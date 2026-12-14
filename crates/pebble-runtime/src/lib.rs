//! pebble-runtime：P0 语义的 Rust 执行运行时——AOT 二进制的「库」半边（ch20）。
//!
//! 与 clang 的 CRT 同构：`pipeline.exe = 查询专属机器码（.o）+ pebble-runtime`。
//! 骨架（算子控制流：扫描/过滤/分组/排序）、CSV 解码、值模型与编组都在这里；
//! 被编译成机器码的是行级表达式（谓词、extend 绑定、聚合参数）——这与
//! ch19 确立的 codegen 边界一致，ch22/23 起逐章把算子搬进 IR，本库随之收缩。
//!
//! 结构（全部从 pebble-mlir 迁来，单一事实源——防止出现第二条骨架）：
//! - [`eval`]：树遍历解释器（ch15，一切差分的基准）
//! - [`exec`]：算子骨架 `execute_plan_with`（ch15/19，引擎可插拔）
//! - [`aot`]：AOT 侧运行时——packed-ABI 编组、表达式位置遍历、
//!   canonical HIR → PhysicalPlan 加载、输出渲染、[`aot::AotEngine`]
//! - [`csv_out`]：write 终端的 CSV 渲染（ch24，与 DuckDB `COPY TO` 逐字节一致）
//!
//! 编译器侧（pebble-mlir）依赖本 crate 并 re-export：JIT/AOT 的编组代码
//! 只此一份（ch19 的教训：`i64 as u128` 符号扩展那类 bug 出在编组——
//! 编组有两份，差分就保不住 ABI 一致性）。

pub mod aot;
pub mod batch;
pub mod csv_out;
pub mod eval;
pub mod exec;

pub use aot::{AotEngine, AotFn, BaseType, ParamKind, call_expr_fn, load_plan, render_csv};
pub use csv_out::render_csv_duckdb;
pub use eval::{EvalError, Row, Value, eval_expr};
pub use exec::{
    Columns, ExprEngine, InterpreterEngine, NativeResult, execute_plan, execute_plan_sources,
    execute_plan_with, single_source,
};
