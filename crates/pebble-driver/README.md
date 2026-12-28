# pebble-driver

职责：编排 `parse → semantics → typed HIR → canonical HIR/hash`，并负责 `build/run/verify` 的 Schema lock、Execution Manifest、ExecutionReceipt 与 TOCTOU 校验闭环。被审工件是 canonical HIR；native / MLIR JIT / AOT 三条执行路径消费同一份 HIR。

路线：默认 native 解释器；MLIR JIT 与 LLVM AOT 为机器码路径（DuckDB 外部引擎对照已移除，保存在特性分支 `feature/duckdb-backend`）。

状态：已实现（M0：`build` / `run` / `verify` / `lock` 与证据链）。M0/M1 不自建 Physical Plan、Arrow 全栈或 storage；教程见 `docs/tutorial/ch07-证据链.md`。
