//! ch19：MLIR JIT 表达式引擎（ch20 从 exec.rs 拆出，随骨架迁入 pebble-runtime）。
//!
//! 骨架在 pebble_runtime::exec；解释器引擎随骨架走，JIT 引擎留在编译器侧
//! （它依赖 melior），AOT 引擎在运行时侧（pebble_runtime::aot::AotEngine）——
//! 三个引擎实现同一个 `ExprEngine` trait，同一个 `execute_plan_with` 骨架。

use pebble_hir::{PhysicalPlan, THirExpr};
use pebble_runtime::{ExprEngine, NativeResult, Row, Value, execute_plan_with, single_source};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// MLIR JIT 引擎（ch19）：表达式 → MLIR 文本 → LLVM 方言 → 机器码。
/// 惰性编译 + 按表达式地址缓存（编译一次，调用多次）。
///
/// 生命周期：缓存以表达式地址为键——引擎只在一次 `execute_plan_jit` 调用内存活，
/// 计划（及其表达式）必然比引擎活得久。单线程执行（骨架无并行），缓存用
/// `Rc`（`JitExpr` 内含 MLIR 原生指针，非 `Send`/`Sync`——`RefCell` 已经
/// 表明了单线程约定，`Arc` 反而是误导）。
pub struct JitEngine {
    cache: RefCell<HashMap<usize, Rc<crate::jit_expr::JitExpr>>>,
}

impl JitEngine {
    pub fn new() -> Self {
        Self {
            cache: RefCell::new(HashMap::new()),
        }
    }
}

impl Default for JitEngine {
    fn default() -> Self {
        Self::new()
    }
}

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
                let c = Rc::new(crate::jit_expr::JitExpr::compile(expr)?);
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

// ---------- ch28：聚合链走批函数 ----------

/// 识别「Scan → (filter →) HashAggregate → 终端」并整段交给聚合批函数。
///
/// 命中则返回批函数的结果；不命中（字符串分组键/参数、链后还有算子、
/// 形状不匹配）返回 `None`，调用方回退行式。
pub fn try_execute_agg(
    plan: &PhysicalPlan,
    sources: &HashMap<String, String>,
) -> Option<Result<NativeResult, String>> {
    use pebble_hir::PhysicalOperator;

    let root = plan.operators.get(plan.root as usize)?;
    let terminal_input = match root {
        PhysicalOperator::Collect { input, .. }
        | PhysicalOperator::Print { input, .. }
        | PhysicalOperator::Write { input, .. } => *input,
        _ => return None,
    };

    // 终端的输入必须是 HashAggregate（链后不能再有算子）
    let agg_op = plan.operators.get(terminal_input as usize)?;
    let PhysicalOperator::HashAggregate {
        input,
        group_keys,
        bindings,
        ..
    } = agg_op
    else {
        return None;
    };

    // 聚合的输入：可选的一层 filter，再往下必须是 Scan
    let mut filter = None;
    let mut cursor = *input;
    if let Some(PhysicalOperator::VectorFilter {
        input: i2, pred, ..
    }) = plan.operators.get(cursor as usize)
    {
        filter = Some(pred.clone());
        cursor = *i2;
    }
    let scan_op = plan.operators.get(cursor as usize)?;
    let PhysicalOperator::Scan {
        schema, locator, ..
    } = scan_op
    else {
        return None;
    };

    let in_fids: Vec<u32> = schema.fields.iter().map(|f| f.id).collect();
    let field_types: HashMap<u32, pebble_runtime::aot::BaseType> = schema
        .fields
        .iter()
        .map(|f| (f.id, crate::jit_expr::base_type(&f.ty)))
        .collect();

    let chain = crate::agg::AggChain {
        in_fids: in_fids.clone(),
        filter,
        group_keys: group_keys.iter().map(|(f, _, e)| (*f, e.clone())).collect(),
        aggs: bindings
            .iter()
            .map(|(fid, _, call)| (*fid, call.func, call.arg.clone()))
            .collect(),
    };

    // 字符串分组键 / 字符串聚合参数 → 回退行式
    let str_key = chain.group_keys.iter().any(|(f, e)| {
        matches!(field_types.get(f), Some(pebble_runtime::aot::BaseType::Str))
            || crate::jit_expr::is_str_typed(e)
    });
    let str_arg = chain.aggs.iter().any(|(_, _, a)| {
        a.as_ref()
            .map(crate::jit_expr::is_str_typed)
            .unwrap_or(false)
    });
    if str_key || str_arg {
        return None;
    }

    // 输入缓冲**只含数值/布尔列**：字符串列不进 packed 缓冲（编组会拒绝）。
    // 聚合链的表达式只引用数值列（上面已排除字符串键/参数），所以过滤后
    // 列下标映射自洽——生成器按 `in_fids.position(fid)` 找列。
    let in_fids: Vec<u32> = in_fids
        .into_iter()
        .filter(|f| !matches!(field_types.get(f), Some(pebble_runtime::aot::BaseType::Str)))
        .collect();
    let chain = crate::agg::AggChain {
        in_fids: in_fids.clone(),
        ..chain
    };

    // 读 CSV → 列缓冲。
    // **读**要用完整的 field_ids（保持与 CSV 列一一对应，否则类型错位），
    // **打包**才用过滤后的数值列。
    let all_fids: Vec<u32> = schema.fields.iter().map(|f| f.id).collect();
    let csv_text = sources.get(locator)?;
    let csv = pebble_runtime::exec::read_csv_public(csv_text, &all_fids, schema);
    let n_in = csv.rows.len();
    let in_buf = match pebble_runtime::batch::pack_rows(&csv.rows, &in_fids) {
        Ok(b) => b,
        Err(e) => return Some(Err(e)),
    };

    let f = match crate::agg::AggFn::compile(&chain) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };
    let nkeys = f.nkeys().max(1);
    let naggs = f.naggs();
    let mut cap = 4usize;
    while cap < n_in * 2 {
        cap *= 2;
    }
    let mut table = vec![crate::agg::EMPTY_SLOT; cap * nkeys];
    let mut acc = vec![0i128; cap * naggs * 2];
    let groups = match f.run(&in_buf, n_in, &mut table, &mut acc) {
        Ok(g) => g,
        Err(e) => return Some(Err(e)),
    };

    // 解码：分组键 + 聚合值
    let mut rows: Vec<Row> = Vec::with_capacity(groups);
    for slot in 0..cap {
        if table[slot * nkeys] == crate::agg::EMPTY_SLOT && !chain.group_keys.is_empty() {
            continue;
        }
        if rows.len() >= groups {
            break;
        }
        let mut row = Row::new();
        for (k, (fid, key_expr)) in chain.group_keys.iter().enumerate() {
            let packed = table[slot * nkeys + k];
            // 分组键的 fid 是聚合算子分配的新 id——类型取自**表达式**的静态类型
            // （不是 schema 的字段类型：那是源字段的）
            let ty = crate::jit_expr::base_type(crate::jit_expr::expr_ty(key_expr));
            match pebble_runtime::batch::unpack_cell(packed, ty) {
                Ok(v) => {
                    row.insert(*fid, v);
                }
                Err(e) => return Some(Err(e)),
            }
        }
        for (a, (fid, func, _)) in chain.aggs.iter().enumerate() {
            let v0 = acc[slot * naggs * 2 + a * 2];
            let v1 = acc[slot * naggs * 2 + a * 2 + 1];
            let ty = f.agg_types()[a];
            let v = match decode_agg(*func, v0, v1, ty) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            row.insert(*fid, v);
        }
        rows.push(row);
    }

    let mut columns: Vec<(u32, String)> =
        group_keys.iter().map(|(f, n, _)| (*f, n.clone())).collect();
    columns.extend(bindings.iter().map(|(f, n, _)| (*f, n.clone())));

    Some(Ok(NativeResult { rows, columns }))
}

/// 累加器 → 值（与解释器语义一致）。
fn decode_agg(
    func: pebble_hir::AggFunc,
    v0: i128,
    v1: i128,
    ty: pebble_runtime::aot::BaseType,
) -> Result<Value, String> {
    use pebble_hir::AggFunc;
    let seen = (v1 as i64) & 0xFF;
    Ok(match func {
        AggFunc::Count => Value::I64(v0 as i64),
        AggFunc::Sum | AggFunc::Min | AggFunc::Max => {
            if seen == 0 {
                Value::Null // 没见过的值 → null（空集合）
            } else if seen == 2 {
                return Err("sum 溢出（IR 侧标记）".into());
            } else {
                match ty {
                    pebble_runtime::aot::BaseType::F64 => Value::F64(f64::from_bits(v0 as u64)),
                    _ => Value::I64(v0 as i64),
                }
            }
        }
        AggFunc::Avg => {
            let count = v1 as i64;
            if count == 0 {
                Value::Null
            } else {
                Value::F64(f64::from_bits(v0 as u64) / count as f64)
            }
        }
    })
}

/// MLIR JIT 引擎的入口（ch19）：谓词等真计算走机器码；
/// 纯字段引用由骨架短路（所有引擎同语义）。
pub fn execute_plan_jit(plan: &PhysicalPlan, csv_text: &str) -> Result<NativeResult, String> {
    execute_plan_with(&JitEngine::new(), plan, &single_source(plan, csv_text)?)
}

/// 多源 + JIT（join 流水线用）。
pub fn execute_plan_jit_sources(
    plan: &PhysicalPlan,
    sources: &HashMap<String, String>,
) -> Result<NativeResult, String> {
    execute_plan_with(&JitEngine::new(), plan, sources)
}

// ---------- ch27：行级链走批函数 ----------

/// 识别「Scan → filter/extend/select 链 → (sort →)? (take →)? 终端」并交给批函数。
///
/// 命中则返回批函数的结果（链内行循环在机器码里）；不命中（链里有字符串、
/// 链后还有 distinct/join/agg、形状不匹配）则返回 `None`，调用方回退行式。
///
/// ch29：链后可以接 **sort 与 take**——排序键在 IR 里内联计算（作为输出缓冲的
/// 末尾列），**排序内核在宿主**（IR 回调 Rust 不可行，ch28 探针证伪）。
/// distinct / join / agg 仍回退行式。
pub fn try_execute_batch(
    plan: &PhysicalPlan,
    sources: &HashMap<String, String>,
) -> Option<Result<NativeResult, String>> {
    use pebble_hir::PhysicalOperator;

    // 1. 找根与它的输入链（终端前可以有一层 take 与一层 sort）
    let root = plan.operators.get(plan.root as usize)?;
    let mut terminal_input = match root {
        PhysicalOperator::Collect { input, .. }
        | PhysicalOperator::Print { input, .. }
        | PhysicalOperator::Write { input, .. } => *input,
        _ => return None,
    };
    let mut take_n: Option<i64> = None;
    if let Some(PhysicalOperator::Limit { input, n, .. }) =
        plan.operators.get(terminal_input as usize)
    {
        take_n = Some(*n);
        terminal_input = *input;
    }
    let mut sort_keys: Vec<(pebble_hir::THirExpr, bool)> = Vec::new();
    if let Some(PhysicalOperator::Sort { input, keys, .. }) =
        plan.operators.get(terminal_input as usize)
    {
        sort_keys = keys.clone();
        terminal_input = *input;
    }

    // 2. 向上收集行级链：Project / VectorExtend / VectorFilter
    let mut chain_ops: Vec<usize> = Vec::new();
    let mut cursor = terminal_input;
    loop {
        let op = plan.operators.get(cursor as usize)?;
        match op {
            PhysicalOperator::Project { input, .. }
            | PhysicalOperator::VectorExtend { input, .. }
            | PhysicalOperator::VectorFilter { input, .. } => {
                chain_ops.push(cursor as usize);
                cursor = *input;
            }
            PhysicalOperator::Scan { .. } => break,
            _ => return None, // 链后还有屏障算子（sort/distinct/join/agg）
        }
    }
    if chain_ops.is_empty() {
        return None; // 没有行级链，交给行式
    }
    chain_ops.reverse(); // 从 Scan 往上

    // 3. 构造 RowChain
    let scan_op = plan.operators.get(cursor as usize)?;
    let PhysicalOperator::Scan {
        schema, locator, ..
    } = scan_op
    else {
        return None;
    };
    let in_fids: Vec<u32> = schema.fields.iter().map(|f| f.id).collect();
    let mut filter = None;
    let mut extends = Vec::new();
    let mut projections = None;
    for idx in &chain_ops {
        match &plan.operators[*idx] {
            PhysicalOperator::VectorFilter { pred, .. } => filter = Some(pred.clone()),
            PhysicalOperator::VectorExtend { bindings, .. } => {
                for (fid, _, e) in bindings {
                    extends.push((*fid, e.clone()));
                }
            }
            PhysicalOperator::Project {
                projections: ps, ..
            } => {
                projections = Some(ps.iter().map(|(f, _, e)| (*f, e.clone())).collect());
            }
            _ => return None,
        }
    }
    let chain = crate::batch::RowChain {
        in_fids: in_fids.clone(),
        filter,
        extends,
        projections,
        sort_keys,
    };

    // 4. 字符串列不进批函数 → 回退行式
    let field_types: HashMap<u32, pebble_runtime::aot::BaseType> = schema
        .fields
        .iter()
        .map(|f| (f.id, crate::jit_expr::base_type(&f.ty)))
        .collect();
    if crate::batch::chain_has_string(&chain, &field_types) {
        return None;
    }

    // 5. 读 CSV → 行 → 列缓冲
    let csv_text = sources.get(locator)?;
    let csv = pebble_runtime::exec::read_csv_public(csv_text, &in_fids, schema);
    let n_in = csv.rows.len();
    let in_buf = match pebble_runtime::batch::pack_rows(&csv.rows, &in_fids) {
        Ok(b) => b,
        Err(e) => return Some(Err(e)),
    };

    // 6. 编译批函数并执行
    let f = match crate::batch::BatchFn::compile(&chain) {
        Ok(f) => f,
        Err(e) => return Some(Err(e)),
    };
    let mut out_buf = vec![0i128; n_in * f.ncols_out().max(1)];
    let n_out = match f.run(&in_buf, n_in, &mut out_buf) {
        Ok(n) => n,
        Err(e) => return Some(Err(e)),
    };

    // 7. 列缓冲 → 行。
    // 输出列的类型取自**表达式**的静态类型（ch28 的教训：extend/投影分配的
    // 新 fid 不在 schema 里，按 schema 取会 fallback 成 i64——f64/bool 会被
    // 解成位模式/0-1）。
    let out_fids = f.out_fids().to_vec();
    let out_types: Vec<pebble_runtime::aot::BaseType> = match &chain.projections {
        Some(ps) => ps
            .iter()
            .map(|(_, e)| crate::jit_expr::base_type(crate::jit_expr::expr_ty(e)))
            .collect(),
        None => {
            let mut v: Vec<pebble_runtime::aot::BaseType> = chain
                .in_fids
                .iter()
                .map(|fid| {
                    field_types
                        .get(fid)
                        .copied()
                        .unwrap_or(pebble_runtime::aot::BaseType::I64)
                })
                .collect();
            for (_, e) in &chain.extends {
                v.push(crate::jit_expr::base_type(crate::jit_expr::expr_ty(e)));
            }
            v
        }
    };
    let mut rows = match pebble_runtime::batch::unpack_rows(
        &out_buf,
        n_out,
        &out_fids,
        &out_types,
        f.ncols_out(),
    ) {
        Ok(r) => r,
        Err(e) => return Some(Err(e)),
    };

    // 8. ch29：排序键列在输出缓冲末尾——按它排序（内核在宿主）。
    // 语义与 exec.rs 的 Sort 一致：逐键比较、nulls last、desc 反转、**稳定**。
    let n_business = f.ncols_business();
    if f.n_sort_keys() > 0 {
        let mut keyed: Vec<(Vec<Value>, Row)> = Vec::with_capacity(n_out);
        for (r, row) in rows.into_iter().enumerate() {
            let mut keys = Vec::with_capacity(f.n_sort_keys());
            for k in 0..f.n_sort_keys() {
                let idx = r * f.ncols_out() + n_business + k;
                let packed = *out_buf.get(idx).unwrap_or(&0);
                match pebble_runtime::batch::unpack_cell(packed, f.sort_key_types()[k]) {
                    Ok(v) => keys.push(v),
                    Err(e) => return Some(Err(e)),
                }
            }
            keyed.push((keys, row));
        }
        let desc_flags: Vec<bool> = chain.sort_keys.iter().map(|(_, d)| *d).collect();
        keyed.sort_by(|a, b| {
            for (i, (ka, kb)) in a.0.iter().zip(b.0.iter()).enumerate() {
                // nulls last 是绝对值规则：desc 只反转非空值的比较方向。
                let cmp = match (ka, kb) {
                    (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
                    (Value::Null, _) => std::cmp::Ordering::Greater,
                    (_, Value::Null) => std::cmp::Ordering::Less,
                    _ => {
                        let c = sort_compare(ka, kb);
                        if desc_flags.get(i).copied().unwrap_or(false) {
                            c.reverse()
                        } else {
                            c
                        }
                    }
                };
                if cmp != std::cmp::Ordering::Equal {
                    return cmp;
                }
            }
            std::cmp::Ordering::Equal
        });
        rows = keyed.into_iter().map(|(_, r)| r).collect();
    }

    // 9. take：截断（与 exec.rs 的 Limit 一致：负数按 0）
    if let Some(n) = take_n {
        rows.truncate(n.max(0) as usize);
    }

    // 8. 列信息：输出列名取自链末算子的输出
    let columns: Vec<(u32, String)> = out_fids
        .iter()
        .map(|fid| {
            let name = schema
                .fields
                .iter()
                .find(|f| f.id == *fid)
                .map(|f| f.name.clone())
                .or_else(|| {
                    // extend / project 的新字段名
                    chain_ops
                        .iter()
                        .find_map(|idx| match &plan.operators[*idx] {
                            PhysicalOperator::VectorExtend { bindings, .. } => bindings
                                .iter()
                                .find(|(f, _, _)| f == fid)
                                .map(|(_, n, _)| n.clone()),
                            PhysicalOperator::Project {
                                projections: ps, ..
                            } => ps
                                .iter()
                                .find(|(f, _, _)| f == fid)
                                .map(|(_, n, _)| n.clone()),
                            _ => None,
                        })
                })
                .unwrap_or_else(|| format!("f{fid}"));
            (*fid, name)
        })
        .collect();

    Some(Ok(NativeResult { rows, columns }))
}

/// ch29：排序比较——与 `exec::compare_values` 同一语义（null 最大 = nulls last）。
fn sort_compare(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::I64(x), Value::I64(y)) => x.cmp(y),
        (Value::F64(x), Value::F64(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        // 跨类型（批函数里不应出现）：稳定排序、不 panic
        (x, y) => format!("{x:?}").cmp(&format!("{y:?}")),
    }
}
