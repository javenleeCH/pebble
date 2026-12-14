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
