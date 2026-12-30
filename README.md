# Pebble（学习精简版 · `learn-lite` 分支）

一个用来**读懂编译器**的最小可运行实现：手写词法/语法 → 类型与语义检查 →
类型化 HIR → 简单 Physical Plan → Rust 解释器执行。只保留核心主线，去掉一切影响阅读的细枝末节。

> 完整版（MLIR JIT、LLVM AOT、证据链 manifest/receipt/verify、Unicode 表、配额预算等）在 `main` 分支；
> 本分支是它的原地裁剪版，Cargo 工作区结构保持不变。

## 快速开始

```powershell
cargo build -p pebble-driver

# 1. 编译：源码 → HIR，写出可读计划 target/pebble/00_m0_revenue/plan.txt
.\target\debug\pebble.exe build examples/00_m0_revenue.pebble --locks tests/locks

# 2. 运行：源码 → HIR → PhysicalPlan → 解释器 → 输出
.\target\debug\pebble.exe run examples/00_m0_revenue.pebble --locks tests/locks
```

`run` 输出：

```text
2 行结果：
c2,2,12000
c6,1,11000
```

给新 CSV 生成 Schema lock：

```powershell
.\target\debug\pebble.exe lock table tests/data/orders.csv order_id:i64 status:str amount:i64? score:f64 customer_id:str --out tests/locks/orders_csv.lock.json
```

## 架构与教程

- 文档导读：[`docs/README.md`](docs/README.md)
- 架构总览（图 + 数据流 + 设计取舍）：[`docs/架构总览.md`](docs/架构总览.md)
- 分章教程（词法/语法/语义/HIR/物理计划/解释器/端到端）：[`docs/教程/`](docs/教程/)

## 代码阅读顺序（按编译流水线）

| 顺序 | 文件 | 看什么 |
|---|---|---|
| 1 | `crates/pebble-diagnostic/src/lib.rs` | Span 与诊断渲染（错误报告基础设施） |
| 2 | `crates/pebble-parser/src/lexer.rs` | 手写词法分析 |
| 3 | `crates/pebble-parser/src/ast.rs`、`parser.rs` | AST 与递归下降解析 |
| 4 | `crates/pebble-semantics/src/lib.rs` | 类型/可空性检查 + AST → HIR lowering |
| 5 | `crates/pebble-hir/src/lib.rs` | 类型化 HIR 数据结构（HirNode/THirExpr/Schema） |
| 6 | `crates/pebble-hir/src/physical.rs` | HIR → PhysicalPlan（执行算子序列） |
| 7 | `crates/pebble-runtime/src/eval.rs`、`exec.rs` | 表达式求值 + 算子骨架（解释器） |
| 8 | `crates/pebble-runtime/src/csv_out.rs` | CSV 输出渲染 |
| 9 | `crates/pebble-driver/src/lib.rs`、`main.rs` | CLI 编排：build / run / lock |

## 相对 main 删掉了什么

- **整个 `pebble-mlir` crate**：MLIR/LLVM JIT、LLVM AOT、批函数/聚合 IR、`pipeline.exe` 链接
- **证据链**：manifest/receipt/verify、content hash、TOCTOU、schema lock 哈希、静态预算/配额
- **canonical 二进制序列化**（`canonical.rs`）与 Unicode 16 大小写表（3065 行 `case_map.rs`）
- 证据链/差分/属性测试矩阵（原 6k 行测试 → 现在只留少量核心冒烟）
- 47 章教程与设计文档、历史分支相关 CI 门禁

## 保留的语义（学习版简化）

- `lower` / `upper` 只做 ASCII 大小写（main 分支有完整 Unicode 简单映射表）
- Schema lock 只是字段声明（无哈希/校验）
- 语义检查保留：类型、可空性、Kleene 三值逻辑、聚合签名、多错误报告与毒化
- 执行器保留全部核心算子：filter / extend / select / distinct / sort / take / join / group_by+agg / collect / print / write

## 测试

```powershell
cargo test --workspace --all-targets --locked
```

- 单元测试：parser（17）、diagnostic（12）、hir（9）、runtime（20）
- 端到端：`crates/pebble-driver/tests/pipeline.rs`（M0 样例 build+run、语法错误诊断）
