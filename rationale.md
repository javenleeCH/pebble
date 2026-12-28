# Pebble Rationale（目标与取舍一页纸）

> **项目目标**：通过一个从 0 到 1 的编译器项目，理解并掌握编译器开发流程与架构，以及具体的 **MLIR / LLVM** 工程实践。
> 语言设计、证据链与后端对照是教学载体；不追求产品化功能堆料，不添加与编译器主线无关的「锦上添花」。
>
> 仓库采用教程驱动开发：实现与 `docs/tutorial/` 同步演进，commit 即教程章节节点；教程与代码由 `docs_gate` 等测试互锁。
> 设计记录见 [`docs/design-decisions.md`](docs/design-decisions.md)；两轮评审见 [`docs/review-2026-11-23.md`](docs/review-2026-11-23.md) 与 [`docs/review-r2-2026-11-23.md`](docs/review-r2-2026-11-23.md)。

## 1. 项目定位

**类别**：面向离线批结构化数据变换的 DSL + 教学型编译器；不是通用编程语言、不是产品化数据平台。

**主线一句话**：**手写前端（词法/语法/诊断/语义）→ canonical typed HIR（唯一语义 + 内容寻址）→ 多后端（DuckDB SQL 对照 / Rust 解释器 / MLIR JIT / LLVM AOT 机器码）。**

**为什么要写这个 DSL**：它足够小，能在有限时间里把编译器的每个阶段真正走一遍，又能自然容纳静态类型、空值语义、作用域、错误恢复、IR、优化与多后端代码生成；同时用 `build → run → verify` 的哈希证据链把「审的计划 == 跑的计划」变成可测试的架构约束。

**不做什么**：

- 不把 HIR hash 当结果正确性证明，也不把非图灵完备当沙箱；
- 审批签名 / 独立 verifier（保存在特性分支 `feature/approval-signing`）、LaTeX 审计视图、Cranelift 占位 crate 等非主线特性不进入主干；
- 不做与编译器学习无关的密钥管理、发布包装或纯装饰性输出。

## 2. 目标与边界

| 项 | 定稿 |
|---|---|
| 学习目标 | 掌握编译器各阶段的实现与衔接、测试与差分方法，以及 MLIR / LLVM 的 JIT/AOT 工程落地 |
| 教学载体 | 链式数据流 DSL、唯一静态语义、canonical HIR、哈希证据链、三后端对拍 |
| 技术主线 | 手写前端 → canonical HIR → Rust 解释器 / MLIR JIT / LLVM AOT（rustc 链接） |
| 非目标 | 通用查询引擎、产品化多租户平台、代理服务、容器/微虚拟机替代品 |

## 3. 核心取舍

| 维度 | 取舍 |
|---|---|
| 最高目标 | 编译器流程与架构的完整理解 > 语言功能数量 > 性能表现 |
| 类型模型 | 静态强类型 + 推导 + `?T` + 可靠但不完备的流敏非空收缩 |
| 执行方式 | canonical Logical HIR → 多后端；native 解释器、MLIR JIT、LLVM AOT 机器码（DuckDB 外部引擎对照已移除，保存在特性分支 `feature/duckdb-backend`） |
| 证据链 | Schema lock + canonical HIR 哈希 + manifest/receipt + verify；只证明一致性与绑定，不冒充结果正确性 |
| 编程范式 | 纯数据流、受控输入输出、无任意 UDF；`if` 只为值选择 |
| 错误模型 | 编译期多错误报告与毒化；用户表达式定义域失败返回类型化 null；IO/OOM/取消等作为执行状态报告 |

## 4. 当前语言子集

`MemoryTable`、`filter`、`extend`、`group_by + agg` / 全局 `agg`、`having`、`select + as`、`distinct`、`join`（inner）、`sort` / `take`、`write` / `print` / `collect`、五类聚合函数、受限 `cast`、严格字符串函数、完整 P0 语义、canonical HIR/hash、Schema lock、Rust 解释器、MLIR JIT 与 LLVM AOT。

原则：**砍功能，不砍保留功能的语义。** 时间函数、`coalesce`/`split`、完整沙箱等后置；主线专注 native / MLIR / LLVM。

## 5. 五条红线

1. 总性：无用户递归 / 循环 / 无界迭代；数据源有限，但终止不冒充资源安全。
2. 一阶纯函数：无一等/高阶函数；无任意 UDF。
3. 线性数据流：单入口单出口；`if` 只能值选择。
4. 受控效应：输入输出只能经显式能力边界，变换核心无任意副作用。
5. 语义封闭：取值和行为唯一确定，禁止「由实现定义」。

## 6. 当前阶段

M4-AOT 已收口：同一份 canonical HIR 可经过 Rust 解释器、MLIR JIT、AOT exe 三条原生路径执行，表达式、行级算子、聚合状态机已进入 MLIR/机器码，并有跨后端差分测试与教程章节（ch26–ch30）。2026-12-28 移除了 DuckDB 外部引擎后端（保存在 `feature/duckdb-backend`）；下一步在 native / MLIR / LLVM 主线上继续补优化 pass、后端能力、调试与可读 IR，保持范围纪律。
