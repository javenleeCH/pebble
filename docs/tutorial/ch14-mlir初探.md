# 第 14 章 MLIR 原生后端初探（M4）：Physical Plan 与 MLIR 文本工件

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-hir/src/physical.rs`（Physical Plan 层）、`crates/pebble-mlir/src/lib.rs`（MLIR 文本生成）、
> `crates/pebble-hir/src/manifest.rs`（BackendArtifact::NativeMlir）。
> 前置阅读：ch06「信任边界」。（原 ch12 签名与 verifier 已移至特性分支 `feature/approval-signing`。）

## 本章目标

1. 理解 **Physical Plan**——评审指出的最大缺失层：HIR 有意排除的执行决策在哪里安家；
2. 实现 HIR → Physical Plan lowering——从逻辑到物理的第一次跨越；
3. 生成 canonical MLIR 文本——用标准 `arith` 方言把表达式变成 SSA 形式；
4. 弄清 MLIR 后端的工件哈希对象是**文本不是机器码**，以及为什么。

## 为什么 Physical Plan 是缺失的一层

第二轮评审的原文（review-r2 §r2-compiler）：

> HIR 被设计成「后端无关、不含内存模型假设」，这把物理层信息永久挡在了「唯一边界」之外，
> 而后端恰恰需要这些信息才能生成快代码——这是一个自相矛盾的设计。

HIR 说「做什么」（filter、join、聚合），不说「怎么做」（向量化谓词求值、哈希 join 还是嵌套循环、批大小多大）。Physical Plan 补上「怎么做」：

| HIR（逻辑） | Physical Plan（物理） |
|---|---|
| `Filter(pred)` | `VectorFilter { pred, batch_size: 1024 }` |
| `Join(on)` | `HashJoin { build: right, probe: left }` |
| `GroupBy + Agg` | `HashAggregate { strategy: hash, batch_size }` |
| `Source` | `Scan { format: Csv/Parquet, locator }` |

关键约束（hir.md §12.2 第 4 条）：**Physical Plan 不反向污染 Logical HIR**——HIR 不知道 Physical Plan 的存在，后端拿 HIR 生成 Physical Plan，语义层完全无感。

## 代码走读

### Physical Plan 的类型设计

```rust
pub struct PhysicalPlan {
    pub operators: Vec<PhysicalOperator>,
    pub config: PhysicalConfig,
    pub root: u32,
}

pub struct PhysicalConfig {
    pub batch_size: u32,     // 1024；调它是改计划 = 改哈希
    pub ssa_offset: u32,     // SSA 编号起始
}
```

`PhysicalConfig` 里的 batch_size 是 M4 固定值（1024）。它不是性能旋钮——它是 canonical 决策，进工件哈希，改变它等于改变计划。这延续了 threads=1 的纪律：**执行配置即被审内容**。

### HIR → Physical Plan lowering

`lower_to_physical(hir)` 是一个纯翻译：每个 HIR 节点映射到对应物理算子，附加执行属性。join 选择哈希策略（build 右表、probe 左表），扫描根据文件后缀选择格式，谓词成为向量化表达式。

这个函数不改变任何语义——**语义已全部在 HIR 层确定，这里只添加执行属性**。这是分层的原则：每一层只做一件事，层与层之间的接口是数据结构。

### MLIR 文本：用标准方言，不自造轮子

生成的 MLIR 使用 LLVM 标准 `arith` 方言。`o.amount > 0` 变成：

```mlir
func.func @pred_1(%f0: i64) -> !pebble.opt<i1> {
  %0 = arith.constant 0 : i64
  %1 = arith.cmpi sgt %f0, %0 : !pebble.opt<i1>
  return %1 : !pebble.opt<i1>
}
```

关键点：

1. **SSA（Static Single Assignment）**：`%0`、`%1` 是值的名字——每个值只赋值一次。MLIR/LLVM 的全部优化都建立在 SSA 上；
2. **参数是 FieldId**：`%f0` 的 0 是 FieldId——与 canonical HIR 的身份系统一脉相承（ch05）；
3. **`arith.cmpi sgt`**：signed greater-than 的标准 MLIR 操作。i64 整数、f64 浮点、`!pebble.opt<T>` 可选——三个类型系统各得其所；
4. **设计定稿的纪律**：「优先复用稳定上游设施，不以自定义 Dialect 掩盖未定义语义」。字符串函数暂用 `!pebble.` 前缀占位——正式启用时要么上游有对应方言，要么认真设计自定义方言。

### 为什么工件哈希是文本不是机器码

MLIR 的编译链是：

```text
HIR → Physical Plan → MLIR 文本 → MLIR 编译器 → 机器码
```

工件哈希对象是 **MLIR 文本**（第三步的输出），不是机器码（第五步的输出）。原因：

1. **机器码不是 bit 稳定的**：MLIR 编译器的版本、flags、目标架构都会改变输出布局——同一 PhysicalPlan 可能产出不同字节的机器码；
2. **MLIR 文本是**：文本的每一行由 PhysicalPlan 的结构唯一确定，不依赖编译器版本；
3. 审批者审批的是「编译器被指示做什么」（MLIR 文本），不是「编译器碰巧产出了什么」（机器码）。

这写在 `BackendArtifact::NativeMlir` 的注释里：

```rust
// MLIR 文本（M4 初探，ch14）：HIR → Physical Plan → canonical MLIR 文本。
// 哈希对象是文本（MLIR 输入），不是机器码——输出非 bit 稳定。
```

### 端到端例子

对于以下 Pebble 程序：

```pebble
Table("orders.csv") as o
  .filter(o.amount > 0)
  .extend({ doubled = o.amount * 2, })
  .collect()
```

生成的 canonical MLIR：

```mlir
// pebble-mlir artifact v1 (canonical)
// config: batch_size=1024
module @pebble {
  // scan[0]: format=Csv locator="orders.csv"
  // filter[0]: predicate
  func.func @pred_1(%f0: i64) -> !pebble.opt<i1> {
    %0 = arith.constant 0 : i64
    %1 = arith.cmpi sgt %f0, %0 : !pebble.opt<i1>
    return %1 : !pebble.opt<i1>
  }
  // extend[0]: 1 bindings
  func.func @bind_doubled(%f0: i64) -> !pebble.opt<i64> {
    %2 = arith.constant 2 : i64
    %3 = arith.muli %f0, %2 : !pebble.opt<i64>
    return %3 : !pebble.opt<i64>
  }
  // collect[0]: materialize to memory
}
```

每个谓词/绑定/投影是一个独立的 `func.func`——表达式级编译单元。这是 MLIR 的常见用法：把热路径表达式变成独立函数，然后内联/矢量化。

## 尚未做的事（诚实边界）

- **不做实际 MLIR 编译**：需要 melior（Rust MLIR 绑定）+ MLIR C 库。ch15+ 议题——本章证明「lowering 路径可走通」，不声称「能执行」。
- **不做向量化循环**：`scf.for` + 批级 SIMD 是 M4 完整版的工作。本章的 batch_size 是配置占位，没有实际的循环展开。
- **不做 null 传播的 SSA 守卫**：`!pebble.opt<T>` 类型正确，但运行时 null 检查（`scf.if` 包裹）还没编码。Pebble 的 checked-null 语义在原生后端怎么落地，是 M4 完整版最核心的设计题。
- **`pebble build` 尚不接受 `--backend mlir`**：加入时机在 MLIR 编译可用之后。当前 `BackendArtifact::NativeMlir` 是枚举占位——证明多后端架构不排斥它，但不用它冒充可用。

## 跑起来

```powershell
# 生成 MLIR 文本（用测试看输出）
cargo test -p pebble-mlir contains_arith -- --nocapture

# 验证 canonical 性
cargo test -p pebble-mlir
# 5 测：同一 PP → 同一文本；不同 PP → 不同文本；含 arith/cmpi/muli/SSA/batch_size
```

## 与 DuckDB 后端的信任边界对比

| | DuckDB 后端 | MLIR 原生后端（M4 展望） |
|---|---|---|
| 工件 | canonical SQL 文本 | canonical MLIR 文本 |
| 执行者 | DuckDB（外部引擎） | Pebble 自身（MLIR JIT） |
| 「审=跑」的边界 | 不可宣称：DuckDB 重写物理计划 | **可宣称**：物理计划由 Pebble 生成并哈希绑定 |
| 信任基 | DuckDB 的优化器 + 执行器 | Pebble 自身的 MLIR lowering 正确性 |
| 独立引擎兜底 | 有（DuckDB 是独立实现） | **没有**——需要独立核验路径（原 M2 verifier 在特性分支） |
| 执行侧自证性 | receipt + DuckDB 版本号是外部事实 | receipt 全靠自报 → 需要执行侧签名 |

这张表在原签名/verifier 章节预演过，本章落地了它的第一行：MLIR 文本工件存在、canonical、可哈希。后续章节逐行兑现。

## 练习

1. **加 if 表达式**：`extend({ level = if o.amount > 100 { "high" } else { "low" } })` 会生成什么 MLIR？手写 SSA 形式（提示：`scf.if` 需要 yield 类型标注）。
2. **cast 的 SSA 映射**：`cast(o.amount as f64)` 从 i64 到 f64 用什么 MLIR 操作？（提示：`arith.sitofp`。查 LLVM 文档确认签名。）
3. **多后端一致性测试**（预热 ch15）：设计一个差分框架——同一 HIR 编译到 DuckDB SQL 和 MLIR 文本，两边对同一数据集执行，结果必须逐行一致。哪些 P0 语义守卫是两套后端都要显式实现的？
4. **为什么不用 LLVM IR 直接生成**？Pebble HIR 直接 lower 到 LLVM IR 是不是更简单？想清楚 MLIR 的层间组合（dialect mixing、渐进 lowering）相对于「一步到 LLVM IR」的优势。

---

## 下一章

第 15 章：MLIR 编译（melior + C 库）——让 NativeMlir 工件真正可执行。向量化的 `scf.for`、null 传播的 SSA 编码、跨后端一致性差分。
