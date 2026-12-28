# 第 16 章 Native 后端落地（M4）：`--backend native` 与实时差分

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-driver/src/lib.rs`（cmd_run_native）、`crates/pebble-driver/tests/realtime_diff.rs`。
> 前置阅读：ch14（Physical Plan）、ch15（表达式求值器与差分）。

## 本章目标

1. 让 native 后端从 crate 内部测试走到 CLI：`pebble run --backend native`；
2. 实时差分测试：同一 build 产物，两个后端各自独立执行，输出逐行比对。

## 为什么 native 后端必须「落地」

ch15 证明了 native 求值器的**语义正确性**（差分通过），但结果只在 `cargo test` 里可见。用户没有入口。如果 native 执行只活在测试里，它与 DuckDB 的「两条独立代码链产出相同结果」就只是一个**测试断言**，不是一个**用户可用的选项**。

落地的意义在于：用户可以选 `--backend native`，亲眼看到 Rust 解释器跑完 M0 demo 并输出与 DuckDB 相同的结果。**选项的存在本身就是多后端架构的证明**——不只是「架构允许」，是「用户可用」。这也是后续 melior JIT 的基础：JIT 替换的是 native 路径里的解释器，入口不变。

## 代码走读

### `pebble run --backend native`：三行改动接线

用户看到的改动很小——`--backend` 参数加一个值。背后的差异：

| | DuckDB 路径 | native 路径 |
|---|---|---|
| 输入工件 | `plan.sql`（SQL 工件哈希） | `canonical.hir`（HIR 哈希） |
| 执行者 | DuckDB 引擎 | Rust 解释器（ch15） |
| 引擎版本 | DuckDB 自报版本 | Pebble 编译器版本 |
| TOCTOU | ✅ 同 | ✅ 同 |

`cmd_run_native` 的执行链：

```text
canonical.hir → 反序列化 → Hir → 哈希核对(manifest.hir_hash)
  → lower_to_physical → PhysicalPlan → 读 CSV → execute_plan → 输出
```

关键点：**输入是 canonical.hir**（审计工件），不是 `plan.sql`——native 后端消费的是 HIR 本身；这与 native/JIT/AOT 的读取路径一致，也沿用了原独立 verifier 的读取接口。

### 实时差分：两条独立代码链的实时比对

ch15 的差分用**已知值**（硬编码预期结果）。本章升级为**实时差分**：

```rust
// 同一 build 目录，两个后端各自执行
let duck_out = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
let native_out = cmd_run_native(&out).expect("native run");

// 实时逐行比对
for (i, (d, n)) in duck_lines.iter().zip(native_lines.iter()).enumerate() {
    for (j, (df, nf)) in d_fields.iter().zip(n_fields.iter()).enumerate() {
        assert_eq!(df, nf, "行 {} 字段 {} 不一致", i, j);
    }
}
```

实际输出（测试的 `--nocapture` stderr）：

```text
DuckDB 输出:
c2,2,12000
c6,1,11000

native 输出:
c2,2,12000
c6,1,11000
```

**逐行逐字段一致**。语义封闭红线的终极验证：同一 HIR、两条完全独立的执行路径（SQL 守卫 vs Rust 解释器）、相同结果。

### 一个输出格式的小坑

第一版 native 输出是 `Str("c2"),I64(2),I64(12000)`——`{:?}` Debug 格式。差分立刻抓到不一致。修复为 `render_value`（原始内容，不带 Debug 包装）——**差分测试的价值在于抓到你没想到的差异**。

## 跑起来

```powershell
# DuckDB 路径（默认）
cargo run -p pebble-driver -- run examples/target/pebble/00_m0_revenue

# native 路径（ch16 新增）
cargo run -p pebble-driver -- run examples/target/pebble/00_m0_revenue --backend native

# 实时差分（需 duckdb）
cargo test -p pebble-driver --test realtime_diff -- --nocapture
```

## 诚实边界

- **HashJoin 仍未实现**：M0 demo 不含 join；`--backend native` 对含 join 的流水线会报错（诚实拒绝，不静默跳过）；
- **单数据源**：native 路径读取第一个有 `data_file` 的源——多源（join 右表）未处理；
- **无 f64 预检**：DuckDB 路径有 RUN-001 预检（数据含 NaN/∞ 拒绝）；native 路径的 CSV 解析器已过滤非有限值；
- **receipt 的 submitted_artifact_hash 用 hir_hash**：与 DuckDB 路径的 artifact_hash 含义不同（输入是 HIR 不是 SQL），`verify` 暂不区分——多后端 receipt 语义是后续设计题。

## 练习

1. **多源读取**：改造 `cmd_run_native` 支持从 manifest.dataset_identities 读取多个数据文件（join 的左右表各一个）。
2. **receipt 后端标识**：核验时检查 `receipt.actual_engine.name` 与 manifest 的 backend 一致——`native-rust` 与 `duckdb-sql` 的 receipt 应走不同的核对路径。设计这个分支。
3. **实时差分扩展**：用 `tests/fixtures/codegen/` 的样例（having_demo、cast_demo）做实时差分——cast 和 having 的语义在 native 端正确吗？
