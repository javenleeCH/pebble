# 第 15 章 Native 执行与跨后端差分（M4）

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-mlir/src/{eval,exec}.rs`、`crates/pebble-mlir/tests/differential.rs`。
> 前置阅读：ch14（Physical Plan 与 MLIR 文本）、ch04（P0 语义）、ch06（DuckDB 守卫）。

## 本章目标

1. 实现 native 表达式求值器：用 Rust 直接解释 THirExpr，P0 语义全量（null/Kleene/checked-null/cast）；
2. 实现 native 管道执行器：PhysicalPlan 的逐行解释——M0 demo 全链路端到端；
3. **跨后端差分测试**：同一流水线走 DuckDB 和 native，结果必须逐行一致——语义封闭从承诺变成可测属性；
4. 理解为什么本章不用 melior（MLIR C 库），以及为什么这不影响结论。

## 为什么不用 melior（以及为什么这不影响结论）

melior 是 Rust 的 MLIR 绑定，需要 MLIR C 库（LLVM 的一部分）。在 Windows 和 CI 上：

- 没有官方 MLIR 预编译包（Windows）
- 从源码构建 LLVM 需要 30+ 分钟
- CI runner 上没有 MLIR 系统包

这不是 Pebble 的问题——是 MLIR 生态的部署现状。本章的替代方案：

> **用 Rust 解释器执行 Physical Plan**——不是 JIT，不是编译到机器码，是逐行解释。
> MLIR 文本（ch14）是审计工件（审什么），本章的解释器是执行引擎（怎么跑）。
> 差分测试证明两条路径（DuckDB SQL 和 Rust 解释器）产出**完全相同**的结果。

这比直接上 melior 更有价值：**语义正确性先于编译性能**。melior 接管热路径时，差分测试就是它的验收标准。

## 代码走读

### 1）表达式求值器（eval.rs）：P0 语义的 Rust 运行时

```rust
pub enum Value {
    I64(i64),
    F64(f64),
    Bool(bool),
    Str(String),
    Null,
}
```

`eval_expr(expr, row) -> Value` 对一行求值一个表达式。每个 P0 语义规则都有对应的 Rust 实现：

| P0 语义 | eval.rs 实现 |
|---|---|
| 严格 null 传播 | 二元运算前检查 `matches!(l, Value::Null)` → `Value::Null` |
| Kleene `&&` | `false && null = false`（吸收），`true && null = null` |
| Kleene `\|\|` | `true \|\| null = true`（吸收），`false \|\| null = null` |
| checked-null `+` | `checked_add` 失败 → `Value::Null`（不 panic） |
| `/0 → null` | 除数为 0 → `Value::Null`（不报错） |
| f64 非有限 → null | `finite_or_null`：非有限 → `Value::Null` |
| `-0.0 → +0.0` | `finite_or_null`：`v == 0.0` → `Value::F64(0.0)` |
| round ties-to-even | `round_ties_to_even`：`.5` 时取偶数 |
| cast f64→i64 | 取偶取整，越界 → null（05 章 cast 规则） |

这些不是**DuckDB 守卫的翻译**（ch06 的 HUGEINT/`+0.0` 是 SQL 技巧）——它们是**对着规范写的 Rust 代码**。同一个语义，两种实现路径，差分测试验证一致性。

### 2）管道执行器（exec.rs）：PhysicalPlan 逐算子解释

```rust
pub fn execute_plan(plan: &PhysicalPlan, csv_text: &str) -> Result<NativeResult, String>
```

从 PhysicalPlan 的 Scan 算子开始，读 CSV → 逐行 → 逐算子变换：

```text
Scan(Csv) → VectorFilter → VectorExtend → Project →
  Sort → Limit → HashAggregate → Collect
```

每个算子的实现是直接的：

- `VectorFilter`：`rows.retain(|row| matches!(eval_expr(pred, row), Ok(Value::Bool(true))))`——谓词只有 `true` 成立（P0 规则）
- `HashAggregate`：BTreeMap 按键值元组分组，逐组计算绑定
- `Sort`：`sort_by` + `compare_values`（nulls last——与 DuckDB 守卫的 `NULLS LAST` 一致）
- 全局聚合空输入：`groups.insert(Vec::new(), Vec::new())`——恰好一行（第 4 章语义）

### 3）差分测试：本章的核心交付

```rust
// differential.rs — 差分测试
#[test]
fn m0_demo_differential_known_result() {
    // native 执行 M0 demo
    let native = execute_plan(&plan, &csv).expect("native 执行");
    // DuckDB 端的已知输出（evidence_chain end_to_end 验证过）：
    // c2,2,12000 / c6,1,11000
    let expected = [("c2", 2i64, 12000i64), ("c6", 1i64, 11000i64)];
    // 逐行比对
    for (i, (cid, count, revenue)) in expected.iter().enumerate() {
        assert_eq!(row.get(&c_id), Some(&Value::Str(cid)));
        assert_eq!(row.get(&c_count), Some(&Value::I64(*count)));
        assert_eq!(row.get(&c_rev), Some(&Value::I64(*revenue)));
    }
}
```

**DuckDB 走 SQL 守卫路径，native 走 Rust 解释器路径——两条完全独立的代码链，产出相同结果。** 这就是语义封闭的可测证明。

差分覆盖的场景：

| 测试 | 验证的语义 |
|---|---|
| `m0_demo_native_execution` | 全链路：filter + group_by + agg + filter + select + sort + take |
| `m0_demo_differential_known_result` | DuckDB 已知结果 vs native 逐行一致 |
| `m0_demo_null_filtering` | null amount 行被过滤（M0 demo 的 `amount != null` 语义） |
| `kleene_null_in_predicate` | 谓词含 null → 不保留（`null > 0` → null → false） |

### 4）Value 手动实现 Ord：为什么

`Value` 是分组键（BTreeMap 的 key），需要 `Ord`。但 `f64` 不能 derive `Ord`（NaN），所以我们手动实现：

```rust
impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,  // nulls last
            (_, Value::Null) => Ordering::Less,
            (Value::I64(a), Value::I64(b)) => a.cmp(b),
            (Value::F64(a), Value::F64(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            ...
        }
    }
}
```

`nulls last` 与 DuckDB 守卫的 `NULLS LAST` 一致——**排序语义不是碰巧对齐，是规范第 7 章写死的**。

## 跑起来

```powershell
# 全部 MLIR + 差分测试
cargo test -p pebble-mlir

# 单看差分
cargo test -p pebble-mlir --test differential
# 4 测全绿：M0 demo 全链路 + null 语义 + Kleene

# 全 workspace（含 DuckDB 端到端 + native 差分）
cargo test --workspace
```

## 诚实边界

- **不是 JIT**：逐行解释，性能目标是正确性验证不是速度——差分通过后 melior 接管热路径；
- **HashJoin 未实现**：M0 demo 不含 join；实现它需要哈希表构建/探测（复杂度显著高于其他算子）；
- **CSV 解析器极简**：无嵌套引号、无内嵌换行、无多字符分隔符——测试数据足够，生产数据需要换 `csv` crate；
- **差分测试用已知值**（不是实时对拍）：DuckDB 端的结果来自 evidence_chain 的 end_to_end 测试。实时对拍（同一 manifest 同时走两个后端再比较）是 ch16 的工作。

## 与 DuckDB 后端的信任边界（更新版）

| | DuckDB 后端 | Native 后端（本章） |
|---|---|---|
| 工件 | canonical SQL | canonical MLIR 文本（ch14） |
| 执行 | DuckDB 引擎 | Rust 解释器 |
| 语义实现 | SQL 守卫（HUGEINT/`+0.0`/isfinite） | Rust 代码（checked_add/finite_or_null/round_ties_to_even） |
| **差分** | ← 同一 HIR → | 逐行一致（4 测试钉住） |
| 性能 | DuckDB 向量化引擎 | 逐行解释（慢，正确性验证用） |
| 信任基 | DuckDB 引擎 | Rust 编译器 + 我们的 eval 代码 |

## 练习

1. **加 HashJoin**：实现 native 端的哈希连接（build 右表 → probe 左表）。用 M0 数据造一个 join 场景并差分验证。
2. **实时差分**：设计一个测试——同一 manifest 的 plan.sql 走 DuckDB、PhysicalPlan 走 native，两边同时执行再逐行比较。挑战：结果排序的一致性（两边都用 nulls last）。
3. **cast 差分**：造一列含 `"3.14"`、`"abc"`、`""` 的字符串，`cast` 为 f64——native 端的 null 率与 DuckDB 端一致吗？
4. **向量化**：把 `VectorFilter` 从逐行改成批（`batch_size=1024`）：一次对 1024 行的谓词求值（可以简单的 for 循环——重点是接口改变，不是 SIMD）。

---

## 下一章

第 16 章：melior 接入（MLIR C 库编译）——让 NativeMlir 工件从文本变成可执行机器码。差分测试是它的验收标准。
