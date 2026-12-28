# 第 23 章 语义边界矩阵与 distinct 硬化（v0.1.1 收尾）：守卫漏洞与两个渲染分叉

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-driver/tests/semantics_matrix.rs`、
> `crates/pebble-duckdb/src/lib.rs`（`emit_int_arith`）、`crates/pebble-runtime/src/exec.rs`（`read_csv`）、
> `crates/pebble-driver/src/lib.rs`（`render_value`）。
> 前置阅读：ch06（DuckDB 语义守卫）、ch11（cast 与已知差集）、ch21（join 硬化的四个分叉）。

## 本章目标

1. 把 ch13 挂着的「更多语义边界测试」补齐：**Kleene 9 格反例矩阵** + **checked-null 动态用例**；
2. 硬化 `distinct`（join 之外第二个从未被差分过的算子）；
3. 修掉矩阵抓到的**三个真分叉**——其中一个是 DuckDB 端守卫的漏洞；
4. 因为守卫改了 canonical SQL，按纪律**升工件版本**（v2 → v3）。

## 为什么「补测试」能抓到守卫漏洞

ch06 的守卫写得很认真：HUGEINT 中转 + 范围 BETWEEN + 除零 → NULL。但它从未被**边界输入**验证过——`MAX + 1` 这类用例在 cast 对拍里出现过，除法却没有。

矩阵的第一轮就炸了：

```text
Conversion Error: Type DOUBLE with value 9.223372036854776e+18 can't be cast
because the value is out of range for the destination type INT64
```

根因：**DuckDB 的 `/` 是浮点除法**。守卫写的是 `CAST(l AS HUGEINT) / CAST(r AS HUGEINT)`，结果类型是 DOUBLE——53 位尾数让 `MAX / 1`（= 2^63）与 `MIN / -1` 都溢出：BETWEEN 判断在 DOUBLE 精度下通过，CAST 回 BIGINT 时炸。

修法是换成整数除法 `//`：

| 表达式 | `/`（浮点） | `//`（整数） |
|---|---|---|
| `MAX / 1` | 9.223372036854776e18（丢精度）→ CAST 失败 | 9223372036854775807 ✓ |
| `MIN / -1` | 同上 | 9223372036854775808 → BETWEEN 外 → null ✓ |
| `-7 / 2` | -3.5 | **-3**（向零截断，与 Rust 一致）✓ |

取模还有独立的一个洞：`MOD(MIN, -1)` 在 DuckDB 报 `Overflow in division`，而 Pebble 语义（`checked_rem`）是 null——需要显式特判。

**教训**：守卫的「论证」和「实测」是两件事。ch06 论证了 HUGEINT 够宽，但没验证 `/` 返回什么类型。

## 代码走读

### 1）矩阵测试（`semantics_matrix.rs`）

9 行数据正好覆盖 Kleene (T/F/N)×(T/F/N) 全部 9 格，同时覆盖 i64 溢出/除零与 f64 非有限/零值：

```text
id,b1,b2,i1,i2,f1,f2
1,true,true,10,2,1.5,2.0
2,true,false,10,0,2.5,0.0        ← 除零
3,true,,10,0,0.0,1.0             ← T&&N
4,false,true,9223372036854775807,1,-0.0,2.0   ← MAX+1 溢出、-0.0
5,false,false,-9223372036854775808,-1,1e308,10.0  ← MIN/-1、MIN%-1、1e308*10
...
```

测试分两个，因为 JIT 引擎的表达式子集有限（ch19 诚实边界）：

| 测试 | 覆盖 | 对拍范围 |
|---|---|---|
| `kleene_matrix_three_way_with_jit` | Kleene 9 格 + checked add | DuckDB ≡ 解释器 ≡ **机器码** |
| `checked_null_arithmetic_duckdb_vs_interpreter` | div/mod/mul/sub + f64 | DuckDB ≡ 解释器（JIT 显式不支持） |

强 Kleene 的两条吸收律逐格钉住——它们是与弱 Kleene（Bochvar：任何 null 参与即 null）的分界：

```text
F && N = F（吸收）    T || N = T（吸收）
T && N = N            F || N = N
N && N = N            N || N = N
```

### 2）distinct 硬化

join 之后第二个从未被差分的算子。三个边界：

- **null 键归组**：SQL 的 DISTINCT 把 null 与 null 视为相同 → 去重后剩一个；
- **f64 零值同一性**：`-0.0` 与 `0.0` 视为同一行；
- **屏障语义**：distinct 之后的 filter 作用在**去重之后**（不能并进 WHERE）。

第一个用例就抓到两个分叉：

```text
DuckDB: a,1,1.0 / b,1,0.0
native: a,1,1   / b,1,-0
```

- **f64 零值未规范化**：native 的 CSV 读入保留 `-0.0`，去重后输出 `-0`；P0 语义要求零值规范化。修复：`read_csv` 读入时 `-0.0 → +0.0`（DuckDB 侧读入后 DISTINCT 输出 `0.0`）；
- **渲染格式**：`f64::to_string()` 把 `1.0` 渲染成 `"1"`，DuckDB 输出 `"1.0"`。修复：`render_value` 用 `{:?}`。

第二个是**摘要渲染格式**差异（不是语义）——`1e+307` vs `1e307`。测试里显式归一化并在注释里说明：receipt 摘要是给人看的，真正的输出工件（write 终端）不走这条路径。

### 3）工件版本 v2 → v3

守卫改了 SQL 正文 → 所有程序的工件哈希改变。按 §7.1「发布之后再发生形态改变，必须升版本」：

```rust
pub const ARTIFACT_HEADER: &str = "-- pebble-duckdb artifact v3 (canonical)";
```

docs_gate 当场抓到 ch10/ch11 的示例 SQL 头还写着 v2（`tutorial_generated_sql_matches_implementation`）——教程与实现的漂移被机器挡住。历史叙述（ch06 讲 v1→v2、design-decisions 的 v2 记录）保持不变。

## 跑起来

```powershell
# 矩阵 + distinct（三方对拍，需 duckdb CLI）
cargo test -p pebble-driver --test semantics_matrix
cargo test -p pebble-driver --features mlir-jit --test semantics_matrix   # 含机器码

# 教程 SQL 与实现一致性（升版本后必须同步）
cargo test -p pebble-driver --test docs_gate tutorial_generated
```

## 诚实边界

- **算术全集不含 JIT**：Sub/Mul/Div/Mod 与 f64 不在 JIT 引擎的表达式子集里（ch19 边界，遇到即显式报错）——机器码侧的算术覆盖留给「表达式全集 IR 编码」章；
- **归一化的两处**：null（空串 vs `null`）与科学计数法指数符号（`1e+307` vs `1e307`）——都是**摘要渲染**差异，已在测试里注明；其余字段逐字比；
- **`distinct` 的输出顺序未定义**（与 SQL 一致）——测试靠 `sort` 对齐；
- **`write` / `print` 仍未硬化**：native 端只物化不落盘（ch21 已标注）；DuckDB 端 `COPY TO` 的路径与格式边界未测——留待下一章。

## 练习

1. **弱 Kleene 对照**：把 `eval_binary` 改成 Bochvar 语义（任何 null 参与即 null），跑同一个矩阵——观察哪几格翻转，判断 Pebble 选强 Kleene 的理由是否站得住；
2. **守卫的负向测试**：故意把 `//` 改回 `/`，确认 `checked_null_arithmetic` 抓到它（复现本章的 bug）；
3. **distinct 与聚合的交互**：`distinct` 后接 `group_by` 与先 `group_by` 后 `distinct`，在含 null 键的数据上结果相同吗？
4. **write 硬化**：给 native 的 `Write` 终端实现真的落盘（原子写 + CSV 引号转义），并与 DuckDB 的 `COPY TO` 逐字节对拍——这是下一章的入口。

---

## 下一章

`write` / `print` 硬化：native 端真落盘、CSV 输出格式三方对拍、路径安全与原子性。
