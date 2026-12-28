# 第 30 章 `pebble compile` 与证据链收口：exe 自证来源

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-driver/src/lib.rs`（`cmd_compile` / `cmd_run_aot` / `CompileRecord`）、
> `crates/pebble-mlir/src/aot_compile.rs`（shim 里的 `PLAN_HIR_HASH`）、
> `crates/pebble-driver/src/main.rs`（CLI）、`crates/pebble-driver/tests/compile_aot.rs`。
> 前置阅读：ch20（AOT 骨架）、ch16（native 回执绑定 canonical.hir）。

## 本章目标

把 ch20 的 AOT 骨架接成**完整的证据链**——M4-AOT 路线的收口：

1. `pebble compile <src>`：build → 机器码 `.o` → rustc 链接出 exe → 写 `compile.json`；
2. **exe 自证来源**：内嵌计划哈希，启动时自报；
3. `pebble run <build_dir> --backend aot`：跑 exe，回执绑定 **exe 哈希**、引擎记 `aot`；
4. 三方差分：AOT ≡ 解释器 ≡ DuckDB。

## 为什么被审对象从 plan.sql 变成 exe

四条 run 路径的「提交工件」各不相同：

| 后端 | 被审工件 | receipt.submitted_artifact_hash |
|---|---|---|
| duckdb | `plan.sql` | SQL 工件哈希 |
| native / native-jit | `canonical.hir` | HIR 哈希 |
| **aot** | **`pipeline.exe`** | **exe 哈希** |

AOT 的执行者是 exe——审批者批准的是「这个 exe 会跑出这个结果」。所以 `compile.json`
记 exe 的内容哈希，`run --backend aot` 用它绑定回执。

但 exe 是**编译产物**，可能与已审计划脱钩（重新编译、手工改字节）。所以两道核对：

1. **exe 哈希** == `compile.json` 记的（防 exe 被换）；
2. **exe 自报的计划哈希** == `compile.json` 的 hir_hash == 已审 manifest 的 hir_hash
   （防 exe 嵌入的不是已审计划）。

## 代码走读

### 1）shim 里的 `PLAN_HIR_HASH`

```rust
/// ch30：内嵌的计划哈希——exe 自证「我执行的是哪个计划」。
const PLAN_HIR_HASH: &str = "sha256:...";
fn main() {
    // 自证来源走 stderr——stdout 只有数据，便于与其它后端逐字对拍
    eprintln!("pebble-aot plan_hash = {PLAN_HIR_HASH}");
    ...
}
```

**为什么走 stderr**：stdout 只有 CSV 数据（与其它后端的输出逐字对拍），自证信息不混进数据流。

### 2）`compile.json`

```json
{
  "compile_version": 1,
  "hir_hash": "sha256:...",
  "manifest_hash": "sha256:...",
  "exe_path": "aot/pipeline.exe",
  "exe_hash": "sha256:...",
  "expr_count": 3,
  "backend": { "name": "aot", "version": "pebble 0.2.0" }
}
```

### 3）`run --backend aot` 的两道核对

```rust
// 1. TOCTOU：exe 内容哈希 == compile.json
if hash_file(&exe) != record.exe_hash { /* RUN-003 */ }
// 2. exe 自报的计划哈希 == compile.json 的 hir_hash
if !stderr.contains(&record.hir_hash) { /* RUN-003 */ }
```

任一不符 → 写失败回执（失败也是证据）。

### 4）rlib 定位

链接要 rustc + `pebble-runtime` 的 rlib。从 ch20 的测试搬过来：
`target/debug/libpebble_runtime.rlib` 与 `build/pebble-runtime/<hash>/out/` 变体里
**取 mtime 最新者**（根拷贝可能滞后于最新的 feature 变体），`search_dirs` 收全部 `out` 目录。

## 跑起来

```powershell
cargo build -p pebble-driver --features mlir-jit

# compile → exe + compile.json
pebble compile examples/00_m0_revenue.pebble --locks tests/locks --out target/pebble/m0

# 跑 exe，receipt 记 aot、绑定 exe 哈希
pebble run target/pebble/m0 --backend aot

# 三方差分
cargo test -p pebble-driver --features mlir-jit --test compile_aot
```

## 诚实边界

- **AOT 的 stdout 是完整 CSV（含表头）**，native 的摘要不含表头——语义相同、格式不同，
  对拍时跳过表头；
- **exe 只吃一个 CSV 参数**（单源）——多源 join 的 AOT 未接（ch21 已标注）；
- **exe 不做 TOCTOU 数据哈希核对**——那是宿主 `run` 的职责，exe 只自证计划来源；
- **`compile` 需要 `--features mlir-jit`**（AOT 走同一份 IR 生成器）；
- **链接依赖本机 rustc 与 target 里的 rlib**——换机器要重新 compile（exe 不跨机器）。

## 练习

1. **exe 自校验**：让 shim 在启动时**重算** canonical.hir 的哈希（需要给 pebble-runtime
   加 sha256），与内嵌常量比对——这样连「compile.json 被改」都能防；
2. **多源 AOT**：让 shim 接受多个 CSV 参数并按 locator 路由，验证 join 流水线也能 AOT；
3. **exe 的 TOCTOU**：把数据哈希核对搬进 shim——exe 自己核对 CSV 内容与 manifest 记录，
   不一致就拒绝执行；
4. **跨机器可复现**：exe 依赖 rlib 与 CRT——要让它在另一台机器上跑，需要什么？
   （静态链接？把 runtime 源码嵌进 shim？）

---

## M4-AOT 收口

至此 M4 的形态完整了：**同一份 canonical HIR，四条执行路径，三方差分**——
DuckDB SQL、Rust 解释器、MLIR 机器码（JIT）、AOT exe。表达式、行循环、聚合状态机
都已进机器码（ch26–ch28），证据链覆盖到 exe 本身。

下一步按 `design-decisions.md` 的路线是 **M5 设计伙伴**——把项目整理成能给外部人看/试的形态。
