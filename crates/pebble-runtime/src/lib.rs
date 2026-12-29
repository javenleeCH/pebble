//! pebble-runtime：Rust 解释器（最直观的执行后端，也是学习版唯一后端）。
//!
//! - `eval`：树遍历表达式求值（THirExpr → Value）
//! - `exec`：算子骨架：Scan / Filter / Extend / Select / Distinct / Sort /
//!   Take / HashJoin / HashAggregate / Collect
//! - `csv_out`：CSV 输出渲染（null → 裸空、空串 → `""`、按需加引号）

pub mod csv_out;
pub mod eval;
pub mod exec;

pub use csv_out::render_csv;
pub use eval::{EvalError, Row, Value, eval_expr};
pub use exec::{
    Columns, ExprEngine, InterpreterEngine, NativeResult, execute_plan, execute_plan_sources,
    execute_plan_with, single_source,
};
