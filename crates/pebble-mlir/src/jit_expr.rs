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
//! - 字符串不走 packed：以 `(ptr: i64, len: i64)` 两个参数传递，**null ⟺ len < 0**
//! - 字符串字面量不嵌进 IR（那需要 global + addressof）：由宿主作为额外的
//!   `(ptr, len)` 参数传入——IR 保持纯 arith/func 方言，全程可被 convert-to-llvm 降级
//! - `memcmp` 用外部 `func.call` 声明——MLIR 的 ExecutionEngine 默认装了
//!   当前进程的符号搜索器（MSVC UCRT / glibc 的 memcmp 直接可解析）
//!
//! 支持的节点（M0 全集 + i64 比较族 + checked add）：
//! Field(i64/bool/str, 可空)、Literal(Int/Bool/Str)、Eq/Neq/Gt/Ge/Lt/Le、
//! And/Or（Kleene）、Not、IsNull、Add（checked-null，ch18 惯用法）。
//! f64 / Sub / Mul / Div / cast / if 是后续章的模板复用点（诚实边界）。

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

enum ParamKind {
    /// 可空/非空 i64 或 bool 字段 → packed i128 参数
    FieldPacked(u32),
    /// 字符串字段 → (ptr, len) 两个参数
    FieldStrPtr(u32),
    FieldStrLen(u32),
    /// 字符串字面量 #i → (ptr, len) 由宿主传入（字面量本体挂在 JitExpr 上保活）
    LitStrPtr(usize),
    LitStrLen(usize),
}

/// 字段在函数签名里的位置：数值/布尔占一个 packed 槽；字符串占 (ptr, len) 两槽。
enum FieldParam {
    Packed(String),
    Str(String, String),
}

/// 一个已编译的表达式机器码实例（编译一次，调用多次）。
pub struct JitExpr {
    params: Vec<ParamKind>,
    /// 字符串字面量的本体——保活，JIT 调用期间 ptr 必须有效
    string_literals: Vec<String>,
    engine: melior::ExecutionEngine,
    /// 表达式静态结果类型（决定解包方式）
    result_ty: Type,
}

// ---------- 代码生成状态 ----------

struct Cg {
    lines: Vec<String>,
    next_ssa: usize,
    next_param: usize,
    params_mlir: Vec<String>,
    params_kind: Vec<ParamKind>,
    string_literals: Vec<String>,
}

impl Cg {
    fn new() -> Self {
        Self {
            lines: vec![
                "    %c0 = arith.constant 0 : i64".into(),
                "    %c1 = arith.constant 1 : i64".into(),
                "    %c64 = arith.constant 64 : i128".into(),
            ],
            next_ssa: 0,
            next_param: 0,
            params_mlir: vec![],
            params_kind: vec![],
            string_literals: vec![],
        }
    }

    /// 分配一个 SSA 值名
    fn ssa(&mut self) -> String {
        let n = self.next_ssa;
        self.next_ssa += 1;
        format!("%t{n}")
    }

    /// 分配一个函数参数（带类型标注），登记编组方式
    fn param(&mut self, mlir_ty: &str, kind: ParamKind) -> String {
        let p = self.next_param;
        self.next_param += 1;
        self.params_mlir.push(format!("%p{p}: {mlir_ty}"));
        self.params_kind.push(kind);
        format!("%p{p}")
    }

    /// 生成一个 i1 → 0/1 的 i64 SSA（MLIR 的零扩展叫 extui——zexti 是 LLVM IR 的名字，
    /// 这个坑 ch18 踩过一次，ch19 又踩一次）
    fn bool_to_i64(&mut self, cond: &str) -> String {
        let z = self.ssa();
        self.lines
            .push(format!("    {z} = arith.extui {cond} : i1 to i64"));
        z
    }

    /// packed i128 → (flag: i64 0/1, val: i64)
    fn unpack(&mut self, packed: &str) -> (String, String) {
        let f128 = self.ssa();
        self.lines
            .push(format!("    {f128} = arith.shrui {packed}, %c64 : i128"));
        let flag = self.ssa();
        self.lines
            .push(format!("    {flag} = arith.trunci {f128} : i128 to i64"));
        let val = self.ssa();
        self.lines
            .push(format!("    {val} = arith.trunci {packed} : i128 to i64"));
        (flag, val)
    }

    /// (flag: i64, val: i64) → packed i128。**值零扩展**——高位只属于标志。
    fn pack(&mut self, flag: &str, val: &str) -> String {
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

    fn select_i64(&mut self, cond: &str, t: &str, f: &str) -> String {
        let s = self.ssa();
        self.lines
            .push(format!("    {s} = arith.select {cond}, {t}, {f} : i64"));
        s
    }
}

/// 表达式引用的字段（去重，保持发现顺序——参数顺序即此顺序）
fn field_ref(expr: &THirExpr, out: &mut Vec<(u32, Type)>) {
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

fn gen_expr(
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
            Literal::Float(_) => Err("JIT 尚不支持 f64 字面量（诚实边界：ch20 模板）".into()),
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
                let (flag, val) = cg.unpack(&packed);
                let nv = cg.ssa();
                cg.lines
                    .push(format!("    {nv} = arith.xori {val}, %c1 : i64"));
                Ok(cg.pack(&flag, &nv))
            }
            UnaryOp::Negate => Err("JIT 尚不支持负号（随 Sub 一并模板化）".into()),
        },

        THirExpr::Call { name, args, .. } => match name {
            BuiltinFn::IsNull => {
                // is_null(x)：唯一可以透视 null 的入口。结果非空。
                let packed = gen_expr(cg, &args[0], field_params)?;
                let (flag, _) = cg.unpack(&packed);
                let cond = cg.ssa();
                cg.lines
                    .push(format!("    {cond} = arith.cmpi ne, {flag}, %c0 : i64"));
                let v = cg.bool_to_i64(&cond);
                Ok(cg.pack("%c0", &v))
            }
            other => Err(format!("JIT 尚不支持内置函数 {other:?}")),
        },

        THirExpr::If { .. } => Err("JIT 尚不支持 if 节点（诚实边界）".into()),
        THirExpr::Cast { .. } => Err("JIT 尚不支持 cast（诚实边界）".into()),
    }
}

/// 字符串节点的中间表示："ptr_ssa|len_ssa"
fn as_str_pair(name: &str) -> Result<(&str, &str), String> {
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
        let (fa, va) = cg.unpack(&lp);
        let (fb, vb) = cg.unpack(&rp);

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
        let (fa, va) = cg.unpack(&lp);
        let (fb, vb) = cg.unpack(&rp);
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
    let (fa, va) = cg.unpack(&lp);
    let (fb, vb) = cg.unpack(&rp);
    let cond = cg.ssa();
    cg.lines
        .push(format!("    {cond} = arith.cmpi {pred}, {va}, {vb} : i64"));
    let val = cg.bool_to_i64(&cond);
    let flag = cg.ssa();
    cg.lines
        .push(format!("    {flag} = arith.ori {fa}, {fb} : i64"));
    Ok(cg.pack(&flag, &val))
}

// ---------- 类型辅助 ----------

enum BaseType {
    I64,
    F64,
    Bool,
    Str,
}

fn base_type(ty: &Type) -> BaseType {
    match ty {
        Type::I64 => BaseType::I64,
        Type::F64 => BaseType::F64,
        Type::Bool => BaseType::Bool,
        Type::Str => BaseType::Str,
        Type::Opt(inner) => base_type(inner),
    }
}

fn is_str_typed(expr: &THirExpr) -> bool {
    matches!(base_type(expr_ty(expr)), BaseType::Str)
}

fn expr_ty(expr: &THirExpr) -> &Type {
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

// ---------- 对外：编译 + 调用 ----------

impl JitExpr {
    /// 编译一个表达式：THirExpr → MLIR 文本 → IR → LLVM 方言 → 机器码。
    pub fn compile(expr: &THirExpr) -> Result<Self, String> {
        let result_ty = expr_ty(expr).clone();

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
                BaseType::F64 => return Err("JIT 尚不支持 f64 字段（诚实边界）".into()),
            }
        }

        // 2. 生成表达式体
        let result = gen_expr(&mut cg, expr, &field_params)?;

        // 3. 组装模块文本
        let params = cg.params_mlir.join(", ");
        let body = cg.lines.join("\n");
        let text = format!(
            r#"
        module {{
          func.func private @memcmp(%a: i64, %b: i64, %n: i64) -> i32
          func.func @jit_expr({params}) -> i128
              attributes {{ llvm.emit_c_interface }} {{
        {body}
            return {result} : i128
          }}
        }}
        "#
        );

        // 4. 解析 → 验证 → convert-to-llvm → JIT
        let context = create_context();
        let mut module =
            Module::parse(&context, &text).ok_or_else(|| format!("MLIR 文本解析失败:\n{text}"))?;
        if !module.as_operation().verify() {
            return Err(format!("JIT IR 验证失败:\n{text}"));
        }
        let pass_manager = pass::PassManager::new(&context);
        pass_manager.add_pass(pass::conversion::create_to_llvm());
        pass_manager
            .run(&mut module)
            .map_err(|e| format!("convert-to-llvm 失败: {e:?}"))?;
        let engine = melior::ExecutionEngine::new(&module, 2, &[], false, false)
            .map_err(|e| format!("ExecutionEngine 创建失败: {e:?}"))?;

        Ok(Self {
            params: cg.params_kind,
            string_literals: cg.string_literals,
            engine,
            result_ty,
        })
    }

    /// 对一行求值：编组参数 → 调用机器码 → 按静态类型解包。
    pub fn eval_row(&self, row: &Row) -> Result<Value, String> {
        // 编组缓冲必须在 invoke 期间存活——先收集再调用
        let mut packed_vals: Vec<i128> = vec![];
        let mut i64_vals: Vec<i64> = vec![];
        let mut slots: Vec<*mut ()> = Vec::with_capacity(self.params.len() + 1);

        for kind in &self.params {
            match kind {
                ParamKind::FieldPacked(fid) => {
                    packed_vals.push(pack_value(row.get(fid))?);
                    let idx = packed_vals.len() - 1;
                    slots.push(&mut packed_vals[idx] as *mut i128 as *mut ());
                }
                ParamKind::FieldStrPtr(fid) => {
                    i64_vals.push(str_ptr_of(row.get(fid))?);
                    let idx = i64_vals.len() - 1;
                    slots.push(&mut i64_vals[idx] as *mut i64 as *mut ());
                }
                ParamKind::FieldStrLen(fid) => {
                    i64_vals.push(str_len_of(row.get(fid))?);
                    let idx = i64_vals.len() - 1;
                    slots.push(&mut i64_vals[idx] as *mut i64 as *mut ());
                }
                ParamKind::LitStrPtr(i) => {
                    let s = &self.string_literals[*i];
                    i64_vals.push(s.as_ptr() as i64);
                    let idx = i64_vals.len() - 1;
                    slots.push(&mut i64_vals[idx] as *mut i64 as *mut ());
                }
                ParamKind::LitStrLen(i) => {
                    let s = &self.string_literals[*i];
                    i64_vals.push(s.len() as i64);
                    let idx = i64_vals.len() - 1;
                    slots.push(&mut i64_vals[idx] as *mut i64 as *mut ());
                }
            }
        }

        let mut packed_result: i128 = 0;
        slots.push(&mut packed_result as *mut i128 as *mut ());
        unsafe {
            self.engine
                .invoke_packed("jit_expr", &mut slots)
                .map_err(|e| format!("invoke_packed 失败: {e:?}"))?;
        }

        // 解包：flag → Null；否则按静态类型出值
        if (packed_result >> 64) != 0 {
            return Ok(Value::Null);
        }
        let low = packed_result as i64;
        Ok(match base_type(&self.result_ty) {
            BaseType::Bool => Value::Bool(low & 1 == 1),
            BaseType::I64 => Value::I64(low),
            BaseType::F64 => return Err("内部错误：f64 不应出现在 JIT 结果（编译期已拒绝）".into()),
            BaseType::Str => {
                return Err("内部错误：字符串结果应由骨架短路处理，不应来自机器码".into());
            }
        })
    }
}

// ---------- 宿主编组辅助 ----------

fn pack_value(v: Option<&Value>) -> Result<i128, String> {
    match v {
        // 先 as u64 再升宽：直接 i64 as u128 会**符号扩展**，负数高位全 1
        // 被误编成 null——row-by-row 差分抓的第二个真 bug
        Some(Value::I64(x)) => Ok((*x as u64 as u128) as i128),
        Some(Value::Bool(b)) => Ok(i128::from(*b as u8)),
        Some(Value::Null) | None => Ok(1i128 << 64),
        other => Err(format!("JIT 编组：字段值类型不符 {other:?}")),
    }
}

fn str_ptr_of(v: Option<&Value>) -> Result<i64, String> {
    match v {
        Some(Value::Str(s)) => Ok(s.as_ptr() as i64),
        Some(Value::Null) | None => Ok(0),
        other => Err(format!("JIT 编组：字符串字段值不符 {other:?}")),
    }
}

fn str_len_of(v: Option<&Value>) -> Result<i64, String> {
    match v {
        Some(Value::Str(s)) => Ok(s.len() as i64),
        // null 字符串：len = -1（JIT 侧以此为 null 标志）
        Some(Value::Null) | None => Ok(-1),
        other => Err(format!("JIT 编组：字符串字段值不符 {other:?}")),
    }
}

fn create_context() -> Context {
    let registry = DialectRegistry::new();
    register_all_dialects(&registry);
    let context = Context::new();
    context.append_dialect_registry(&registry);
    context.load_all_available_dialects();
    context
}
