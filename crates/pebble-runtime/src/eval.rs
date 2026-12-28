//! Native 表达式求值器（ch15）：用 Rust 直接解释 THirExpr，P0 语义全量。
//!
//! 这是「原生执行」的最小可信证明：
//! - 表达式层：严格 null 传播、Kleene 逻辑、checked-null、cast——全部对着规范实现
//! - 差分测试：同一流水线走 native 解释器、MLIR JIT 与 AOT，结果必须逐行一致
//!
//! MLIR 文本（ch14）是审计工件；melior 编译是后续步骤——本章的求值器
//! 证明「语义正确」，melior 证明「编译路径可走通」，两者互补。
//!
//! **诚实边界**：这不是 JIT——没有机器码生成，是逐行解释。
//! 性能目标是「正确性验证」，不是「快」。差分通过后，melior 接管热路径。

use pebble_hir::{BinOp, BuiltinFn, Literal, THirExpr, Type, UnaryOp};
use std::collections::BTreeMap;

/// Pebble 标量值：求值的结果。
/// 手动实现 Ord：Value 是 BTreeMap 的键（分组），f64 不能 derive Ord（NaN），
/// 但我们的 F64 保证有限（RUN-001 预检 + finite_or_null），所以手动比较安全。
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    I64(i64),
    F64(f64),
    Bool(bool),
    Str(String),
    Null,
}

impl Eq for Value {}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        // null 排最后（与 sort 的 nulls last 一致）
        match (self, other) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            (Value::I64(a), Value::I64(b)) => a.cmp(b),
            (Value::F64(a), Value::F64(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            (Value::Str(a), Value::Str(b)) => a.cmp(b),
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            // 不同类型：按 type_name 排序保证全序
            _ => self.type_name().cmp(other.type_name()),
        }
    }
}

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::I64(_) => "i64",
            Value::F64(_) => "f64",
            Value::Bool(_) => "bool",
            Value::Str(_) => "string",
            Value::Null => "null",
        }
    }
}

/// 一行数据：FieldId → Value。
pub type Row = BTreeMap<u32, Value>;

/// 求值错误（类型不匹配等——语义层已拦截，这里是运行时兜底）。
#[derive(Debug)]
pub struct EvalError(pub String);

/// 对一行求值一个表达式。P0 语义（05/07 章）的运行时实现。
pub fn eval_expr(expr: &THirExpr, row: &Row) -> Result<Value, EvalError> {
    match expr {
        THirExpr::Literal { value, .. } => Ok(match value {
            Literal::Int(v) => Value::I64(*v),
            Literal::Float(v) => Value::F64(*v),
            Literal::Bool(v) => Value::Bool(*v),
            Literal::Str(s) => Value::Str(s.clone()),
            Literal::Null => Value::Null,
        }),
        THirExpr::Field { field, .. } => Ok(row.get(field).cloned().unwrap_or(Value::Null)),
        THirExpr::Binary {
            op, left, right, ..
        } => eval_binary(*op, left, right, row),
        THirExpr::Unary { op, expr, .. } => {
            let v = eval_expr(expr, row)?;
            eval_unary(*op, v)
        }
        THirExpr::If {
            condition,
            then,
            else_,
            ..
        } => {
            let cond = eval_expr(condition, row)?;
            match cond {
                Value::Bool(true) => eval_expr(then, row),
                Value::Bool(false) | Value::Null => eval_expr(else_, row),
                _ => Err(EvalError(format!("if 条件不是 bool：{}", cond.type_name()))),
            }
        }
        THirExpr::Call { name, args, .. } => {
            let vals: Result<Vec<Value>, EvalError> =
                args.iter().map(|a| eval_expr(a, row)).collect();
            let vals = vals?;
            eval_call(*name, vals)
        }
        THirExpr::Cast { expr, to, .. } => {
            let v = eval_expr(expr, row)?;
            eval_cast(v, to)
        }
    }
}

fn eval_binary(
    op: BinOp,
    left: &THirExpr,
    right: &THirExpr,
    row: &Row,
) -> Result<Value, EvalError> {
    use BinOp::*;
    let l = eval_expr(left, row)?;
    let r = eval_expr(right, row)?;

    match op {
        And => Ok(match (l, r) {
            (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
            (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
            _ => Value::Null, // Kleene：含 null 且无 false 吸收 → null
        }),
        Or => Ok(match (l, r) {
            (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
            (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
            _ => Value::Null,
        }),
        _ => {
            // 严格传播：任一侧 null → null（判空在语义层已展开为 is_null 调用）
            if matches!(l, Value::Null) || matches!(r, Value::Null) {
                return Ok(Value::Null);
            }
            match op {
                Add => eval_arith(op, l, r),
                Sub => eval_arith(op, l, r),
                Mul => eval_arith(op, l, r),
                Div => eval_arith(op, l, r),
                Mod => eval_arith(op, l, r),
                Eq | Neq | Gt | Lt | Gte | Lte => eval_compare(op, l, r),
                And | Or => unreachable!(),
            }
        }
    }
}

fn eval_arith(op: BinOp, l: Value, r: Value) -> Result<Value, EvalError> {
    use BinOp::*;
    // 先取类型名——match 会 move 值，错误消息在最后才用
    let l_type = l.type_name().to_string();
    let r_type = r.type_name().to_string();
    match (l, r) {
        (Value::I64(a), Value::I64(b)) => Ok(match op {
            Add => a.checked_add(b).map(Value::I64).unwrap_or(Value::Null),
            Sub => a.checked_sub(b).map(Value::I64).unwrap_or(Value::Null),
            Mul => a.checked_mul(b).map(Value::I64).unwrap_or(Value::Null),
            Div => {
                if b == 0 {
                    Value::Null
                } else {
                    a.checked_div(b).map(Value::I64).unwrap_or(Value::Null)
                }
            }
            Mod => {
                if b == 0 {
                    Value::Null
                } else {
                    a.checked_rem(b).map(Value::I64).unwrap_or(Value::Null)
                }
            }
            _ => return Err(EvalError("算术运算符不匹配".into())),
        }),
        (Value::F64(a), Value::F64(b)) => Ok(match op {
            Add => finite_or_null(a + b),
            Sub => finite_or_null(a - b),
            Mul => finite_or_null(a * b),
            Div => {
                if b == 0.0 {
                    Value::Null
                } else {
                    finite_or_null(a / b)
                }
            }
            Mod => {
                if b == 0.0 {
                    Value::Null
                } else {
                    finite_or_null(a % b)
                }
            }
            _ => return Err(EvalError("算术运算符不匹配".into())),
        }),
        // i64 op f64 → 提升 f64
        (Value::I64(a), Value::F64(b)) => eval_arith(op, Value::F64(a as f64), Value::F64(b)),
        (Value::F64(a), Value::I64(b)) => eval_arith(op, Value::F64(a), Value::F64(b as f64)),
        // 字符串拼接
        (Value::Str(a), Value::Str(b)) if op == Add => Ok(Value::Str(a + &b)),
        _ => Err(EvalError(format!(
            "算术运算不支持的类型组合：{} {} {}",
            l_type,
            binop_name(op),
            r_type
        ))),
    }
}

fn eval_compare(op: BinOp, l: Value, r: Value) -> Result<Value, EvalError> {
    use BinOp::*;
    let l_type = l.type_name().to_string();
    let r_type = r.type_name().to_string();
    let result = match (l, r) {
        (Value::I64(a), Value::I64(b)) => match op {
            Eq => a == b,
            Neq => a != b,
            Gt => a > b,
            Lt => a < b,
            Gte => a >= b,
            Lte => a <= b,
            _ => return Err(EvalError("比较运算符不匹配".into())),
        },
        (Value::F64(a), Value::F64(b)) => match op {
            Eq => a == b,
            Neq => a != b,
            Gt => a > b,
            Lt => a < b,
            Gte => a >= b,
            Lte => a <= b,
            _ => return Err(EvalError("比较运算符不匹配".into())),
        },
        (Value::I64(a), Value::F64(b)) => {
            let (a, b) = (a as f64, b);
            match op {
                Eq => a == b,
                Neq => a != b,
                Gt => a > b,
                Lt => a < b,
                Gte => a >= b,
                Lte => a <= b,
                _ => return Err(EvalError("比较运算符不匹配".into())),
            }
        }
        (Value::F64(a), Value::I64(b)) => {
            let (a, b) = (a, b as f64);
            match op {
                Eq => a == b,
                Neq => a != b,
                Gt => a > b,
                Lt => a < b,
                Gte => a >= b,
                Lte => a <= b,
                _ => return Err(EvalError("比较运算符不匹配".into())),
            }
        }
        (Value::Str(a), Value::Str(b)) => match op {
            Eq => a == b,
            Neq => a != b,
            Gt => a > b,
            Lt => a < b,
            Gte => a >= b,
            Lte => a <= b,
            _ => return Err(EvalError("比较运算符不匹配".into())),
        },
        (Value::Bool(a), Value::Bool(b)) => match op {
            Eq => a == b,
            Neq => a != b,
            _ => return Err(EvalError("bool 只支持 ==/!=".into())),
        },
        _ => {
            return Err(EvalError(format!(
                "比较不支持的类型组合：{} {} {}",
                l_type,
                binop_name(op),
                r_type
            )));
        }
    };
    Ok(Value::Bool(result))
}

fn eval_unary(op: UnaryOp, v: Value) -> Result<Value, EvalError> {
    match op {
        UnaryOp::Negate => match v {
            Value::Null => Ok(Value::Null),
            Value::I64(i) => Ok(i.checked_neg().map(Value::I64).unwrap_or(Value::Null)),
            Value::F64(f) => Ok(Value::F64(-f)),
            _ => Err(EvalError(format!("一元 - 不支持 {}", v.type_name()))),
        },
        UnaryOp::Not => match v {
            Value::Null => Ok(Value::Null),
            Value::Bool(b) => Ok(Value::Bool(!b)),
            _ => Err(EvalError(format!("! 不支持 {}", v.type_name()))),
        },
    }
}

fn eval_call(name: BuiltinFn, args: Vec<Value>) -> Result<Value, EvalError> {
    use BuiltinFn::*;
    match name {
        IsNull => Ok(Value::Bool(matches!(args[0], Value::Null))),
        Abs => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::I64(i) => Ok(i.checked_abs().map(Value::I64).unwrap_or(Value::Null)),
            Value::F64(f) => Ok(Value::F64(f.abs())),
            _ => Err(EvalError("abs 参数类型不匹配".into())),
        },
        Round => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::F64(f) => Ok(Value::F64(round_ties_to_even(*f))),
            _ => Err(EvalError("round 需要 f64".into())),
        },
        // lower/upper 走 Pebble 内置的 Unicode 16.0 **简单**映射表（ch22）——
        // 不用 Rust 的 to_lowercase()：那是全映射（含词尾 sigma、ß→SS），
        // 且随 rustc 的 Unicode 版本漂移。语义由 pebble_hir::case_map 单一事实源定义。
        Lower => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Str(s) => Ok(Value::Str(pebble_hir::case_map::lower(s))),
            _ => Err(EvalError("lower 需要 string".into())),
        },
        Upper => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Str(s) => Ok(Value::Str(pebble_hir::case_map::upper(s))),
            _ => Err(EvalError("upper 需要 string".into())),
        },
        Trim => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Str(s) => Ok(Value::Str(s.trim().to_string())),
            _ => Err(EvalError("trim 需要 string".into())),
        },
        Length => match &args[0] {
            Value::Null => Ok(Value::Null),
            Value::Str(s) => Ok(Value::I64(s.chars().count() as i64)),
            _ => Err(EvalError("length 需要 string".into())),
        },
        Contains => match (&args[0], &args[1]) {
            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
            (Value::Str(h), Value::Str(n)) => Ok(Value::Bool(h.contains(n.as_str()))),
            _ => Err(EvalError("contains 需要 (string, string)".into())),
        },
    }
}

fn eval_cast(v: Value, to: &Type) -> Result<Value, EvalError> {
    match (v, to.base()) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::I64(a), Type::F64) => Ok(Value::F64(a as f64)),
        (Value::F64(a), Type::I64) => {
            // f64→i64：取偶取整，越界为 null（05 章 cast 规则）
            let r = round_ties_to_even(a);
            // 2^63 在 f64 中精确可表示；i64 值域是 [-2^63, 2^63)，上界必须开区间。
            if r.is_finite() && (-9223372036854775808.0..9223372036854775808.0).contains(&r) {
                Ok(Value::I64(r as i64))
            } else {
                Ok(Value::Null)
            }
        }
        (Value::Str(s), Type::I64) => match parse_i64_strict(&s) {
            Some(v) => Ok(Value::I64(v)),
            None => Ok(Value::Null),
        },
        (Value::Str(s), Type::F64) => match parse_f64_strict(&s) {
            // 与参考实现一致：有限值；-0.0 归一化为 +0.0（05 §5.1）。
            Some(v) => Ok(finite_or_null(v)),
            None => Ok(Value::Null),
        },
        (v, _) => Ok(v), // 同类型 cast 是恒等
    }
}

/// `string → i64`：只接受 `[+-]?[0-9]+`（ASCII，不 trim）。与 `pebble_semantics::cast` 同规则。
fn parse_i64_strict(s: &str) -> Option<i64> {
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// `string → f64`：只接受 `[+-]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][+-]?[0-9]+)?`，不 trim。
/// 与 `pebble_semantics::cast::parse_f64_strict` 同规则。
fn parse_f64_strict(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
        *i > start
    };
    let int_digits = digits(&mut i);
    let mut frac_digits = false;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        frac_digits = digits(&mut i);
    }
    if !int_digits && !frac_digits {
        return None;
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        if !digits(&mut i) {
            return None;
        }
    }
    if i != bytes.len() {
        return None;
    }
    let v = s.parse::<f64>().ok()?;
    v.is_finite().then_some(if v == 0.0 { 0.0 } else { v })
}

/// f64 结果非有限 → null；-0.0 → +0.0（05 章 f64 规范化）。
fn finite_or_null(v: f64) -> Value {
    if v.is_finite() {
        if v == 0.0 {
            Value::F64(0.0)
        } else {
            Value::F64(v)
        }
    } else {
        Value::Null
    }
}

/// round-to-nearest, ties-to-even（05 章 round 规则）。
fn round_ties_to_even(f: f64) -> f64 {
    let frac = f - f.floor();
    if frac < 0.5 {
        f.floor()
    } else if frac > 0.5 {
        f.floor() + 1.0
    } else {
        // 恰在 .5：取偶
        let floor = f.floor();
        if (floor as i64) % 2 == 0 {
            floor
        } else {
            floor + 1.0
        }
    }
}

fn binop_name(op: BinOp) -> &'static str {
    use BinOp::*;
    match op {
        Add => "+",
        Sub => "-",
        Mul => "*",
        Div => "/",
        Mod => "%",
        Eq => "==",
        Neq => "!=",
        Gt => ">",
        Lt => "<",
        Gte => ">=",
        Lte => "<=",
        And => "&&",
        Or => "||",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pebble_diagnostic::Span;

    fn test_hir() -> pebble_hir::Hir {
        let src = r#"
Table("orders.csv") as o
  .filter(o.amount > 0)
  .extend({ doubled = o.amount * 2, })
  .collect()
"#;
        let mut diags = pebble_diagnostic::DiagBag::new();
        let program = pebble_parser::parse(src, &mut diags).expect("parse");
        let catalog = pebble_semantics::Catalog::from_locks(vec![pebble_hir::SchemaLock::build(
            pebble_hir::LockSource::Table {
                locator: "orders.csv".into(),
            },
            vec![pebble_hir::LockField {
                name: "amount".into(),
                ty: pebble_hir::LockType::I64,
                optional: false,
            }],
        )]);
        pebble_semantics::compile(&program, &catalog, &mut diags).expect("lower")
    }

    #[test]
    fn eval_filter_predicate() {
        let hir = test_hir();
        // filter 节点在 nodes[1]
        if let pebble_hir::HirNode::Transform {
            kind: pebble_hir::TransformKind::Filter { pred },
            ..
        } = &hir.nodes[1]
        {
            // amount = 5: 5 > 0 → true
            let mut row = Row::new();
            row.insert(0, Value::I64(5)); // FieldId 0 = amount
            assert_eq!(eval_expr(pred, &row).unwrap(), Value::Bool(true));

            // amount = -1: -1 > 0 → false
            row.insert(0, Value::I64(-1));
            assert_eq!(eval_expr(pred, &row).unwrap(), Value::Bool(false));
        } else {
            panic!("nodes[1] 应该是 filter");
        }
    }

    #[test]
    fn eval_extend_binding() {
        let hir = test_hir();
        // extend 节点在 nodes[2]
        if let pebble_hir::HirNode::Transform {
            kind: pebble_hir::TransformKind::Extend { bindings },
            ..
        } = &hir.nodes[2]
        {
            let expr = &bindings[0].value;
            let mut row = Row::new();
            row.insert(0, Value::I64(21));
            assert_eq!(eval_expr(expr, &row).unwrap(), Value::I64(42));
        } else {
            panic!("nodes[2] 应该是 extend");
        }
    }

    #[test]
    fn null_propagation() {
        let hir = test_hir();
        if let pebble_hir::HirNode::Transform {
            kind: pebble_hir::TransformKind::Filter { pred },
            ..
        } = &hir.nodes[1]
        {
            let mut row = Row::new();
            row.insert(0, Value::Null); // amount = null
            // null > 0 → null → filter 不保留
            assert_eq!(eval_expr(pred, &row).unwrap(), Value::Null);
        }
    }

    #[test]
    fn kleene_logic() {
        // false && null = false
        assert_eq!(
            eval_binary(
                BinOp::And,
                &THirExpr::Literal {
                    value: Literal::Bool(false),
                    ty: Type::Bool,
                    span: Span::new(0, 0),
                },
                &THirExpr::Literal {
                    value: Literal::Null,
                    ty: Type::Opt(Box::new(Type::Bool)),
                    span: Span::new(0, 0),
                },
                &Row::new(),
            )
            .unwrap(),
            Value::Bool(false)
        );
        // true || null = true
        assert_eq!(
            eval_binary(
                BinOp::Or,
                &THirExpr::Literal {
                    value: Literal::Bool(true),
                    ty: Type::Bool,
                    span: Span::new(0, 0),
                },
                &THirExpr::Literal {
                    value: Literal::Null,
                    ty: Type::Opt(Box::new(Type::Bool)),
                    span: Span::new(0, 0),
                },
                &Row::new(),
            )
            .unwrap(),
            Value::Bool(true)
        );
    }

    #[test]
    fn checked_null_division() {
        let mut row = Row::new();
        row.insert(0, Value::I64(10));
        let div = THirExpr::Binary {
            op: BinOp::Div,
            left: Box::new(THirExpr::Field {
                field: 0,
                ty: Type::I64,
                span: Span::new(0, 0),
            }),
            right: Box::new(THirExpr::Literal {
                value: Literal::Int(0),
                ty: Type::I64,
                span: Span::new(0, 0),
            }),
            ty: Type::Opt(Box::new(Type::I64)),
            span: Span::new(0, 0),
        };
        assert_eq!(eval_expr(&div, &row).unwrap(), Value::Null);
    }

    #[test]
    fn round_ties_to_even_works() {
        assert_eq!(round_ties_to_even(2.5), 2.0);
        assert_eq!(round_ties_to_even(3.5), 4.0);
        assert_eq!(round_ties_to_even(-2.5), -2.0);
        assert_eq!(round_ties_to_even(-3.5), -4.0);
        assert_eq!(round_ties_to_even(2.4), 2.0);
        assert_eq!(round_ties_to_even(2.6), 3.0);
    }

    /// ch22：lower/upper 走 Pebble 的简单映射表，**不是** Rust std 的全映射。
    /// 三处经典分叉逐个钉住——它们是「用错实现」最容易被发现的指纹。
    #[test]
    fn lower_upper_use_simple_mapping_table() {
        let call = |name: BuiltinFn, s: &str| {
            let expr = THirExpr::Call {
                name,
                args: vec![THirExpr::Literal {
                    value: Literal::Str(s.to_string()),
                    ty: Type::Str,
                    span: Span::new(0, 0),
                }],
                ty: Type::Str,
                span: Span::new(0, 0),
            };
            eval_expr(&expr, &Row::new()).expect("求值")
        };

        // İ：全映射给 i + U+0307（2 码点）；简单映射给 i
        assert_eq!(call(BuiltinFn::Lower, "İ"), Value::Str("i".into()));
        // ß：全映射大写给 SS；简单映射恒等（UnicodeData 的 Simple_Uppercase 为空）
        assert_eq!(call(BuiltinFn::Upper, "ß"), Value::Str("ß".into()));
        // 词尾 sigma：全映射给 ς；简单映射无上下文规则
        assert_eq!(call(BuiltinFn::Lower, "ΣΑΣ"), Value::Str("σασ".into()));
        // ASCII 照常
        assert_eq!(call(BuiltinFn::Lower, "ABC"), Value::Str("abc".into()));
        assert_eq!(call(BuiltinFn::Upper, "abc"), Value::Str("ABC".into()));
        // null 传播
        let null_expr = THirExpr::Call {
            name: BuiltinFn::Lower,
            args: vec![THirExpr::Literal {
                value: Literal::Null,
                ty: Type::Opt(Box::new(Type::Str)),
                span: Span::new(0, 0),
            }],
            ty: Type::Opt(Box::new(Type::Str)),
            span: Span::new(0, 0),
        };
        assert_eq!(eval_expr(&null_expr, &Row::new()).unwrap(), Value::Null);
    }
}
