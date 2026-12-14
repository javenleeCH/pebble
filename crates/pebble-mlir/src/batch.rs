//! ch27：行级算子链的**批函数**——把 filter / extend / select 的行循环搬进 IR。
//!
//! ## 为什么这是 M4 的新边界
//!
//! ch19 立的边界是「表达式编译成机器码，算子控制流在宿主」。ch27 把控制流
//! 往前推一格：**行循环本身进 IR**（`scf.for`），宿主只负责 CSV 解码与缓冲区分配。
//!
//! ## ABI（裸指针 + 计数；探针实测可行）
//!
//! ```text
//! func @pebble_batch(%in: i64, %n_in: i64, %ncols: i64, %out: i64) -> i64
//!   %in   输入列缓冲：packed i128 行主序（n_in × ncols）
//!   %out  输出列缓冲：packed i128 行主序（容量 n_in × n_out_cols）
//!   返回  输出行数
//! ```
//!
//! 三个必须记住的坑（都来自 ch27 的可行性探针）：
//! 1. **`convert-to-llvm` 不降级 `scf`**——必须先跑 `convert-scf-to-cf`，
//!    否则留下 `unrealized_conversion_cast`，ExecutionEngine 直接创建失败；
//! 2. **`scf.for` 的归纳变量是 `index`**——用 `arith.index_cast` 转 i64 再算偏移；
//! 3. **`invoke_packed` 的参数是「指向参数值的指针」**——`%in: i64` 期望的是
//!    数据地址的**整数值**，所以要把数据指针存进 i64 变量再传它的地址
//!    （传 `Vec` 结构体的地址会访问违例）。
//!
//! ## 诚实边界
//!
//! - **字符串列不进批函数**（packed 装不下 ptr+len）——含字符串字段的链回退行式；
//! - sort / distinct / join / aggregate 仍在宿主（它们的控制流不是「行循环」）；
//! - 批函数**不短路**：filter 之后 extend 与 select 的表达式只对保留的行求值
//!   （`scf.if` 包住），但两支共享的输入列加载在外层——无副作用，语义等价。

use crate::aot::{BaseType, ParamKind};
use crate::jit_expr::{Cg, FieldParam, base_type, expr_ty, field_ref, gen_expr, is_str_typed};
use pebble_hir::THirExpr;
use std::collections::HashMap;

/// 一段行级算子链：filter → extend → select。
#[derive(Clone, Debug)]
pub struct RowChain {
    /// 输入缓冲的列顺序（field id）
    pub in_fids: Vec<u32>,
    /// filter 谓词（None = 不过滤）
    pub filter: Option<THirExpr>,
    /// extend 绑定（按顺序求值，后面的可引用前面的）
    pub extends: Vec<(u32, THirExpr)>,
    /// 投影（None = 保留输入列 + 绑定列）
    pub projections: Option<Vec<(u32, THirExpr)>>,
    /// ch29：排序键（表达式, desc）——输出列**末尾追加**，宿主据此排序。
    /// 键在 IR 里内联计算（与业务列同批），排序内核在宿主（IR 回调 Rust 不可行）。
    pub sort_keys: Vec<(THirExpr, bool)>,
}

/// 批函数的代码生成产物。
pub struct BatchCode {
    pub func_text: String,
    /// 字符串字面量参数（顺序在固定参数之后）
    pub params: Vec<ParamKind>,
    pub literals: Vec<String>,
    /// 输入/输出列数（编组缓冲用）
    pub ncols_in: usize,
    pub ncols_out: usize,
    /// 输出列的 field id 顺序（业务列，不含排序键列）
    pub out_fids: Vec<u32>,
    /// 排序键列数（输出缓冲末尾追加；宿主解码后排序）
    pub n_sort_keys: usize,
}

/// 链里是否出现字符串（字符串列不进批函数）。
pub fn chain_has_string(chain: &RowChain, field_types: &HashMap<u32, BaseType>) -> bool {
    let mut str_seen = |fid: &u32| matches!(field_types.get(fid), Some(BaseType::Str));
    if chain.in_fids.iter().any(&mut str_seen) {
        return true;
    }
    let exprs = chain
        .filter
        .iter()
        .chain(chain.extends.iter().map(|(_, e)| e))
        .chain(
            chain
                .projections
                .iter()
                .flat_map(|p| p.iter().map(|(_, e)| e)),
        );
    for e in exprs {
        if is_str_typed(e) {
            return true;
        }
        let mut fields = vec![];
        field_ref(e, &mut fields);
        if fields.iter().any(|(f, _)| str_seen(f)) {
            return true;
        }
    }
    false
}

/// 生成批函数文本。
///
/// `field_types`：fid → 基类型（只用于字符串判定与类型检查）。
pub fn codegen_batch(chain: &RowChain) -> Result<BatchCode, String> {
    let mut cg = Cg::new();
    let ncols_in = chain.in_fids.len();

    // 收集链里引用的全部输入 fid（只为它们生成 load）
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
    for (_, e) in &chain.extends {
        push_fields(e, &mut referenced);
    }
    if let Some(ps) = &chain.projections {
        for (_, e) in ps {
            push_fields(e, &mut referenced);
        }
    }
    // 输出列：投影列表，或「输入列 + 绑定列」。
    // `None` 表达式 = 直接拷贝该 fid 已加载/已求值的 SSA（不重新求值）。
    let out_cols: Vec<(u32, Option<THirExpr>)> = match &chain.projections {
        Some(ps) => ps.iter().map(|(f, e)| (*f, Some(e.clone()))).collect(),
        None => {
            let mut v: Vec<(u32, Option<THirExpr>)> =
                chain.in_fids.iter().map(|f| (*f, None)).collect();
            for (fid, _) in &chain.extends {
                v.push((*fid, None));
            }
            v
        }
    };
    for e in out_cols.iter().filter_map(|(_, e)| e.as_ref()) {
        push_fields(e, &mut referenced);
    }
    // ch29：排序键也引用输入列——同样要预加载
    for (e, _) in &chain.sort_keys {
        push_fields(e, &mut referenced);
    }
    let ncols_out = out_cols.len() + chain.sort_keys.len();

    // 函数参数：in, n_in, ncols_in, out
    let p_in = cg.param("i64", ParamKind::FieldPacked(0)); // 编组时按固定顺序覆盖
    let p_n = cg.param("i64", ParamKind::FieldPacked(1));
    let p_ncols = cg.param("i64", ParamKind::FieldPacked(2));
    let p_out = cg.param("i64", ParamKind::FieldPacked(3));

    // 输出列数是编译期常量
    let n_out_c = cg.ssa();
    cg.lines
        .push(format!("    {n_out_c} = arith.constant {ncols_out} : i64"));

    // 循环边界：index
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

    let c16 = cg.ssa();
    cg.lines
        .push(format!("    {c16} = arith.constant 16 : i64"));
    let c1 = cg.ssa();
    cg.lines.push(format!("    {c1} = arith.constant 1 : i64"));

    // 循环体（手工展开 scf.for 的结构，便于把 gen_expr 嵌进去）
    let i = cg.ssa();
    let o = cg.ssa();
    cg.lines.push(format!(
        "    %cnt = scf.for {i} = {zero} to {nidx} step {one} iter_args({o} = %c0) -> (i64) {{"
    ));

    let i64v = cg.ssa();
    cg.lines.push(format!(
        "        {i64v} = arith.index_cast {i} : index to i64"
    ));

    // 行基址：in + i * ncols_in * 16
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

    // 加载被引用的输入列 → field_params
    let mut field_params: HashMap<u32, FieldParam> = HashMap::new();
    for fid in &referenced {
        let Some(col) = chain.in_fids.iter().position(|f| f == fid) else {
            continue; // 引用的是 extend 的绑定（稍后填）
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

    // filter 谓词 → keep (i1)
    let keep_c = match &chain.filter {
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
            let k = cg.ssa();
            cg.lines.push(format!(
                "        {k} = arith.andi {not_null}, {is_true} : i1"
            ));
            Some(k)
        }
        None => None,
    };

    // 保留分支：extend 绑定 → 输出列求值 → 写 out。
    // **scf.if 的开头必须在内容之前发出**——gen_expr 直接 push 到 cg.lines，
    // 所以先开 if，再生成内容，最后 yield 与收尾。
    let if_result = match &keep_c {
        Some(k) => {
            let r = cg.ssa();
            cg.lines
                .push(format!("        {r} = scf.if {k} -> (i64) {{"));
            Some(r)
        }
        None => None,
    };

    // extend 绑定（后面可引用前面的）
    let mut ext_params: HashMap<u32, FieldParam> = field_params
        .iter()
        .map(|(k, v)| {
            (
                *k,
                match v {
                    FieldParam::Packed(p) => FieldParam::Packed(p.clone()),
                    FieldParam::Str(a, b) => FieldParam::Str(a.clone(), b.clone()),
                },
            )
        })
        .collect();
    for (fid, e) in &chain.extends {
        let v = gen_expr(&mut cg, e, &ext_params)?;
        ext_params.insert(*fid, FieldParam::Packed(v));
    }

    // 输出行基址：out + o * n_out * 16
    let out_off = cg.ssa();
    cg.lines.push(format!(
        "        {out_off} = arith.muli {o}, {n_out_c} : i64"
    ));
    let out_bytes = cg.ssa();
    cg.lines.push(format!(
        "        {out_bytes} = arith.muli {out_off}, {c16} : i64"
    ));
    let out_addr = cg.ssa();
    cg.lines.push(format!(
        "        {out_addr} = arith.addi {p_out}, {out_bytes} : i64"
    ));
    for (col, (fid, e)) in out_cols.iter().enumerate() {
        let v = match e {
            // 纯字段引用（或无表达式）：直接取已加载/已求值的 SSA
            None => match ext_params.get(fid) {
                Some(FieldParam::Packed(p)) => p.clone(),
                Some(FieldParam::Str(..)) => {
                    return Err("批函数不支持字符串列".into());
                }
                None => return Err(format!("输出列引用了未加载的字段 f{fid}")),
            },
            Some(THirExpr::Field { field, .. }) => match ext_params.get(field) {
                Some(FieldParam::Packed(p)) => p.clone(),
                _ => gen_expr(&mut cg, e.as_ref().unwrap(), &ext_params)?,
            },
            Some(expr) => gen_expr(&mut cg, expr, &ext_params)?,
        };
        let col_c = cg.ssa();
        cg.lines
            .push(format!("        {col_c} = arith.constant {col} : i64"));
        let off = cg.ssa();
        cg.lines
            .push(format!("        {off} = arith.muli {col_c}, {c16} : i64"));
        let addr = cg.ssa();
        cg.lines.push(format!(
            "        {addr} = arith.addi {out_addr}, {off} : i64"
        ));
        let ptr = cg.ssa();
        cg.lines.push(format!(
            "        {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
        ));
        cg.lines
            .push(format!("        llvm.store {v}, {ptr} : i128, !llvm.ptr"));
    }
    // ch29：排序键列（接在业务列之后）——键在 IR 里算，宿主据此排序
    for (ki, (e, _desc)) in chain.sort_keys.iter().enumerate() {
        let col = out_cols.len() + ki;
        let v = match e {
            THirExpr::Field { field, .. } => match ext_params.get(field) {
                Some(FieldParam::Packed(p)) => p.clone(),
                _ => gen_expr(&mut cg, e, &ext_params)?,
            },
            _ => gen_expr(&mut cg, e, &ext_params)?,
        };
        let col_c = cg.ssa();
        cg.lines
            .push(format!("        {col_c} = arith.constant {col} : i64"));
        let off = cg.ssa();
        cg.lines
            .push(format!("        {off} = arith.muli {col_c}, {c16} : i64"));
        let addr = cg.ssa();
        cg.lines.push(format!(
            "        {addr} = arith.addi {out_addr}, {off} : i64"
        ));
        let ptr = cg.ssa();
        cg.lines.push(format!(
            "        {ptr} = llvm.inttoptr {addr} : i64 to !llvm.ptr"
        ));
        cg.lines
            .push(format!("        llvm.store {v}, {ptr} : i128, !llvm.ptr"));
    }
    let o_next = cg.ssa();
    cg.lines
        .push(format!("        {o_next} = arith.addi {o}, {c1} : i64"));

    // 收尾 if / yield
    let yield_expr = match if_result {
        Some(r) => {
            cg.lines
                .push(format!("            scf.yield {o_next} : i64"));
            cg.lines.push("        } else {".into());
            cg.lines.push(format!("            scf.yield {o} : i64"));
            cg.lines.push("        }".into());
            r
        }
        None => o_next,
    };

    cg.lines
        .push(format!("        scf.yield {yield_expr} : i64"));
    cg.lines.push("    }".into());
    cg.lines.push("    return %cnt : i64".into());

    let func_text = format!(
        "  func.func @pebble_batch({}) -> i64\n      attributes {{ llvm.emit_c_interface }} {{\n{}\n  }}\n",
        cg.params_mlir.join(", "),
        cg.lines.join("\n")
    );

    Ok(BatchCode {
        func_text,
        // 前 4 个固定参数由批编组直接填，其余（字符串字面量）沿用 params
        params: cg.params_kind,
        literals: cg.string_literals.clone(),
        ncols_in,
        ncols_out,
        out_fids: out_cols.iter().map(|(f, _)| *f).collect(),
        n_sort_keys: chain.sort_keys.len(),
    })
}

/// 表达式的静态类型是否在批函数支持的范围内（i64/f64/bool）。
pub fn expr_batchable(expr: &THirExpr) -> bool {
    !matches!(base_type(expr_ty(expr)), BaseType::Str)
}

// ---------- 批执行器（JIT）----------

/// 编译好的批函数：一次调用处理整段行级链。
pub struct BatchFn {
    engine: melior::ExecutionEngine,
    /// 参数表（前 4 个是固定槽：in / n_in / ncols / out，其余是字符串字面量）
    params: Vec<ParamKind>,
    literals: Vec<String>,
    ncols_in: usize,
    ncols_out: usize,
    out_fids: Vec<u32>,
    /// ch29：排序键列数（输出缓冲末尾）
    n_sort_keys: usize,
    /// 排序键的静态类型（宿主解码用）
    sort_key_types: Vec<BaseType>,
}

impl BatchFn {
    /// 编译一段行级链。
    pub fn compile(chain: &RowChain) -> Result<Self, String> {
        let code = codegen_batch(chain)?;
        let text = crate::jit_expr::module_text(&[code.func_text]);
        let engine = crate::jit_expr::with_lowered_module(&text, |module| {
            melior::ExecutionEngine::new(module, 2, &[], false, false)
                .map_err(|e| format!("批函数 ExecutionEngine 创建失败: {e:?}"))
        })?;
        let sort_key_types = chain
            .sort_keys
            .iter()
            .map(|(e, _)| base_type(expr_ty(e)))
            .collect();
        Ok(Self {
            engine,
            params: code.params,
            literals: code.literals,
            ncols_in: code.ncols_in,
            ncols_out: code.ncols_out,
            out_fids: code.out_fids,
            n_sort_keys: code.n_sort_keys,
            sort_key_types,
        })
    }

    pub fn ncols_in(&self) -> usize {
        self.ncols_in
    }

    /// 输出缓冲的总列数（业务列 + 排序键列）。
    pub fn ncols_out(&self) -> usize {
        self.ncols_out
    }

    /// 业务列数（不含排序键列）。
    pub fn ncols_business(&self) -> usize {
        self.ncols_out - self.n_sort_keys
    }

    pub fn n_sort_keys(&self) -> usize {
        self.n_sort_keys
    }

    pub fn sort_key_types(&self) -> &[BaseType] {
        &self.sort_key_types
    }

    pub fn out_fids(&self) -> &[u32] {
        &self.out_fids
    }

    /// 跑一批：`in_buf` 是 packed i128 行主序（n_in × ncols_in），
    /// `out_buf` 至少 n_in × ncols_out。返回输出行数。
    ///
    /// 探针的教训：invoke_packed 的参数是「指向参数值的指针」——
    /// IR 的 `%in: i64` 期望数据地址的**整数值**，所以要把指针存进 i64 再传它的地址。
    pub fn run(&self, in_buf: &[i128], n_in: usize, out_buf: &mut [i128]) -> Result<usize, String> {
        if in_buf.len() < n_in * self.ncols_in {
            return Err(format!(
                "输入缓冲不足：需要 {}，实际 {}",
                n_in * self.ncols_in,
                in_buf.len()
            ));
        }
        if out_buf.len() < n_in * self.ncols_out {
            return Err(format!(
                "输出缓冲不足：需要 {}，实际 {}",
                n_in * self.ncols_out,
                out_buf.len()
            ));
        }
        let in_ptr = in_buf.as_ptr() as i64;
        let n_i64 = n_in as i64;
        let ncols_i64 = self.ncols_in as i64;
        let out_ptr = out_buf.as_mut_ptr() as i64;

        let mut slots: Vec<*mut ()> = vec![
            &in_ptr as *const i64 as *mut (),
            &n_i64 as *const i64 as *mut (),
            &ncols_i64 as *const i64 as *mut (),
            &out_ptr as *const i64 as *mut (),
        ];
        // 字符串字面量参数（第 5 个起）
        for (i, kind) in self.params.iter().skip(4).enumerate() {
            let idx = match kind {
                ParamKind::LitStrPtr(k) | ParamKind::LitStrLen(k) => *k,
                _ => return Err("批函数的第 5 个起参数应是字符串字面量".into()),
            };
            let s = self.literals.get(idx).ok_or("字符串字面量索引越界")?;
            let (ptr, len) = if matches!(kind, ParamKind::LitStrPtr(_)) {
                (s.as_ptr() as i64, 0i64)
            } else {
                (0i64, s.len() as i64)
            };
            let _ = i;
            slots.push(if matches!(kind, ParamKind::LitStrPtr(_)) {
                &ptr as *const i64 as *mut ()
            } else {
                &len as *const i64 as *mut ()
            });
        }
        let mut result: i64 = -1;
        slots.push(&mut result as *mut i64 as *mut ());

        unsafe {
            self.engine
                .invoke_packed("pebble_batch", &mut slots[..])
                .map_err(|e| format!("批函数 invoke_packed 失败: {e:?}"))?;
        }
        if result < 0 {
            return Err("批函数返回了负的行数".into());
        }
        Ok(result as usize)
    }
}
