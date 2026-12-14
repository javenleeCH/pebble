# 第 26 章 表达式全集 IR 编码：i64 算术、f64、if 与 cast 全进机器码

> 对应文件：`crates/pebble-mlir/src/jit_expr.rs`、`crates/pebble-runtime/src/aot.rs`（编组）、
> `crates/pebble-driver/tests/semantics_matrix.rs`。
> 前置阅读：ch18（packed-i128 ABI）、ch19（JIT 接入）、ch23（语义边界矩阵——本章的验收网）。

## 本章目标

把 ch19 诚实边界清单里「表达式」这一层**搬空**：

| 之前不支持 | 本章之后 |
|---|---|
| Sub / Mul / Div / Mod | ✅ checked-null（溢出与除零 → null） |
| Negate | ✅ MIN 取负溢出 → null |
| f64（字段/字面量/运算/比较） | ✅ 位模式走 packed ABI |
| if | ✅ 三态条件 select |
| cast | ✅ i64 ↔ f64（取偶取整 + 越界 null） |

仍不在子集里：**字符串结果**（packed 装不下 ptr+len）、**string ↔ 数字的 cast**（需要运行时解析）。

## 为什么不用新 ABI

f64 的 null 标志 + 64 位值，装进 packed i128 绰绰有余：

```text
packed = (null标志 << 64) | 低 64 位
         i64  → 低 64 位是整数值
         f64  → 低 64 位是**位模式**（arith.bitcast i64 ↔ f64 往返）
```

所以编组只加两行（`f.to_bits()` / `f64::from_bits`），IR 侧不新增参数槽。
ch19 立的规矩是「编组只有一份」——JIT 与 AOT 共用 `pack_value`/`unmarshal`，
f64 自然同时对两条路径生效。

## 代码走读

### 1）i64 checked 算术全集

四种运算的溢出判据各不相同，**取自 Rust `checked_*` 的语义**：

| 运算 | 判据 |
|---|---|
| Sub | `(a ^ b) & (a ^ r) < 0`（操作数异号且结果与被减数异号） |
| Mul | **i128 精确相乘**后查值域（i64×i64 不溢出 i128）——比 `mulhi` 的符号处理更不容易错 |
| Div / Mod | 除零；以及 `MIN / -1`（i64 唯一的除法溢出点） |

**除/模必须先保护再算**：`arith.divsi` 对 0 与 `MIN/-1` 是 UB/trap——
先把除数 `select` 成 1，算完再把结果 `select` 成 0，最后把 flag 置上。
ch23 的矩阵（MIN/-1、MIN%-1、除零）就是这一段的验收网。

### 2）f64：非有限、除零、零规范化

```mlir
%a = arith.bitcast %va : i64 to f64
%r = arith.mulf %a, %b : f64
// 有限 ⟺ (r < +inf) && (r > -inf)；NaN 两者皆 false
// 零规范化：cmpf oeq 对 -0.0 与 +0.0 都是 true → select 成 +0.0
```

与解释器（`finite_or_null` + 显式除零检查 + `norm_zero`）逐条对应。

### 3）一个值得记住的顺序陷阱

f64 分支最初被放在 i64 算术分支**之后**——结果 f64 的 Mul/Div/Sub/Add 全被 i64 分支截走，
**位模式被当整数相乘**：`1.5 * 10.0` 变成两个位模式相乘（溢出）→ 非有限检查 → null。
测试当场抓到（`fmul` 全是 NULL、值乱成 `5e-324`）。

**教训**：当两个类型共用同一 ABI 表示时，**判别必须最先做**——否则「按表示解释」
会把另一种类型的值算错，而且不报错。

### 4）if 与 cast

`if` 是纯表达式（Pebble 无副作用）：两支都求值，`arith.select` 取一。
条件仅 `true` 走 then——`false` 与 `null` 都走 else（规范的三态条件）。

`cast` 的两条纯 IR 路径：
- i64 → f64：`arith.sitofp`
- f64 → i64：`math.roundeven`（**在 math 方言**，arith 没有）+ 值域检查（越界 → null）；
  `arith.fptosi` 对越界值是 UB，所以先 `select` 到 0 再转。

## 跑起来

```powershell
# 语义矩阵三方对拍（含机器码）——本章的验收网
cargo test -p pebble-driver --features mlir-jit --test semantics_matrix

# 6 个用例：Kleene 9 格 / i64 算术全集 / f64 / if+cast+Negate / distinct ×2
```

## 诚实边界

- **字符串结果仍不支持**：`extend({ x = "literal" })` 这类绑定在 JIT 下显式拒绝
  （ch24/ch25 已把报错从「一段内部 IR 文本」改成一句人话）；
- **string ↔ 数字的 cast 不支持**：需要运行时解析（严格文法），不在纯 IR 子集里；
- **聚合调用仍在宿主**：表达式里的 `sum(...)` 由骨架的聚合状态机处理；
- **if 不短路**：两支都求值——Pebble 表达式无副作用，语义上等价；
- **AOT 侧同步受益**：`pack_value`/`unmarshal` 是 JIT 与 AOT 共用的一份编组，
  f64 的位模式往返对两条路径同时生效（AOT 的表达式编译与 JIT 同源）。

## 练习

1. **Mul 的另一种实现**：用 `arith.mului_extended`（返回 lo/hi）替代 i128 中转，
   对比生成的 IR 文本与可读性；
2. **f64 取模的语义**：`arith.remf` 降级到 LLVM `frem`（fmod 语义）——
   验证它与 Rust `%` 在负数上的一致性（`-7.5 % 2.0`）；
3. **字符串结果 ABI**：设计一个「返回 (ptr, len) 两槽」的 ABI 变体，
   让 `extend({ x = "a" + "b" })` 能进机器码——代价是什么？
4. **向量化入口**：ch26 的规划里还有「向量化批处理入口 ABI」——把 packed ABI
   从「一行一调用」改成「一列一批」，表达式编译要改什么？

---

## 下一章

行级算子进 IR——scan/filter/extend/select 变 `scf.for` 列式批循环，runtime 退到 CSV 解码与分配器。
