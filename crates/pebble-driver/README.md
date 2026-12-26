# pebble-driver

职责：编排 `parse → semantics → typed HIR → canonical HIR/hash → BackendArtifact`，并负责 `build/run/verify` 的 Schema lock、Execution Manifest、ExecutionReceipt 和输入校验闭环。执行工件（DuckDB SQL 与 native 后端）必须消费同一 canonical HIR。

路线：DuckDB SQL 作为外部引擎对照；M4 主线是 MLIR / LLVM 原生后端（JIT 与 AOT），同一份 canonical HIR 驱动多条后端路径。

状态：已实现（M0：`build` / `run` / `verify` / `lock` 与证据链）。M0/M1 不自建 Physical Plan、Arrow 全栈或 storage；教程见 `docs/tutorial/ch07-证据链.md`。
