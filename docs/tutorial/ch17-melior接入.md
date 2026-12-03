# 第 17 章 melior 接入（M4）：MLIR 从文本走向对象

> 对应文件：`crates/pebble-mlir/src/jit.rs`、`crates/pebble-mlir/Cargo.toml`、`.github/workflows/mlir-release.yml`、`.github/workflows/ci.yml` 的 mlir job。
> 前置阅读：ch14（Physical Plan 与 MLIR 文本）、ch15（Native 求值器与差分）、ch16（native 后端落地）。

## 本章目标

1. 在 Windows 上从源码构建 MLIR C API（LLVM 23.1.7）——踩过三个编译器的坑之后走通；
2. 用 melior（MLIR C API 的 Rust 绑定）构建**真正的 MLIR IR 对象**（不是文本），并让它通过 MLIR 的合法性验证；
3. 让「melior 可用」本身成为一道 CI 门禁——Linux 用 apt，Windows 用 CI 预编译包；
4. 建立预编译包的**自动发布管道**：CI 源码构建 → Release 资产，不再有任何本地上传的产物。

## 为什么 melior 接入值得单独一章

ch14 生成的 MLIR **文本**是审计工件——人看它审批，机器不执行它；执行走的是 ch15 的 Rust 解释器。「MLIR 后端」这个说法因此一直有名无实。melior 接入是分水岭：Pebble 第一次用**真的 MLIR**——`Context`、`Module`、`Operation` 这些 C API 对象——构建 IR 并由 MLIR 自己验证（`verify()`）。此后 JIT 编译（MLIR → LLVM IR → 机器码）只是在这条对象链上继续往前走，而不再是「重新发明一个字符串后端」。

真正的拦路虎不是 API，是**构建**：MLIR 是 LLVM 的子项目，各平台打包现状差别巨大。这一章一半的篇幅属于那些用掉了一下午的构建坑。

## 代码走读

### 1）jit.rs：用 melior 构建 IR 对象

```rust
// crates/pebble-mlir/src/jit.rs —— 特性门控：--features mlir-jit
fn create_context() -> Context {
    let registry = DialectRegistry::new();
    register_all_dialects(&registry);        // arith、func、以及 MLIR 全套方言
    let context = Context::new();
    context.append_dialect_registry(&registry);
    context.load_all_available_dialects();
    context
}
```

然后构建 `(i64, i64) -> i64` 的加法函数——melior 版「Hello World」：

```rust
let block = Block::new(&[i64_type.into(), i64_type.into()], &[location, location])?;
let sum = block
    .append_operation(arith::addi(          // %sum = arith.addi %arg0, %arg1
        block.argument(0).unwrap().into(),
        block.argument(1).unwrap().into(),
        location,
    ))
    .result(0)
    .unwrap();
block.append_operation(func::r#return(&[sum.into()], location));
```

与 ch14 的**文本**逐字对应——但这次每个节点都是 MLIR C API 里的真对象，最后由 MLIR 自己裁决：

```rust
if !module.as_operation().verify() {        // MLIR 验证 IR 合法性
    return Err("MLIR IR 验证失败".to_string());
}
```

melior 的 API 风格是「trait 别名谜题」：`append_operation` 在 `BlockLike` trait 上、`verify` 在 `OperationLike` 上、`append_block` 在 `RegionLike` 上——三个 trait 各自 import 缺一个都编译不过。这是把 C++ 对象图的借用规则编码成了 Rust 的类型系统。

### 2）Windows 上从源码构建 MLIR：三次尝试的编年史

| 尝试 | 编译器 | 结果 | 死因 |
|---|---|---|---|
| 1 | `clang`（GNU 模式） | 23 分钟编完，melior 编译成功 | 链接失败：对象引用 POSIX 符号名（`__imp_strdup`），MSVC `link.exe` 找不到——**ABI 不匹配** |
| 2 | `clang-cl`（MSVC 模式） | CMake 配置阶段即败 | CMake 的 `cmake_llvm_rc` 工具不认 `clang-cl` 的参数格式 |
| 3 | `cl.exe`（真 MSVC）+ `/utf-8` | **47 分钟编完，16 测全绿** | （成功） |

三条教训，都写进了 workflow 注释：
- **ABI 是二进制契约**：Rust 的 MSVC 工具链只认 MSVC ABI 的对象文件——不是「能用 clang 就用 clang」；
- **`/utf-8`**：MLIR 源码含 Unicode 字符，`cl.exe` 默认编码下直接报 `U+40 not permitted`；
- **环境传播**：`LaunchDevCmd.bat` 的 INCLUDE/LIB/PATH 在 pwsh 里逐层丢失——CI 里用 `ilammy/msvc-dev-cmd@v1` 一次解决。

### 3）LLVM 源码构建的隐藏依赖：读源码，别猜

CI 从源码 tarball **按成员**抽取（省磁盘），连续踩出两个本地全量解压掩盖的硬依赖：

- `libc/`：`llvm/CMakeLists.txt:740` **无条件**要求 `llvm-libc-common-utilities` 目标（`FindLibcCommonUtils.cmake` 只检查目录存在性），且 `llvm/lib/Support/CMakeLists.txt:407` 把 `../libc` 直接挂进 LLVMSupport 的 include 路径；
- `third-party/siphash`：`llvm/lib/Support/CMakeLists.txt:406` 无条件引用 `${LLVM_THIRD_PARTY_DIR}/siphash/include`，`SipHash.cpp` 硬 `#include "siphash/SipHash.h"`。

全量甄别（扫了 llvm+mlir 全部 CMake 文件的 `../<dir>` 引用）确认不再有其他缺口：`unittest`/`benchmark` 有开关守卫、`clang` 只是 mlir-rewrite 里的死 include 路径、`runtimes` 有守卫。最终成员清单：**llvm + mlir + cmake + libc + third-party**。

### 4）打包失败烧掉两小时之后：把「贵步骤」和「易错步骤」拆开

第一次 Windows 构建成功后死在打包——一个 PowerShell 解析错误（双引号字符串里裸 `$zip` 后跟冒号被解析成变量驱动器语法）。整段脚本**解析期**失败，零执行；runner 是临时的，2 小时的 install 树随之蒸发。

结构性修复（`.github/workflows/mlir-release.yml`）：

```text
build-windows   构建→install→组装 pkg/（bin 三件套 + include + lib）
                → pkg 作为 artifact 上传          ←— 贵：~2h，产出被保护
package-windows  下载 artifact → Compress-Archive → 发布到 Release  ←— 易错：几分钟
```

此后打包环节再出任何错，重跑的只是几分钟的 `package-windows`。**让失败的重试成本与失败点的易错程度成正比**——这是从这次事故里提炼的 CI 设计规则。

### 5）CI 门禁化：五 job 里的 melior

| Job | 平台 | MLIR 来源 | 验证内容 |
|---|---|---|---|
| MLIR + melior gate | ubuntu | apt（llvm.sh 23 + libmlir-23-dev + libpolly-23-dev） | `cargo test -p pebble-mlir --features mlir-jit` |
| MLIR + melior gate | windows | 从 Release `mlir-deps` 下载预编译 zip | 同上 |

两个坑：melior 依赖链的 MSRV 超过项目 MSRV（独立 job 用 stable 而非 1.100.1 门禁共用版本）；feature 名不能与 crate 名同名（`melior` → 重命名 `mlir-jit`）。Linux 端还暴露过 apt 版 llvm-config 的组件表包含 Polly——CI 装了 `libpolly-23-dev`；而源码构建的包不含 Polly 项目，组件表自洽，无需它（两条路径的差异点，已注明）。

## 跑起来

```powershell
# 本地（Windows，已有 tools/llvm/install 的 MLIR）
$env:LLVM_CONFIG_PATH = "D:\codespace\pebble\tools\llvm\install\bin\llvm-config.exe"
cargo test -p pebble-mlir --features mlir-jit -- --nocapture
#   jit::tests::build_and_verify_add 输出真实 MLIR 文本（由 MLIR 自己 verify 过）

# CI 资产的来源（无本地产物）
gh workflow run mlir-release.yml -f llvm_version=23.1.7
#   build-linux   → mlir-23.1.7-linux-x86_64.tar.gz  (~125 MB, CI 构建)
#   build-windows → package-windows → mlir-23.1.7-windows-x86_64.zip (CI 构建)
#   verify        → 双 OS 下载资产、llvm-config 冒烟、头文件/库存在性

# 本地 Linux/macOS 开发者
./scripts/fetch-mlir.sh
export LLVM_CONFIG_PATH=tools/llvm/install/bin/llvm-config
```

## 诚实边界

- `build_add_function` 只构建并验证 IR——**没有** JIT 执行、没有 LLVM lowering、没有机器码。「melior 接入」完成的是 IR 对象链路，JIT 是下一章；
- melior 0.30 依赖链 MSRV 高于项目的 1.100.1 门禁版本，故 mlir job 单独用 stable；这意味着 pebble-mlir 的 `--features mlir-jit` 并不在 MSRV 1.100.1 的保障范围内；
- Windows 预编译 zip 由 CI 构建，但 llvm-config.exe 依赖 MSVC 运行时（vcruntime 等）——消费机通常有，但这是事实上的环境前提；
- 构建时长：Linux ~98 分钟、Windows ~2 小时（4 核 runner）——预编译包按需手动触发，不随每次 push 跑。

## 练习

1. **谓词 IR**：仿照 `build_add_function` 写 `build_filter_predicate`——`(i64) -> i1` 的 `cmpi sgt %arg, 0`，verify 通过后再与 ch14 生成的 `pred_amount_gt_0` 文本做逐行比对；
2. **SSA 观察**：把 `build_add_function` 的输出喂给 `mlir-opt --mlir-print-ir-after-all`（需要本地 MLIR 工具链），观察每个 operation 前后的 IR 变化；
3. **产物自检**：给 `package-windows` 加一步——用刚发布的 zip 设 `LLVM_CONFIG_PATH` 跑 `cargo build -p pebble-mlir --features mlir-jit`，让发布物在发布当刻就被完整消费一遍（而不只是 llvm-config --version 冒烟）；
4. **低成本重跑实验**：故意在 `package-windows` 的 Compress 步骤引入一个错误，`gh run rerun --failed`，验证只有分钟级 job 重跑而构建不重烧——用实验确认这条设计规则真的生效。

---

## 下一章

第 18 章：MLIR → LLVM lowering + JIT 执行——让本章构建的 IR 对象编译成机器码并运行，与 ch15 解释器做差分（JIT 结果必须与解释器逐行一致）。
