# 第 18 章 JIT 执行与机器码差分（M4）：从 IR 对象到 checked-null 机器码

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-mlir/src/jit.rs`（`CheckedAddJit`、`CHECKED_ADD_MLIR`）。
> 前置阅读：ch14（MLIR 文本）、ch15（解释器与差分）、ch17（melior IR 对象）。

## 本章目标

1. 走完「MLIR 文本 → IR 对象 → LLVM 方言 → 机器码 → 执行」的最后一公里；
2. 把 P0 的 checked-null 语义（i64 溢出 → null）**编码进 IR 本身**，而非留给宿主语言兜底；
3. **机器码与解释器全量对拍**：边界 + 1024 组确定性模糊，P0 语义封闭到机器码层；
4. 用「编译一次、调用多次」的 API 形态证明 JIT 的性能价值（测试耗时 20s → 0.17s）。

## 为什么必须把语义编码进 IR

ch17 结束时我们有 IR 对象，但没有人执行它。执行的第一反应可以是「把值传回来、在 Rust 里检查溢出」——那是解释器的思路，等于把 JIT 当远程函数调用，P0 语义仍然只活在解释器里。真正的问题（ch14 遗留的「null 传播 SSA 守卫」）是：**溢出检测和 null 表示必须成为机器码的一部分**，否则换一个执行器就换一种语义——P0 的可移植性承诺作废。

本章的答案分两层：

**溢出检测在 IR 里**——xor-符号位惯用法：`(sum^a) & (sum^b) < 0` 当且仅当加法溢出。四个 `arith` op（`xori`、`andi`、`cmpi slt`、`select`）就把「溢出 → null」编译进了数据通路。

**null 的物理 ABI**——`(flag, value)` 对打包进 i128：高 64 位是 null 标志，低 64 位是值。ch14 文本里的 `!pebble.opt<i64>` 是类型层的占位；到了机器码层，「可空 i64」就是这个 16 字节的对。这也是 `invoke_packed` 单 result 槽约束下的自然解——不需要多返回值 ABI。

## 代码走读

### 1）checked-add 的 MLIR 文本（`CHECKED_ADD_MLIR`）

```mlir
func.func @checked_add(%a: i64, %b: i64) -> i128
    attributes { llvm.emit_c_interface } {        // invoke_packed 的调用约定
  %c0 = arith.constant 0 : i64
  %sum = arith.addi %a, %b : i64
  %xa = arith.xori %sum, %a : i64                // 溢出惯用法开始
  %xb = arith.xori %sum, %b : i64
  %bad = arith.andi %xa, %xb : i64
  %ovf = arith.cmpi slt, %bad, %c0 : i64         // 符号位=1 ⟺ 溢出
  %val = arith.select %ovf, %c0, %sum : i64      // 溢出 → 值置 0（null 语义）
  %valw = arith.extui %val : i64 to i128         // 值零扩展进低位
  %flagw = arith.extui %ovf : i1 to i128         // 标志左移进高位
  %c64 = arith.constant 64 : i128
  %shifted = arith.shli %flagw, %c64 : i128
  %res = arith.ori %shifted, %valw : i128
  return %res : i128
}
```

一个用血换来的细节：**值必须零扩展（`extui`）**。第一版用了 `extsi` 符号扩展——负值的高 64 位全是 1，正好淹没 null 标志位，`(i64::MIN + 0)` 这种完全合法的加法被误判成 null。差分测试当场抓住（「解释器非 null，但 JIT 给了 null」）。这行注释现在写在源码里。

两个 MLIR 方言细节：零扩展叫 `extui` 不是 `zexti`（那是 LLVM IR 的名字）；`Module::parse` 在 melior 0.30 返回 `Option` 不是 `Result`。

### 2）`CheckedAddJit`：编译一次，调用多次

```rust
pub struct CheckedAddJit {
    engine: melior::ExecutionEngine,   // 无生命周期参数——自持有
}

impl CheckedAddJit {
    pub fn new() -> Result<Self, String> {
        let context = create_context();
        let mut module = Module::parse(&context, CHECKED_ADD_MLIR)...
        let pass_manager = pass::PassManager::new(&context);
        pass_manager.add_pass(pass::conversion::create_to_llvm());
        pass_manager.run(&mut module)...;
        let engine = melior::ExecutionEngine::new(&module, 2, &[], false, false)...;
        Ok(Self { engine })
    }
}
```

**所有权论证**（结构体里为什么不持有 `Module`）：`ExecutionEngine` 创建时已把 MLIR 模块翻译成自持有的 LLVM IR，机器码随之 JIT 完成，不回引用 MLIR Context/Module——所以引擎可以脱离那些短命对象存活。melior 把 `ExecutionEngine` 设计成无生命周期参数就是这个原因；`Module<'c>` 的上下文借用反过来存进结构体才是自引用结构的坑。

`new()` 里 context/module 是局部变量，函数返回即释放——引擎带着机器码独立活着。

### 3）调用约定：`invoke_packed`

```rust
let mut packed: i128 = 0;
unsafe {
    self.engine.invoke_packed("checked_add", &mut [
        &mut arg_a as *mut i64 as *mut (),   // 参数指针在前
        &mut arg_b as *mut i64 as *mut (),
        &mut packed as *mut i128 as *mut (), // result 槽在后
    ])?;
}
Ok((packed as i64, (packed >> 64) != 0))     // 高位=标志，低位=值
```

`invoke_packed` 的契约（读 `mlir-c/ExecutionEngine.h`）：**参数与 result 以指针数组传递，函数必须带 `llvm.emit_c_interface`**；文档明说 result（单数）——所以多返回值有 ABI 风险，i128 打包正是绕开它的设计。

### 4）差分：JIT 机器码 vs 解释器

```rust
let jit = CheckedAddJit::new().expect("JIT 编译失败");  // 编译一次
for (a, b) in cases {                                     // 调用 1033 次
    let expected = interpreter(a, b);                     // 解释器：eval_arith(Add, …)
    let (val, null) = jit.call(a, b)?;                   // JIT：机器码
    match expected {
        Value::I64(e) => { assert!(!null); assert_eq!(val, e); }
        Value::Null   => { assert!(null); }
    }
}
```

用例集 = 9 个手写边界（MAX+1 上溢、MIN-1 下溢、MAX+MAX、**MIN+0 必须不溢出**……）+ LCG 确定性伪随机 1024 组。两台执行器——树遍历解释器与 OrcJIT 机器码——在同一份 P0 语义下逐例一致。ch15 的差分证明了 DuckDB ≡ 解释器；本章证明了机器码 ≡ 解释器。三方闭环。

## 跑起来

```powershell
$env:LLVM_CONFIG_PATH = "D:\codespace\pebble\tools\llvm\install\bin\llvm-config.exe"
cargo test -p pebble-mlir --features mlir-jit --lib -- jit -- --nocapture
# 4 测全绿；jit_matches_interpreter 覆盖 1033 例
```

CI 侧：mlir gate（Linux apt / Windows 预编译包）自动跑同一批 JIT 测试——机器码差分在双平台 CI 上都是门禁。

## 诚实边界

- **只 hardened 了 `+`**：Sub/Mul/Div 的溢出惯用法、f64 的 finite 检查、Kleene 三值逻辑、null 字面量输入——P0 语义的全量 IR 编码是后续工作，本章给的是可复制的模板（每个语义规则对应一段 IR 惯用法 + 差分用例）；
- **表达式还没接进 exec.rs 管道**：`CheckedAddJit` 是独立验证器，`execute_plan` 仍走解释器。把 eval 路径换成 JIT（字段值 → packed ABI 进、结果解包出）是下一步；
- **i128 打包 ABI 的成本**：每次调用解包/打包两个 i64——真正的向量化后端会用寄存器内的 (value, flag) 对，不走过 i128；本章的 ABI 选择优先「单 result 槽可承载」而非极致性能；
- **opt level 2 固定**：没有基准测试对比 0/2/3——差分只证正确性，不证性能；
- JIT 只在 `--features mlir-jit` 下存在：CI 的 mlir gate 覆盖它，MSRV 基线不含它（melior 依赖链 MSRV 更高）。

## 练习

1. **checked-sub**：写出减法的溢出惯用法（提示：`(a-b)` 溢出 ⟺ `(a^b) & (a^r) < 0`，r 是差），加 JIT + 差分；
2. **Kleene 三值 `&&`**：把 `(bool, nullflag)` 对做成 IR 级表示，`false && null = false` 的吸收律要在 select 链里可见，差分覆盖 9 行真值表；
3. **性能基准**：用 `dump_to_object_file` 导出机器码，`llvm-objdump` 反汇编看溢出检测被优化成几条指令（opt 2 下可能是 4~6 条 add/xor/test/setg）；
4. **接进管道**：给 `exec.rs` 的 `VectorFilter` 加一个 JIT 模式——谓词编译一次、每行调用，与解释器逐行对拍 M0 demo。

---

## 下一章

P0 语义的全量 IR 编码（Sub/Mul/Div、f64 finite、Kleene）+ JIT 接进 `execute_plan`——完成 M4 的「原生执行语义闭环」。
