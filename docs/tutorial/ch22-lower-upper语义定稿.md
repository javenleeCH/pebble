# 第 22 章 lower/upper 语义定稿（M4）：量化、拍板与守卫

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-hir/src/case_map.rs`、`crates/pebble-duckdb/src/lib.rs`（`case_macros`）、
> `crates/pebble-runtime/src/eval.rs`、`crates/pebble-driver/src/lib.rs`（RUN-005）、
> `docs/draft/spec/04-expressions.md` §4.8。
> 前置阅读：ch06（DuckDB 语义守卫）、ch11（已知语义差集）。

## 本章目标

1. 把 ch11 挂着的「lower/upper 差集」从**三行 special case** 变成**精确量化的 254 个码点**；
2. 用数据拍板语言设计决定：规范改为「逐码点简单映射 + 锁定 Unicode 版本」；
3. 实现单一事实源（内置表）+ 双后端守卫，验收标准是**全量码点零差异**；
4. 给语义变更加上执行期的版本绑定——旧审批不被新二进制悄悄重新解释。

## 为什么这一章是「设计决定」而不是「修 bug」

ch11 记的是「三处差集，修不修待定」。真要动手才发现问题比三处大得多——**先量化，再拍板**：

全量 1,112,064 个码点，Rust 全映射 vs DuckDB 1.4.1：

| 类别 | lower | upper | 合计 |
|---|---|---|---|
| 语义差异（简单 vs 全映射） | 1（İ） | 28 | **29** |
| **Unicode 版本差异**（DuckDB 表旧、恒等未映射） | 75 | 150 | **225** |
| 合计 | 76 | 178 | **254** |

三条事实改变了问题的性质：

1. **版本差异占 225/254**。规范承诺「Unicode 16.0」，但引擎和语言运行时自带的表**都不可控**：DuckDB 升级会漂移，native 侧 Rust 的 `to_lowercase()` 还随 rustc 漂移。「同一份 manifest 可复现」因此不成立——除非 Pebble 自己锁定表。
2. **全映射在 SQL 里无法正确实现**。词尾 sigma 需要 lookahead，DuckDB 的 `regexp_replace` 用 RE2，不支持。选全映射 = 放弃 DuckDB 后端的一致性。
3. **native 与 DuckDB 早已分叉**（Rust 全映射 vs DuckDB 简单映射），而且从未被对拍覆盖。

所以这不是「改规范还是改实现」的二选一，而是：**锁定版本 + 内置表 + 两个后端都从表实现**。

## 代码走读

### 1）`case_map.rs`：单一事实源

从 UCD 可复现生成（字段 12/13 = `Simple_Uppercase_Mapping` / `Simple_Lowercase_Mapping`）：

```rust
pub const UNICODE_VERSION: &str = "16.0.0";
static CASE_MAP: &[(u32, u32, u32)] = &[ (0x41, 0x61, 0x41), /* … 2933 条 … */ ];

pub fn lower(s: &str) -> String { s.chars().map(simple_lower).collect() }
```

语义边界（写进规范 §4.8）：逐码点、一对一、**无上下文规则**（`lower("ΣΑΣ")` = `"σασ"`）、无区域特化（`lower("İ")` = `"i"`）、**无映射即恒等**（`upper("ß")` = `"ß"`——UnicodeData 的 `Simple_Uppercase_Mapping` 为空，全映射的 `SS` 只在 `SpecialCasing.txt` 里，本规范不采用）。

6 个自检测试钉住：表严格升序、目标都是有效标量值、三处经典分叉、Unicode 16 新增映射（U+1C89 → U+1C8A、U+10D50 → U+10D70）、无映射恒等。

### 2）DuckDB 守卫：`translate` 宏

```sql
CREATE OR REPLACE MACRO pebble_lower(s) AS translate(s, '<1460 个码点>', '<1460 个目标>');
```

**为什么不用引擎的 `lower()` 再修正**——那会误伤：假设引擎把 A 映射成 B 而规范要 C，修正规则是「B → C」；但输入里本来就有的 B 也会被改成 C。SQL 没有「这个字符原本是什么」的上下文，事后修正原理上不可行。

`translate` 逐码点一对一替换，**恰好就是简单映射的形状**——于是「完全不用引擎映射，让 `translate` 成为表的实现」。宏体进 canonical 前言，是**被审内容**：审批者看到的 SQL 里写着完整的映射表，而不是一句行为随版本漂移的 `lower(x)`。

**验收（本章的核心数字）**：全量 1,112,064 码点，Pebble 表 vs DuckDB 宏，**差异 0**。

### 3）native 侧与常量折叠：查同一张表

```rust
Lower => Value::Str(pebble_hir::case_map::lower(s)),   // 不用 s.to_lowercase()
```

解释器、常量折叠、DuckDB 守卫——三处同源。ch19 的教训（「编组有两份，差分就保不住 ABI 一致性」）在这里同样成立：映射表有两份，差分就保不住语义一致性。

### 4）语义版本绑定：RUN-005

语义变了，`SEMANTICS_VERSION` 从 `pebble-semantics-0.1` 升到 `0.2`。它进 canonical HIR，所以**所有程序的 HIR 哈希都变了**——这是语义变更应有的诚实表现：旧审批不会被新二进制悄悄重新解释。

但光升版本不够——**run 时必须核对**：

```rust
if manifest.semantics_version != pebble_hir::SEMANTICS_VERSION {
    // RUN-005：拒绝执行，写失败回执
}
```

引擎版本绑定（`engine_version_requirement`）管不到这一层：native 路径的引擎版本是编译器版本，而映射表是 Pebble 自己的。两条 run 路径都拒绝，已测。

## 跑起来

```powershell
# 表的自检（6 测）
cargo test -p pebble-hir --lib case_map

# native 走表而不是 Rust std
cargo test -p pebble-runtime --lib lower_upper

# DuckDB 守卫 vs Pebble 表（真实引擎逐格对拍）
cargo test -p pebble-driver --test differential string_builtins

# 语义版本绑定
cargo test -p pebble-driver --test evidence_chain run_rejects
```

## 诚实边界

- **表是 Unicode 16.0 的快照**：Unicode 升级时需要重新生成表并升语义版本——这是刻意的（可复现性优先于「自动跟上最新版」）；
- **SQL 工件变大**：宏定义约 24KB（lower + upper 两对 from/to），进 canonical 前言；
- **`translate` 的语义假设**：from/to 等长、from 无重复、逐码点替换——表生成时保证；若未来 Unicode 引入一对多的简单映射（不会，简单映射按定义是一对一），需要换守卫形式；
- **区域特化不做**：土耳其语 `lower("İ")` = `"ı"`、`upper("i")` = `"İ"` 都需要 locale 参数，本规范不提供。

## 练习

1. **表再生成**：改 `case_map.rs` 顶部的生成说明，脚本化生成（把 UCD 解析写成 `xtask`），加一个测试断言「表与 UCD 16.0.0 一致」；
2. **守卫的负向测试**：故意把宏里的一个目标码点改错，验证全量对拍能抓到它——确认验收标准真的有效；
3. **语义版本拒绝的边界**：语义版本不匹配时，拒绝是否仍然正确？如果未来引入审批签名，拒绝与签名校验应由哪一侧负责？写下你的论证；
4. **`length` 的定义**：`length` 目前是 Unicode 标量值数量；字素簇（grapheme cluster）版本需要 ICU 级数据——评估把它也锁进内置表的成本。

---

## 下一章

P0 表达式全集 IR 编码（Sub/Mul/Div、f64 finite、cast、if）+ 向量化批处理入口 ABI——搬空 ch19 诚实边界清单。
