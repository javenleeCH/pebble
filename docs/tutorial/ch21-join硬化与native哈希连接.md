# 第 21 章 join 硬化与 native HashJoin（M4）：DAG 执行与第五个硬化发现

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-hir/src/physical.rs`、`crates/pebble-runtime/src/exec.rs`、
> `crates/pebble-mlir/tests/{physical_dag,join_differential}.rs`、
> `crates/pebble-driver/tests/realtime_diff.rs`（join 三方差分）。
> 前置阅读：ch15（解释器）、ch16（native 落地）、ch19（JIT 接进管道）。

## 本章目标

1. 让 join 在**三条执行路径**（DuckDB / 解释器 / MLIR 机器码）上都可信——join 此前在 native 端是「诚实报错」；
2. 修掉为实现 join 而暴露的**物理计划 id 退化 bug**（DAG 的前提）；
3. 把 join 硬化过程里抓到的**四个语义分叉**逐个修掉（CSV null、别名投影……）；
4. 建立 join 的四层测试网：DAG 结构回归 / 表达式级差分 / 端到端三方差分 / 手算期望值。

## 为什么 join 是「硬化」而不是「加功能」

join 在 parser、semantics、HIR、canonical 序列化、DuckDB codegen、预算模型里**早就存在**——但从没有被端到端验证过：native 端直接返回「尚未实现」，DuckDB 端只有零星的证据链测试。v0.1.1 清单里的「join 硬化」指的是这件事：不是让它「能跑」，而是让它**在每条路径上都被证明语义一致**。

真正动手后才发现，硬化 join 会牵出四个此前没人碰过的角落——本章一半篇幅是这些发现。

## 代码走读

### 1）前置修复：物理计划的 id 退化成 0

`physical_walk` 在**递归子节点之前**取 `physical_id = ops.len()`：

```rust
fn physical_walk(hir, node_id, ops) -> u32 {
    let physical_id = ops.len() as u32;      // ← 子节点还没 emit！
    match node {
        HirNode::Transform { base, kind } => {
            let input = physical_walk(hir, base.inputs[0], ops);   // 子树在这里 emit
            ops.push(VectorFilter { id: physical_id, input, .. });  // id 却是入口时的值
        }
        ...
    }
    physical_id
}
```

实证（探针 dump M0 计划）：

```text
plan.root = 0
  ops[0] Scan       id=0 -
  ops[1] Filter     id=0 in=0
  ops[2] Aggregate  id=0 in=0      ← 全部 0
  ...
```

线性链上 id/input/root **全部退化成 0**——执行器只是靠「push 顺序 + 单线程状态」硬撑。
join 是第一个需要「按 id 取两个输入」的算子，这个 bug 必须先修：

```rust
// 修复：id 在子节点全部 emit 之后取（此时 ops.len() 才是本算子的下标）
let input = physical_walk(hir, base.inputs[0], ops);
let right = match kind { TransformKind::Join {..} => physical_walk(hir, base.inputs[1], ops), _ => 0 };
let id = ops.len() as u32;
ops.push(...);
id
```

`tests/physical_dag.rs` 把这个不变量钉住：id 唯一且等于下标、每个输入都指向**更早**的算子、root 是终端、join 的左右子树**不相交**（真 DAG 而非共享子图）。

### 2）骨架从「顺序线程」改为「按 id 索引」

ch19 的执行器把一个 `(rows, columns)` 状态顺着 `plan.operators` 顺序往下传——对线性链成立，对 DAG 是错的（左子树和右子树会共用同一份状态）。改为：

```rust
let mut results: Vec<Option<(Vec<Row>, Columns)>> = vec![None; plan.operators.len()];
for op in &plan.operators {            // 拓扑序（子先于父）
    let out = match op {
        Scan { schema, locator, .. } => read_csv(sources.get(locator)?...),
        VectorFilter { input, pred, .. } => { let (mut rows, cols) = take_result(&mut results, *input)?; ... }
        HashJoin { left, right, on, .. } => {
            let (l_rows, l_cols) = take_result(&mut results, *left)?;
            let (r_rows, r_cols) = take_result(&mut results, *right)?;
            hash_join(engine, &l_rows, &l_cols, &r_rows, &r_cols, on)?
        }
        ...
    };
    results[id] = Some(out);
}
let (rows, columns) = take_result(&mut results, plan.root)?;
```

`take_result` 取走结果（每个算子只被消费一次）——借用检查天然保证「不重复消费、不读到未计算的输入」。

数据源从「单个 csv 文本」改为 **`HashMap<locator, csv>`**（Table 的路径 / MemoryTable 的名字）。单源便捷入口 `execute_plan(plan, csv)` 保留，但它现在**诚实检查**：计划里必须恰好一个 Scan，多源时直接报错让你用 `execute_plan_sources`。

### 3）HashJoin：两级实现

语义与 DuckDB 的 `INNER JOIN … ON` 对齐：**`on` 求值为 `true` 的行对保留，`false` 与 `null` 都丢弃**。

```text
1. 等值键提取：on 的顶层 AND 合取项里形如 Field(l) == Field(r)
   （一侧属左、一侧属右）的项 → 哈希键；build 右表建索引，probe 左表查候选
2. 全谓词复核：候选行对**合并后重新求值整个 on**——
   多出来的非等值合取项、以及提取不到等值键的情形（退化为嵌套循环）都靠它保底
```

两条关键纪律：
- **null 键永不匹配**：`NULL = NULL` 是 null 不是 true。build 阶段任一键分量为 null 的行不入桶，probe 阶段同理直接跳过；
- **正确性不依赖提取**：提取只是加速，语义完全由「全谓词复核」决定——所以非等值 join 也能正确工作（只是慢）。

合并行 = 左行 + 右行（FieldId 每源独立分配，`lower_source` 用 `fresh_field()`，所以两侧 id 不冲突）。

### 4）硬化抓到的四个语义分叉

| # | 发现 | 根因 | 修复 |
|---|---|---|---|
| 1 | **null 键竟匹配 null 键** | native CSV 解析把空单元读成 `Str("")`，DuckDB 默认读成 NULL | `parse_csv` 记录「是否加引号」：**未加引号的空单元 = NULL**，加引号的 `""` = 空串 |
| 2 | **带别名的 select 投影静默变 NULL** | `Project` 只按 fid 拷贝已有值，不求值投影表达式；语义层对「有 as」的项分配**新** id | 投影改为求值 `expr` 写入 `output`（纯字段引用走 `eval_field_or` 短路） |
| 3 | select 同时取 `a.id` 和 `b.id` 被拒 | 这是**正确**行为（SCH-003 输出名唯一），测试写法问题 | 测试改用 `b.id as bid` |
| 4 | 物理计划 id 全是 0 | `physical_walk` 在递归前取 id | 见 §1 |

第 1、2 条都是**真分叉**：此前没有任何测试覆盖「可空字符串列的 CSV null」和「带别名的 select」，所以 M0 demo 一路绿到今天。第 1 条尤其险——只有 join 的 null 键用例会踩到它。

### 5）四层测试网

| 层 | 文件 | 断言 |
|---|---|---|
| DAG 结构 | `physical_dag.rs` | id 唯一=下标、输入指向更早算子、root 是终端、join 子树不相交 |
| 表达式/管道差分 | `join_differential.rs`（10 用例） | 手算期望值 **且** 解释器 ≡ JIT |
| 端到端三方 | `realtime_diff.rs::join_duckdb_vs_native_backends` | DuckDB ≡ 解释器 ≡ 机器码（含 null 键、重复键、别名投影） |
| 语义边界 | 同上 | null 键两侧互不匹配、c2 重复键 2×2、c9 无匹配 |

用例覆盖：等值 i64 键 / 字符串键（前缀不算等）/ null 键 / 重复键笛卡尔 / 空右表 / 非等值（嵌套循环）/ 等值+非等值混合 / 复合键 / ON 求值为 null 丢弃 / join 后接聚合。

## 跑起来

```powershell
# native 的 join（此前是报错）
pebble run <build_dir> --backend native          # 解释器
pebble run <build_dir> --backend native-jit      # 机器码（需 --features mlir-jit）

# 四层测试
cargo test -p pebble-mlir --test physical_dag
cargo test -p pebble-mlir --test join_differential
cargo test -p pebble-driver --test realtime_diff join_duckdb   # 需 duckdb CLI
```

实测（端到端三方对拍，5 行与手算一致）：

```text
DuckDB:  1,Alice,A / 2,Bob,B / 2,Carol,B / 3,Bob,B / 3,Carol,B
native:  1,Alice,A / 2,Bob,B / 2,Carol,B / 3,Bob,B / 3,Carol,B
JIT:     1,Alice,A / 2,Bob,B / 2,Carol,B / 3,Bob,B / 3,Carol,B
```

## 诚实边界

- **只有 inner join**：左外/右外/全外/半连接都没有——语义层就没定义，本章不发明；
- **等值键提取只认顶层合取项**：`Field(l) == Field(r)` 的直接形式；`(a.x + 1) == b.y` 这类表达式键提取不到 → 退化为嵌套循环（正确但 O(n·m)）；
- **join 输出顺序未定义**：与 SQL 一致——两条路径都靠测试里的 `sort` 对齐；
- **聚合状态机仍在宿主**：被编译成机器码的是行级表达式，join 的 build/probe 循环是 Rust（与主流引擎的 codegen 边界一致）；
- **CSV 解析器仍是极简版**：无嵌套引号、无内嵌换行、无转义——生产数据需要换 `csv` crate（null/引号规则已在测试里钉住，替换时不至于静默漂移）。

## 练习

1. **左外连接**：给语义层加 `.join_left(...)`（语义层、canonical 标签、DuckDB `LEFT JOIN`、native build/probe 都要动）——体会「加一个语义」比「加一个算子」贵多少；
2. **键提取器一般化**：把 `equi_keys` 扩展到识别 `Field(l) == Literal` 与算术表达式键（需要对表达式做规范化），并给 `hash_join` 加一个「提取失败」的诊断计数器；
3. **多路 join**：`a ⋈ b ⋈ c`——physical_walk 的 post-order 已经支持，验证 `physical_dag` 的子树不相交断言在三路下仍成立；
4. **join 预算**：预算模型里 join 是唯一的乘法算子（`budget.rs`）——写一个测试断言「native 执行的实际行数 ≤ 静态预算上界」，把 ch13 的承诺和本章的执行接起来。

---

## 下一章

P0 表达式全集的 IR 编码（Sub/Mul/Div、f64 finite、cast）+ 向量化批处理——把 ch19 诚实边界清单逐项搬空。
