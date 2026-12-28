# 测试与验收

> 测试体系：`cargo test --workspace --all-targets --locked` 全绿；**不需要 DuckDB 或任何外部数据库**。
> 默认构建覆盖前端、HIR、语义、native 运行时、证据链与属性/错误恢复；MLIR/LLVM 相关测试在 `--features mlir-jit`（需 MLIR/LLVM 23）下启用。

## 单元测试（随 crate）

| crate | 覆盖 |
|---|---|
| `pebble-diagnostic` | Span 定位/渲染、错误码稳定性、诊断体积有界、排序去重、行号二分（CRLF/多字节） |
| `pebble-parser` | 词法/语法、`having`/`cast`、错误恢复矩阵（同步点、多错误、残渣模式、上限、病态输入）；`tests/recovery.rs` 全样例解析 |
| `pebble-hir` | lock 哈希与篡改检测、manifest/receipt 绑定、HIR canonical 序列化/反序列化 roundtrip、Unicode case 表、Physical Plan |
| `pebble-semantics` | 类型/可空性、Kleene/checked-null、cast 参考实现、常量诊断、错误毒化、多错误报告 |
| `pebble-runtime` | Rust 解释器、CSV 状态机、批处理、HashJoin、排序（nulls last）、CSV 输出转义、AOT 运行时编组 |
| `pebble-mlir` | MLIR 文本生成/IR 对象、表达式 JIT、行链/聚合批函数、AOT `.o` 与链接；`tests/` 见下 |

## 集成测试（pebble-driver/tests）

| 文件 | 内容 |
|---|---|
| `diagnostics.rs` | 错误码/位置/提示、多错误按序报告、语义毒化、退出码 2、海量错误有界渲染 |
| `evidence_chain.rs` | build 确定性、manifest↔receipt 绑定与篡改检测、native 端到端、TOCTOU→RUN-002、语义版本→RUN-005、首算子与顺序语义 |
| `artifacts.rs` | 原子发布无 `.tmp-*` 残留、重复构建 manifest 逐字节一致、canonical.hir 与 manifest 不一致时拒绝执行并写 RUN-003 失败回执、build 不产 receipt |
| `portability.rs` | locator 书写差异（`\`/`/`/冗余段）保持 HIR、canonical.hir 与 manifest 哈希一致 |
| `differential.rs` | **native 执行**与 `pebble_semantics::cast`/Unicode 表等参考实现逐格对拍（cast 矩阵、字符串函数、round/abs、having≡filter、HIR 哈希钉住） |
| `semantics_matrix.rs` | Kleene 9 格、checked-null 动态用例、f64 非有限/零值、cast/if、distinct 屏障；native 与（启用 feature 时）JIT 一致 |
| `realtime_diff.rs` | M0 demo 预期输出、native ≡ JIT（feature）、join 手算预期与 JIT 一致 |
| `csv_input_diff.rs` | RFC 4180 复杂 CSV：引号内逗号/转义引号/换行、`""` 空串 vs 裸空 NULL、CRLF；native 与 JIT 一致 |
| `write_diff.rs` | write 输出转义、空结果只写表头、聚合后落盘；native 与 JIT 逐字节一致 |
| `budget.rs` | 静态成本模型（`max_rows`→预算）、`--quota-rows` 拒绝/通过、确定性；无配额时预算仅记录 |
| `properties.rs` | 随机 token 汤/任意 Unicode/随机流水线不 panic；成功则 canonical 确定，失败则诊断合法可渲染 |
| `internal_error.rs` | panic → 单行消息 + 退出码 70；正常路径保留退出码 |
| `docs_gate.rs` | 教程章节存在/五段、引用资产存在、ch08/ch09 输出与实现一致、Rust 引用逐字一致、每个样例有 lock；README 关键路径存在 |
| `agg_pipeline.rs`、`batch_pipeline.rs`、`compile_aot.rs` | **仅 `--features mlir-jit`**：聚合批/行链批命中与回退、AOT 产 exe/compile.json、exe 篡改拒绝、AOT≡解释器≡JIT（适用处）、纯字段程序 |

## MLIR / LLVM feature 测试

先装好 MLIR/LLVM 23（见新手入门 §1.3 或 CI 的 MLIR gate），再运行：

```powershell
# pebble-mlir 的 feature 测试（JIT/AOT/join/批函数，约 30 项）
cargo test -p pebble-mlir --features mlir-jit --locked

# driver 的 feature 测试（JIT 路径：realtime_diff、semantics_matrix、write_diff、csv_input_diff、agg/batch、compile_aot 等）
cargo test -p pebble-driver --features mlir-jit --locked
```

## 与 DuckDB 相关的历史

DuckDB 外部引擎后端、SQL codegen、parquet 样例及依赖它的三方对拍测试已随 `feature/duckdb-backend` 分支移除；原 `pebble-verifier` 攻防矩阵与审批签名测试随 `feature/approval-signing` 分支移除。主干保留的差分口径是：**手算/参考实现 vs native 运行时 vs MLIR JIT/AOT**。

## 覆盖率与门禁

- CI：`msrv`（Rust 1.100.1 locked 构建/测试）、`verify`（fmt/clippy/全量测试/docs_gate/证据链 smoke/release 构建，双 OS 矩阵）、`coverage`（行覆盖率地板 75%）、`mlir`（双 OS 安装 MLIR 后跑 feature 测试）。
- 本地：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings -A clippy::collapsible_if -A clippy::manual_is_multiple_of`、`cargo test --workspace --all-targets --locked`。
- 失败回执也是证据：`run` 失败时同样写 `receipt.json`（`status: failed`），且 `receipt` 仍绑定已审 manifest 时可被 `verify` 接受。
