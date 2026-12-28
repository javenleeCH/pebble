# 第 27 章 行级算子进 IR：批函数与列缓冲 ABI

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-mlir/src/batch.rs`、`crates/pebble-runtime/src/batch.rs`（编组）、
> `crates/pebble-mlir/src/jit_engine.rs`（`try_execute_batch`）、
> `crates/pebble-mlir/tests/batch_row_chain.rs`、`crates/pebble-driver/tests/batch_pipeline.rs`。
> 前置阅读：ch19（表达式 JIT）、ch26（表达式全集）。

## 本章目标

把 ch19 立的边界「表达式编译成机器码、**算子控制流在宿主**」往前推一格：
**行循环本身进 IR**（`scf.for`），宿主退到 CSV 解码与缓冲区分配。

- `filter → extend → select` 的行级链编译成一个**批函数**：一次调用处理整批行；
- 列缓冲 ABI（packed i128 行主序），编组在 runtime 侧与 JIT/AOT 共用；
- 形状不匹配时**诚实回退**行式（不静默算错）。

## 为什么：三个探针换来的事实

动手前先写了一个最小探针（`scf.for` + 裸指针 load/store），它换来三条**不看就一定会踩**的事实：

1. **`convert-to-llvm` 不降级 `scf`**——必须先跑 `convert-scf-to-cf`，否则留下
   `unrealized_conversion_cast`，`ExecutionEngine` 直接创建失败。
   ch19 的表达式 IR 纯 arith，所以这条一直用不上；ch27 一进控制流就撞上。
2. **`scf.for` 的归纳变量是 `index` 类型**——算偏移前要 `arith.index_cast`。
3. **`invoke_packed` 的参数是「指向参数值的指针」**——IR 的 `%in: i64` 期望数据地址的
   **整数值**，所以要把数据指针存进一个 i64 变量再传它的地址。传 `Vec` 结构体的地址
   → 访问违例（探针第一版就是这么炸的）。

## 代码走读

### 1）批函数 ABI

```text
func @pebble_batch(%in: i64, %n_in: i64, %ncols: i64, %out: i64) -> i64
  %in   输入列缓冲：packed i128 行主序（n_in × ncols）
  %out  输出列缓冲：packed i128 行主序（容量 n_in × n_out_cols）
  返回  输出行数
```

循环体结构（`scf.for` + `scf.if`）：

```mlir
%cnt = scf.for %i = 0 to %n step 1 iter_args(%o = 0) -> (i64) {
  // 1. 加载被引用的输入列 → field_params（喂给 gen_expr）
  // 2. filter 谓词（内联 ch26 的 gen_expr）→ %keep
  %next = scf.if %keep -> (i64) {
    // 3. extend 绑定（后一个可引用前一个）
    // 4. 输出列求值并写 out[o * n_out + col]
    scf.yield %o+1
  } else { scf.yield %o }
  scf.yield %next
}
```

**生成顺序有个坑**：`gen_expr` 直接 push 到 `cg.lines`，所以 `scf.if` 的开头必须在
生成内容**之前**发出——第一版把 if 开头写在内容之后，生成的是「内容在 if 外」的非法结构。

### 2）列缓冲编组（runtime，单一事实源）

`pebble-runtime/src/batch.rs`：`pack_rows` / `unpack_rows`，packed 编码与 `aot::pack_value`
同一约定（null 标志在高位、i64 零扩展、f64 位模式）。JIT 与 AOT 共用——ch19 的教训是
「编组有两份，差分就保不住 ABI 一致性」。

### 3）命中与回退

`try_execute_batch` 识别「Scan → filter/extend/select 链 → 终端」：

| 形状 | 结果 |
|---|---|
| 链后直接是终端（collect/print/write） | ✅ 走批函数 |
| 链后还有 sort / distinct / join / agg | ↩️ 回退行式（批输出要重新喂回骨架，需裁剪计划） |
| 链里有字符串列 | ↩️ 回退行式（packed 装不下 ptr+len） |
| 没有行级链 | ↩️ 回退行式 |

**回退不报错**——所以必须有测试断言「该命中时确实命中」（`batch_pipeline.rs` 的
`chain_to_terminal_hits_batch_and_matches_duckdb` 断言 `try_execute_batch` 返回 `Some`，
另两个用例断言该回退时返回 `None`）。

## 跑起来

```powershell
# 批函数与解释器逐行对比（4 测：全链 / 空批 / 无 filter / null 传播）
cargo test -p pebble-mlir --features mlir-jit --test batch_row_chain

# 端到端：命中 / 回退 / 与 DuckDB 对拍（3 测）
cargo test -p pebble-driver --features mlir-jit --test batch_pipeline
```

## 诚实边界

- **只覆盖「链后直接是终端」的形状**——链后还有屏障算子时回退行式
  （要裁剪 PhysicalPlan 才能把批输出喂回骨架）；
- **字符串列不进批函数**（packed 装不下 ptr+len）；
- **sort / distinct / join / aggregate 仍在宿主**——它们的控制流不是「行循环」；
- **本轮不是性能优化**：批函数省掉的是每行一次的 FFI 调用与编组，
  但没有做真正的向量化（SIMD）——ch26 规划里的「向量化批处理入口」是它的下一步。

## 练习

1. **链后接屏障**：把批函数的输出写成新的 Scan 结果，裁剪 PhysicalPlan 后喂回骨架，
   让「批 + sort」也能命中；
2. **真向量化**：把行主序缓冲改成列主序，循环体内按列访问——`scf.for` 遍历行、
   表达式按列批量计算，LLVM 更容易做 SIMD；
3. **字符串列的批 ABI**：给字符串列加 `(ptr, len)` 两个平行的 i64 缓冲，
   让含字符串的链也能命中——代价是什么？
4. **AOT 侧接入**：批函数与表达式函数同源（`codegen_batch` 复用 `gen_expr`）——
   让 `aot_compile` 也发射批函数，验证 AOT 路径同样受益。

---

## 下一章

聚合状态机进 IR——分组哈希与累加搬出宿主。
