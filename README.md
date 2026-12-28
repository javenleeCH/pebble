# Pebble

[![CI](https://github.com/javenleeCH/pebble/actions/workflows/ci.yml/badge.svg)](https://github.com/javenleeCH/pebble/actions/workflows/ci.yml)

**项目目标：通过一个从 0 到 1 的可运行编译器项目，理解并掌握编译器开发流程与架构，以及具体的 MLIR / LLVM 工程实践。**

Pebble 是一个面向离线批处理数据的变换 DSL：链式流水线源码 → 手写词法/语法 → 诊断与错误恢复 → 类型与语义检查 → canonical typed HIR（内容寻址哈希）→ 三条执行路径（Rust 解释器、MLIR JIT、LLVM AOT 机器码 + rustc 链接）。每一步都配有教程章节与自动化测试。

> 这是一个**编译器学习项目**：只做「编译器流程与架构 / MLIR / LLVM」主线。DuckDB 外部引擎后端、审批签名/独立 verifier、LaTeX 审计视图等非主线特性均已从主干移除（见[范围纪律](#范围纪律)与对应特性分支）。

## 文档导航

| 产物 | 位置 |
|---|---|
| **新手入门（第一次接触 Pebble 从这里开始）** | [`docs/新手入门.md`](docs/新手入门.md) |
| **从 0 到 1 系列教程（教程驱动开发）** | [`docs/tutorial/README.md`](docs/tutorial/README.md) |
| 定位与取舍 | [`rationale.md`](rationale.md) |
| 设计记录（目标/边界/语法/语义/技术路线） | [`docs/design-decisions.md`](docs/design-decisions.md) |
| 第一轮 / 第二轮专家评审（历史） | [`docs/review-2026-11-23.md`](docs/review-2026-11-23.md)、[`docs/review-r2-2026-11-23.md`](docs/review-r2-2026-11-23.md) |
| 证据链样例（M0 demo） | [`examples/00_m0_revenue.pebble`](examples/00_m0_revenue.pebble) |
| 样例与预期输出 | [`examples/`](examples/) |
| 规范 / 内部设计草案 | [`docs/draft/`](docs/draft/) |
| EBNF 文法草案 | [`grammar/pebble.ebnf`](grammar/pebble.ebnf) |
| 测试与验收 | [`tests/README.md`](tests/README.md) |

## 快速上手

先安装一次（Cargo 只在这一步用；之后直接敲 `pebble`，不需要再带 cargo）：

```powershell
cargo install --path crates/pebble-driver --locked     # 安装 pebble
```

> 不想装到全局：`cargo build -p pebble-driver --locked` 后，把下面的 `pebble` 换成 `.\target\debug\pebble.exe`（Linux/macOS：`target/debug/pebble`）。完整的新手步骤见 [docs/新手入门.md](docs/新手入门.md)。

```text
# 1. build：canonical HIR/hash + manifest（被审工件即 canonical HIR）
pebble build examples/00_m0_revenue.pebble --locks tests/locks

# 2. run（默认 native 后端：内置 Rust 解释器，不需要任何外部数据库）
pebble run examples/target/pebble/00_m0_revenue

# 3. verify：APPROVED PLAN == EXECUTED PLAN（核对 manifest 与 receipt 的哈希绑定）
pebble verify examples/target/pebble/00_m0_revenue/manifest.json examples/target/pebble/00_m0_revenue/receipt.json

# 4. MLIR JIT（需要 MLIR/LLVM 23 与 --features mlir-jit 构建，见新手入门）
# pebble run examples/target/pebble/00_m0_revenue --backend native-jit

# 5. LLVM AOT：编译机器码 + 链接独立 exe，再执行并生成回执
# cargo build -p pebble-driver --locked --features mlir-jit
# pebble compile examples/00_m0_revenue.pebble --locks tests/locks --out target/newbie/aot-build
# pebble run target/newbie/aot-build --backend aot
```

> 教程样例的 Schema lock 在 `tests/locks`；自己新建 CSV 的 lock 用 `pebble lock` 生成。更完整的环境准备与语法说明见 [docs/新手入门.md](docs/新手入门.md)。

## 编译器主线与代码地图

| 阶段 | crate | 学什么 / 做什么 |
|---|---|---|
| 诊断基础设施 | `pebble-diagnostic` | Span、稳定错误码、源码级渲染、多错误报告 |
| 词法与语法 | `pebble-parser` | 手写 lexer、递归下降 parser、AST、错误恢复 |
| 类型与语义 | `pebble-semantics` | 类型检查、null/Kleene/checked-null、作用域、lowering、错误毒化 |
| 中端 | `pebble-hir` | canonical typed HIR、内容寻址哈希、Schema lock、Physical Plan、manifest/receipt |
| 原生运行时 | `pebble-runtime` | Rust 解释器、批处理、CSV、HashJoin、AOT 运行时 |
| MLIR / LLVM | `pebble-mlir` | MLIR 文本与 IR 对象、JIT 表达式/批处理/聚合、AOT `.o` + rustc 链接 |
| 编排与证据链 | `pebble-driver` | CLI：`build` / `run` / `verify` / `lock` / `compile` |

三条执行路径（同一份 canonical HIR）：

| 后端 | 调用 | 需要 |
|---|---|---|
| `native`（默认） | `pebble run <build>` | 无额外依赖 |
| `native-jit` | `pebble run <build> --backend native-jit` | `--features mlir-jit` + MLIR/LLVM 23 |
| `aot` | `pebble compile <src> ...` 再 `pebble run <build> --backend aot` | `--features mlir-jit` + MLIR/LLVM 23 + rustc/rlib |

## 语言设计五条红线

1. 总性：无用户无界控制流；终止不等于资源安全。
2. 一阶纯函数：无一等/高阶函数；无任意 UDF。
3. 线性数据流：单入口单出口；`if` 只能值选择。
4. 受控效应：输入输出经显式能力边界。
5. 语义封闭：禁止「由实现定义」。

## 范围纪律

- **只做编译器学习主线**：前端 → 语义 → HIR → 原生执行 / MLIR JIT / LLVM AOT；
- 已从主干移除的「锦上添花」不再回来：
  - DuckDB 外部引擎后端（`pebble-duckdb`、SQL 工件与 DuckDB CLI 依赖）→ 保存在特性分支 `feature/duckdb-backend`；
  - 审批签名、独立 verifier、教程第 12 章 → 保存在特性分支 `feature/approval-signing`；
  - LaTeX 审计视图（`pebble-latex`、`plan.algebra.tex`）与占位的 `pebble-backend` / `pebble-cranelift` 目录 → 已删除（历史提交可查）；
- 新功能必须同时有教程章节、测试与真实运行验证；纯装饰性输出、密钥/审批、与编译流程无关的包装不进入主干。

## 已知边界

- 无用户自定义函数、无 Lambda、无循环、无子查询；无日期/时间函数、`coalesce`/`split`；
- `join` 只有 inner join，右表必须是源表；`group_by` 键只接受字段引用；
- 输入只支持 CSV；无 parquet 支持；`native-jit` / `aot` 覆盖表达式与部分算子子集，不支持处显式报错或回退；
- AOT 仅支持单 CSV 源，依赖本机 rustc/rlib 链接（不跨机器分发）；`compile` 需要 `--features mlir-jit`；
- 更多语义与边界见 [`docs/新手入门.md`](docs/新手入门.md) 与各章教程。
