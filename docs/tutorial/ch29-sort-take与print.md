# 第 29 章 sort/take 接入批函数与 print 落 stdout

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-mlir/src/batch.rs`（`sort_keys`）、`crates/pebble-runtime/src/batch.rs`
> （`unpack_rows` 的 `row_width`）、`crates/pebble-mlir/src/jit_engine.rs`（宿主排序 + take）、
> `crates/pebble-driver/src/lib.rs`（print 落 stdout）、`crates/pebble-driver/tests/batch_pipeline.rs`。
> 前置阅读：ch27（行级批函数）、ch28（聚合状态机与「IR 回调 Rust 不可行」）。

## 本章目标

1. 把 ch27 的「链后直接是终端」放宽到 **链 → sort → take → 终端**：排序键在 IR 里算，
   排序内核在宿主；
2. `print` 终端真落 stdout（此前 ≡ collect，只进摘要）；
3. 修掉过程中暴露的**输出列类型解码**问题。

## 为什么排序内核留在宿主

ch28 的探针已经证伪「IR 回调 Rust 函数」：`#[no_mangle]` 的函数在 exe 里不是导出符号，
JIT 的符号搜索器解析不到。排序要么**全在 IR**（自己实现排序算法），要么**在宿主**。

本章选后者——理由是**代价与收益不对称**：

- 排序键的**计算**是表达式，ch26 已经能内联进 IR（这是大头）；
- 排序算法本身是「比较 + 交换」的控制流，写进 IR 要处理稳定性、nulls last、
  多键、desc——几百行 IR 文本换不来可读性，也换不来性能（宿主用 `sort_by` 的稳定排序）；
- 宿主的排序是**一次** O(n log n)，批函数的收益（省掉每行 FFI 调用）不受影响。

所以分工：**键在 IR（随行批量算出）、排序在宿主、take 在宿主**。

## 代码走读

### 1）排序键列：输出缓冲末尾追加

```rust
pub struct RowChain {
    // ...
    /// ch29：排序键（表达式, desc）——输出列**末尾追加**，宿主据此排序
    pub sort_keys: Vec<(THirExpr, bool)>,
}
```

批函数生成时，排序键与业务列**同批**求出（循环体内多写几列）——一次调用就把
业务列和排序键都算好，宿主拿到的是「已经带键的行」。

### 2）一个必须记住的偏移陷阱

输出缓冲的行宽是 `ncols_out`（业务列 + 排序键列），但解包只取业务列——
`unpack_rows` 原先按 `fids.len()` 算行偏移，**遇到排序键列就错位**：

```rust
pub fn unpack_rows(buf, n_rows, fids, types, row_width: usize)
// 偏移按 row_width 算；fids/types 只描述要取的前几列
```

第一版的症状很怪：id 列读出了 amount 的值（`[150, 2]` 而非 `[4, 2]`）——
因为少算了每行末尾的排序键列宽。

### 3）宿主排序与 take

```rust
// 逐键比较、nulls last、desc 反转、稳定排序（与 exec.rs 的 Sort 同语义）
keyed.sort_by(|a, b| { /* sort_compare */ });
// take 在排序之后（顺序不能反）
if let Some(n) = take_n { rows.truncate(n.max(0) as usize); }
```

`sort_compare` 与 `exec::compare_values` 同一语义（null 最大 = nulls last），
跨类型不 panic（按 Debug 串稳定排序）——批函数里不该出现跨类型，但**不 panic** 是底线。

### 4）print 落 stdout

```rust
CanonicalTerminalOptions::Print => {
    let csv = pebble_runtime::render_csv_duckdb(&native);
    print!("{csv}");                     // 含表头，与 write 同一套渲染规则
    Some(format!("print → stdout（{} 行）", native.rows.len()))
}
```

受控终端效应：计算核心不打印，宿主层负责——与 ch24 的 write 同一分工。

### 5）顺带修的：输出列类型解码

批函数输出列的 fid 是 extend/投影分配的**新 id**，不在 schema 里——
按 schema 取类型会 fallback 成 i64，**f64 被解成位模式、bool 被解成 0/1**
（测试当场抓到：`15.0` 变成 `4624633867356078080`）。

修法与 ch28 的分组键同源：**类型取自表达式的静态类型**。

## 跑起来

```powershell
# 批函数 + sort + take（4 测：命中 / take 在 sort 后 / 字符串回退 / 与 DuckDB 一致）
cargo test -p pebble-driver --features mlir-jit --test batch_pipeline

# 语义矩阵（验证类型解码修复没有回归）
cargo test -p pebble-driver --features mlir-jit --test semantics_matrix
```

## 诚实边界

- **排序内核在宿主**——这是刻意的分工（见上），不是没做完；
- **排序算法不进 IR**：IR 里没有稳定排序的原生 op，自己实现要处理稳定性与 nulls last；
- **distinct / join 仍回退行式**——它们的控制流不是「行循环 + 排序」；
- **聚合后接 sort 仍回退**（ch28 的聚合批函数只覆盖「聚合后直接是终端」）；
- **print 与 write 的输出格式相同**（都是 CSV），print 多了表头——与 DuckDB 的 `-csv` 一致。

## 练习

1. **IR 排序**：用 `scf.while` + 插入排序实现一个 IR 内的稳定排序（键列已在缓冲里），
   与宿主 `sort_by` 对拍——IR 版本的可读性如何？
2. **take 推进 IR**：把 `take(n)` 变成批函数的循环上界（`scf.for %i = 0 to min(n_in, n)`），
   省掉宿主截断——但要注意「take 在 sort 之后」的顺序；
3. **聚合后接 sort**：让 ch28 的聚合批函数也支持链后 sort（排序键取分组键或聚合值）；
4. **distinct 的批函数**：distinct 是「分组但只保留一行」——能复用 ch28 的开放寻址表吗？
   代价是什么？

---

## 下一章

`pebble compile` 命令与证据链收口——compile.json、exe 内嵌计划哈希、`run --backend aot`、receipt 记 `aot`。
