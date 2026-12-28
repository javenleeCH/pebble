# 第 20 章 AOT 骨架（M4）：`.o` 落盘、pebble-runtime 与 `pipeline.exe`

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-mlir/src/{aot_compile,jit_expr}.rs`、`crates/pebble-runtime/src/{lib,aot,eval,exec}.rs`、
> `crates/pebble-mlir/tests/aot_pipeline.rs`。
> 前置阅读：ch15（解释器与骨架）、ch18（checked-null 机器码）、ch19（JIT 接进管道）。

## 本章目标

1. 把 ch19 的 JIT 从「进程内」解放出来：**同一份 jit_expr IR** 不走 `ExecutionEngine`，
   降级后落盘成宿主对象文件 `query.o`（Windows = x64 COFF）；
2. 新 crate **`pebble-runtime`**：算子骨架、CSV 解码、值模型与编组的静态库——
   与 clang 链 CRT 同构（`pipeline.exe = query.o + pebble-runtime`）；
3. rustc 直驱链接出 `pipeline.exe`，作为**独立进程**跑 `00_m0_revenue`；
4. 差分升级为三方：**DuckDB ≡ 解释器（ch16）+ 解释器 ≡ JIT（ch19）+
   解释器 ≡ AOT exe（本章）** ⇒ 机器码离开编译器进程仍算对。

## 为什么是「`.o` + 运行时库」，以及被否决的备选

**备选 A：全部 lower 进 IR（freestanding，连 CSV 解码和分配器都编成机器码）。**
被否决：那是把一个数据库引擎用 IR 重写一遍——Hyper/Umbra 也不这么做
（它们的算子控制流同样在宿主 C++ 里）。一人量级的项目，先让「编译产物
独立成二进制」成立，深浅后调。Go/Rust 的二进制里也装着各自的 runtime。

**备选 B：复制一份 exec.rs 进 runtime crate。**
被否决得更快：那就是 ch19 开篇批判的「第二条算子骨架」——骨架每改一处
要改两处，差分保不住骨架本身。正确方向是反过来：**骨架迁入 pebble-runtime，
编译器侧（pebble-mlir）依赖它并 re-export**——解释器、JIT、AOT 三个引擎
实现同一个 trait、共用同一个 `execute_plan_with`。

**备选 C：直接 `extern "C"` 声明 MLIR 的 C 接口符号。**
被实测否决（这是本章最值钱的一课，见代码走读）：MLIR 的 C 接口包装对
i128 返回走 **RAX:RDX 寄存器对**（SysV 风格），而 rustc 的 windows-msvc
目标对 `extern "C" -> i128` 走 **sret 隐藏指针**（Win64 风格）。两侧 LLVM
的 C ABI 降级不一致，探针三组边界全错——拿到的是从未写过的栈内存。

**选定：packed ABI。** MLIR 对每个 `llvm.emit_c_interface` 函数额外发出
`_mlir_<name>` 符号：单参数指针数组（参数指针在前、结果槽在后）——
正是 `invoke_packed` 在用的约定（ch18/19 已证明）。只传指针，天然规避
i128 返回的 ABI 分歧；shim 与 JIT 的差别只剩「函数指针哪里来」。

**计划是数据，表达式是代码。** exe 嵌入的是 canonical.hir 字节
（`include_bytes!`），启动时反序列化、lower 成 PhysicalPlan——被审计划
与执行计划天然同源；被编译的只有行级表达式。这与 ch19 确立的 codegen
边界（表达式编译、算子控制流在宿主）完全一致，ch22/23 再逐章搬空。

## 代码走读

### 1）aot_compile.rs：编译 + 链接两步

```rust
pub fn compile_pipeline(
    plan: &PhysicalPlan,
    canonical_hir: &[u8],
    out_dir: &Path,
) -> Result<AotArtifact, String> {
```

三件事：`expr_sites` 确定性遍历计划，把每个表达式编成 `pebble_expr_<i>`
（一个多函数 MLIR 模块——`module_text` 把 `memcmp` 声明与 N 个函数拼在一起，
JIT 的单函数模块是 N=1 特例，**同一条 codegen 路径**）；降级后
`ExecutionEngine::new(module, 2, &[], true, false)` + `dump_to_object_file`
落盘；生成 `pipeline.rs`（shim）并复制 canonical.hir。

链接走 `link_pipeline`：`rustc pipeline.rs --extern=pebble_runtime=<rlib>
-Ldependency=… -Clink-arg=query.o -o pipeline.exe`。链接器由 rustc 驱动
（clang 也调链接器，这不丢人；msvc/gnu 的 CRT 细节由 rustc 吸收）；
`current_dir` 设为仓库根，让 rustup 按 rust-toolchain 解析出与 rlibs
同一版本的编译器。参数经 **`@` 响应文件**传递——`-Ldependency` 会有几十个
（每个 feature 变体一个目录），Windows 命令行 32K 上限真的会被撑爆
（os error 206，clippy 构建出多余变体后实测翻车）。

### 2）探针：dump 的对象文件里到底有什么

对 `checked_add` 探针模块 dump 后用 llvm-nm/llvm-objdump 解剖，导出四个
符号——这层符号结构值得记住：

```text
pebble_probe_add                    ; C ABI 包装的别名（i128 走 RAX:RDX）
_mlir_ciface_pebble_probe_add       ; C ABI 包装（同上）
_mlir_pebble_probe_add              ; packed 包装：单参数指针数组 ← AOT 用这个
_mlir__mlir_ciface_pebble_probe_add ; ciface 的 packed 包装
```

反汇编确认 `_mlir_pebble_probe_add` 的开头是 `movq (%rcx), %rax …
movq 0x10(%rcx), %rcx`——从指针数组取参、写回结果槽。**AOT 与 JIT
调的是同一个符号约定**，编组代码只此一份。

### 3）pebble-runtime/aot.rs：编组与路由

`ParamKind`/`BaseType`/`marshal`/`unmarshal` 从 jit_expr 迁来并 pub——
`JitExpr::eval_row`（经 invoke_packed）与生成的 shim（直接调函数指针）
**共用同一份编组**。ch19 的教训写在注释里：符号扩展 bug 出在编组，
编组有两份，差分就保不住 ABI 一致性。

`AotEngine` 按**表达式地址**路由：编译器侧用 `expr_sites` 的顺序编号生成
函数；exe 侧对自己的计划实例跑**同一遍历**，把第 i 个函数指针绑到第 i
个表达式上。两侧计划都来自同一 canonical 字节，遍历确定性保证索引一致。

### 4）顺手抓到两个 ch19 潜伏 bug

骨架迁移时差分纪律立刻变现（多一双眼睛盯着同一份骨架）：

- **VectorExtend 静默吞错**：原来 `if let Ok(v) = engine.eval(expr, row)`
  ——字符串绑定在 JIT 下编译失败，整列**无声消失**。改为 `eval_field_or`
  短路纯字段（字符串字段复制不再进机器码）+ 错误传播；
- **count(x) 把 Err 当非空**：`!matches!(engine.eval(..), Ok(Null))` 会把
  引擎失败的行计入计数。改为显式循环 + `?` 传播。

两个都不是 m0 demo 的路径（所以 ch19 没炸），但都是「静默错」而不是
「响亮错」——AOT 的编译期遍历（`expr_sites`）让第二类问题在**编译时**
就变成硬错误。

## 跑起来

前置：MLIR 工具链（`scripts/fetch-mlir.sh` 或从 `mlir-deps` Release 手动下载
到 `tools/llvm/install`）+ libclang（bindgen 需要；Windows 可
`scoop install llvm`）。

```powershell
$mlir = "D:\CodeSpace\RustDir\pebble\tools\llvm\install"
$env:MLIR_SYS_230_PREFIX   = $mlir   # mlir-sys 的 llvm-config 前缀
$env:TABLEGEN_230_PREFIX   = $mlir   # tblgen 同上
$env:LIBCLANG_PATH         = "D:\ProgramData\Scoop\apps\llvm\current\bin"
$env:CARGO_TARGET_DIR      = "D:\CodeSpace\RustDir\pebble\target"  # 见下方翻车注
cargo test -p pebble-mlir --features mlir-jit --test aot_pipeline
```

测试在 `%TEMP%\pebble-aot-it\` 下产出可把玩的三件套：`query.o`（机器码）、
`pipeline.rs`（生成的 shim）、`pipeline.exe`（链接产物）。手动跑：

```powershell
& "$env:TEMP\pebble-aot-it\m0\pipeline.exe" tests\data\orders.csv
# customer_id,order_count,revenue
# c2,2,12000
# c6,1,11000
```

> **翻车注（本地 Windows）**：若在 DSH 的 `.agents\worktrees\*` 工作树里构建，
> 请把 `CARGO_TARGET_DIR` 指到仓库主 target（或任何**先于沙箱标签存在**的目录）。
> worktree 子树带着 Low 完整性标签，从中启动的测试进程写 `%TEMP%` 会被
> 拒绝访问（os error 5）——症状是 docs_gate 之类写临时目录的测试无端红灯。
> 主仓 `target/`、`tools/` 是干净区（先于标签存在，不继承）。

CI：AOT 差分并入 mlir gate（ubuntu apt MLIR + windows 预编译包双平台）。

## 诚实边界

- **表达式子集与 ch19 完全相同**（无 f64/Sub/Mul/Div/cast/if）——第 21 章
  补全并加批处理入口 ABI；
- **算子骨架在 pebble-runtime（宿主）**：聚合状态机、排序、CSV 解码都在
  库里——ch22/23 逐章搬进 IR，库随之收缩；
- **逐行编组**：每行一次 marshal + 调用，无向量化；
- **机器码非 bit 稳定**：`query.o`/`pipeline.exe` 是派生工件，被审哈希对象
  仍是 canonical MLIR 文本；`pebble compile` 命令、exe 内嵌计划哈希自证、
  receipt 记 `aot`——第 25 章收口；
- **链接依赖 rustc**：`pipeline.exe` 的产出需要 Rust 工具链在场（clang 之于
  `a.out` 同理）。

## 练习

1. **编译期覆盖率检查**：给 `compile_pipeline` 加一个断言——shim 的函数数
   必须等于 `expr_sites` 的长度（生成器与计划的契约，现在是运行期报错，
   能不能提前到编译期？）；
2. **exe 自证**：让生成的 main 在 `--plan-hash` 参数下打印 canonical.hir 的
   SHA-256——ch25 证据链收口的预演（提示：shim 里 `include_bytes!` 的字节
   就是哈希对象）；
3. **批处理入口 ABI**：把 `pebble_expr_<i>` 的签名从逐行改成一次传 1024 行
   的指针数组（`scf.for` 进 IR 的第一步——这题做通，ch22 的行级算子
   向量化就只剩循环体）；
4. **产物体检**：用 llvm-objdump 对比 `query.o` 与 JIT 进程内机器码的大小
   与指令数，记录差值——「翻译一次两头用」的成本直观化。
