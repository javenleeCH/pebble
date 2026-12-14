//! ch28：聚合状态机进 IR——分组哈希与累加全在机器码里。
//!
//! ## 为什么状态机必须全在 IR
//!
//! 第一反应是「哈希表留在宿主，IR 回调宿主查表」。**探针证伪**：
//! `#[no_mangle] extern "C"` 的 Rust 函数在 exe 里不是导出符号，
//! JIT 的符号搜索器（`SearchForAddressOfSymbol`）解析不到——`InvokeFunction` 失败
//! （ch19 的 `memcmp` 能用是因为它在 UCRT/libc 的**已加载 DLL** 里）。
//! 所以：宿主只分配缓冲区，**开放寻址探测与累加全部在 IR 里**。
//!
//! ## ABI
//!
//! ```text
//! func @pebble_agg(%in: i64, %n_in: i64, %ncols: i64,
//!                  %table: i64, %mask: i64, %acc: i64) -> i64
//!   %in     输入列缓冲（packed i128 行主序）
//!   %table  分组键槽位：每槽 nkeys 个 packed i128，空槽 = 全 null 标志
//!   %mask   槽位数 - 1（容量必须是 2 的幂）
//!   %acc    累加器：每组 2 × naggs 个 packed i128
//!   返回    组数
//! ```
//!
//! ## 累加器布局（每聚合 2 槽）
//!
//! | 聚合 | 槽 0 | 槽 1 |
//! |---|---|---|
//! | `count()` / `count(x)` | 计数 | — |
//! | `sum(x)` | 累加值 | 是否见过非 null（0/1；**2 = i64 溢出**） |
//! | `min(x)` / `max(x)` | 当前最优 | 是否见过（0/1） |
//! | `avg(x)` | sum | count |
//!
//! ## 诚实边界
//!
//! - 字符串分组键 / 字符串聚合参数不在子集（packed 装不下 ptr+len）→ 回退行式；
//! - 表容量固定为 2 的幂且 ≥ 2 × 输入行数——**装载因子 ≤ 0.5**，
//!   线性探测不会退化（宿主保证）；
//! - `sum` 的 i64 溢出在 IR 里标成槽 1 = 2，宿主读到后**报错**（与解释器一致）。

use crate::aot::BaseType;
use crate::jit_expr::{Cg, FieldParam, base_type, expr_ty, field_ref, gen_expr};
use pebble_hir::{AggFunc, THirExpr};
use std::collections::HashMap;

/// 一段聚合链：`Scan → (filter →) HashAggregate → 终端`。
#[derive(Clone, Debug)]
pub struct AggChain {
    pub in_fids: Vec<u32>,
    pub filter: Option<THirExpr>,
    /// 分组键（fid, 表达式）
    pub group_keys: Vec<(u32, THirExpr)>,
    /// 聚合绑定（fid, 函数, 参数表达式）
    pub aggs: Vec<(u32, AggFunc, Option<THirExpr>)>,
}

/// 聚合批函数的代码生成产物。
pub struct AggCode {
    pub func_text: String,
    pub params: Vec<crate::aot::ParamKind>,
    pub literals: Vec<String>,
    pub ncols_in: usize,
    pub nkeys: usize,
    pub naggs: usize,
    /// 输出列的 fid 顺序：分组键在前、聚合在后
    pub out_fids: Vec<u32>,
}

/// 空槽标记（packed i128）。
///
/// **不能**用 null 标志（`1 << 64`）：null 分组键本身是合法键，null 键的行
/// 会把每个空槽都当成「未命中且空」→ 每次新建组。取 `2 << 64`——
/// packed 的高位只可能是 0 或 1（null 标志），2 不可能由任何键产生。
const EMPTY: &str = "36893488147419103232"; // 2 << 64

/// 生成聚合批函数文本。
pub fn codegen_agg(chain: &AggChain) -> Result<AggCode, String> {
    let mut cg = Cg::new();
    let ncols_in = chain.in_fids.len();
    let nkeys = chain.group_keys.len();
    let naggs = chain.aggs.len();
    let nacc = naggs * 2;

    // 收集被引用的输入 fid
    let mut referenced: Vec<u32> = Vec::new();
    let push_fields = |e: &THirExpr, out: &mut Vec<u32>| {
        let mut fs = vec![];
        field_ref(e, &mut fs);
        for (f, _) in fs {
            if !out.contains(&f) {
                out.push(f);
            }
        }
    };
    if let Some(p) = &chain.filter {
        push_fields(p, &mut referenced);
    }
    for (_, e) in &chain.group_keys {
        push_fields(e, &mut referenced);
    }
    for (_, _, a) in &chain.aggs {
        if let Some(e) = a {
            push_fields(e, &mut referenced);
        }
    }

    // 参数
    let p_in = cg.param("i64", crate::aot::ParamKind::FieldPacked(0));
    let p_n = cg.param("i64", crate::aot::ParamKind::FieldPacked(1));
    let p_ncols = cg.param("i64", crate::aot::ParamKind::FieldPacked(2));
    let p_table = cg.param("i64", crate::aot::ParamKind::FieldPacked(3));
    let p_mask = cg.param("i64", crate::aot::ParamKind::FieldPacked(4));
    let p_acc = cg.param("i64", crate::aot::ParamKind::FieldPacked(5));

    let nkeys_c = cg.ssa();
    cg.lines
        .push(format!("    {nkeys_c} = arith.constant {nkeys} : i64"));
    let nacc_c = cg.ssa();
    cg.lines
        .push(format!("    {nacc_c} = arith.constant {nacc} : i64"));

    let c16 = cg.ssa();
    cg.lines
        .push(format!("    {c16} = arith.constant 16 : i64"));
    let c1 = cg.ssa();
    cg.lines.push(format!("    {c1} = arith.constant 1 : i64"));
    let empty_c = cg.ssa();
    cg.lines
        .push(format!("    {empty_c} = arith.constant {EMPTY} : i128"));
    let c0_128 = cg.ssa();
    cg.lines
        .push(format!("    {c0_128} = arith.constant 0 : i128"));
    let cmul = cg.ssa();
    cg.lines.push(format!(
        "    {cmul} = arith.constant 11400714819323198485 : i64"
    ));

    let zero = cg.ssa();
    cg.lines
        .push(format!("    {zero} = arith.constant 0 : index"));
    let one = cg.ssa();
    cg.lines
        .push(format!("    {one} = arith.constant 1 : index"));
    let nidx = cg.ssa();
    cg.lines.push(format!(
        "    {nidx} = arith.index_cast {p_n} : i64 to index"
    ));

    // 外层：遍历输入行
    let i = cg.ssa();
    let groups = cg.ssa();
    cg.lines.push(format!(
        "    %ng = scf.for {i} = {zero} to {nidx} step {one} iter_args({groups} = %c0) -> (i64) {{"
    ));
    let i64v = cg.ssa();
    cg.lines.push(format!(
        "        {i64v} = arith.index_cast {i} : index to i64"
    ));

    // 行基址
    let row_off = cg.ssa();
    cg.lines.push(format!(
        "        {row_off} = arith.muli {i64v}, {p_ncols} : i64"
    ));
    let row_bytes = cg.ssa();
    cg.lines.push(format!(
        "        {row_bytes} = arith.muli {row_off}, {c16} : i64"
    ));
    let row_addr = cg.ssa();
    cg.lines.push(format!(
        "        {row_addr} = arith.addi {p_in}, {row_bytes} : i64"
    ));

    // 加载被引用的输入列
    let mut field_params: HashMap<u32, FieldParam> = HashMap::new();
    for fid in &referenced {
        let Some(col) = chain.in_fids.iter().position(|f| f == fid) else {
            return Err(format!("聚合引用了输入缓冲之外的字段 f{fid}"));
        };
        let col_c = cg.ssa();
        cg.lines
            .push(format!("        {col_c} = arith.constant {col} : i64"));
        let off = cg.ssa();
        cg.lines
            .push(format!("        {off} = arith.muli {col_c}, {c16} : i64"));
        let addr = cg.ssa();
        cg.lines.push(format!(
            "        {addr} = arith.addi {row_addr}, {off} : i64"
        ));
        let ptr = cg.ssa();
        cg.lines.push(format!(
            "        {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
        ));
        let v = cg.ssa();
        cg.lines
            .push(format!("        {v} = llvm.load {ptr} : !llvm.ptr -> i128"));
        field_params.insert(*fid, FieldParam::Packed(v));
    }

    // 可选的 filter：谓词为「保留」时才继续
    let body_open = match &chain.filter {
        Some(pred) => {
            let packed = gen_expr(&mut cg, pred, &field_params)?;
            let (flag, val) = cg.unpack(&packed)?;
            let not_null = cg.ssa();
            cg.lines.push(format!(
                "        {not_null} = arith.cmpi eq, {flag}, %c0 : i64"
            ));
            let is_true = cg.ssa();
            cg.lines.push(format!(
                "        {is_true} = arith.cmpi ne, {val}, %c0 : i64"
            ));
            let keep = cg.ssa();
            cg.lines.push(format!(
                "        {keep} = arith.andi {not_null}, {is_true} : i1"
            ));
            Some(keep)
        }
        None => None,
    };
    // filter 的 if：条件不满足 → 直接 yield 原 groups
    let if_res = match &body_open {
        Some(k) => {
            let r = cg.ssa();
            cg.lines
                .push(format!("        {r} = scf.if {k} -> (i64) {{"));
            Some(r)
        }
        None => None,
    };

    // ---- 分组键 ----
    let mut key_vals: Vec<String> = Vec::new();
    for (_, e) in &chain.group_keys {
        let v = match e {
            THirExpr::Field { field, .. } => match field_params.get(field) {
                Some(FieldParam::Packed(p)) => p.clone(),
                _ => gen_expr(&mut cg, e, &field_params)?,
            },
            _ => gen_expr(&mut cg, e, &field_params)?,
        };
        key_vals.push(v);
    }
    // 键的哈希：逐个折叠（key_i * C 异或累加）
    let mut h = if key_vals.is_empty() {
        let z = cg.ssa();
        cg.lines
            .push(format!("        {z} = arith.constant 0 : i64"));
        z
    } else {
        let mut acc = cg.ssa();
        cg.lines.push(format!(
            "        {acc} = arith.trunci {0} : i128 to i64",
            key_vals[0]
        ));
        for kv in key_vals.iter().skip(1) {
            let k64 = cg.ssa();
            cg.lines
                .push(format!("        {k64} = arith.trunci {kv} : i128 to i64"));
            let m = cg.ssa();
            cg.lines
                .push(format!("        {m} = arith.muli {k64}, {cmul} : i64"));
            let x = cg.ssa();
            cg.lines
                .push(format!("        {x} = arith.xori {acc}, {m} : i64"));
            acc = x;
        }
        acc
    };
    let h0 = cg.ssa();
    cg.lines
        .push(format!("        {h0} = arith.muli {h}, {cmul} : i64"));
    let hslot = cg.ssa();
    cg.lines
        .push(format!("        {hslot} = arith.andi {h0}, {p_mask} : i64"));
    h = hslot;

    // ---- 开放寻址探测（scf.while）----
    // 状态：found(0/1) / slot / groups
    let f0 = cg.ssa();
    cg.lines
        .push(format!("        {f0} = arith.constant 0 : i64"));
    let r0 = cg.ssa();
    let r1 = cg.ssa();
    let r2 = cg.ssa();
    cg.lines.push(format!(
        "        {r0}, {r1}, {r2} = scf.while (%fd = {f0}, %sl = {h}, %gp = {groups}) : (i64, i64, i64) -> (i64, i64, i64) {{"
    ));
    let cont = cg.ssa();
    cg.lines.push(format!(
        "            {cont} = arith.cmpi eq, %fd, %c0 : i64"
    ));
    cg.lines.push(format!(
        "            scf.condition({cont}) %fd, %sl, %gp : i64, i64, i64"
    ));
    cg.lines.push("        } do {".into());
    cg.lines
        .push("        ^bb0(%fd2: i64, %sl2: i64, %gp2: i64):".into());

    // 槽位基址：table + slot * nkeys * 16
    let s_off = cg.ssa();
    cg.lines.push(format!(
        "            {s_off} = arith.muli %sl2, {nkeys_c} : i64"
    ));
    let s_bytes = cg.ssa();
    cg.lines.push(format!(
        "            {s_bytes} = arith.muli {s_off}, {c16} : i64"
    ));
    let s_addr = cg.ssa();
    cg.lines.push(format!(
        "            {s_addr} = arith.addi {p_table}, {s_bytes} : i64"
    ));

    // 逐键比较：全等 = 命中；任一为空标记 = 空槽
    let mut all_match: Option<String> = None;
    let mut any_empty: Option<String> = None;
    for (ki, kv) in key_vals.iter().enumerate() {
        let kc = cg.ssa();
        cg.lines
            .push(format!("            {kc} = arith.constant {ki} : i64"));
        let off = cg.ssa();
        cg.lines
            .push(format!("            {off} = arith.muli {kc}, {c16} : i64"));
        let addr = cg.ssa();
        cg.lines.push(format!(
            "            {addr} = arith.addi {s_addr}, {off} : i64"
        ));
        let ptr = cg.ssa();
        cg.lines.push(format!(
            "            {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
        ));
        let cur = cg.ssa();
        cg.lines.push(format!(
            "            {cur} = llvm.load {ptr} : !llvm.ptr -> i128"
        ));
        let eq = cg.ssa();
        cg.lines.push(format!(
            "            {eq} = arith.cmpi eq, {cur}, {kv} : i128"
        ));
        let is_empty = cg.ssa();
        cg.lines.push(format!(
            "            {is_empty} = arith.cmpi eq, {cur}, {empty_c} : i128"
        ));
        all_match = Some(match all_match {
            None => eq,
            Some(prev) => {
                let a = cg.ssa();
                cg.lines
                    .push(format!("            {a} = arith.andi {prev}, {eq} : i1"));
                a
            }
        });
        any_empty = Some(match any_empty {
            None => is_empty,
            Some(prev) => {
                let a = cg.ssa();
                cg.lines.push(format!(
                    "            {a} = arith.ori {prev}, {is_empty} : i1"
                ));
                a
            }
        });
    }
    let (hit_c, empty_c2) = match (all_match, any_empty) {
        (Some(m), Some(e)) => (m, e),
        _ => {
            // 无分组键（全局聚合）：总是命中同一个槽 0
            let t = cg.ssa();
            cg.lines
                .push(format!("            {t} = arith.constant true"));
            (t, cg.ssa())
        }
    };
    // 空槽且非命中 → 写入键、groups+1
    let not_hit = cg.ssa();
    cg.lines.push(format!(
        "            {not_hit} = arith.xori {hit_c}, %true : i1"
    ));
    let is_new = cg.ssa();
    cg.lines.push(format!(
        "            {is_new} = arith.andi {empty_c2}, {not_hit} : i1"
    ));
    // 空槽且非命中 → 新组：写键 + 累加器清零（**只在 is_new 时**——
    // 无条件写会清掉已有组的累加器，命中时把状态抹掉）。
    cg.lines.push(format!("            scf.if {is_new} {{"));
    for (ki, kv) in key_vals.iter().enumerate() {
        let kc = cg.ssa();
        cg.lines
            .push(format!("                {kc} = arith.constant {ki} : i64"));
        let off = cg.ssa();
        cg.lines.push(format!(
            "                {off} = arith.muli {kc}, {c16} : i64"
        ));
        let addr = cg.ssa();
        cg.lines.push(format!(
            "                {addr} = arith.addi {s_addr}, {off} : i64"
        ));
        let ptr = cg.ssa();
        cg.lines.push(format!(
            "                {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
        ));
        cg.lines.push(format!(
            "                llvm.store {kv}, {ptr} : i128, !llvm.ptr"
        ));
    }
    // 累加器基址：acc + slot * nacc * 16
    let a_off = cg.ssa();
    cg.lines.push(format!(
        "                {a_off} = arith.muli %sl2, {nacc_c} : i64"
    ));
    let a_bytes = cg.ssa();
    cg.lines.push(format!(
        "                {a_bytes} = arith.muli {a_off}, {c16} : i64"
    ));
    let a_addr = cg.ssa();
    cg.lines.push(format!(
        "                {a_addr} = arith.addi {p_acc}, {a_bytes} : i64"
    ));
    // 新组：累加器清零
    for ai in 0..nacc {
        let ac = cg.ssa();
        cg.lines
            .push(format!("                {ac} = arith.constant {ai} : i64"));
        let off = cg.ssa();
        cg.lines.push(format!(
            "                {off} = arith.muli {ac}, {c16} : i64"
        ));
        let addr = cg.ssa();
        cg.lines.push(format!(
            "                {addr} = arith.addi {a_addr}, {off} : i64"
        ));
        let ptr = cg.ssa();
        cg.lines.push(format!(
            "                {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
        ));
        cg.lines.push(format!(
            "                llvm.store {c0_128}, {ptr} : i128, !llvm.ptr"
        ));
    }
    cg.lines.push("            }".into());
    let gp_new = cg.ssa();
    cg.lines.push(format!(
        "            {gp_new} = arith.addi %gp2, {c1} : i64"
    ));
    let gp_out = cg.ssa();
    cg.lines.push(format!(
        "            {gp_out} = arith.select {is_new}, {gp_new}, %gp2 : i64"
    ));
    let found = cg.ssa();
    cg.lines.push(format!(
        "            {found} = arith.ori {hit_c}, {is_new} : i1"
    ));
    let found64 = cg.ssa();
    cg.lines.push(format!(
        "            {found64} = arith.extui {found} : i1 to i64"
    ));
    let s_next = cg.ssa();
    cg.lines.push(format!(
        "            {s_next} = arith.addi %sl2, {c1} : i64"
    ));
    let s_wrap = cg.ssa();
    cg.lines.push(format!(
        "            {s_wrap} = arith.andi {s_next}, {p_mask} : i64"
    ));
    // **命中的槽是当前探测槽**（`%sl2`），不是下一个——退出后累加器要写到
    // 命中的那一组，否则写到隔壁槽（第一版就错在这里）。
    let s_out = cg.ssa();
    cg.lines.push(format!(
        "            {s_out} = arith.select {found}, %sl2, {s_wrap} : i64"
    ));
    cg.lines.push(format!(
        "            scf.yield {found64}, {s_out}, {gp_out} : i64, i64, i64"
    ));
    cg.lines.push("        }".into());

    // ---- 累加器更新（对每个聚合）----
    let slot = r1.clone();
    let a_off2 = cg.ssa();
    cg.lines.push(format!(
        "        {a_off2} = arith.muli {slot}, {nacc_c} : i64"
    ));
    let a_bytes2 = cg.ssa();
    cg.lines.push(format!(
        "        {a_bytes2} = arith.muli {a_off2}, {c16} : i64"
    ));
    let a_addr2 = cg.ssa();
    cg.lines.push(format!(
        "        {a_addr2} = arith.addi {p_acc}, {a_bytes2} : i64"
    ));

    for (ai, (_, func, arg)) in chain.aggs.iter().enumerate() {
        let base = ai * 2;
        // 槽地址
        let load_slot = |cg: &mut Cg, base: &str, idx: usize| -> (String, String) {
            let c = cg.ssa();
            cg.lines
                .push(format!("        {c} = arith.constant {idx} : i64"));
            let off = cg.ssa();
            cg.lines
                .push(format!("        {off} = arith.muli {c}, {c16} : i64"));
            let addr = cg.ssa();
            cg.lines
                .push(format!("        {addr} = arith.addi {base}, {off} : i64"));
            let ptr = cg.ssa();
            cg.lines.push(format!(
                "        {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
            ));
            let v = cg.ssa();
            cg.lines
                .push(format!("        {v} = llvm.load {ptr} : !llvm.ptr -> i128"));
            (ptr, v)
        };
        let (ptr0, cur0) = load_slot(&mut cg, &a_addr2, base);
        let (_ptr1, cur1) = load_slot(&mut cg, &a_addr2, base + 1);

        // 参数值（可能没有：count()）
        let arg_packed = match arg {
            Some(e) => Some(match e {
                THirExpr::Field { field, .. } => match field_params.get(field) {
                    Some(FieldParam::Packed(p)) => p.clone(),
                    _ => gen_expr(&mut cg, e, &field_params)?,
                },
                _ => gen_expr(&mut cg, e, &field_params)?,
            }),
            None => None,
        };
        let is_float = arg
            .as_ref()
            .map(|e| matches!(base_type(expr_ty(e)), BaseType::F64))
            .unwrap_or(false);

        match func {
            AggFunc::Count => {
                // count()：每行 +1；count(x)：x 非 null +1
                let inc_c = match &arg_packed {
                    None => {
                        let t = cg.ssa();
                        cg.lines.push(format!("        {t} = arith.constant true"));
                        t
                    }
                    Some(p) => {
                        let (f, _) = cg.unpack(p)?;
                        let c = cg.ssa();
                        cg.lines
                            .push(format!("        {c} = arith.cmpi eq, {f}, %c0 : i64"));
                        c
                    }
                };
                let cur = cg.ssa();
                cg.lines
                    .push(format!("        {cur} = arith.trunci {cur0} : i128 to i64"));
                let n1 = cg.ssa();
                cg.lines
                    .push(format!("        {n1} = arith.addi {cur}, {c1} : i64"));
                let sel = cg.ssa();
                cg.lines.push(format!(
                    "        {sel} = arith.select {inc_c}, {n1}, {cur} : i64"
                ));
                let z = cg.ssa();
                cg.lines
                    .push(format!("        {z} = arith.extui {sel} : i64 to i128"));
                cg.lines
                    .push(format!("        llvm.store {z}, {ptr0} : i128, !llvm.ptr"));
            }
            AggFunc::Sum | AggFunc::Avg => {
                let Some(p) = &arg_packed else {
                    return Err("sum/avg 需要参数".into());
                };
                let (flag, val) = cg.unpack(p)?;
                let not_null = cg.ssa();
                cg.lines.push(format!(
                    "        {not_null} = arith.cmpi eq, {flag}, %c0 : i64"
                ));
                // 累加（i64 checked / f64 直接加）。
                // **avg 的 sum 恒为 f64**（解释器：`total += v as f64`）——
                // 即使参数是 i64 也要先 sitofp，否则槽里存的是整数、和/计数就错了。
                let as_f64 = is_float || matches!(func, AggFunc::Avg);
                let (sum128, ovf64) = if as_f64 {
                    // f64 累加：packed 低 64 位是位模式——先 trunci 再 bitcast
                    // （i128 不能直接 bitcast 到 f64）
                    let cur64 = cg.ssa();
                    cg.lines.push(format!(
                        "        {cur64} = arith.trunci {cur0} : i128 to i64"
                    ));
                    let cur_f = cg.ssa();
                    cg.lines.push(format!(
                        "        {cur_f} = arith.bitcast {cur64} : i64 to f64"
                    ));
                    let v_f = cg.ssa();
                    if is_float {
                        cg.lines
                            .push(format!("        {v_f} = arith.bitcast {val} : i64 to f64"));
                    } else {
                        cg.lines
                            .push(format!("        {v_f} = arith.sitofp {val} : i64 to f64"));
                    }
                    let s = cg.ssa();
                    cg.lines
                        .push(format!("        {s} = arith.addf {cur_f}, {v_f} : f64"));
                    let s_i = cg.ssa();
                    cg.lines
                        .push(format!("        {s_i} = arith.bitcast {s} : f64 to i64"));
                    let s128 = cg.ssa();
                    cg.lines
                        .push(format!("        {s128} = arith.extui {s_i} : i64 to i128"));
                    let no_ovf = cg.ssa();
                    cg.lines
                        .push(format!("        {no_ovf} = arith.constant 0 : i64"));
                    (s128, no_ovf)
                } else {
                    let cur = cg.ssa();
                    cg.lines
                        .push(format!("        {cur} = arith.trunci {cur0} : i128 to i64"));
                    let s = cg.ssa();
                    cg.lines
                        .push(format!("        {s} = arith.addi {cur}, {val} : i64"));
                    let xa = cg.ssa();
                    cg.lines
                        .push(format!("        {xa} = arith.xori {cur}, {val} : i64"));
                    let xb = cg.ssa();
                    cg.lines
                        .push(format!("        {xb} = arith.xori {s}, {cur} : i64"));
                    let bad = cg.ssa();
                    cg.lines
                        .push(format!("        {bad} = arith.andi {xa}, {xb} : i64"));
                    let ovf_c = cg.ssa();
                    cg.lines.push(format!(
                        "        {ovf_c} = arith.cmpi slt, {bad}, %c0 : i64"
                    ));
                    let ovf = cg.ssa();
                    cg.lines
                        .push(format!("        {ovf} = arith.extui {ovf_c} : i1 to i64"));
                    let s128 = cg.ssa();
                    cg.lines
                        .push(format!("        {s128} = arith.extui {s} : i64 to i128"));
                    (s128, ovf)
                };
                // 非 null 才写
                let cur_s = cg.ssa();
                cg.lines.push(format!(
                    "        {cur_s} = arith.trunci {cur0} : i128 to i64"
                ));
                let s64 = cg.ssa();
                cg.lines.push(format!(
                    "        {s64} = arith.trunci {sum128} : i128 to i64"
                ));
                let new_val = cg.ssa();
                cg.lines.push(format!(
                    "        {new_val} = arith.select {not_null}, {s64}, {cur_s} : i64"
                ));
                let new128 = cg.ssa();
                cg.lines.push(format!(
                    "        {new128} = arith.extui {new_val} : i64 to i128"
                ));
                cg.lines.push(format!(
                    "        llvm.store {new128}, {ptr0} : i128, !llvm.ptr"
                ));
                // 槽 1：sum 记「是否见过」（溢出标 2）；avg 记 count
                let seen = cg.ssa();
                cg.lines.push(format!(
                    "        {seen} = arith.trunci {cur1} : i128 to i64"
                ));
                if matches!(func, AggFunc::Avg) {
                    let n1 = cg.ssa();
                    cg.lines
                        .push(format!("        {n1} = arith.addi {seen}, {c1} : i64"));
                    let new_seen = cg.ssa();
                    cg.lines.push(format!(
                        "        {new_seen} = arith.select {not_null}, {n1}, {seen} : i64"
                    ));
                    let ns128 = cg.ssa();
                    cg.lines.push(format!(
                        "        {ns128} = arith.extui {new_seen} : i64 to i128"
                    ));
                    // avg 的槽 1 写回（用第二个槽的指针）
                    let c = cg.ssa();
                    cg.lines
                        .push(format!("        {c} = arith.constant {} : i64", base + 1));
                    let off = cg.ssa();
                    cg.lines
                        .push(format!("        {off} = arith.muli {c}, {c16} : i64"));
                    let addr = cg.ssa();
                    cg.lines.push(format!(
                        "        {addr} = arith.addi {a_addr2}, {off} : i64"
                    ));
                    let ptr = cg.ssa();
                    cg.lines.push(format!(
                        "        {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
                    ));
                    cg.lines.push(format!(
                        "        llvm.store {ns128}, {ptr} : i128, !llvm.ptr"
                    ));
                } else {
                    // 槽 1 = 是否见过（1）；溢出 → 2
                    let ovf2 = cg.ssa();
                    cg.lines
                        .push(format!("        {ovf2} = arith.addi {ovf64}, %c1 : i64"));
                    let two = cg.ssa();
                    cg.lines
                        .push(format!("        {two} = arith.constant 2 : i64"));
                    let ovf_flag = cg.ssa();
                    cg.lines.push(format!(
                        "        {ovf_flag} = arith.select {not_null}, {ovf2}, {seen} : i64"
                    ));
                    // 溢出时置 2：flag = seen==0 ? (ovf ? 2 : 1) : seen
                    let is_ovf = cg.ssa();
                    cg.lines.push(format!(
                        "        {is_ovf} = arith.cmpi ne, {ovf64}, %c0 : i64"
                    ));
                    let v_ovf = cg.ssa();
                    cg.lines.push(format!(
                        "        {v_ovf} = arith.select {is_ovf}, {two}, %c1 : i64"
                    ));
                    let v_new = cg.ssa();
                    cg.lines.push(format!(
                        "        {v_new} = arith.select {not_null}, {v_ovf}, {seen} : i64"
                    ));
                    let _ = ovf_flag;
                    let ns128 = cg.ssa();
                    cg.lines.push(format!(
                        "        {ns128} = arith.extui {v_new} : i64 to i128"
                    ));
                    let c = cg.ssa();
                    cg.lines
                        .push(format!("        {c} = arith.constant {} : i64", base + 1));
                    let off = cg.ssa();
                    cg.lines
                        .push(format!("        {off} = arith.muli {c}, {c16} : i64"));
                    let addr = cg.ssa();
                    cg.lines.push(format!(
                        "        {addr} = arith.addi {a_addr2}, {off} : i64"
                    ));
                    let ptr = cg.ssa();
                    cg.lines.push(format!(
                        "        {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
                    ));
                    cg.lines.push(format!(
                        "        llvm.store {ns128}, {ptr} : i128, !llvm.ptr"
                    ));
                }
            }
            AggFunc::Min | AggFunc::Max => {
                let Some(p) = &arg_packed else {
                    return Err("min/max 需要参数".into());
                };
                let (flag, val) = cg.unpack(p)?;
                let not_null = cg.ssa();
                cg.lines.push(format!(
                    "        {not_null} = arith.cmpi eq, {flag}, %c0 : i64"
                ));
                let seen = cg.ssa();
                cg.lines.push(format!(
                    "        {seen} = arith.trunci {cur1} : i128 to i64"
                ));
                let not_seen = cg.ssa();
                cg.lines.push(format!(
                    "        {not_seen} = arith.cmpi eq, {seen}, %c0 : i64"
                ));
                let cur = cg.ssa();
                cg.lines
                    .push(format!("        {cur} = arith.trunci {cur0} : i128 to i64"));
                let better = cg.ssa();
                if is_float {
                    let cf = cg.ssa();
                    cg.lines
                        .push(format!("        {cf} = arith.bitcast {cur} : i64 to f64"));
                    let vf = cg.ssa();
                    cg.lines
                        .push(format!("        {vf} = arith.bitcast {val} : i64 to f64"));
                    let pred = if matches!(func, AggFunc::Min) {
                        "olt"
                    } else {
                        "ogt"
                    };
                    cg.lines.push(format!(
                        "        {better} = arith.cmpf {pred}, {vf}, {cf} : f64"
                    ));
                } else {
                    let pred = if matches!(func, AggFunc::Min) {
                        "slt"
                    } else {
                        "sgt"
                    };
                    cg.lines.push(format!(
                        "        {better} = arith.cmpi {pred}, {val}, {cur} : i64"
                    ));
                }
                let take = cg.ssa();
                cg.lines.push(format!(
                    "        {take} = arith.ori {not_seen}, {better} : i1"
                ));
                let take2 = cg.ssa();
                cg.lines.push(format!(
                    "        {take2} = arith.andi {take}, {not_null} : i1"
                ));
                let new_val = cg.ssa();
                cg.lines.push(format!(
                    "        {new_val} = arith.select {take2}, {val}, {cur} : i64"
                ));
                let new128 = cg.ssa();
                cg.lines.push(format!(
                    "        {new128} = arith.extui {new_val} : i64 to i128"
                ));
                cg.lines.push(format!(
                    "        llvm.store {new128}, {ptr0} : i128, !llvm.ptr"
                ));
                // 槽 1 = 是否见过
                let one = cg.ssa();
                cg.lines
                    .push(format!("        {one} = arith.constant 1 : i64"));
                let new_seen = cg.ssa();
                cg.lines.push(format!(
                    "        {new_seen} = arith.select {not_null}, {one}, {seen} : i64"
                ));
                let ns128 = cg.ssa();
                cg.lines.push(format!(
                    "        {ns128} = arith.extui {new_seen} : i64 to i128"
                ));
                let c = cg.ssa();
                cg.lines
                    .push(format!("        {c} = arith.constant {} : i64", base + 1));
                let off = cg.ssa();
                cg.lines
                    .push(format!("        {off} = arith.muli {c}, {c16} : i64"));
                let addr = cg.ssa();
                cg.lines.push(format!(
                    "        {addr} = arith.addi {a_addr2}, {off} : i64"
                ));
                let ptr = cg.ssa();
                cg.lines.push(format!(
                    "        {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
                ));
                cg.lines.push(format!(
                    "        llvm.store {ns128}, {ptr} : i128, !llvm.ptr"
                ));
            }
        }
    }

    // 收尾
    let yield_expr = match if_res {
        Some(r) => {
            cg.lines.push(format!("            scf.yield {r2} : i64"));
            cg.lines.push("        } else {".into());
            cg.lines
                .push(format!("            scf.yield {groups} : i64"));
            cg.lines.push("        }".into());
            r
        }
        None => r2.clone(),
    };
    cg.lines
        .push(format!("        scf.yield {yield_expr} : i64"));
    cg.lines.push("    }".into());
    cg.lines.push("    return %ng : i64".into());

    let func_text = format!(
        "  func.func @pebble_agg({}) -> i64\n      attributes {{ llvm.emit_c_interface }} {{\n{}\n  }}\n",
        cg.params_mlir.join(", "),
        cg.lines.join("\n")
    );

    let mut out_fids: Vec<u32> = chain.group_keys.iter().map(|(f, _)| *f).collect();
    out_fids.extend(chain.aggs.iter().map(|(f, _, _)| *f));

    Ok(AggCode {
        func_text,
        params: cg.params_kind,
        literals: cg.string_literals,
        ncols_in,
        nkeys,
        naggs,
        out_fids,
    })
}

// ---------- 聚合批执行器 ----------

/// 编译好的聚合批函数。
pub struct AggFn {
    engine: melior::ExecutionEngine,
    params: Vec<crate::aot::ParamKind>,
    literals: Vec<String>,
    ncols_in: usize,
    nkeys: usize,
    naggs: usize,
    out_fids: Vec<u32>,
    /// 每个聚合的输出类型（宿主解码用）
    agg_types: Vec<BaseType>,
}

impl AggFn {
    pub fn compile(chain: &AggChain) -> Result<Self, String> {
        let code = codegen_agg(chain)?;
        let text = crate::jit_expr::module_text(&[code.func_text]);
        let engine = crate::jit_expr::with_lowered_module(&text, |module| {
            melior::ExecutionEngine::new(module, 2, &[], false, false)
                .map_err(|e| format!("聚合批函数 ExecutionEngine 创建失败: {e:?}"))
        })?;
        let agg_types = chain
            .aggs
            .iter()
            .map(|(_, f, a)| {
                // count 恒 i64；其余按参数类型
                match f {
                    AggFunc::Count => BaseType::I64,
                    AggFunc::Avg => BaseType::F64,
                    _ => a
                        .as_ref()
                        .map(|e| base_type(expr_ty(e)))
                        .unwrap_or(BaseType::I64),
                }
            })
            .collect();
        Ok(Self {
            engine,
            params: code.params,
            literals: code.literals,
            ncols_in: code.ncols_in,
            nkeys: code.nkeys,
            naggs: code.naggs,
            out_fids: code.out_fids,
            agg_types,
        })
    }

    pub fn ncols_in(&self) -> usize {
        self.ncols_in
    }
    pub fn nkeys(&self) -> usize {
        self.nkeys
    }
    pub fn naggs(&self) -> usize {
        self.naggs
    }
    pub fn out_fids(&self) -> &[u32] {
        &self.out_fids
    }
    pub fn agg_types(&self) -> &[BaseType] {
        &self.agg_types
    }

    /// 跑一批聚合。`table` 需预填空槽标记、容量为 2 的幂且 ≥ 2 × n_in；
    /// `acc` 容量 = 槽位数 × 2 × naggs。返回组数。
    pub fn run(
        &self,
        in_buf: &[i128],
        n_in: usize,
        table: &mut [i128],
        acc: &mut [i128],
    ) -> Result<usize, String> {
        let cap = table.len() / self.nkeys.max(1);
        if cap == 0 || (cap & (cap - 1)) != 0 {
            return Err(format!("表容量必须是 2 的幂，实际 {cap}"));
        }
        if cap < n_in * 2 {
            return Err(format!(
                "表容量 {cap} 不足：需 ≥ 2 × 输入行数 {}（装载因子 ≤ 0.5）",
                n_in * 2
            ));
        }
        let mask = (cap - 1) as i64;
        let in_ptr = in_buf.as_ptr() as i64;
        let n_i64 = n_in as i64;
        let ncols_i64 = self.ncols_in as i64;
        let table_ptr = table.as_mut_ptr() as i64;
        let acc_ptr = acc.as_mut_ptr() as i64;

        let mut slots: Vec<*mut ()> = vec![
            &in_ptr as *const i64 as *mut (),
            &n_i64 as *const i64 as *mut (),
            &ncols_i64 as *const i64 as *mut (),
            &table_ptr as *const i64 as *mut (),
            &mask as *const i64 as *mut (),
            &acc_ptr as *const i64 as *mut (),
        ];
        for kind in self.params.iter().skip(6) {
            let idx = match kind {
                crate::aot::ParamKind::LitStrPtr(k) | crate::aot::ParamKind::LitStrLen(k) => *k,
                _ => return Err("聚合批函数第 7 个起参数应是字符串字面量".into()),
            };
            let s = self.literals.get(idx).ok_or("字面量索引越界")?;
            let (ptr, len) = if matches!(kind, crate::aot::ParamKind::LitStrPtr(_)) {
                (s.as_ptr() as i64, 0i64)
            } else {
                (0i64, s.len() as i64)
            };
            slots.push(if matches!(kind, crate::aot::ParamKind::LitStrPtr(_)) {
                &ptr as *const i64 as *mut ()
            } else {
                &len as *const i64 as *mut ()
            });
        }
        let mut result: i64 = -1;
        slots.push(&mut result as *mut i64 as *mut ());

        unsafe {
            self.engine
                .invoke_packed("pebble_agg", &mut slots[..])
                .map_err(|e| format!("聚合批函数 invoke_packed 失败: {e:?}"))?;
        }
        if result < 0 {
            return Err("聚合批函数返回了负的组数".into());
        }
        Ok(result as usize)
    }
}

/// 空槽标记（宿主预填表用）。
pub const EMPTY_SLOT: i128 = 2i128 << 64;
