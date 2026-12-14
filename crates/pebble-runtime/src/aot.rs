//! AOT 侧运行时（ch20）：pipeline.exe 里的「引擎」半边。
//!
//! exe = `query.o`（pebble-mlir 发射的机器码）+ 本 crate（骨架与编组）+ 生成的
//! shim（extern 声明 + 每表达式的元数据表 + `include_bytes!` 嵌入的 canonical.hir）。
//! 计划本体是**数据**（canonical HIR 字节），表达式是**代码**（机器码）——
//! ch19 确立的 codegen 边界（表达式编译、算子控制流在宿主）的 AOT 化。
//!
//! ## packed ABI（与 JIT 同一份约定）
//!
//! MLIR 的 `_mlir_<name>` 符号接收**一个指针数组**：参数指针在前、结果槽在后。
//! 这是 `ExecutionEngine::invoke_packed` 在用的约定（ch18/19 已证明）。
//! 教训（ch20 探针实测）：MLIR 的 C 接口包装（`_mlir_ciface_*` / 裸名符号）对
//! i128 返回走 RAX:RDX（SysV 风格），而 rustc 的 windows-msvc 期望 sret 隐藏
//! 指针（Win64 风格）——两侧 LLVM 降级不一致。packed ABI 只传指针，天然规避。
//!
//! ## 编组只有一份
//!
//! [`marshal`] / [`unmarshal`] / [`pack_value`] 同时服务 JIT（pebble-mlir 的
//! `JitExpr::eval_row` 经 invoke_packed 调用）与 AOT（[`call_expr_fn`] 直接调
//! 函数指针）——ch19 的 `i64 as u128` 符号扩展 bug 出在编组；编组若有两份，
//! 差分就保不住 ABI 一致性。
//!
//! ## 表达式位置遍历
//!
//! AOT 是**编译期静态**的：必须提前知道骨架会调用哪些表达式。[`expr_sites`]
//! 按 `execute_plan_with` 的实际调用模式遍历计划，输出确定顺序的表达式列表；
//! 编译器侧据此编号生成 `pebble_expr_<i>`，运行时侧据此把同一顺序的函数指针
//! 路由到骨架递来的表达式（两侧的计划都来自同一 canonical 字节，遍历确定性
//! 保证索引一致）。

pub use crate::eval::{Row, Value};
use crate::exec::{ExprEngine, NativeResult, execute_plan_with};
use pebble_hir::{PhysicalOperator, PhysicalPlan, THirExpr};
use std::collections::HashMap;

// ---------- ABI 元数据（jit_expr 生成、shim 携带、本模块消费） ----------

/// 一个已编译表达式的参数编组方式（按函数签名顺序）。
///
/// 生成 shim 时作为静态表发出；`marshal` 按它把 Row 编组进 packed 槽。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamKind {
    /// 可空/非空 i64 或 bool 字段 → packed i128 参数
    FieldPacked(u32),
    /// 字符串字段 → (ptr, len) 两个参数
    FieldStrPtr(u32),
    FieldStrLen(u32),
    /// 字符串字面量 #i → (ptr, len) 由调用方传入（字面量本体挂在元数据上保活）
    LitStrPtr(usize),
    LitStrLen(usize),
}

/// 表达式静态结果类型（决定 packed 结果的解包方式）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseType {
    I64,
    F64,
    Bool,
    Str,
}

// ---------- 宿主编组（单一事实源：JIT 与 AOT 共用） ----------

/// packed i128 → (值, null 标志) 的值侧。
fn pack_value(v: Option<&Value>) -> Result<i128, String> {
    match v {
        // 先 as u64 再升宽：直接 i64 as u128 会**符号扩展**，负数高位全 1
        // 被误编成 null——row-by-row 差分抓的第二个真 bug（ch19）
        Some(Value::I64(x)) => Ok((*x as u64 as u128) as i128),
        Some(Value::Bool(b)) => Ok(i128::from(*b as u8)),
        // ch26：f64 走同一 packed ABI——低 64 位存**位模式**（bitcast），
        // IR 侧用 `arith.bitcast i64 ↔ f64` 往返。高位仍只属于 null 标志。
        Some(Value::F64(f)) => Ok(f.to_bits() as i128),
        Some(Value::Null) | None => Ok(1i128 << 64),
        other => Err(format!("编组：字段值类型不符 {other:?}")),
    }
}

fn str_ptr_of(v: Option<&Value>) -> Result<i64, String> {
    match v {
        Some(Value::Str(s)) => Ok(s.as_ptr() as i64),
        Some(Value::Null) | None => Ok(0),
        other => Err(format!("编组：字符串字段值不符 {other:?}")),
    }
}

fn str_len_of(v: Option<&Value>) -> Result<i64, String> {
    match v {
        Some(Value::Str(s)) => Ok(s.len() as i64),
        // null 字符串：len = -1（机器码侧以此为 null 标志）
        Some(Value::Null) | None => Ok(-1),
        other => Err(format!("编组：字符串字段值不符 {other:?}")),
    }
}

/// 编组缓冲：参数槽 + 结果槽的所有者。
/// 编组值必须存活到调用结束——先收集再调用（ch19 的教训写进了类型设计）。
///
/// `packed`/`i64s` 在 Rust 侧只写不读——机器码经槽里的指针读写它们
/// （编译器看不见，所有权才是它们存在的理由）。
#[allow(dead_code)]
pub struct SlotBuffers {
    packed: Vec<i128>,
    i64s: Vec<i64>,
    slots: Vec<*mut ()>,
    result: i128,
}

/// 把一行按参数表编组成 packed 槽（不含结果槽——由 [`SlotBuffers::call`] 追加）。
pub fn marshal(params: &[ParamKind], literals: &[&str], row: &Row) -> Result<SlotBuffers, String> {
    let mut packed: Vec<i128> = Vec::new();
    let mut i64s: Vec<i64> = Vec::new();
    let mut slots: Vec<*mut ()> = Vec::with_capacity(params.len() + 1);

    for kind in params {
        match kind {
            ParamKind::FieldPacked(fid) => {
                packed.push(pack_value(row.get(fid))?);
                let idx = packed.len() - 1;
                slots.push(&mut packed[idx] as *mut i128 as *mut ());
            }
            ParamKind::FieldStrPtr(fid) => {
                i64s.push(str_ptr_of(row.get(fid))?);
                let idx = i64s.len() - 1;
                slots.push(&mut i64s[idx] as *mut i64 as *mut ());
            }
            ParamKind::FieldStrLen(fid) => {
                i64s.push(str_len_of(row.get(fid))?);
                let idx = i64s.len() - 1;
                slots.push(&mut i64s[idx] as *mut i64 as *mut ());
            }
            ParamKind::LitStrPtr(i) => {
                let s = literals
                    .get(*i)
                    .ok_or_else(|| format!("字面量 #{i} 不存在"))?;
                i64s.push(s.as_ptr() as i64);
                let idx = i64s.len() - 1;
                slots.push(&mut i64s[idx] as *mut i64 as *mut ());
            }
            ParamKind::LitStrLen(i) => {
                let s = literals
                    .get(*i)
                    .ok_or_else(|| format!("字面量 #{i} 不存在"))?;
                i64s.push(s.len() as i64);
                let idx = i64s.len() - 1;
                slots.push(&mut i64s[idx] as *mut i64 as *mut ());
            }
        }
    }

    Ok(SlotBuffers {
        packed,
        i64s,
        slots,
        result: 0,
    })
}

impl SlotBuffers {
    /// 供 JIT 侧使用：invoke_packed 需要完整的 `&mut [*mut ()]`（含结果槽）。
    pub fn slots_with_result(&mut self) -> &mut [*mut ()] {
        self.slots.push(&mut self.result as *mut i128 as *mut ());
        &mut self.slots
    }

    /// AOT 侧直接调用：传函数指针（`_mlir_<name>` 的 packed 约定）。
    ///
    /// # Safety
    ///
    /// `f` 必须是按本缓冲参数表编译的 `_mlir_<name>` 符号地址。
    pub unsafe fn call(&mut self, f: unsafe extern "C" fn(*mut *mut ())) {
        self.slots.push(&mut self.result as *mut i128 as *mut ());
        unsafe { f(self.slots.as_mut_ptr()) };
    }

    /// 取出 packed 结果（调用完成后）。
    pub fn take_result(&self) -> i128 {
        self.result
    }
}

/// 解包 packed i128 结果：flag → Null；否则按静态类型出值。
pub fn unmarshal(packed: i128, result: BaseType) -> Result<Value, String> {
    if (packed >> 64) != 0 {
        return Ok(Value::Null);
    }
    let low = packed as i64;
    Ok(match result {
        BaseType::Bool => Value::Bool(low & 1 == 1),
        BaseType::I64 => Value::I64(low),
        // ch26：f64 的位模式在低 64 位（与编组对称）
        BaseType::F64 => Value::F64(f64::from_bits(low as u64)),
        BaseType::Str => return Err("内部错误：字符串结果应由骨架短路处理，不应来自机器码".into()),
    })
}

/// AOT 侧的一次调用：编组 → 直接调函数指针 → 解包。
///
/// # Safety
///
/// `f` 必须是按 `params`/`literals`/`result` 元数据编译的 `_mlir_<name>` 符号。
pub unsafe fn call_expr_fn(
    f: unsafe extern "C" fn(*mut *mut ()),
    params: &[ParamKind],
    literals: &[&str],
    result: BaseType,
    row: &Row,
) -> Result<Value, String> {
    let mut buf = marshal(params, literals, row)?;
    unsafe { buf.call(f) };
    unmarshal(buf.take_result(), result)
}

// ---------- 表达式位置遍历（编译侧与运行侧共用的确定性序） ----------

/// 计划中会被 `execute_plan_with` 送进引擎的表达式，按算子顺序列出。
///
/// 编译器侧：第 i 项编译成 `pebble_expr_<i>`（shim 的 extern 声明与元数据表同序）。
/// 运行时侧：[`AotEngine::new`] 对自己的计划实例跑同一遍历，把第 i 个函数指针
/// 绑到第 i 个表达式的地址上。
///
/// 与骨架的调用点严格对应：Filter 谓词与聚合参数**直接**进引擎（纯字段也收——
/// i128 恒等函数合法且无害）；Extend 绑定、Sort/Group 键经 `eval_field_or`
/// （纯字段短路，**不收**——字符串字段键生成不了合法 IR：字符串结果走
/// (ptr,len) 对，不进 packed i128。骨架短路正是为此存在的）。
pub fn expr_sites(plan: &PhysicalPlan) -> Vec<&THirExpr> {
    let mut sites = Vec::new();
    for op in &plan.operators {
        match op {
            PhysicalOperator::VectorFilter { pred, .. } => sites.push(pred),
            PhysicalOperator::VectorExtend { bindings, .. } => {
                for (_, _, expr) in bindings {
                    if !matches!(expr, THirExpr::Field { .. }) {
                        sites.push(expr);
                    }
                }
            }
            PhysicalOperator::Sort { keys, .. } => {
                for (expr, _) in keys {
                    if !matches!(expr, THirExpr::Field { .. }) {
                        sites.push(expr);
                    }
                }
            }
            PhysicalOperator::HashAggregate {
                group_keys,
                bindings,
                ..
            } => {
                for (_, _, expr) in group_keys {
                    if !matches!(expr, THirExpr::Field { .. }) {
                        sites.push(expr);
                    }
                }
                for (_, _, call) in bindings {
                    if let Some(arg) = &call.arg {
                        sites.push(arg);
                    }
                }
            }
            PhysicalOperator::Project { projections, .. } => {
                // Project 只搬运已物化的列值（fid），不计算表达式——
                // 但防御性收集投影表达式里的非字段项（若未来骨架改为求值）。
                for (_, _, expr) in projections {
                    if !matches!(expr, THirExpr::Field { .. }) {
                        sites.push(expr);
                    }
                }
            }
            _ => {}
        }
    }
    sites
}

// ---------- AOT 引擎（exe 内的 ExprEngine 实现） ----------

/// 生成的 shim 里每个表达式的包装函数签名。
pub type AotFn = fn(&Row) -> Result<Value, String>;

/// AOT 表达式引擎：函数指针按 [`expr_sites`] 顺序与计划里的表达式配对。
///
/// 生命周期：以表达式**地址**路由——引擎在一次执行内存活，计划必然活得比它久
/// （与 ch19 JitEngine 的缓存同一论证）。
pub struct AotEngine {
    fns: HashMap<usize, AotFn>,
}

impl AotEngine {
    /// 用计划 + 按序的包装函数构建引擎。数量不符是编译期/生成期的契约破坏——
    /// 诚实报错，不静默丢表达式。
    pub fn new(plan: &PhysicalPlan, fns: Vec<AotFn>) -> Result<Self, String> {
        let sites = expr_sites(plan);
        if sites.len() != fns.len() {
            return Err(format!(
                "AOT 引擎构建：计划有 {} 个表达式位置，但 shim 提供 {} 个函数——生成器与计划不一致",
                sites.len(),
                fns.len()
            ));
        }
        let mut map = HashMap::with_capacity(fns.len());
        for (expr, f) in sites.into_iter().zip(fns) {
            map.insert(expr as *const THirExpr as usize, f);
        }
        Ok(Self { fns: map })
    }
}

impl ExprEngine for AotEngine {
    fn eval(&self, expr: &THirExpr, row: &Row) -> Result<Value, String> {
        let f = self
            .fns
            .get(&(expr as *const THirExpr as usize))
            .copied()
            .ok_or_else(|| format!("AOT 引擎未覆盖该表达式（编译期遍历遗漏？）：{:?}", expr))?;
        f(row)
    }
    fn name(&self) -> &'static str {
        "mlir-aot"
    }
}

// ---------- 计划加载与输出渲染（exe 的 main 走这两条路） ----------

/// canonical HIR 字节 → PhysicalPlan（exe 启动时执行；计划是数据不是代码）。
pub fn load_plan(canonical_hir: &[u8]) -> Result<PhysicalPlan, String> {
    let hir = pebble_hir::canonical::canonical_hir(canonical_hir)
        .map_err(|e| format!("canonical.hir 解析失败: {e}"))?;
    Ok(pebble_hir::lower_to_physical(&hir))
}

/// 执行入口（exe 的 main 调用）：解释器/JIT/AOT 同一个骨架。
///
/// 单源入口：计划里必须恰好一个 Scan（多源 join 流水线在 AOT 侧尚未支持——
/// 诚实边界，见 ch21）。骨架本身已是 DAG + 多源（`execute_plan_with`），
/// 这里只是把单个 CSV 文本按 locator 编组。
pub fn run_plan(
    engine: &AotEngine,
    plan: &PhysicalPlan,
    csv_text: &str,
) -> Result<NativeResult, String> {
    execute_plan_with(engine, plan, &crate::exec::single_source(plan, csv_text)?)
}

/// 结果渲染为 CSV 文本（含表头；null 渲染为 `null`）。
///
/// 差分测试用同一函数渲染三方结果——渲染本身不是被差分对象，格式自洽即可。
pub fn render_csv(result: &NativeResult) -> String {
    let mut out = String::new();
    let header: Vec<&str> = result
        .columns
        .iter()
        .map(|(_, name)| name.as_str())
        .collect();
    out.push_str(&header.join(","));
    out.push('\n');
    for row in &result.rows {
        let cells: Vec<String> = result
            .columns
            .iter()
            .map(|(fid, _)| match row.get(fid) {
                Some(Value::I64(v)) => v.to_string(),
                Some(Value::F64(v)) => v.to_string(),
                Some(Value::Bool(b)) => b.to_string(),
                Some(Value::Str(s)) => s.clone(),
                Some(Value::Null) | None => "null".to_string(),
            })
            .collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}
