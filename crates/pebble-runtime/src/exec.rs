//! Native 管道执行器（ch15/19，ch20 迁入 pebble-runtime）：算子骨架 + 可插拔表达式引擎。
//!
//! ch15：`InterpreterEngine`——树遍历解释器逐行求值（正确性基准）。
//! ch19：`JitEngine`——表达式编译成 MLIR 机器码（在 pebble-mlir，`--features mlir-jit`）。
//! ch20：`AotEngine`——rustc 链接进独立 exe 的机器码（在 [`crate::aot`]）。
//! **同一个算子骨架**（本文件），三种表达式执行器；差分测试要求逐行一致。
//!
//! 支持的算子：
//! Scan(Csv) / VectorFilter / VectorExtend / Project / HashDistinct / Sort /
//! Limit / HashJoin / HashAggregate / Collect（Write/Print 物化不落盘）。
//!
//! ch20：骨架改为 **DAG 感知**（按算子 id 取输入）、**多源**（locator → CSV）、
//! **HashJoin**（等值键提取 + 全谓词复核；无等值键时诚实退化为嵌套循环）。
//! 只支持 inner join——与 DuckDB codegen 的 `INNER JOIN … ON` 对齐。

use crate::eval::{Row, Value, eval_expr};
use pebble_hir::{AggFunc, PhysicalOperator, PhysicalPlan, THirExpr};
use std::collections::{BTreeMap, HashMap};

// ---------- 表达式引擎（ch19）：骨架不变，引擎可插拔 ----------

/// 表达式执行引擎。算子骨架只依赖本 trait——解释器、JIT、AOT 是同一骨架的三个实现。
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

/// 纯字段引用 = 行取值——所有引擎共用同一短路（表达式层没有计算可编）。
fn eval_field_or<E: ExprEngine>(engine: &E, expr: &THirExpr, row: &Row) -> Result<Value, String> {
    match expr {
        THirExpr::Field { field, .. } => Ok(row.get(field).cloned().unwrap_or(Value::Null)),
        _ => engine.eval(expr, row),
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
///
/// **每个字段带「是否被引号包过」标记**（ch20）：DuckDB 的 CSV 默认把**未加引号的
/// 空单元**读成 NULL、把 `""` 读成空串。native 此前不区分两者，可空字符串列的
/// null 语义与 DuckDB 分叉——join 的 null 键用例当场抓到（null 键竟匹配了 null 键）。
fn parse_csv(text: &str) -> Vec<Vec<(String, bool)>> {
    let mut records = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut fields = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut was_quoted = false;
        for ch in line.chars() {
            match ch {
                '"' => {
                    in_quotes = !in_quotes;
                    was_quoted = true;
                }
                ',' if !in_quotes => {
                    fields.push((current.clone(), was_quoted));
                    current.clear();
                    was_quoted = false;
                }
                _ => current.push(ch),
            }
        }
        fields.push((current, was_quoted));
        records.push(fields);
    }
    records
}

/// 从 CSV 文本构建行数据：第一行是表头（列名），后续行按位置映射到 FieldId。
///
/// null 规则（与 DuckDB CSV 默认对齐）：**未加引号的空单元 = NULL**；
/// 加引号的空串 `""` = 空字符串（不是 null）。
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
                let (cell, quoted) = &record[i];
                // 引号内的内容按字面（不 trim）；引号外 trim 后为空即 NULL
                let raw = if *quoted { cell.as_str() } else { cell.trim() };
                let value = if raw.is_empty() && !quoted {
                    Value::Null
                } else {
                    match schema.fields[i].ty.base() {
                        pebble_hir::Type::I64 => {
                            raw.parse::<i64>().map(Value::I64).unwrap_or(Value::Null)
                        }
                        pebble_hir::Type::F64 => raw
                            .parse::<f64>()
                            .map(|f| {
                                if f.is_finite() {
                                    // ch23：读入值也做零值规范化（-0.0 → +0.0）——
                                    // P0 语义要求 f64 零值规范化，DuckDB 侧的 DISTINCT
                                    // 把 -0.0 与 0.0 视为同一行并输出 0.0；native 若
                                    // 保留 -0.0，去重结果与输出都会分叉（distinct 硬化抓到）。
                                    Value::F64(if f == 0.0 { 0.0 } else { f })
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
                    }
                };
                row.insert(*fid, value);
            }
        }
        rows.push(row);
    }
    CsvData { rows, columns }
}

/// 执行 PhysicalPlan（ch20：DAG 感知 + 多源 + HashJoin）。
///
/// `sources` 以 **Scan locator** 为键（Table 的路径 / MemoryTable 的名字）。
/// 算子按 `plan.operators` 的拓扑序（子先于父）各算一次，结果按算子 id 索引——
/// join 靠 `left`/`right` 两个 id 取输入，这是 ch19 之前做不到的（id 全是 0）。
pub fn execute_plan_with<E: ExprEngine>(
    engine: &E,
    plan: &PhysicalPlan,
    sources: &HashMap<String, String>,
) -> Result<NativeResult, String> {
    // results[id] = (rows, columns)；拓扑序保证取输入时它已算好
    let mut results: Vec<Option<(Vec<Row>, Columns)>> = vec![None; plan.operators.len()];

    for op in &plan.operators {
        let out = match op {
            PhysicalOperator::Scan {
                schema, locator, ..
            } => {
                let csv_text = sources
                    .get(locator)
                    .ok_or_else(|| format!("缺少数据源 `{locator}` 的 CSV 文本"))?;
                let field_ids: Vec<u32> = schema.fields.iter().map(|f| f.id).collect();
                let csv = read_csv(csv_text, &field_ids, schema);
                (csv.rows, csv.columns)
            }
            PhysicalOperator::VectorFilter { input, pred, .. } => {
                let (mut rows, columns) = take_result(&mut results, *input)?;
                rows.retain(|row| matches!(engine.eval(pred, row), Ok(Value::Bool(true))));
                (rows, columns)
            }
            PhysicalOperator::VectorExtend {
                input, bindings, ..
            } => {
                let (mut rows, mut columns) = take_result(&mut results, *input)?;
                for row in rows.iter_mut() {
                    for (fid, _, expr) in bindings {
                        // 纯字段引用短路（含字符串字段复制——机器码 ABI 不回传字符串，
                        // 短路让所有引擎语义一致）；计算表达式进引擎，错误**传播**
                        // （ch20 修复：原来 `if let Ok` 会静默丢绑定——字符串绑定
                        // 在 JIT 下整列消失，比报错危险得多）。
                        let v = eval_field_or(engine, expr, row)?;
                        row.insert(*fid, v);
                    }
                }
                // 新字段追加到列信息
                for (fid, name, _) in bindings {
                    if !columns.iter().any(|(f, _)| f == fid) {
                        columns.push((*fid, name.clone()));
                    }
                }
                (rows, columns)
            }
            PhysicalOperator::Project {
                input, projections, ..
            } => {
                let (rows, _) = take_result(&mut results, *input)?;
                let new_columns: Columns = projections
                    .iter()
                    .map(|(fid, name, _)| (*fid, name.clone()))
                    .collect();
                // ch20 修复：投影必须**求值表达式**并写入 `output` 字段 id——
                // 语义层对「无 as」保留字段身份（output == 源字段 id，拷贝即可），
                // 但「有 as」会分配**新** id，此前只按 fid 拷贝导致带别名的投影静默变 NULL。
                // 纯字段引用走 `eval_field_or` 短路（行取值，两引擎同语义）。
                let new_rows: Vec<Row> = rows
                    .iter()
                    .map(|row| {
                        let mut new_row = Row::new();
                        for (fid, _, expr) in projections {
                            if let Ok(v) = eval_field_or(engine, expr, row) {
                                new_row.insert(*fid, v);
                            }
                        }
                        new_row
                    })
                    .collect();
                (new_rows, new_columns)
            }
            PhysicalOperator::HashDistinct { input, .. } => {
                let (mut rows, columns) = take_result(&mut results, *input)?;
                let mut seen = std::collections::BTreeSet::new();
                rows.retain(|row| seen.insert(row.clone()));
                (rows, columns)
            }
            PhysicalOperator::Sort { input, keys, .. } => {
                let (mut rows, columns) = take_result(&mut results, *input)?;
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
                (rows, columns)
            }
            PhysicalOperator::Limit { input, n, .. } => {
                let (mut rows, columns) = take_result(&mut results, *input)?;
                rows.truncate((*n).max(0) as usize);
                (rows, columns)
            }
            PhysicalOperator::HashJoin {
                left, right, on, ..
            } => {
                let (l_rows, l_cols) = take_result(&mut results, *left)?;
                let (r_rows, r_cols) = take_result(&mut results, *right)?;
                hash_join(engine, &l_rows, &l_cols, &r_rows, &r_cols, on)?
            }
            PhysicalOperator::HashAggregate {
                input,
                group_keys,
                bindings,
                ..
            } => {
                let (rows, _) = take_result(&mut results, *input)?;
                hash_aggregate(engine, &rows, group_keys, bindings)?
            }
            PhysicalOperator::Collect { input, .. } => take_result(&mut results, *input)?,
            // Write / Print 是受控终端效应：native 后端只物化，不落盘不打印
            PhysicalOperator::Write { input, .. } | PhysicalOperator::Print { input, .. } => {
                take_result(&mut results, *input)?
            }
        };
        let id = match op {
            PhysicalOperator::Scan { id, .. }
            | PhysicalOperator::VectorFilter { id, .. }
            | PhysicalOperator::VectorExtend { id, .. }
            | PhysicalOperator::Project { id, .. }
            | PhysicalOperator::HashDistinct { id, .. }
            | PhysicalOperator::Sort { id, .. }
            | PhysicalOperator::Limit { id, .. }
            | PhysicalOperator::HashJoin { id, .. }
            | PhysicalOperator::HashAggregate { id, .. }
            | PhysicalOperator::Collect { id, .. }
            | PhysicalOperator::Write { id, .. }
            | PhysicalOperator::Print { id, .. } => *id,
        };
        results[id as usize] = Some(out);
    }

    let (rows, columns) = take_result(&mut results, plan.root)?;
    Ok(NativeResult { rows, columns })
}

/// 取走某个算子的结果（每个算子的结果只被消费一次）。
fn take_result(
    results: &mut [Option<(Vec<Row>, Columns)>],
    id: u32,
) -> Result<(Vec<Row>, Columns), String> {
    results
        .get_mut(id as usize)
        .and_then(Option::take)
        .ok_or_else(|| format!("内部错误：算子 {id} 的结果不存在或被重复消费"))
}

/// 单源便捷入口（ch15/ch19 语义不变）：把唯一 Scan 的 locator 映射到给定 CSV。
pub fn execute_plan(plan: &PhysicalPlan, csv_text: &str) -> Result<NativeResult, String> {
    execute_plan_with(&InterpreterEngine, plan, &single_source(plan, csv_text)?)
}

/// 多源入口（join 流水线用）。
pub fn execute_plan_sources(
    plan: &PhysicalPlan,
    sources: &HashMap<String, String>,
) -> Result<NativeResult, String> {
    execute_plan_with(&InterpreterEngine, plan, sources)
}

/// 单源便捷入口的诚实边界：计划里必须**恰好**一个 Scan，否则报错（不静默取第一个）。
/// 公开给编译器侧（pebble-mlir 的 JIT 入口）复用——编组只此一份。
pub fn single_source(
    plan: &PhysicalPlan,
    csv_text: &str,
) -> Result<HashMap<String, String>, String> {
    let locators: Vec<&String> = plan
        .operators
        .iter()
        .filter_map(|op| match op {
            PhysicalOperator::Scan { locator, .. } => Some(locator),
            _ => None,
        })
        .collect();
    match locators.as_slice() {
        [one] => {
            let mut m = HashMap::new();
            m.insert((*one).clone(), csv_text.to_string());
            Ok(m)
        }
        [] => Err("PhysicalPlan 无 Scan 算子".into()),
        many => Err(format!(
            "这是单源便捷入口，但计划有 {} 个数据源（{:?}）——请用 execute_plan_sources",
            many.len(),
            many
        )),
    }
}

// ---------- HashJoin（ch20）----------

/// 哈希连接：build 右表 → probe 左表。
///
/// 语义（与 DuckDB codegen 的 `INNER JOIN … ON` 对齐）：`on` 求值为 `true` 的行对保留；
/// `false` 与 `null` 都丢弃（HIR 注释：「on=true 才保留行对」）。
///
/// 实现分两级：
/// 1. **等值键提取**：取 `on` 的顶层 AND 合取项里形如 `Field(l) == Field(r)`
///    （一侧属左、一侧属右）的项作为哈希键——build 右表建索引，probe 左表查候选；
/// 2. **全谓词复核**：候选行对合并后**重新求值整个 `on`**。多出来的非等值合取项、
///    以及提取不到等值键时（退化为嵌套循环）都靠这一步保底——正确性不依赖提取。
///
/// null 键永不匹配（`NULL = NULL` 为 null 不是 true）：任一键分量为 null → 该行无候选。
fn hash_join<E: ExprEngine>(
    engine: &E,
    left_rows: &[Row],
    left_cols: &Columns,
    right_rows: &[Row],
    right_cols: &Columns,
    on: &pebble_hir::THirExpr,
) -> Result<(Vec<Row>, Columns), String> {
    let left_ids: std::collections::BTreeSet<u32> = left_cols.iter().map(|(f, _)| *f).collect();
    let right_ids: std::collections::BTreeSet<u32> = right_cols.iter().map(|(f, _)| *f).collect();

    // 等值键：Vec<(左字段, 右字段)>
    let keys = equi_keys(on, &left_ids, &right_ids);

    let mut out_rows: Vec<Row> = Vec::new();
    let mut merged = Row::new();

    if keys.is_empty() {
        // 无等值键 → 嵌套循环（诚实退化：O(n·m)，全谓词复核）
        for l in left_rows {
            for r in right_rows {
                if join_pair_keeps(engine, l, r, on, &mut merged) {
                    out_rows.push(merged.clone());
                }
            }
        }
    } else {
        // build：右表按右键元组分桶；任一分量为 null 的行不入桶
        let mut index: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
        for (i, r) in right_rows.iter().enumerate() {
            let mut key = Vec::with_capacity(keys.len());
            let mut any_null = false;
            for (_, rf) in &keys {
                match r.get(rf) {
                    Some(Value::Null) | None => {
                        any_null = true;
                        break;
                    }
                    Some(v) => key.push(v.clone()),
                }
            }
            if !any_null {
                index.entry(key).or_default().push(i);
            }
        }
        // probe：左表按键查候选，全谓词复核
        for l in left_rows {
            let mut key = Vec::with_capacity(keys.len());
            let mut any_null = false;
            for (lf, _) in &keys {
                match l.get(lf) {
                    Some(Value::Null) | None => {
                        any_null = true;
                        break;
                    }
                    Some(v) => key.push(v.clone()),
                }
            }
            if any_null {
                continue;
            }
            if let Some(candidates) = index.get(&key) {
                for &ri in candidates {
                    if join_pair_keeps(engine, l, &right_rows[ri], on, &mut merged) {
                        out_rows.push(merged.clone());
                    }
                }
            }
        }
    }

    // 输出列：左列在前、右列在后（FieldId 全局唯一，合并无冲突）
    let mut out_cols = left_cols.clone();
    out_cols.extend(right_cols.iter().cloned());
    Ok((out_rows, out_cols))
}

/// 合并行对并求值 `on`；只有 `Bool(true)` 保留。`merged` 是复用缓冲。
fn join_pair_keeps<E: ExprEngine>(
    engine: &E,
    l: &Row,
    r: &Row,
    on: &pebble_hir::THirExpr,
    merged: &mut Row,
) -> bool {
    merged.clear();
    for (k, v) in l.iter() {
        merged.insert(*k, v.clone());
    }
    for (k, v) in r.iter() {
        merged.insert(*k, v.clone());
    }
    matches!(engine.eval(on, merged), Ok(Value::Bool(true)))
}

/// 从 `on` 的顶层 AND 合取项里提取等值键：`Field(l) == Field(r)`，
/// 一个字段属左、另一个属右。提取不到返回空（调用方退化为嵌套循环）。
fn equi_keys(
    expr: &pebble_hir::THirExpr,
    left_ids: &std::collections::BTreeSet<u32>,
    right_ids: &std::collections::BTreeSet<u32>,
) -> Vec<(u32, u32)> {
    use pebble_hir::{BinOp, THirExpr};
    let mut out = Vec::new();
    let mut conjuncts = vec![expr];
    while let Some(e) = conjuncts.pop() {
        match e {
            THirExpr::Binary {
                op: BinOp::And,
                left,
                right,
                ..
            } => {
                conjuncts.push(left);
                conjuncts.push(right);
            }
            THirExpr::Binary {
                op: BinOp::Eq,
                left,
                right,
                ..
            } => {
                if let (THirExpr::Field { field: a, .. }, THirExpr::Field { field: b, .. }) =
                    (left.as_ref(), right.as_ref())
                {
                    if left_ids.contains(a) && right_ids.contains(b) {
                        out.push((*a, *b));
                    } else if left_ids.contains(b) && right_ids.contains(a) {
                        out.push((*b, *a));
                    }
                }
            }
            _ => {}
        }
    }
    out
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
                // count(x)：非空计数。求值错误传播（ch20 修复：原来 filter 里
                // `!matches!(engine.eval(..), Ok(Null))` 会把 Err 误当「非空」
                // 计入——引擎失败的行不该被算进 count）。
                let mut count = 0usize;
                for r in rows {
                    if !matches!(engine.eval(arg, r)?, Value::Null) {
                        count += 1;
                    }
                }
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
