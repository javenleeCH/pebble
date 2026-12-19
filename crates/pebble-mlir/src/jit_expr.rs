//! ch19：THirExpr → MLIR 文本 → 机器码的表达式 JIT 编译器。
//!
//! **职责边界**：把表达式（谓词、having、extend 绑定、聚合参数）编译成机器码；
//! 纯字段引用是行取值，无计算可编——由执行骨架直接短路（见 exec.rs 的 `eval_field_or`）。
//!
//! ## 统一 ABI（一切数值/布尔都是 packed i128）
//!
//! ```text
//! packed = (null标志 << 64) | 零扩展的值位
//! ```
//!
//! - i64：低 64 位是值；布尔：低位 0/1——**高位只属于标志**（ch18 的血泪：
//!   值必须零扩展，符号扩展会淹没标志位）
//! - f64（ch26）：低 64 位是**位模式**，IR 里用 `arith.bitcast i64 ↔ f64` 往返——
//!   同一 packed ABI，不新增参数槽
//! - 字符串不走 packed：以 `(ptr: i64, len: i64)` 两个参数传递，**null ⟺ len < 0**
//! - 字符串字面量不嵌进 IR（那需要 global + addressof）：由宿主作为额外的
//!   `(ptr, len)` 参数传入——IR 保持纯 arith/func/math 方言，全程可被 convert-to-llvm 降级
//! - `memcmp` 用外部 `func.call` 声明——MLIR 的 ExecutionEngine 默认装了
//!   当前进程的符号搜索器（MSVC UCRT / glibc 的 memcmp 直接可解析）
//!
//! ## 支持的节点（ch26 起：表达式全集）
//!
//! Field(i64/f64/bool/str, 可空)、Literal(Int/Float/Bool/Str)、
//! i64 checked 算术全集（Add/Sub/Mul/Div/Mod，溢出与除零 → null）、
//! f64 算术与比较（除零与非有限 → null，零值规范化）、
//! i64 比较族、字符串相等（memcmp）、Kleene And/Or、Not、Negate、IsNull、
//! if（三态条件）、cast（i64 ↔ f64，取偶取整 + 越界 null）。
//!
//! 仍不在子集里：字符串结果（packed 装不下 ptr+len）、string ↔ 数字的 cast
//! （需要运行时解析）、聚合调用（骨架在宿主）。遇到即**提前拒绝并给清晰错误**，
//! 不生成非法 IR（ch24/ch25 的教训）。

use crate::aot::{BaseType, ParamKind, marshal, unmarshal};
use crate::eval::{Row, Value};
use melior::{
    Context,
    dialect::DialectRegistry,
    ir::{Module, operation::OperationLike},
    pass,
    utility::register_all_dialects,
};
use pebble_hir::{BinOp, BuiltinFn, Literal, THirExpr, Type, UnaryOp};
use std::collections::HashMap;

// ---------- 签名：参数怎么从 Row 编组进 JIT 槽 ----------
// ParamKind/BaseType 与编组实现都在 pebble_runtime::aot——JIT 与 AOT 共一份
// （编组出过真 bug：i64 as u128 符号扩展；两份实现 = 差分保不住 ABI 一致性）。

pub(crate) enum FieldParam {
    Packed(String),
    Str(String, String),
}

/// 一个已编译的表达式机器码实例（编译一次，调用多次）。
pub struct JitExpr {
    params: Vec<ParamKind>,
    /// 字符串字面量的本体——保活，JIT 调用期间 ptr 必须有效
    string_literals: Vec<String>,
    /// 引擎持有模块与符号表——`packed_fn` 指向的机器码由它保活（Rust 侧
    /// 不再读它，但指针的生命周期属于引擎；drop 顺序保证 engine 后于
    /// packed_fn 的最后一次使用被释放——同 struct 内字段按声明序 drop）
    #[allow(dead_code)]
    engine: melior::ExecutionEngine,
    /// packed 包装的直调指针（编译期经 `lookup("_mlir_jit_expr")` 解析一次）
    packed_fn: PackedFn,
    /// 表达式静态结果类型（决定解包方式）
    result_base: BaseType,
}

// ---------- 代码生成状态 ----------

pub(crate) struct Cg {
    pub(crate) lines: Vec<String>,
    pub(crate) next_ssa: usize,
    pub(crate) next_param: usize,
    pub(crate) params_mlir: Vec<String>,
    pub(crate) params_kind: Vec<ParamKind>,
    pub(crate) string_literals: Vec<String>,
}

impl Cg {
    pub(crate) fn new() -> Self {
        Self {
            lines: vec![
                "    %c0 = arith.constant 0 : i64".into(),
                "    %c1 = arith.constant 1 : i64".into(),
                "    %c64 = arith.constant 64 : i128".into(),
                // ch26：i64 算术全集的边界常量
                "    %cmin = arith.constant -9223372036854775808 : i64".into(),
                "    %cmax = arith.constant 9223372036854775807 : i64".into(),
                "    %cneg1 = arith.constant -1 : i64".into(),
                "    %ci64min = arith.constant -9223372036854775808 : i128".into(),
                "    %ci64max = arith.constant 9223372036854775807 : i128".into(),
                // ch26：Mul 的值域判断要取反（in_range 的反面），i1 常量
                "    %true = arith.constant true".into(),
                // ch26：f64 运算的常量（零 / 一 / ±inf）
                "    %fzero = arith.constant 0.0 : f64".into(),
                "    %fone = arith.constant 1.0 : f64".into(),
                "    %finf = arith.constant 0x7FF0000000000000 : f64".into(),
                "    %fninf = arith.constant 0xFFF0000000000000 : f64".into(),
                // ch26：f64 → i64 cast 的值域边界（i64::MAX 不可精确表示 → 用 2^63）
                "    %fmax_i64 = arith.constant 0x43E0000000000000 : f64".into(),
                "    %fmin_i64 = arith.constant 0xC3E0000000000000 : f64".into(),
            ],
            next_ssa: 0,
            next_param: 0,
            params_mlir: vec![],
            params_kind: vec![],
            string_literals: vec![],
        }
    }

    /// 分配一个 SSA 值名
    pub(crate) fn ssa(&mut self) -> String {
        let n = self.next_ssa;
        self.next_ssa += 1;
        format!("%t{n}")
    }

    /// 分配一个函数参数（带类型标注），登记编组方式
    pub(crate) fn param(&mut self, mlir_ty: &str, kind: ParamKind) -> String {
        let p = self.next_param;
        self.next_param += 1;
        self.params_mlir.push(format!("%p{p}: {mlir_ty}"));
        self.params_kind.push(kind);
        format!("%p{p}")
    }

    /// 生成一个 i1 → 0/1 的 i64 SSA（MLIR 的零扩展叫 extui——zexti 是 LLVM IR 的名字，
    /// 这个坑 ch18 踩过一次，ch19 又踩一次）
    pub(crate) fn bool_to_i64(&mut self, cond: &str) -> String {
        let z = self.ssa();
        self.lines
            .push(format!("    {z} = arith.extui {cond} : i1 to i64"));
        z
    }

    /// packed i128 → (flag: i64 0/1, val: i64)
    ///
    /// ch25：入参若是字符串节点的 `ptr|len` 标记，说明调用方没处理字符串——
    /// 继续生成会得到非法 IR（`arith.shrui %p0|%p1`），报错是一大段内部文本。
    /// 这里直接 panic-free 地报错：标记泄漏必须是清晰的一行消息。
    pub(crate) fn unpack(&mut self, packed: &str) -> Result<(String, String), String> {
        if packed.contains('|') {
            return Err("JIT 引擎：字符串节点（ptr|len）被当作 packed 值使用——\
                 字符串只支持 Eq(str,str) 比较与 is_null（ch25）"
                .into());
        }
        let f128 = self.ssa();
        self.lines
            .push(format!("    {f128} = arith.shrui {packed}, %c64 : i128"));
        let flag = self.ssa();
        self.lines
            .push(format!("    {flag} = arith.trunci {f128} : i128 to i64"));
        let val = self.ssa();
        self.lines
            .push(format!("    {val} = arith.trunci {packed} : i128 to i64"));
        Ok((flag, val))
    }

    /// (flag: i64, val: i64) → packed i128。**值零扩展**——高位只属于标志。
    pub(crate) fn pack(&mut self, flag: &str, val: &str) -> String {
        let fw = self.ssa();
        self.lines
            .push(format!("    {fw} = arith.extui {flag} : i64 to i128"));
        let sh = self.ssa();
        self.lines
            .push(format!("    {sh} = arith.shli {fw}, %c64 : i128"));
        let vw = self.ssa();
        self.lines
            .push(format!("    {vw} = arith.extui {val} : i64 to i128"));
        let p = self.ssa();
        self.lines
            .push(format!("    {p} = arith.ori {sh}, {vw} : i128"));
        p
    }

    pub(crate) fn select_i64(&mut self, cond: &str, t: &str, f: &str) -> String {
        let s = self.ssa();
        self.lines
            .push(format!("    {s} = arith.select {cond}, {t}, {f} : i64"));
        s
    }
}

/// 表达式引用的字段（去重，保持发现顺序——参数顺序即此顺序）
pub(crate) fn field_ref(expr: &THirExpr, out: &mut Vec<(u32, Type)>) {
    match expr {
        THirExpr::Field { field, ty, .. } => {
            if !out.iter().any(|(f, _)| f == field) {
                out.push((*field, ty.clone()));
            }
        }
        THirExpr::Binary { left, right, .. } => {
            field_ref(left, out);
            field_ref(right, out);
        }
        THirExpr::Unary { expr, .. } => field_ref(expr, out),
        THirExpr::Call { args, .. } => {
            for a in args {
                field_ref(a, out);
            }
        }
        THirExpr::If {
            condition,
            then,
            else_,
            ..
        } => {
            field_ref(condition, out);
            field_ref(then, out);
            field_ref(else_, out);
        }
        THirExpr::Cast { expr, .. } => field_ref(expr, out),
        THirExpr::Literal { .. } => {}
    }
}

// ---------- 递归代码生成 ----------
// 约定：数值/布尔节点返回 packed i128 的 SSA 名；
// 字符串节点返回 "ptr_ssa|len_ssa"（只在 Eq(str,str) 里消费）。

pub(crate) fn gen_expr(
    cg: &mut Cg,
    expr: &THirExpr,
    field_params: &HashMap<u32, FieldParam>,
) -> Result<String, String> {
    match expr {
        THirExpr::Field { field, .. } => match field_params.get(field) {
            Some(FieldParam::Packed(p)) => Ok(p.clone()),
            Some(FieldParam::Str(p, l)) => Ok(format!("{p}|{l}")),
            None => Err("内部错误：字段缺参数".into()),
        },

        THirExpr::Literal { value, .. } => match value {
            Literal::Int(v) => {
                // 负数：i64 常量再零扩展（直接 i128 负常量会淹没标志位）
                let name = cg.ssa();
                if *v >= 0 {
                    cg.lines
                        .push(format!("    {name} = arith.constant {v} : i128"));
                } else {
                    let c = cg.ssa();
                    cg.lines.push(format!("    {c} = arith.constant {v} : i64"));
                    cg.lines
                        .push(format!("    {name} = arith.extui {c} : i64 to i128"));
                }
                Ok(name)
            }
            Literal::Bool(b) => {
                let v = i64::from(*b);
                let name = cg.ssa();
                cg.lines
                    .push(format!("    {name} = arith.constant {v} : i128"));
                Ok(name)
            }
            Literal::Str(s) => {
                // 字符串字面量：登记为宿主参数 (ptr, len)——不嵌 IR
                let idx = cg.string_literals.len();
                cg.string_literals.push(s.clone());
                let ptr = cg.param("i64", ParamKind::LitStrPtr(idx));
                let len = cg.param("i64", ParamKind::LitStrLen(idx));
                Ok(format!("{ptr}|{len}"))
            }
            Literal::Float(f) => {
                // ch26：f64 字面量——常量 → bitcast 成 i64 位模式 → 零扩展进 packed
                let c = cg.ssa();
                cg.lines
                    .push(format!("    {c} = arith.constant {f:?} : f64"));
                let bits = cg.ssa();
                cg.lines
                    .push(format!("    {bits} = arith.bitcast {c} : f64 to i64"));
                Ok(cg.pack("%c0", &bits))
            }
            Literal::Null => Err("JIT 尚不支持 null 字面量节点".into()),
        },

        THirExpr::Binary {
            op, left, right, ..
        } => gen_binary(cg, *op, left, right, field_params),

        THirExpr::Unary {
            op, expr: inner, ..
        } => match op {
            UnaryOp::Not => {
                // !x：null 传播；值翻转。flag 不动，val ^= 1
                let packed = gen_expr(cg, inner, field_params)?;
                let (flag, val) = cg.unpack(&packed)?;
                let nv = cg.ssa();
                cg.lines
                    .push(format!("    {nv} = arith.xori {val}, %c1 : i64"));
                Ok(cg.pack(&flag, &nv))
            }
            UnaryOp::Negate => {
                // ch26：-x = 0 - x；MIN 取负溢出 → null
                let packed = gen_expr(cg, inner, field_params)?;
                let (flag, val) = cg.unpack(&packed)?;
                let r = cg.ssa();
                cg.lines
                    .push(format!("    {r} = arith.subi %c0, {val} : i64"));
                let ovf_c = cg.ssa();
                cg.lines
                    .push(format!("    {ovf_c} = arith.cmpi eq, {val}, %cmin : i64"));
                let ovf = cg.bool_to_i64(&ovf_c);
                let nv = cg.select_i64(&ovf_c, "%c0", &r);
                let fo = cg.ssa();
                cg.lines
                    .push(format!("    {fo} = arith.ori {flag}, {ovf} : i64"));
                Ok(cg.pack(&fo, &nv))
            }
        },

        THirExpr::Call { name, args, .. } => match name {
            BuiltinFn::IsNull => {
                // is_null(x)：唯一可以透视 null 的入口。结果非空。
                //
                // ch25：字符串参数走 len 判据（null ⟺ len < 0）——
                // 字符串节点在 IR 里是 `ptr|len` 标记，直接 unpack 会生成非法 IR
                // （ch24 的标记泄漏检查只覆盖返回值，这里是中间子表达式）。
                let arg = &args[0];
                let inner = gen_expr(cg, arg, field_params)?;
                let v = if is_str_typed(arg) {
                    let (_, len) = as_str_pair(&inner)?;
                    let cond = cg.ssa();
                    cg.lines
                        .push(format!("    {cond} = arith.cmpi slt, {len}, %c0 : i64"));
                    cg.bool_to_i64(&cond)
                } else {
                    let (flag, _) = cg.unpack(&inner)?;
                    let cond = cg.ssa();
                    cg.lines
                        .push(format!("    {cond} = arith.cmpi ne, {flag}, %c0 : i64"));
                    cg.bool_to_i64(&cond)
                };
                Ok(cg.pack("%c0", &v))
            }
            other => Err(format!("JIT 尚不支持内置函数 {other:?}")),
        },

        THirExpr::If {
            condition,
            then,
            else_,
            ..
        } => {
            // ch26：if 是纯表达式（Pebble 无副作用），两支都求值、select 取一。
            // 条件仅 `true` 走 then；false 与 null 都走 else（规范 §4.x）。
            let cp = gen_expr(cg, condition, field_params)?;
            let (cf, cv) = cg.unpack(&cp)?;
            // cond_true = (flag == 0) && (val == 1)
            let not_null_c = cg.ssa();
            cg.lines
                .push(format!("    {not_null_c} = arith.cmpi eq, {cf}, %c0 : i64"));
            let is_true_c = cg.ssa();
            cg.lines
                .push(format!("    {is_true_c} = arith.cmpi ne, {cv}, %c0 : i64"));
            let take_then_c = cg.ssa();
            cg.lines.push(format!(
                "    {take_then_c} = arith.andi {not_null_c}, {is_true_c} : i1"
            ));
            let tp = gen_expr(cg, then, field_params)?;
            let ep = gen_expr(cg, else_, field_params)?;
            if tp.contains('|') || ep.contains('|') {
                return Err("JIT 引擎不支持字符串结果的 if（packed ABI 装不下 ptr+len）".into());
            }
            // packed i128 的 select
            let r = cg.ssa();
            cg.lines.push(format!(
                "    {r} = arith.select {take_then_c}, {tp}, {ep} : i128"
            ));
            Ok(r)
        }

        THirExpr::Cast {
            expr: inner, ty, ..
        } => {
            // ch26：i64 ↔ f64 的 cast（string 相关的 cast 需要运行时解析，不在子集里）
            let from = base_type(expr_ty(inner));
            let to = base_type(ty);
            let src = gen_expr(cg, inner, field_params)?;
            match (from, to) {
                (BaseType::I64, BaseType::F64) => {
                    let (flag, val) = cg.unpack(&src)?;
                    let f = cg.ssa();
                    cg.lines
                        .push(format!("    {f} = arith.sitofp {val} : i64 to f64"));
                    let bits = cg.ssa();
                    cg.lines
                        .push(format!("    {bits} = arith.bitcast {f} : f64 to i64"));
                    Ok(cg.pack(&flag, &bits))
                }
                (BaseType::F64, BaseType::I64) => {
                    // 语义（规范 §4.x）：取偶取整；越界 → null；null 传播。
                    let (flag, val) = cg.unpack(&src)?;
                    let f = cg.ssa();
                    cg.lines
                        .push(format!("    {f} = arith.bitcast {val} : i64 to f64"));
                    // 取偶：roundeven（round half to even）——在 **math** 方言里
                    // （arith 没有这个 op；math 可被 convert-to-llvm 降级）
                    let r = cg.ssa();
                    cg.lines.push(format!("    {r} = math.roundeven {f} : f64"));
                    // 越界检查：结果必须在 [-2^63, 2^63) 内，且输入必须有限
                    let lt_inf = cg.ssa();
                    cg.lines.push(format!(
                        "    {lt_inf} = arith.cmpf olt, {r}, %fmax_i64 : f64"
                    ));
                    let gt_min = cg.ssa();
                    cg.lines.push(format!(
                        "    {gt_min} = arith.cmpf oge, {r}, %fmin_i64 : f64"
                    ));
                    let in_range_c = cg.ssa();
                    cg.lines.push(format!(
                        "    {in_range_c} = arith.andi {lt_inf}, {gt_min} : i1"
                    ));
                    let out_c = cg.ssa();
                    cg.lines
                        .push(format!("    {out_c} = arith.xori {in_range_c}, %true : i1"));
                    let out = cg.bool_to_i64(&out_c);
                    // fptosi 对越界值是 UB——先 select 到 0
                    let safe = cg.ssa();
                    cg.lines.push(format!(
                        "    {safe} = arith.select {in_range_c}, {r}, %fzero : f64"
                    ));
                    let i = cg.ssa();
                    cg.lines
                        .push(format!("    {i} = arith.fptosi {safe} : f64 to i64"));
                    let fo = cg.ssa();
                    cg.lines
                        .push(format!("    {fo} = arith.ori {flag}, {out} : i64"));
                    Ok(cg.pack(&fo, &i))
                }
                (a, b) if a == b => Ok(src),
                (a, b) => Err(format!(
                    "JIT 尚不支持 {a:?} → {b:?} 的 cast（string 相关 cast 需要运行时解析，不在子集里）"
                )),
            }
        }
    }
}

/// 字符串节点的中间表示："ptr_ssa|len_ssa"
pub(crate) fn as_str_pair(name: &str) -> Result<(&str, &str), String> {
    name.split_once('|')
        .ok_or_else(|| "内部错误：字符串节点缺 (ptr,len) 对".into())
}

fn gen_binary(
    cg: &mut Cg,
    op: BinOp,
    left: &THirExpr,
    right: &THirExpr,
    field_params: &HashMap<u32, FieldParam>,
) -> Result<String, String> {
    use BinOp::*;

    // ---- f64 运算与比较（ch26）——**必须最先判**----
    // f64 的值以位模式存在 packed 低 64 位；IR 里用 arith.bitcast i64 ↔ f64 往返。
    // 语义与解释器一致：除/模零 → null；结果非有限 → null；零值规范化（-0.0 → +0.0）。
    //
    // 顺序陷阱：i64 算术分支（Sub/Mul/Div/Mod/Add）也在这个函数里，且它们按
    // packed 低 64 位做**整数**运算——若 f64 先落到那些分支，位模式会被当整数
    // 相乘（1.5*10 的位模式相乘溢出 → 乱值）。第一版就踩了这个坑。
    if matches!(base_type(expr_ty(left)), BaseType::F64)
        || matches!(base_type(expr_ty(right)), BaseType::F64)
    {
        return gen_f64_binary(cg, op, left, right, field_params);
    }

    // ---- 字符串相等：memcmp + 长度核对 + 严格 null 传播 ----
    if op == Eq && is_str_typed(left) && is_str_typed(right) {
        let l = gen_expr(cg, left, field_params)?;
        let r = gen_expr(cg, right, field_params)?;
        let (lp, ll) = as_str_pair(&l)?;
        let (rp, rl) = as_str_pair(&r)?;
        // null 标志：len < 0（宿主对 null 字符串传 (0, -1)）
        let lnull_c = cg.ssa();
        cg.lines
            .push(format!("    {lnull_c} = arith.cmpi slt, {ll}, %c0 : i64"));
        let rnull_c = cg.ssa();
        cg.lines
            .push(format!("    {rnull_c} = arith.cmpi slt, {rl}, %c0 : i64"));
        let fa = cg.bool_to_i64(&lnull_c);
        let fb = cg.bool_to_i64(&rnull_c);
        // memcmp 长度：任一 null → 0（防越界读；此时结果被 flag 废弃）
        let min_n = cg.ssa();
        cg.lines
            .push(format!("    {min_n} = arith.minsi {ll}, {rl} : i64"));
        let any_null_i64 = cg.ssa();
        cg.lines
            .push(format!("    {any_null_i64} = arith.ori {fa}, {fb} : i64"));
        let any_null_c = cg.ssa();
        cg.lines.push(format!(
            "    {any_null_c} = arith.cmpi ne, {any_null_i64}, %c0 : i64"
        ));
        let safe_n = cg.select_i64(&any_null_c, "%c0", &min_n);
        // memcmp(a, b, n) —— 外部调用，进程符号表解析（UCRT/libc）
        let m = cg.ssa();
        cg.lines.push(format!(
            "    {m} = func.call @memcmp({lp}, {rp}, {safe_n}) : (i64, i64, i64) -> i32"
        ));
        let m64 = cg.ssa();
        cg.lines
            .push(format!("    {m64} = arith.extsi {m} : i32 to i64"));
        let mz_c = cg.ssa();
        cg.lines
            .push(format!("    {mz_c} = arith.cmpi eq, {m64}, %c0 : i64"));
        let mz = cg.bool_to_i64(&mz_c);
        // 长度也必须相等（memcmp 只看了前 min 字节）
        let len_eq_c = cg.ssa();
        cg.lines
            .push(format!("    {len_eq_c} = arith.cmpi eq, {ll}, {rl} : i64"));
        let len_eq = cg.bool_to_i64(&len_eq_c);
        let val = cg.ssa();
        cg.lines
            .push(format!("    {val} = arith.andi {mz}, {len_eq} : i64"));
        // 严格 null 传播：任一 null → null
        let flag = cg.ssa();
        cg.lines
            .push(format!("    {flag} = arith.ori {fa}, {fb} : i64"));
        return Ok(cg.pack(&flag, &val));
    }

    // ---- Kleene And / Or：定义性值吸收 null ----
    if op == And || op == Or {
        let lp = gen_expr(cg, left, field_params)?;
        let rp = gen_expr(cg, right, field_params)?;
        let (fa, va) = cg.unpack(&lp)?;
        let (fb, vb) = cg.unpack(&rp)?;

        // 定义性吸收：a 为定义性 false(And)/true(Or) ⟺ flag==0 且 val==0(And)/==1(Or)
        // nfa = !fa, nva = !va, nfb = !fb, nvb = !vb —— 全 0/1 i64
        let nfa = cg.ssa();
        cg.lines
            .push(format!("    {nfa} = arith.xori {fa}, %c1 : i64"));
        let nfb = cg.ssa();
        cg.lines
            .push(format!("    {nfb} = arith.xori {fb}, %c1 : i64"));
        let absorb_a;
        let absorb_b;
        let val;
        if op == And {
            // And：定义性 false 吸收 null。val = va & vb。
            let nva = cg.ssa();
            cg.lines
                .push(format!("    {nva} = arith.xori {va}, %c1 : i64"));
            let nvb = cg.ssa();
            cg.lines
                .push(format!("    {nvb} = arith.xori {vb}, %c1 : i64"));
            absorb_a = cg.ssa();
            cg.lines
                .push(format!("    {absorb_a} = arith.andi {nfa}, {nva} : i64"));
            absorb_b = cg.ssa();
            cg.lines
                .push(format!("    {absorb_b} = arith.andi {nfb}, {nvb} : i64"));
            val = cg.ssa();
            cg.lines
                .push(format!("    {val} = arith.andi {va}, {vb} : i64"));
        } else {
            // Or：定义性 true 吸收 null。val = va | vb。
            absorb_a = cg.ssa();
            cg.lines
                .push(format!("    {absorb_a} = arith.andi {nfa}, {va} : i64"));
            absorb_b = cg.ssa();
            cg.lines
                .push(format!("    {absorb_b} = arith.andi {nfb}, {vb} : i64"));
            val = cg.ssa();
            cg.lines
                .push(format!("    {val} = arith.ori {va}, {vb} : i64"));
        }
        let fo = cg.ssa();
        cg.lines
            .push(format!("    {fo} = arith.ori {fa}, {fb} : i64"));
        let any_abs = cg.ssa();
        cg.lines.push(format!(
            "    {any_abs} = arith.ori {absorb_a}, {absorb_b} : i64"
        ));
        let any_abs_c = cg.ssa();
        cg.lines.push(format!(
            "    {any_abs_c} = arith.cmpi ne, {any_abs}, %c0 : i64"
        ));
        // 吸收发生 → 结果确定（flag=0）；否则 flag = fa|fb
        let flag = cg.select_i64(&any_abs_c, "%c0", &fo);
        return Ok(cg.pack(&flag, &val));
    }

    // ---- checked add（ch18 惯用法）----
    if op == Add {
        let lp = gen_expr(cg, left, field_params)?;
        let rp = gen_expr(cg, right, field_params)?;
        let (fa, va) = cg.unpack(&lp)?;
        let (fb, vb) = cg.unpack(&rp)?;
        // 严格 null 传播：任一 null → null（不进加法）
        let flag = cg.ssa();
        cg.lines
            .push(format!("    {flag} = arith.ori {fa}, {fb} : i64"));
        let sum = cg.ssa();
        cg.lines
            .push(format!("    {sum} = arith.addi {va}, {vb} : i64"));
        let xa = cg.ssa();
        cg.lines
            .push(format!("    {xa} = arith.xori {sum}, {va} : i64"));
        let xb = cg.ssa();
        cg.lines
            .push(format!("    {xb} = arith.xori {sum}, {vb} : i64"));
        let bad = cg.ssa();
        cg.lines
            .push(format!("    {bad} = arith.andi {xa}, {xb} : i64"));
        let ovf_c = cg.ssa();
        cg.lines
            .push(format!("    {ovf_c} = arith.cmpi slt, {bad}, %c0 : i64"));
        let ovf = cg.bool_to_i64(&ovf_c);
        // flag |= ovf：溢出 → null；值取 select(ovf, 0, sum)
        let fo = cg.ssa();
        cg.lines
            .push(format!("    {fo} = arith.ori {flag}, {ovf} : i64"));
        let val = cg.select_i64(&ovf_c, "%c0", &sum);
        return Ok(cg.pack(&fo, &val));
    }

    // ---- i64 checked 算术全集（ch26）：Sub / Mul / Div / Mod ----
    // 语义与解释器一致（`checked_*` → null）：溢出与除零都得到 null，不是 trap、不是错值。
    if matches!(op, Sub | Mul | Div | Mod) {
        let lp = gen_expr(cg, left, field_params)?;
        let rp = gen_expr(cg, right, field_params)?;
        let (fa, va) = cg.unpack(&lp)?;
        let (fb, vb) = cg.unpack(&rp)?;
        // 严格 null 传播：任一 null → null（不进运算）
        let null_flag = cg.ssa();
        cg.lines
            .push(format!("    {null_flag} = arith.ori {fa}, {fb} : i64"));

        // 溢出/非法判据（i1 条件）
        let bad_c = match op {
            Sub => {
                // (a - b) 溢出 ⟺ a 与 b 异号 且 结果与 a 异号
                let r = cg.ssa();
                cg.lines
                    .push(format!("    {r} = arith.subi {va}, {vb} : i64"));
                let xa = cg.ssa();
                cg.lines
                    .push(format!("    {xa} = arith.xori {va}, {vb} : i64"));
                let xb = cg.ssa();
                cg.lines
                    .push(format!("    {xb} = arith.xori {r}, {va} : i64"));
                let bad = cg.ssa();
                cg.lines
                    .push(format!("    {bad} = arith.andi {xa}, {xb} : i64"));
                let c = cg.ssa();
                cg.lines
                    .push(format!("    {c} = arith.cmpi slt, {bad}, %c0 : i64"));
                c
            }
            Mul => {
                // i64 × i64 不会溢出 i128：精确算完再查值域（比 mulhi 的符号处理更不容易错）
                let a128 = cg.ssa();
                cg.lines
                    .push(format!("    {a128} = arith.extsi {va} : i64 to i128"));
                let b128 = cg.ssa();
                cg.lines
                    .push(format!("    {b128} = arith.extsi {vb} : i64 to i128"));
                let r128 = cg.ssa();
                cg.lines
                    .push(format!("    {r128} = arith.muli {a128}, {b128} : i128"));
                let lo_c = cg.ssa();
                cg.lines.push(format!(
                    "    {lo_c} = arith.cmpi sge, {r128}, %ci64min : i128"
                ));
                let hi_c = cg.ssa();
                cg.lines.push(format!(
                    "    {hi_c} = arith.cmpi sle, {r128}, %ci64max : i128"
                ));
                let in_range = cg.ssa();
                cg.lines
                    .push(format!("    {in_range} = arith.andi {lo_c}, {hi_c} : i1"));
                let c = cg.ssa();
                cg.lines
                    .push(format!("    {c} = arith.xori {in_range}, %true : i1"));
                c
            }
            Div | Mod => {
                // 除零；以及 MIN / -1（i64 唯一溢出点）
                let z_c = cg.ssa();
                cg.lines
                    .push(format!("    {z_c} = arith.cmpi eq, {vb}, %c0 : i64"));
                let min_c = cg.ssa();
                cg.lines
                    .push(format!("    {min_c} = arith.cmpi eq, {va}, %cmin : i64"));
                let n1_c = cg.ssa();
                cg.lines
                    .push(format!("    {n1_c} = arith.cmpi eq, {vb}, %cneg1 : i64"));
                let ovf_c = cg.ssa();
                cg.lines
                    .push(format!("    {ovf_c} = arith.andi {min_c}, {n1_c} : i1"));
                let c = cg.ssa();
                cg.lines
                    .push(format!("    {c} = arith.ori {z_c}, {ovf_c} : i1"));
                c
            }
            _ => unreachable!(),
        };

        // 除/模在非法时**不能真算**（arith.divsi 对 0 与 MIN/-1 是 UB/trap）——
        // 先把除数换成 1，再 select 掉结果。
        let (val, bad_i64) = if matches!(op, Div | Mod) {
            let safe_vb = cg.select_i64(&bad_c, "%c1", &vb);
            let r = cg.ssa();
            let op_name = if op == Div { "divsi" } else { "remsi" };
            cg.lines
                .push(format!("    {r} = arith.{op_name} {va}, {safe_vb} : i64"));
            let v = cg.select_i64(&bad_c, "%c0", &r);
            let b = cg.bool_to_i64(&bad_c);
            (v, b)
        } else {
            let r = cg.ssa();
            match op {
                Sub => cg
                    .lines
                    .push(format!("    {r} = arith.subi {va}, {vb} : i64")),
                Mul => {
                    // 低 64 位就是结果（溢出时会被 select 掉）
                    cg.lines
                        .push(format!("    {r} = arith.muli {va}, {vb} : i64"));
                }
                _ => unreachable!(),
            }
            let v = cg.select_i64(&bad_c, "%c0", &r);
            let b = cg.bool_to_i64(&bad_c);
            (v, b)
        };

        // flag = null_flag | bad
        let flag = cg.ssa();
        cg.lines.push(format!(
            "    {flag} = arith.ori {null_flag}, {bad_i64} : i64"
        ));
        return Ok(cg.pack(&flag, &val));
    }

    // ---- i64 比较（Eq/Neq/Gt/Gte/Lt/Lte）：严格 null 传播 ----
    let pred = match op {
        Eq => "eq",
        Neq => "ne",
        Gt => "sgt",
        Gte => "sge",
        Lt => "slt",
        Lte => "sle",
        other => {
            return Err(format!(
                "JIT 尚不支持 {other:?}（诚实边界：Sub/Mul/Div 随 ch20 模板化）"
            ));
        }
    };
    let lp = gen_expr(cg, left, field_params)?;
    let rp = gen_expr(cg, right, field_params)?;
    let (fa, va) = cg.unpack(&lp)?;
    let (fb, vb) = cg.unpack(&rp)?;
    let cond = cg.ssa();
    cg.lines
        .push(format!("    {cond} = arith.cmpi {pred}, {va}, {vb} : i64"));
    let val = cg.bool_to_i64(&cond);
    let flag = cg.ssa();
    cg.lines
        .push(format!("    {flag} = arith.ori {fa}, {fb} : i64"));
    Ok(cg.pack(&flag, &val))
}

// ---------- f64 二元运算（ch26）----------

/// f64 的一对操作数 SSA（已 bitcast 成 f64）。
fn gen_f64_binary(
    cg: &mut Cg,
    op: BinOp,
    left: &THirExpr,
    right: &THirExpr,
    field_params: &HashMap<u32, FieldParam>,
) -> Result<String, String> {
    use BinOp::*;
    let lp = gen_expr(cg, left, field_params)?;
    let rp = gen_expr(cg, right, field_params)?;
    let (fa, va) = cg.unpack(&lp)?;
    let (fb, vb) = cg.unpack(&rp)?;
    // i64 → f64 提升（混合类型）：与解释器的 `as f64` 一致
    let to_f64 = |cg: &mut Cg, expr: &THirExpr, v: &str| -> String {
        if matches!(base_type(expr_ty(expr)), BaseType::F64) {
            let f = cg.ssa();
            cg.lines
                .push(format!("    {f} = arith.bitcast {v} : i64 to f64"));
            f
        } else {
            let f = cg.ssa();
            cg.lines
                .push(format!("    {f} = arith.sitofp {v} : i64 to f64"));
            f
        }
    };
    let a = to_f64(cg, left, &va);
    let b = to_f64(cg, right, &vb);

    // 严格 null 传播
    let null_flag = cg.ssa();
    cg.lines
        .push(format!("    {null_flag} = arith.ori {fa}, {fb} : i64"));

    // ---- 比较：arith.cmpf（ordered：任一 NaN → false；Pebble 输入已排除 NaN）----
    let pred = match op {
        Eq => "oeq",
        Neq => "une",
        Gt => "ogt",
        Gte => "oge",
        Lt => "olt",
        Lte => "ole",
        _ => {
            // ---- 算术 ----
            let (r, zero_div_c) = match op {
                Add | Sub | Mul => {
                    let name = match op {
                        Add => "addf",
                        Sub => "subf",
                        _ => "mulf",
                    };
                    let r = cg.ssa();
                    cg.lines
                        .push(format!("    {r} = arith.{name} {a}, {b} : f64"));
                    (r, None)
                }
                Div | Mod => {
                    // 除/模零 → null（解释器显式检查；IEEE 的 inf/NaN 也会被下面的
                    // 非有限检查抓到，但显式判零更直白）
                    let z_c = cg.ssa();
                    cg.lines
                        .push(format!("    {z_c} = arith.cmpf oeq, {b}, %fzero : f64"));
                    // 除数换成 1，避免非法运算产生未定义行为
                    let safe_b = cg.ssa();
                    cg.lines.push(format!(
                        "    {safe_b} = arith.select {z_c}, %fone, {b} : f64"
                    ));
                    let name = if op == Div { "divf" } else { "remf" };
                    let r = cg.ssa();
                    cg.lines
                        .push(format!("    {r} = arith.{name} {a}, {safe_b} : f64"));
                    (r, Some(z_c))
                }
                _ => return Err(format!("JIT 尚不支持 f64 的 {op:?}")),
            };

            // 非有限检查：有限 ⟺ (r < +inf) && (r > -inf)；NaN 两者皆 false
            let lt_inf = cg.ssa();
            cg.lines
                .push(format!("    {lt_inf} = arith.cmpf olt, {r}, %finf : f64"));
            let gt_ninf = cg.ssa();
            cg.lines
                .push(format!("    {gt_ninf} = arith.cmpf ogt, {r}, %fninf : f64"));
            let finite_c = cg.ssa();
            cg.lines.push(format!(
                "    {finite_c} = arith.andi {lt_inf}, {gt_ninf} : i1"
            ));
            let nonfinite_c = cg.ssa();
            cg.lines.push(format!(
                "    {nonfinite_c} = arith.xori {finite_c}, %true : i1"
            ));

            // 零值规范化：-0.0 → +0.0（`cmpf oeq` 对两者为 true）
            let is_zero_c = cg.ssa();
            cg.lines.push(format!(
                "    {is_zero_c} = arith.cmpf oeq, {r}, %fzero : f64"
            ));
            let norm = cg.ssa();
            cg.lines.push(format!(
                "    {norm} = arith.select {is_zero_c}, %fzero, {r} : f64"
            ));

            // flag = null | nonfinite | zero_div
            let nonfinite = cg.bool_to_i64(&nonfinite_c);
            let mut flag = cg.ssa();
            cg.lines.push(format!(
                "    {flag} = arith.ori {null_flag}, {nonfinite} : i64"
            ));
            if let Some(z_c) = zero_div_c {
                let zd = cg.bool_to_i64(&z_c);
                let f2 = cg.ssa();
                cg.lines
                    .push(format!("    {f2} = arith.ori {flag}, {zd} : i64"));
                flag = f2;
            }
            // 非法时值取 0（flag 已经把它标成 null）
            let val_f = cg.ssa();
            cg.lines.push(format!(
                "    {val_f} = arith.select {nonfinite_c}, %fzero, {norm} : f64"
            ));
            let val_i = cg.ssa();
            cg.lines
                .push(format!("    {val_i} = arith.bitcast {val_f} : f64 to i64"));
            return Ok(cg.pack(&flag, &val_i));
        }
    };

    let cond = cg.ssa();
    cg.lines
        .push(format!("    {cond} = arith.cmpf {pred}, {a}, {b} : f64"));
    let val = cg.bool_to_i64(&cond);
    Ok(cg.pack(&null_flag, &val))
}

// ---------- 类型辅助 ----------

pub(crate) fn base_type(ty: &Type) -> BaseType {
    match ty {
        Type::I64 => BaseType::I64,
        Type::F64 => BaseType::F64,
        Type::Bool => BaseType::Bool,
        Type::Str => BaseType::Str,
        Type::Opt(inner) => base_type(inner),
    }
}

pub(crate) fn is_str_typed(expr: &THirExpr) -> bool {
    matches!(base_type(expr_ty(expr)), BaseType::Str)
}

pub(crate) fn expr_ty(expr: &THirExpr) -> &Type {
    match expr {
        THirExpr::Literal { ty, .. }
        | THirExpr::Field { ty, .. }
        | THirExpr::Binary { ty, .. }
        | THirExpr::Unary { ty, .. }
        | THirExpr::Call { ty, .. }
        | THirExpr::If { ty, .. }
        | THirExpr::Cast { ty, .. } => ty,
    }
}

// ---------- 代码生成产物（JIT 与 AOT 的共同中间层，ch20） ----------

/// 一个表达式的代码生成产物：函数文本 + 编组元数据。
///
/// JIT：单函数模块 → ExecutionEngine（ch19 路径，行为不变）。
/// AOT：多函数模块 → dump 成 `.o` 落盘（ch20 路径）——**同一份代码生成**，
/// 两种「后端调用」，这是 AOT 章节能短平快落地的全部原因。
pub(crate) struct ExprCode {
    /// 完整的 `func.func @<name>(…) -> i128 attributes {…} {…}` 文本
    pub(crate) func_text: String,
    /// 参数编组方式（与函数签名同序）
    pub(crate) params: Vec<ParamKind>,
    /// 字符串字面量本体（宿主传参时保活）
    pub(crate) literals: Vec<String>,
    /// 结果静态类型（解包方式）
    pub(crate) result_base: BaseType,
}

/// 生成一个表达式的函数文本与元数据（三步：收字段 → 生成体 → 组装）。
pub(crate) fn codegen_func(name: &str, expr: &THirExpr) -> Result<ExprCode, String> {
    // 1. 收集字段引用 → 参数（字符串字段占两个槽）
    let mut fields = vec![];
    field_ref(expr, &mut fields);
    let mut field_params: HashMap<u32, FieldParam> = HashMap::new();

    let mut cg = Cg::new();
    for (fid, ty) in &fields {
        match base_type(ty) {
            BaseType::Str => {
                let p = cg.param("i64", ParamKind::FieldStrPtr(*fid));
                let l = cg.param("i64", ParamKind::FieldStrLen(*fid));
                field_params.insert(*fid, FieldParam::Str(p, l));
            }
            BaseType::I64 | BaseType::Bool => {
                let p = cg.param("i128", ParamKind::FieldPacked(*fid));
                field_params.insert(*fid, FieldParam::Packed(p));
            }
            // ch26：f64 走同一 packed ABI——低 64 位是位模式
            BaseType::F64 => {
                let p = cg.param("i128", ParamKind::FieldPacked(*fid));
                field_params.insert(*fid, FieldParam::Packed(p));
            }
        }
    }

    // 2. 生成表达式体
    let result = gen_expr(&mut cg, expr, &field_params)?;

    // 2b. 提前拒绝无法用 packed-i128 ABI 返回的结果（ch24）：
    // 字符串节点在 IR 里是 "ptr|len" 标记（只在 Eq(str,str) 里消费），
    // 一旦它成为返回值就会生成非法 IR——那时的报错是一大段内部 IR 文本，
    // 没人看得懂。f64 同理（编译期就该拒绝，而不是解包时报「内部错误」）。
    if result.contains('|') {
        return Err(
            "JIT 引擎不支持字符串结果的表达式（packed-i128 ABI 装不下 ptr+len；\
             字符串只在 Eq(str,str) 比较里支持）"
                .into(),
        );
    }
    match base_type(expr_ty(expr)) {
        BaseType::Str => {
            return Err("JIT 引擎不支持字符串结果（ch19 边界）".into());
        }
        // ch26：f64 结果已支持（位模式走 packed ABI）
        BaseType::F64 | BaseType::I64 | BaseType::Bool => {}
    }

    // 3. 组装函数文本
    let params = cg.params_mlir.join(", ");
    let body = cg.lines.join("\n");
    let func_text = format!(
        "  func.func @{name}({params}) -> i128\n      attributes {{ llvm.emit_c_interface }} {{\n{body}\n    return {result} : i128\n  }}\n"
    );

    Ok(ExprCode {
        func_text,
        params: cg.params_kind,
        literals: cg.string_literals,
        result_base: base_type(expr_ty(expr)),
    })
}

/// 组装模块文本：`memcmp` 外部声明一份 + N 个函数。
/// AOT 的多函数模块由此而来；JIT 的单函数模块是 N=1 特例——同一条路径。
pub(crate) fn module_text(funcs: &[String]) -> String {
    let mut text =
        String::from("module {\n  func.func private @memcmp(%a: i64, %b: i64, %n: i64) -> i32\n");
    for f in funcs {
        text.push_str(f);
    }
    text.push_str("}\n");
    text
}

/// 解析 → 验证 → convert-to-llvm，把降级后的模块交给调用方。
///
/// Context 的生命周期被闭包边界罩住：ExecutionEngine 创建 / 对象文件 dump
/// 完成后即可整体释放（ch18 的所有权论证：引擎自持有翻译后的 LLVM IR）。
pub(crate) fn with_lowered_module<T>(
    text: &str,
    f: impl FnOnce(&mut Module) -> Result<T, String>,
) -> Result<T, String> {
    let context = create_context();
    let mut module =
        Module::parse(&context, text).ok_or_else(|| format!("MLIR 文本解析失败:\n{text}"))?;
    if !module.as_operation().verify() {
        return Err(format!("MLIR IR 验证失败:\n{text}"));
    }
    let pass_manager = pass::PassManager::new(&context);
    // ch27：**scf 必须先降到 cf**——convert-to-llvm 不处理 scf，会留下
    // unrealized_conversion_cast，ExecutionEngine 创建直接失败（探针实测）。
    // 表达式函数里没有 scf op 时，这个 pass 空转。
    pass_manager.add_pass(pass::conversion::create_scf_to_control_flow());
    pass_manager.add_pass(pass::conversion::create_to_llvm());
    pass_manager
        .run(&mut module)
        .map_err(|e| format!("convert-to-llvm 失败: {e:?}"))?;
    f(&mut module)
}

// ---------- 对外：编译 + 调用 ----------

/// packed 包装的函数指针类型（`_mlir_<name>` 符号：单参数指针数组）。
pub type PackedFn = unsafe extern "C" fn(*mut *mut ());

impl JitExpr {
    /// 编译一个表达式：THirExpr → MLIR 文本 → IR → LLVM 方言 → 机器码。
    pub fn compile(expr: &THirExpr) -> Result<Self, String> {
        let code = codegen_func("jit_expr", expr)?;
        let text = module_text(&[code.func_text]);
        let engine = with_lowered_module(&text, |module| {
            melior::ExecutionEngine::new(module, 2, &[], false, false)
                .map_err(|e| format!("ExecutionEngine 创建失败: {e:?}"))
        })?;
        // 编译期一次解析 packed 包装的地址，逐行直调——`invoke_packed`
        // 每次调用都按**函数名字符串**查符号表，1M 行的管道把它放大成
        // 2.2 倍的总时长（2026-12-19 bench.ps1 实测；AOT 的 shim 从第一天
        // 就是直调函数指针，同一份 IR 两条路径差出的就是这层查表）。
        let raw = engine.lookup("_mlir_jit_expr");
        if raw.is_null() {
            return Err("MLIR 引擎未导出 _mlir_jit_expr packed 符号（工具链行为变化？）".into());
        }
        let packed_fn: PackedFn = unsafe { std::mem::transmute(raw) };
        Ok(Self {
            params: code.params,
            string_literals: code.literals,
            engine,
            packed_fn,
            result_base: code.result_base,
        })
    }

    /// 对一行求值：编组参数 → 调用机器码 → 按静态类型解包。
    ///
    /// 编组与解组来自 `pebble_runtime::aot`——与 AOT exe 同一份实现
    /// （单一事实源；ch19 的符号扩展 bug 出在编组，编组不能有两份）。
    pub fn eval_row(&self, row: &Row) -> Result<Value, String> {
        let literals: Vec<&str> = self.string_literals.iter().map(|s| s.as_str()).collect();
        let mut buf = marshal(&self.params, &literals, row)?;
        unsafe { buf.call(self.packed_fn) };
        unmarshal(buf.take_result(), self.result_base)
    }
}

// ---------- 上下文 ----------

fn create_context() -> Context {
    let registry = DialectRegistry::new();
    register_all_dialects(&registry);
    let context = Context::new();
    context.append_dialect_registry(&registry);
    context.load_all_available_dialects();
    context
}
