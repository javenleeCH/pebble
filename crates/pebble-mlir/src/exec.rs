//! Native 管道执行器（ch15/19）：算子骨架 + 可插拔表达式引擎。
//!
//! ch15：`InterpreterEngine`——树遍历解释器逐行求值（正确性基准）。
//! ch19：`JitEngine`——表达式编译成 MLIR 机器码（`--features mlir-jit`）。
//! **同一个算子骨架**，两种表达式执行器；差分测试要求两者逐行一致。
//!
//! 支持的算子（M0 demo 全覆盖）：
//! Scan(Csv) / VectorFilter / VectorExtend / Project / Sort / Limit /
//! HashAggregate / Collect。
//! HashJoin 暂未实现（M0 demo 不含 join；实现它需要哈希表构建/探测，后续补）。

use crate::eval::{Row, Value, eval_expr};
use pebble_hir::{AggFunc, PhysicalOperator, PhysicalPlan, THirExpr};
use std::collections::BTreeMap;

// ---------- 表达式引擎（ch19）：骨架不变，引擎可插拔 ----------

/// 表达式执行引擎。算子骨架只依赖本 trait——解释器与 JIT 是同一骨架的两个实现。
pub trait ExprEngine {
    /// 对一行求值一个表达式。
    fn eval(&self, expr: &THirExpr, row: &Row) -> Result<Value, String>;
    /// 引擎名（诊断/文档用）。
    fn name(&self) -> &'static str;
}

/// 树遍历解释器（ch15）——一切差分的基准。
pub struct InterpreterEngine;

impl ExprEngine for InterpreterEngine {
    fn eval(&self, expr: &THirExpr, row: &Row) -> Result<Value, String> {
        eval_expr(expr, row).map_err(|e| e.0)
    }
    fn name(&self) -> &'static str {
        "tree-walk-interpreter"
    }
}

/// 纯字段引用 = 行取值——两种引擎共用同一短路（表达式层没有计算可编）。
fn eval_field_or<E: ExprEngine>(engine: &E, expr: &THirExpr, row: &Row) -> Result<Value, String> {
    match expr {
        THirExpr::Field { field, .. } => Ok(row.get(field).cloned().unwrap_or(Value::Null)),
        _ => engine.eval(expr, row),
    }
}

/// MLIR JIT 引擎（ch19）：表达式 → MLIR 文本 → LLVM 方言 → 机器码。
/// 惰性编译 + 按表达式地址缓存（编译一次，调用多次）。
///
/// 生命周期：缓存以表达式地址为键——引擎只在一次 `execute_plan_jit` 调用内存活，
/// 计划（及其表达式）必然比引擎活得久。
#[cfg(feature = "mlir-jit")]
pub struct JitEngine {
    cache: std::cell::RefCell<
        std::collections::HashMap<usize, std::sync::Arc<crate::jit_expr::JitExpr>>,
    >,
}

#[cfg(feature = "mlir-jit")]
impl JitEngine {
    pub fn new() -> Self {
        Self {
            cache: std::cell::RefCell::new(std::collections::HashMap::new()),
        }
    }
}

#[cfg(feature = "mlir-jit")]
impl ExprEngine for JitEngine {
    fn eval(&self, expr: &THirExpr, row: &Row) -> Result<Value, String> {
        let key = expr as *const THirExpr as usize;
        let compiled = {
            let cache = self.cache.borrow();
            cache.get(&key).cloned()
        };
        let compiled = match compiled {
            Some(c) => c,
            None => {
                let c = std::sync::Arc::new(crate::jit_expr::JitExpr::compile(expr)?);
                self.cache.borrow_mut().insert(key, c.clone());
                c
            }
        };
        compiled.eval_row(row)
    }
    fn name(&self) -> &'static str {
        "mlir-jit"
    }
}

/// 执行结果：行集合 + schema 信息（列名与 FieldId 的对应关系）。
pub struct NativeResult {
    pub rows: Vec<Row>,
    /// (FieldId, name) 按输出列顺序。
    pub columns: Vec<(u32, String)>,
}

/// 输出列：(FieldId, 列名) 按输出顺序。
pub type Columns = Vec<(u32, String)>;

/// CSV 读取结果：行集合 + (FieldId, 列名) 列表。
struct CsvData {
    rows: Vec<Row>,
    columns: Vec<(u32, String)>,
}

/// 极简 CSV 解析：按逗号分割、处理双引号、跳过表头。
/// 测试数据的约束：无嵌套引号、无内嵌换行——足够覆盖 M0 demo。
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut fields = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        for ch in line.chars() {
            match ch {
                '"' => in_quotes = !in_quotes,
                ',' if !in_quotes => {
                    fields.push(current.clone());
                    current.clear();
                }
                _ => current.push(ch),
            }
        }
        fields.push(current);
        records.push(fields);
    }
    records
}

/// 从 CSV 文本构建行数据：第一行是表头（列名），后续行按位置映射到 FieldId。
fn read_csv(text: &str, field_ids: &[u32], schema: &pebble_hir::Schema) -> CsvData {
    let records = parse_csv(text);
    if records.is_empty() {
        return CsvData {
            rows: Vec::new(),
            columns: field_ids
                .iter()
                .zip(schema.fields.iter())
                .map(|(id, f)| (*id, f.name.clone()))
                .collect(),
        };
    }
    let _header = &records[0];
    let columns: Vec<(u32, String)> = field_ids
        .iter()
        .zip(schema.fields.iter())
        .map(|(id, f)| (*id, f.name.clone()))
        .collect();

    let mut rows = Vec::new();
    for record in &records[1..] {
        let mut row = Row::new();
        for (i, (fid, _name)) in columns.iter().enumerate() {
            if i < record.len() && i < schema.fields.len() {
                let raw = record[i].trim();
                let value = match schema.fields[i].ty.base() {
                    pebble_hir::Type::I64 => {
                        raw.parse::<i64>().map(Value::I64).unwrap_or(Value::Null)
                    }
                    pebble_hir::Type::F64 => raw
                        .parse::<f64>()
                        .map(|f| {
                            if f.is_finite() {
                                Value::F64(f)
                            } else {
                                Value::Null
                            }
                        })
                        .unwrap_or(Value::Null),
                    pebble_hir::Type::Bool => match raw {
                        "true" | "1" => Value::Bool(true),
                        "false" | "0" => Value::Bool(false),
                        _ => Value::Null,
                    },
                    pebble_hir::Type::Str => Value::Str(raw.to_string()),
                    pebble_hir::Type::Opt(_) => Value::Null,
                };
                row.insert(*fid, value);
            }
        }
        rows.push(row);
    }
    CsvData { rows, columns }
}

/// 执行 PhysicalPlan：从终端反向走到源，收集数据，逐算子变换。
/// `execute_plan` = 解释器引擎；`execute_plan_jit`（feature 门控）= MLIR 机器码引擎。
pub fn execute_plan_with<E: ExprEngine>(
    engine: &E,
    plan: &PhysicalPlan,
    csv_text: &str,
) -> Result<NativeResult, String> {
    // 1. 扫描：CSV → Row 列表
    let scan_op = plan
        .operators
        .iter()
        .find(|op| matches!(op, PhysicalOperator::Scan { .. }))
        .ok_or("PhysicalPlan 无 Scan 算子")?;

    let (schema, field_ids) = match scan_op {
        PhysicalOperator::Scan { schema, .. } => {
            let ids: Vec<u32> = schema.fields.iter().map(|f| f.id).collect();
            (schema, ids)
        }
        _ => unreachable!(),
    };

    let csv = read_csv(csv_text, &field_ids, schema);
    let mut rows = csv.rows;
    let mut columns = csv.columns;

    // 2. 按计划顺序执行各算子（PhysicalPlan 的 operators 已按依赖顺序排列）
    for op in &plan.operators {
        match op {
            PhysicalOperator::Scan { .. } => {
                // 已处理
            }
            PhysicalOperator::VectorFilter { pred, .. } => {
                rows.retain(|row| matches!(engine.eval(pred, row), Ok(Value::Bool(true))));
            }
            PhysicalOperator::VectorExtend { bindings, .. } => {
                for row in rows.iter_mut() {
                    for (fid, _, expr) in bindings {
                        if let Ok(v) = engine.eval(expr, row) {
                            row.insert(*fid, v);
                        }
                    }
                }
                // 更新列信息：新字段追加
                for (fid, name, _) in bindings {
                    if !columns.iter().any(|(f, _)| f == fid) {
                        columns.push((*fid, name.clone()));
                    }
                }
            }
            PhysicalOperator::Project { projections, .. } => {
                let new_columns: Vec<(u32, String)> = projections
                    .iter()
                    .map(|(fid, name, _)| (*fid, name.clone()))
                    .collect();
                let new_rows: Vec<Row> = rows
                    .iter()
                    .map(|row| {
                        let mut new_row = Row::new();
                        for (fid, _, _) in projections {
                            if let Some(v) = row.get(fid) {
                                new_row.insert(*fid, v.clone());
                            }
                        }
                        new_row
                    })
                    .collect();
                rows = new_rows;
                columns = new_columns;
            }
            PhysicalOperator::HashDistinct { .. } => {
                let mut seen = std::collections::BTreeSet::new();
                rows.retain(|row| seen.insert(row.clone()));
            }
            PhysicalOperator::Sort { keys, .. } => {
                rows.sort_by(|a, b| {
                    for (expr, desc) in keys {
                        let va = eval_field_or(engine, expr, a).unwrap_or(Value::Null);
                        let vb = eval_field_or(engine, expr, b).unwrap_or(Value::Null);
                        let cmp = compare_values(&va, &vb);
                        let cmp = if *desc { cmp.reverse() } else { cmp };
                        if cmp != std::cmp::Ordering::Equal {
                            return cmp;
                        }
                    }
                    std::cmp::Ordering::Equal
                });
            }
            PhysicalOperator::Limit { n, .. } => {
                rows.truncate((*n).max(0) as usize);
            }
            PhysicalOperator::HashJoin { .. } => {
                return Err("HashJoin 尚未在 native 后端实现（M0 demo 不含 join）".into());
            }
            PhysicalOperator::HashAggregate {
                group_keys,
                bindings,
                ..
            } => {
                let aggregated = hash_aggregate(engine, &rows, group_keys, bindings)?;
                rows = aggregated.0;
                columns = aggregated.1;
            }
            PhysicalOperator::Collect { .. } => {
                // 终端：直接返回
            }
            PhysicalOperator::Write { .. } | PhysicalOperator::Print { .. } => {
                // 终端：不改变行集
            }
        }
    }

    Ok(NativeResult { rows, columns })
}

/// 解释器引擎的便捷入口（ch15 语义不变）。
pub fn execute_plan(plan: &PhysicalPlan, csv_text: &str) -> Result<NativeResult, String> {
    execute_plan_with(&InterpreterEngine, plan, csv_text)
}

/// MLIR JIT 引擎的入口（ch19）：谓词等真计算走机器码；
/// 纯字段引用由骨架短路（两种引擎同语义）。
#[cfg(feature = "mlir-jit")]
pub fn execute_plan_jit(plan: &PhysicalPlan, csv_text: &str) -> Result<NativeResult, String> {
    execute_plan_with(&JitEngine::new(), plan, csv_text)
}

/// 哈希聚合：按键分组，逐组计算绑定。
fn hash_aggregate<E: ExprEngine>(
    engine: &E,
    rows: &[Row],
    group_keys: &[(u32, String, pebble_hir::THirExpr)],
    bindings: &[(u32, String, pebble_hir::AggCallH)],
) -> Result<(Vec<Row>, Columns), String> {
    // 分组：键值元组 → 行列表
    let mut groups: BTreeMap<Vec<Value>, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        let key: Vec<Value> = group_keys
            .iter()
            .map(|(_, _, expr)| eval_field_or(engine, expr, row).unwrap_or(Value::Null))
            .collect();
        groups.entry(key).or_default().push(row);
    }

    // 全局聚合：空输入恰好一行
    if group_keys.is_empty() && rows.is_empty() {
        groups.insert(Vec::new(), Vec::new());
    }

    // 输出列：分组键在前，聚合绑定在后
    let mut out_columns: Vec<(u32, String)> = group_keys
        .iter()
        .map(|(fid, name, _)| (*fid, name.clone()))
        .collect();
    for (fid, name, _) in bindings {
        out_columns.push((*fid, name.clone()));
    }

    // 逐组计算
    let mut out_rows = Vec::new();
    for group_rows in groups.values() {
        let mut out_row = Row::new();
        // 分组键
        for (fid, _, expr) in group_keys {
            let v = group_rows
                .first()
                .map(|r| eval_field_or(engine, expr, r).unwrap_or(Value::Null))
                .unwrap_or(Value::Null);
            out_row.insert(*fid, v);
        }
        // 聚合绑定
        for (fid, _, call) in bindings {
            let v = eval_aggregate(engine, call, group_rows)?;
            out_row.insert(*fid, v);
        }
        out_rows.push(out_row);
    }

    Ok((out_rows, out_columns))
}

fn eval_aggregate<E: ExprEngine>(
    engine: &E,
    call: &pebble_hir::AggCallH,
    rows: &[&Row],
) -> Result<Value, String> {
    match call.func {
        AggFunc::Count => {
            if let Some(arg) = &call.arg {
                // count(x)：非空计数
                let count = rows
                    .iter()
                    .filter(|r| !matches!(engine.eval(arg, r), Ok(Value::Null)))
                    .count();
                Ok(Value::I64(count as i64))
            } else {
                // count()：行数
                Ok(Value::I64(rows.len() as i64))
            }
        }
        AggFunc::Sum => {
            let arg = call.arg.as_ref().ok_or("sum 需要参数")?;
            let mut total_i: i64 = 0;
            let mut total_f: f64 = 0.0;
            let mut is_float = false;
            let mut any_value = false;
            for r in rows {
                match engine.eval(arg, r) {
                    Ok(Value::I64(v)) => {
                        total_i = total_i.checked_add(v).ok_or("sum 溢出")?;
                        any_value = true;
                    }
                    Ok(Value::F64(v)) => {
                        total_f += v;
                        is_float = true;
                        any_value = true;
                    }
                    _ => {}
                }
            }
            if !any_value {
                return Ok(Value::Null); // 空集合 → null
            }
            if is_float {
                Ok(Value::F64(total_f))
            } else {
                Ok(Value::I64(total_i))
            }
        }
        AggFunc::Min | AggFunc::Max => {
            let arg = call.arg.as_ref().ok_or("min/max 需要参数")?;
            let mut best: Option<Value> = None;
            for r in rows {
                let v = engine.eval(arg, r)?;
                if matches!(v, Value::Null) {
                    continue;
                }
                best = Some(match best {
                    None => v,
                    Some(b) => {
                        let cmp = compare_values(&v, &b);
                        if (call.func == AggFunc::Min && cmp == std::cmp::Ordering::Less)
                            || (call.func == AggFunc::Max && cmp == std::cmp::Ordering::Greater)
                        {
                            v
                        } else {
                            b
                        }
                    }
                });
            }
            Ok(best.unwrap_or(Value::Null))
        }
        AggFunc::Avg => {
            let arg = call.arg.as_ref().ok_or("avg 需要参数")?;
            let mut total = 0.0;
            let mut count = 0;
            for r in rows {
                if let Ok(Value::I64(v)) = engine.eval(arg, r) {
                    total += v as f64;
                    count += 1;
                } else if let Ok(Value::F64(v)) = engine.eval(arg, r) {
                    total += v;
                    count += 1;
                }
            }
            if count == 0 {
                Ok(Value::Null)
            } else {
                Ok(Value::F64(total / count as f64))
            }
        }
    }
}

/// 值比较（null 最大：nulls last）。
fn compare_values(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater, // nulls last
        (_, Value::Null) => Ordering::Less,
        (Value::I64(x), Value::I64(y)) => x.cmp(y),
        (Value::F64(x), Value::F64(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}
