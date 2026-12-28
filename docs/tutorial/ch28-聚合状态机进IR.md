# 第 28 章 聚合状态机进 IR：开放寻址哈希表在机器码里

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-mlir/src/agg.rs`、`crates/pebble-mlir/src/jit_engine.rs`（`try_execute_agg`）、
> `crates/pebble-mlir/tests/agg_batch.rs`、`crates/pebble-driver/tests/agg_pipeline.rs`。
> 前置阅读：ch19（表达式 JIT）、ch26（表达式全集）、ch27（行级批函数）。

## 本章目标

把 ch19 边界里最后一块大的宿主控制流搬进机器码：**分组哈希与累加**。

- 聚合链（`filter? → HashAggregate`）编译成批函数：开放寻址探测 + 累加器更新全在 IR；
- 宿主退到：读 CSV、分配表与累加器缓冲、解码结果；
- 命中与回退显式验证（回退不报错，不验证就会漏）。

## 为什么状态机必须全在 IR

第一反应是「哈希表留在宿主，IR 回调宿主查表」——**探针证伪了这个方案**：

```rust
#[unsafe(no_mangle)] pub extern "C" fn probe_slot_of(key: i64) -> i64 { ... }
```

IR 里 `func.call @probe_slot_of(...)` → `InvokeFunction` 失败。
原因：`#[no_mangle]` 的函数在 **exe 里不是导出符号**，JIT 的符号搜索器
（`SearchForAddressOfSymbol`）解析不到。ch19 的 `memcmp` 能用，是因为它在
**已加载的 UCRT/libc DLL** 里。

所以宿主只分配缓冲区，**开放寻址探测与累加全部在 IR 里**（`scf.while` + 算术）。

## 代码走读

### 1）ABI 与累加器布局

```text
func @pebble_agg(%in, %n_in, %ncols, %table, %mask, %acc) -> i64
  %table  分组键槽位：每槽 nkeys 个 packed i128，空槽 = 2 << 64
  %mask   槽位数 - 1（容量是 2 的幂，装载因子 ≤ 0.5）
  %acc    累加器：每组 2 × naggs 个 packed i128
```

| 聚合 | 槽 0 | 槽 1 |
|---|---|---|
| `count()` / `count(x)` | 计数 | — |
| `sum(x)` | 累加值 | 是否见过（0/1；**2 = i64 溢出**） |
| `min(x)` / `max(x)` | 当前最优 | 是否见过 |
| `avg(x)` | sum（**恒 f64**） | count |

**空槽标记必须与 null 键可区分**：null 键本身是合法键（null 归一组），
若空槽 = null 标志，null 键的行会把每个空槽都当成「未命中且空」→ 每次新建组。
所以取 `2 << 64`——packed 高位只可能是 0 或 1，2 不可能由任何键产生。

### 2）探测循环（`scf.while`）

状态 `(found, slot, groups)`；每次读槽的 nkeys 个键逐个比较：
全等 = 命中；任一为空标记 = 空槽（新建组）；否则 `(slot + 1) & mask` 继续。

两个第一版踩的坑：

1. **写键与清零累加器必须用 `scf.if is_new` 保护**——无条件写会清掉已有组的累加器；
2. **while 退出时的 slot 是命中的槽，不是下一个槽**——`select(found, %sl2, s_wrap)`。
   第一版 yield 的是 `s_wrap`（下一个槽），累加器写到了隔壁组。

### 3）avg 的 sum 恒为 f64

解释器是 `total += v as f64`——即使参数是 i64 也要先 `sitofp`。
第一版按参数类型走 i64 路径，槽里存整数、解码成 f64 → `7.4e-323`（测试当场抓到）。

### 4）命中与回退

| 形状 | 结果 |
|---|---|
| `Scan → (filter →) HashAggregate → 终端` | ✅ 聚合批函数 |
| 字符串分组键 / 字符串聚合参数 | ↩️ 回退行式 |
| 聚合后还有算子（sort 等） | ↩️ 回退行式 |
| 输入缓冲 | 只含数值/布尔列（字符串列不进 packed） |

**读 CSV 用完整列映射、打包才用过滤后的列**——否则 `read_csv` 的
`field_ids[i] ↔ schema.fields[i]` 配对错位。

## 跑起来

```powershell
# 批函数与解释器逐组对比（5 测：多聚合 / null 跳过 / null 分组键 / avg / filter）
cargo test -p pebble-mlir --features mlir-jit --test agg_batch

# 端到端：命中 / 回退 / 与 DuckDB 和解释器一致（3 测）
cargo test -p pebble-driver --features mlir-jit --test agg_pipeline
```

## 诚实边界

- **字符串分组键/参数不在子集**（packed 装不下 ptr+len）→ 回退行式；
- **只覆盖「聚合后直接是终端」**——聚合后还有 sort 等算子时回退；
- **表容量固定 2 的幂、装载因子 ≤ 0.5**——线性探测不会退化（宿主保证）；
- **聚合输出顺序未定义**（与 SQL 一致）——对拍要排序后比；
- `sum` 的 i64 溢出在 IR 里标成「槽 1 = 2」，宿主读到后**报错**（与解释器一致）。

## 练习

1. **链后接 sort**：把聚合批函数的输出重新喂回骨架（裁剪 PhysicalPlan），
   让「聚合 + sort」也能命中；
2. **真哈希函数**：当前是 `(key * 0x9E3779B97F4A7C15) & mask` 的乘法哈希——
   换成 FNV 或 murmur 的混合步骤，对比冲突率；
3. **字符串分组键**：给分组键加 `(ptr, len)` 平行的键缓冲 + 哈希，
   让字符串键也能命中——代价是什么？
4. **聚合 + having**：`having` 是紧跟聚合的 filter（ch11）——它与聚合批函数怎么合并？

---

## 下一章

sort/take 与输出格式化；排序内核先走 runtime 调用（诚实标注）。
