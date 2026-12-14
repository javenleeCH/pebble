//! pebble-mlir：Physical Plan → canonical MLIR 文本（M4 初探，ch14）。
//!
//! 生成 MLIR 标准方言的 SSA 文本——**不是自定义方言**（设计定稿：优先复用
//! 稳定上游设施，不以自定义 Dialect 掩盖未定义语义）。
//!
//! 范围（初探）：
//! - 表达式 → `arith` 方言的 SSA 形式（addi/subi/muli/cmpi/cmpf…）
//! - 流水线结构 → 模块级注释 + 每个谓词/绑定/投影一个 `func.func`
//! - null 传播 → guard 注释（M4 完整版会生成显式 null 检查）
//!
//! **canonical 约束**：同一 PhysicalPlan → 同一文本 → 同一哈希。
//! 机器码不是 bit 稳定的；MLIR 输入文本是——工件哈希对象是文本。
//!
//! 尚未做的事（诚实边界）：
//! - 不做实际 MLIR 编译（需要 melior + MLIR C 库，ch15+ 议题）
//! - 不做向量化循环（batch 级的 scf.for，留给后续）
//! - 不做 null 传播守卫的 SSA 编码（guard 注释占位）

// ch20：骨架迁入 pebble-runtime（AOT 的库半边），这里 re-export 维持旧路径——
// 模块路径（`pebble_mlir::eval::…`）与条目路径（`pebble_mlir::Value`）都保持可用，
// ch15-19 的测试与 driver 不需要改 import。
pub use pebble_runtime::aot;
pub use pebble_runtime::eval;
pub use pebble_runtime::exec;

#[cfg(feature = "mlir-jit")]
pub mod agg;
#[cfg(feature = "mlir-jit")]
pub mod aot_compile;
#[cfg(feature = "mlir-jit")]
pub mod batch;
pub mod jit;
#[cfg(feature = "mlir-jit")]
pub mod jit_engine;
#[cfg(feature = "mlir-jit")]
pub mod jit_expr;

#[cfg(feature = "mlir-jit")]
pub use jit_engine::{
    JitEngine, execute_plan_jit, execute_plan_jit_sources, try_execute_agg, try_execute_batch,
};
pub use pebble_runtime::{EvalError, Row, Value, eval_expr};
pub use pebble_runtime::{
    ExprEngine, InterpreterEngine, NativeResult, execute_plan, execute_plan_sources,
    execute_plan_with,
};

use pebble_hir::{
    AggCallH, AggFunc, BinOp, BuiltinFn, Literal, PhysicalOperator, PhysicalPlan, THirExpr, Type,
    UnaryOp,
};

/// MLIR 文本前奏：域分隔 + 物理配置。参与工件哈希。
const MLIR_HEADER: &str = "// pebble-mlir artifact v1 (canonical)";

/// 生成 canonical MLIR 文本工件。同一 PhysicalPlan → 同一文本 → 同一哈希。
pub fn compile_mlir(plan: &PhysicalPlan) -> String {
    let mut out = String::new();
    out.push_str(MLIR_HEADER);
    out.push('\n');
    out.push_str(&format!(
        "// config: batch_size={}\n",
        plan.config.batch_size
    ));
    out.push_str("module @pebble {\n");

    let mut ssa = SsaNumbering::new(plan.config.ssa_offset);

    for op in &plan.operators {
        match op {
            PhysicalOperator::Scan {
                id,
                format,
                locator,
                ..
            } => {
                out.push_str(&format!(
                    "  // scan[{id}]: format={format:?} locator={locator:?}\n",
                ));
            }
            PhysicalOperator::VectorFilter { id, pred, .. } => {
                out.push_str(&format!("  // filter[{id}]: predicate\n"));
                out.push_str(&emit_predicate_function(pred, &mut ssa));
            }
            PhysicalOperator::VectorExtend { id, bindings, .. } => {
                out.push_str(&format!("  // extend[{id}]: {} bindings\n", bindings.len()));
                for (fid, name, expr) in bindings {
                    out.push_str(&emit_binding_function(fid, name, expr, &mut ssa));
                }
            }
            PhysicalOperator::Project {
                id, projections, ..
            } => {
                out.push_str(&format!(
                    "  // project[{id}]: {} columns\n",
                    projections.len()
                ));
                for (fid, name, expr) in projections {
                    out.push_str(&emit_binding_function(fid, name, expr, &mut ssa));
                }
            }
            PhysicalOperator::HashDistinct { id, .. } => {
                out.push_str(&format!("  // distinct[{id}]: hash\n"));
            }
            PhysicalOperator::Sort { id, keys, .. } => {
                out.push_str(&format!("  // sort[{id}]: {} keys\n", keys.len()));
                for (expr, desc) in keys {
                    out.push_str(&format!(
                        "  //   key: {} {}\n",
                        mlir_type_of(expr.ty()),
                        if *desc { "desc" } else { "asc" }
                    ));
                }
            }
            PhysicalOperator::Limit { id, n, .. } => {
                out.push_str(&format!("  // limit[{id}]: {n}\n"));
            }
            PhysicalOperator::HashJoin {
                id,
                left,
                right,
                on,
            } => {
                out.push_str(&format!(
                    "  // hash_join[{id}]: build=right[{right}] probe=left[{left}]\n"
                ));
                out.push_str(&format!("  // join[{}]: condition\n", id));
                out.push_str(&emit_predicate_function(on, &mut ssa));
            }
            PhysicalOperator::HashAggregate {
                id,
                group_keys,
                bindings,
                ..
            } => {
                out.push_str(&format!(
                    "  // hash_aggregate[{id}]: {} keys, {} bindings\n",
                    group_keys.len(),
                    bindings.len()
                ));
                for (_, name, call) in bindings {
                    out.push_str(&emit_aggregate_function(name, call, &mut ssa));
                }
            }
            PhysicalOperator::Collect { id, .. } => {
                out.push_str(&format!("  // collect[{id}]: materialize to memory\n"));
            }
            PhysicalOperator::Write { id, path, .. } => {
                out.push_str(&format!("  // write[{id}]: path={path:?}\n"));
            }
            PhysicalOperator::Print { id, .. } => {
                out.push_str(&format!("  // print[{id}]: stdout\n"));
            }
        }
    }

    out.push_str("}\n");
    out
}

/// 谓词表达式 → 独立的 MLIR 函数。
/// 参数命名：`%f{field_id}`——FieldId 即参数身份。
fn emit_predicate_function(expr: &THirExpr, ssa: &mut SsaNumbering) -> String {
    let params = collect_field_params(expr);
    let param_list: Vec<String> = params
        .iter()
        .map(|(fid, ty)| format!("%f{fid}: {}", mlir_type_of(ty)))
        .collect();
    let result_type = mlir_type_of(expr.ty());
    let body = emit_expr(expr, ssa);
    let result_ssa = ssa.last();

    format!(
        "  func.func @pred_{}({}) -> {} {{\n{}    return {} : {}\n  }}\n",
        ssa.func_count(),
        param_list.join(", "),
        result_type,
        body,
        result_ssa,
        result_type,
    )
}

/// 绑定表达式 → 独立的 MLIR 函数。
fn emit_binding_function(
    _fid: &u32,
    name: &str,
    expr: &THirExpr,
    ssa: &mut SsaNumbering,
) -> String {
    let params = collect_field_params(expr);
    let param_list: Vec<String> = params
        .iter()
        .map(|(field_id, ty)| format!("%f{field_id}: {}", mlir_type_of(ty)))
        .collect();
    let result_type = mlir_type_of(expr.ty());
    let body = emit_expr(expr, ssa);
    let result_ssa = ssa.last();

    format!(
        "  func.func @bind_{}({}) -> {} {{\n{}    return {} : {}\n  }}\n",
        name.replace('_', "__"),
        param_list.join(", "),
        result_type,
        body,
        result_ssa,
        result_type,
    )
}

/// 聚合调用 → MLIR 注释 + 函数签名（表达式级聚合在 M4 完整版实现）。
fn emit_aggregate_function(name: &str, call: &AggCallH, _ssa: &mut SsaNumbering) -> String {
    let func_name = agg_func_name(&call.func);
    let arg_type = call
        .arg
        .as_ref()
        .map(|a| mlir_type_of(a.ty()))
        .unwrap_or_else(|| "i64".to_string());
    let result_type = match call.func {
        AggFunc::Count => "i64".to_string(),
        _ => arg_type.clone(),
    };
    format!("  // aggregate: {name} = {func_name}(...) -> {result_type}\n")
}

fn agg_func_name(f: &AggFunc) -> &'static str {
    match f {
        AggFunc::Count => "count",
        AggFunc::Sum => "sum",
        AggFunc::Min => "min",
        AggFunc::Max => "max",
        AggFunc::Avg => "avg",
    }
}

// ---------- SSA 表达式发射 ----------

/// SSA 编号分配器：同一函数内从 %0 递增。
pub struct SsaNumbering {
    next: u32,
    last: String,
    func_count: u32,
}

impl SsaNumbering {
    pub fn new(offset: u32) -> Self {
        SsaNumbering {
            next: offset,
            last: String::new(),
            func_count: 0,
        }
    }

    fn alloc(&mut self) -> String {
        let name = format!("%{}", self.next);
        self.next += 1;
        self.last = name.clone();
        name
    }

    fn last(&self) -> String {
        self.last.clone()
    }

    fn func_count(&mut self) -> u32 {
        self.func_count += 1;
        self.func_count
    }
}

/// 递归发射 THirExpr → SSA 形式的 MLIR 文本。返回发射到 out 的行列表，
/// 最底层 SSA 值的名字记录在 ssa.last()。
fn emit_expr(e: &THirExpr, ssa: &mut SsaNumbering) -> String {
    match e {
        THirExpr::Literal { value, ty, .. } => {
            let result = ssa.alloc();
            let type_str = mlir_type_of(ty);
            let const_val = literal_to_mlir(value, ty);
            format!(
                "    {} = arith.constant {} : {}\n",
                result, const_val, type_str
            )
        }
        THirExpr::Field { field, .. } => {
            // 字段引用直接映射为函数参数 %f{field_id}
            ssa.last = format!("%f{field}");
            String::new()
        }
        THirExpr::Binary {
            op,
            left,
            right,
            ty,
            ..
        } => {
            let left_body = emit_expr(left, ssa);
            let left_ssa = ssa.last();
            let right_body = emit_expr(right, ssa);
            let right_ssa = ssa.last();
            let result = ssa.alloc();
            let op_str = binop_to_mlir(op, ty);
            let type_str = mlir_type_of(ty);
            format!(
                "{}{}    {} = {} {}, {} : {}\n",
                left_body, right_body, result, op_str, left_ssa, right_ssa, type_str
            )
        }
        THirExpr::Unary { op, expr, ty, .. } => {
            let inner_body = emit_expr(expr, ssa);
            let inner_ssa = ssa.last();
            let result = ssa.alloc();
            let op_str = match op {
                UnaryOp::Negate => "arith.negi",
                UnaryOp::Not => "arith.xori",
            };
            let type_str = mlir_type_of(ty);
            format!(
                "{}    {} = {} {} : {}\n",
                inner_body, result, op_str, inner_ssa, type_str
            )
        }
        THirExpr::If {
            condition,
            then,
            else_,
            ty,
            ..
        } => {
            let cond_body = emit_expr(condition, ssa);
            let cond_ssa = ssa.last();
            let then_body = emit_expr(then, ssa);
            let then_ssa = ssa.last();
            let else_body = emit_expr(else_, ssa);
            let else_ssa = ssa.last();
            let result = ssa.alloc();
            let type_str = mlir_type_of(ty);
            format!(
                "{}{}{}    {} = scf.if {} -> {} {{\n      scf.yield {} : {}\n    }} else {{\n      scf.yield {} : {}\n    }}\n",
                cond_body,
                then_body,
                else_body,
                result,
                cond_ssa,
                type_str,
                then_ssa,
                type_str,
                else_ssa,
                type_str,
            )
        }
        THirExpr::Call { name, args, ty, .. } => {
            let mut bodies = String::new();
            let mut arg_ssas = Vec::new();
            for a in args {
                bodies.push_str(&emit_expr(a, ssa));
                arg_ssas.push(ssa.last());
            }
            let result = ssa.alloc();
            let type_str = mlir_type_of(ty);
            let func = builtin_to_mlir(name);
            let args_str = arg_ssas.join(", ");
            format!(
                "{}    {} = {} {} : {}\n",
                bodies, result, func, args_str, type_str
            )
        }
        THirExpr::Cast { expr, to, ty, .. } => {
            let inner_body = emit_expr(expr, ssa);
            let inner_ssa = ssa.last();
            let result = ssa.alloc();
            let cast_op = cast_to_mlir(expr.ty(), to);
            let type_str = mlir_type_of(ty);
            format!(
                "{}    {} = {} {} : {}\n",
                inner_body, result, cast_op, inner_ssa, type_str
            )
        }
    }
}

fn collect_field_params(e: &THirExpr) -> Vec<(u32, Type)> {
    let mut params = Vec::new();
    collect_fields(e, &mut params);
    params
}

fn collect_fields(e: &THirExpr, out: &mut Vec<(u32, Type)>) {
    match e {
        THirExpr::Field { field, ty, .. } => {
            if !out.iter().any(|(f, _)| f == field) {
                out.push((*field, ty.clone()));
            }
        }
        THirExpr::Binary { left, right, .. } => {
            collect_fields(left, out);
            collect_fields(right, out);
        }
        THirExpr::Unary { expr, .. } => collect_fields(expr, out),
        THirExpr::If {
            condition,
            then,
            else_,
            ..
        } => {
            collect_fields(condition, out);
            collect_fields(then, out);
            collect_fields(else_, out);
        }
        THirExpr::Call { args, .. } => {
            for a in args {
                collect_fields(a, out);
            }
        }
        THirExpr::Cast { expr, .. } => collect_fields(expr, out),
        _ => {}
    }
}

// ---------- 类型与运算符映射 ----------

fn mlir_type_of(ty: &Type) -> String {
    match ty {
        Type::I64 => "i64".into(),
        Type::F64 => "f64".into(),
        Type::Bool => "i1".into(),
        Type::Str => "!pebble.string".into(),
        Type::Opt(inner) => format!("!pebble.opt<{}>", mlir_type_of(inner)),
    }
}

fn literal_to_mlir(v: &Literal, _ty: &Type) -> String {
    match v {
        Literal::Int(i) => i.to_string(),
        Literal::Float(f) => format!("{:?}", f),
        Literal::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Literal::Str(s) => format!("{:?}", s),
        Literal::Null => "null".to_string(),
    }
}

fn binop_to_mlir(op: &BinOp, ty: &Type) -> String {
    let is_float = matches!(ty.base(), Type::F64);
    match op {
        BinOp::Add => if is_float { "arith.addf" } else { "arith.addi" }.to_string(),
        BinOp::Sub => if is_float { "arith.subf" } else { "arith.subi" }.to_string(),
        BinOp::Mul => if is_float { "arith.mulf" } else { "arith.muli" }.to_string(),
        BinOp::Div => if is_float {
            "arith.divf"
        } else {
            "arith.divsi"
        }
        .to_string(),
        BinOp::Mod => if is_float {
            "arith.remf"
        } else {
            "arith.remsi"
        }
        .to_string(),
        BinOp::Eq => if is_float {
            "arith.cmpf oeq"
        } else {
            "arith.cmpi eq"
        }
        .to_string(),
        BinOp::Neq => if is_float {
            "arith.cmpf one"
        } else {
            "arith.cmpi ne"
        }
        .to_string(),
        BinOp::Gt => if is_float {
            "arith.cmpf ogt"
        } else {
            "arith.cmpi sgt"
        }
        .to_string(),
        BinOp::Lt => if is_float {
            "arith.cmpf olt"
        } else {
            "arith.cmpi slt"
        }
        .to_string(),
        BinOp::Gte => if is_float {
            "arith.cmpf oge"
        } else {
            "arith.cmpi sge"
        }
        .to_string(),
        BinOp::Lte => if is_float {
            "arith.cmpf ole"
        } else {
            "arith.cmpi sle"
        }
        .to_string(),
        BinOp::And => "arith.andi".to_string(),
        BinOp::Or => "arith.ori".to_string(),
    }
}

fn builtin_to_mlir(f: &BuiltinFn) -> String {
    match f {
        BuiltinFn::Abs => "math.abs".to_string(),
        BuiltinFn::Round => "math.round".to_string(),
        BuiltinFn::Lower => "pebble.lower".to_string(),
        BuiltinFn::Upper => "pebble.upper".to_string(),
        BuiltinFn::Trim => "pebble.trim".to_string(),
        BuiltinFn::Length => "pebble.length".to_string(),
        BuiltinFn::Contains => "pebble.contains".to_string(),
        BuiltinFn::IsNull => "pebble.is_null".to_string(),
    }
}

fn cast_to_mlir(from: &Type, to: &Type) -> String {
    match (from.base(), to.base()) {
        (Type::I64, Type::F64) => "arith.sitofp".to_string(),
        (Type::F64, Type::I64) => "arith.fptosi".to_string(),
        (Type::Str, Type::I64) => "pebble.parse_i64".to_string(),
        (Type::Str, Type::F64) => "pebble.parse_f64".to_string(),
        _ => "arith.bitcast".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pebble_hir::lower_to_physical;

    fn build_test_hir() -> pebble_hir::Hir {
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
    fn generates_canonical_mlir_text() {
        let hir = build_test_hir();
        let plan = lower_to_physical(&hir);
        let mlir1 = compile_mlir(&plan);
        let mlir2 = compile_mlir(&plan);
        assert_eq!(mlir1, mlir2, "canonical：同一 PhysicalPlan → 同一文本");
    }

    #[test]
    fn contains_arith_dialect() {
        let hir = build_test_hir();
        let plan = lower_to_physical(&hir);
        let mlir = compile_mlir(&plan);
        println!("{}", mlir);
        assert!(
            mlir.contains("arith.constant"),
            "应有 arith.constant:\n{}",
            mlir
        );
        assert!(mlir.contains("arith.cmpi"), "应有 arith.cmpi:\n{}", mlir);
        assert!(mlir.contains("arith.muli"), "应有 arith.muli:\n{}", mlir);
    }

    #[test]
    fn contains_ssa_form() {
        let hir = build_test_hir();
        let plan = lower_to_physical(&hir);
        let mlir = compile_mlir(&plan);
        // SSA：%0 = arith.constant 0 : i64
        assert!(mlir.contains("%0 ="), "应有 SSA 编号:\n{}", mlir);
        assert!(mlir.contains("func.func"), "应有 func.func:\n{}", mlir);
        assert!(mlir.contains("return"), "应有 return:\n{}", mlir);
    }

    #[test]
    fn header_includes_batch_size() {
        let hir = build_test_hir();
        let plan = lower_to_physical(&hir);
        let mlir = compile_mlir(&plan);
        assert!(
            mlir.contains("batch_size=1024"),
            "前奏应含批大小:\n{}",
            mlir
        );
        assert!(
            mlir.contains("pebble-mlir artifact v1"),
            "前奏域分隔:\n{}",
            mlir
        );
    }

    #[test]
    fn different_plans_different_text() {
        let hir1 = build_test_hir();
        let mlir1 = compile_mlir(&lower_to_physical(&hir1));

        let src2 = r#"
Table("orders.csv") as o
  .filter(o.amount > 100)
  .extend({ tripled = o.amount * 3, })
  .collect()
"#;
        let mut diags = pebble_diagnostic::DiagBag::new();
        let program2 = pebble_parser::parse(src2, &mut diags).expect("parse");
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
        let hir2 = pebble_semantics::compile(&program2, &catalog, &mut diags).expect("lower");
        let mlir2 = compile_mlir(&lower_to_physical(&hir2));
        assert_ne!(mlir1, mlir2, "不同计划必须生成不同 MLIR 文本");
    }
}
