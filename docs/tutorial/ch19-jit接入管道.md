# 第 19 章 JIT 接进执行管道（M4）：`--backend native-jit` 与三方闭环

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-mlir/src/{jit_expr,exec}.rs`、`crates/pebble-driver/src/lib.rs`、
> `crates/pebble-mlir/tests/jit_pipeline.rs`、`crates/pebble-driver/tests/realtime_diff.rs`。
> 前置阅读：ch15（解释器与差分）、ch16（native 落地）、ch18（checked-null 机器码）。

## 本章目标

1. 把 ch18 的 JIT 从测试里解放出来：demo 的**每一个真计算表达式**（两个谓词）跑 MLIR 机器码；
2. 算子骨架只写一次：`ExprEngine` trait 让解释器与 JIT 共用同一个 `execute_plan`；
3. 三方闭环：DuckDB ≡ 解释器（ch16）+ 解释器 ≡ 机器码（本章）⇒ **DuckDB ≡ 机器码**；
4. `pebble run --backend native-jit` 落进 CLI 与证据链（receipt 记录 `native-jit`）。

## 为什么必须动骨架，而不是另写一个执行器

ch18 结束时机器码只活在单测里。把它接进管道的最省事写法是复制 `exec.rs`、把 `eval_expr` 换成 JIT 调用——那是**第二条算子骨架**：分组/排序/去重的逻辑从此每改一处要改两处，差分保不住骨架本身的一致性。

本章的选择是把骨架参数化：

```rust
pub trait ExprEngine {
    fn eval(&self, expr: &THirExpr, row: &Row) -> Result<Value, String>;
}

pub struct InterpreterEngine;      // ch15：树遍历，一切的基准
#[cfg(feature = "mlir-jit")]
pub struct JitEngine { cache: RefCell<HashMap<usize, Arc<JitExpr>>> }  // 编译一次调用多次

pub fn execute_plan_with<E: ExprEngine>(engine: &E, plan, csv) -> Result<NativeResult, String>
pub fn execute_plan(...)      = execute_plan_with(&InterpreterEngine, ...)   // ch15 语义不变
pub fn execute_plan_jit(...)  = execute_plan_with(&JitEngine::new(), ...)    // ch19
```

差分测试于是有了新形态：**同一个骨架跑两遍，只换引擎**——骨架若有分歧，两边一起错；
两边的分歧只能在引擎里。纯字段引用（分组键/投影/排序键）是行取值，无计算可编——
`eval_field_or` 让两种引擎在字段引用上共用同一短路。

## 代码走读

### 1）jit_expr.rs：THirExpr → MLIR 文本编译器

ch18 手写了一段 IR；本章把它泛化成编译器，约定三条：

**一切数值/布尔都是 packed i128**——`(null标志 << 64) | 零扩展值位`（ch18 的 ABI）。
字符串例外：`(ptr: i64, len: i64)` 两参数传递，**null ⟺ len < 0**。

**字符串字面量不嵌 IR**。在 IR 里嵌字符串常量需要 `llvm.mlir.global` + `addressof`
（LLVM 方言的全局地址机制）——为了「IR 保持纯 arith/func 方言、全程可被
convert-to-llvm 一把降级」的简单性，字面量由**宿主作为额外参数**传入。字面量本体挂在
`JitExpr` 上保活，调用期间指针有效。

**字符串相等 = `memcmp` + 长度核对**。`func.func private @memcmp(...)` 外部声明 +
`func.call`——MLIR 的 ExecutionEngine 默认装了当前进程的符号搜索器，UCRT/glibc 的
memcmp 直接可解析，不需要 register_symbol。长度必须另比：memcmp 只看了前 min 字节。
安全细节：任一 null 时比较长度强制为 0（min(len) 可能是 -1，传给 memcmp 是灾难）。

Kleene `&&` 的 IR 惯用法（`Or` 对偶）：**定义性值吸收 null**。a 为定义性 false ⟺
flag==0 且 val==0——此时结果为 false，即使另一侧是 null：

```mlir
%absorb_a = andi(not(fa), not(va)) : i64    ; a 是定义性 false
%absorb_b = andi(not(fb), not(vb)) : i64
%val      = andi va, vb : i64
%flag     = select %any_absorb, c0, (fa or fb) : i64
```

九行真值表（T/F/N × T/F/N）逐格可验：F∧N=F、T∧N=N、N∧N=N——P0 的 Kleene 三值
逻辑全部活在几条整数指令里。

### 2）差分抓出的两个真 bug

**同一个坑踩两次**：`arith.zexti` 不存在——MLIR 的零扩展叫 `extui`，zexti 是 LLVM IR
的名字。ch18 修过一次，ch19 在新文件里又写出来。教训升级：这类「方言名漂移」已经写进
helper 的注释，下次直接抄 helper。

**符号扩展吞 null 标志（第二个真 bug）**：宿主编组 `pack_value` 里写了
`*x as u128 as i128`——Rust 的 `i64 as u128` 是**符号扩展**，`i64::MIN` 的高 64 位全 1，
负数金额全部被编组成 null。最险的是：**两个整管道差分测试都没抓到**——orders.csv 里
唯一的负金额行 status 是 refund，`&&` 的定义性 false 把它吸收了，两引擎碰巧同错同对。
抓它的是逐行细粒度测试（`m0_filter_predicate_row_by_row`）：给 `paid` 配一个 MIN 金额，
解释器说 true、机器码说 false，当场暴露。修复一行：`*x as u64 as u128`（先截位再零扩展）。
**结论**：管道级差分证明「结果一致」，表达式级差分才能证明「路径一致」——两者都要。

### 3）CLI 与证据链

`pebble run <dir> --backend native-jit`（需要 `--features mlir-jit` 构建，缺 feature 时
诚实报错不静默降级）。receipt 的 `actual_engine.name` 记录 `native-jit`——证据链如实
记载「本次执行者是 MLIR 机器码」。执行输入仍是 canonical.hir + TOCTOU 数据哈希核对，
与 DuckDB/native 路径共用同一套审计面。

## 跑起来

```powershell
$env:LLVM_CONFIG_PATH = "D:\codespace\pebble\tools\llvm\install\bin\llvm-config.exe"
cargo build --release -p pebble-driver --features mlir-jit --locked

pebble run examples/target/pebble/00_m0_revenue --backend native-jit
#   c2,2,12000 / c6,1,11000 —— 与 DuckDB、与解释器逐行一致
```

CI：mlir gate 现在跑 `cargo test -p pebble-mlir --features mlir-jit` +
`cargo test -p pebble-driver --features mlir-jit --test realtime_diff`——机器码差分
（`jit_pipeline.rs` 3 测 + `DuckDB vs JIT` 端到端）在 ubuntu（apt MLIR）和
windows（CI 预编译包）都是门禁。

## 诚实边界

- **表达式子集**：Field(i64/bool/str)、Int/Bool/Str 字面量、i64 比较、Kleene And/Or、
  Not、IsNull、checked Add。f64、Sub/Mul/Div、cast、if、Negate 不支持——JIT 引擎对
  它们显式报错（不静默回退）；模板就位，ch20 逐个补；
- **聚合状态机在宿主**：sum/min/max/count 的分组与累加是算子骨架的一部分（host Rust），
  被编译成机器码的是**行级表达式**（谓词、extend 绑定、聚合参数）——这与主流引擎的
  codegen 边界一致（表达式编译、算子控制流在宿主）；
- **每行编组**：字段 → packed i128 的编组/解包逐行发生（BTreeMap 查行 + i128 打包），
  没有向量化批处理——性能还不是这一章的故事；
- **非 feature 构建不含 JIT**：默认二进制的 `--backend native-jit` 明确报错；
  v0.2.0 Release 的三平台包走的是解释器 native 路径。

## 练习

1. **checked-sub**：减法溢出惯用法 `(a^b) & (a^r) < 0`（r 是差）编进 jit_expr，
   表达式级差分对拍 `i64::MIN - 1`；
2. **f64 通路**：给 F64 字段设计 packed 表示（低位是位模式还是数值？finite 检查放
   编组还是放 IR？），`score > 1.0` 走通；
3. **谓词批处理**：把 VectorFilter 从逐行 invoke 改成一次编组 1024 行的参数数组
   （接口不变，语义不变，测量差分时间变化）；
4. **三向同跑**：写一个测试同时跑 DuckDB、解释器、JIT 三引擎并两两断言——
   把三方闭环写进一个测试函数而不是三个。

---

## 下一章

P0 表达式全集的 IR 编码（Sub/Mul/Div、f64 finite、cast）+ 向量化批处理——
把「诚实边界」清单逐项搬空，M4 语义闭环收官。
