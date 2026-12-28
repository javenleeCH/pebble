# Pebble 从 0 到 1：亲手造一门语言（M0 系列教程）

> **2026-12-28 更新（DuckDB 后端已移除）**：DuckDB 外部引擎后端、SQL codegen 与 parquet 样例已从主干移到特性分支 `feature/duckdb-backend`；当前主线为 **native（默认）/ native-jit（MLIR）/ aot（LLVM）**，被审工件是 canonical HIR。下面地图中标有「历史」的章节（以及正文中涉及 DuckDB SQL/CLI 三方对拍的段落）仅作历史与语义参考，不再对应可运行的 SQL 后端；进阶阅读以 ch14–ch20、ch26–ch30 为主。
>

> 本系列仿照 LLVM「Writing a Toy Compiler（Kaleidoscope）」的写法：**每个章节对应一个可运行、可测试的代码状态**；读者可以 checkout 到任意章节的 commit，跟着做、跟着跑、跟着改。
>
> 本项目的第一目标是「完整体验一门语言从立项、实现到落地」，语言本身的意义与价值是其次。因此——**实现改动必须与教程同步演进**。

## 开发纪律（对本仓库具有约束力）

1. **教程即代码的说明书**：任何实现改动，同一个 commit 内要么更新对应章节，要么在章节标注「TODO 待补」；教程滞后实现不得超过一章。
2. **一章 = 一个可运行状态**：每章结束时的代码必须 `cargo test` 全绿；读者 checkout 到该章的 commit 就能复现本章内容。
3. **commit 规范**：`<type>(ch<N>-<crate>): 摘要`，正文写「这一步教什么 / 为什么」。例：
   - `feat(ch07-driver): 证据链四幕——build/run/verify/lock`
   - `docs(ch04-semantics): 补写 NN 收缩的可靠性证明小节`
4. **每章必含五段**：本章目标 → 为什么这样设计（含被否决的备选）→ 代码走读 → 跑起来 → 练习（带提示，不给完整答案）。
5. **不写「正确废话」**：教程引用的代码必须与仓库当前实现一致（可加节选标记），过期即视为 bug。

## 章节地图

| 章 | 主题 | 对应 crate / 关键文件 | commit |
|---|---|---|---|
| [第 0 章](ch00-立项.md) | 立项：从「我想造语言」到 rationale 与五条红线 | `rationale.md`、两轮评审 | `3bccd59`（补写） |
| [第 1 章](ch01-词法.md) | 词法分析：token 模型与错误码 | `pebble-parser/src/lexer.rs` | `3bccd59` |
| [第 2 章](ch02-解析与AST.md) | 递归下降解析器与 AST | `pebble-parser/src/{ast,parser}.rs` | `3bccd59` |
| [第 3 章](ch03-诊断契约.md) | 诊断系统：错误码是稳定契约 | `pebble-diagnostic/src/lib.rs` | `3bccd59` |
| [第 4 章](ch04-类型与语义.md) | 类型系统与 P0 语义（null/Kleene/checked-null/流敏收缩） | `pebble-semantics/src/lib.rs` | `3bccd59` |
| [第 5 章](ch05-HIR与哈希.md) | HIR：字段身份、canonical 序列化与内容寻址 | `pebble-hir/src/{lib,canonical,lock}.rs` | `3bccd59` |
| [第 6 章](ch06-DuckDB语义守卫.md)（历史） | 后端 codegen：不继承 SQL 默认行为（DuckDB 已移除，SQL 守卫为历史） | — | `3bccd59` |
| [第 7 章](ch07-证据链.md) | 落地：build/run/verify 证据链闭环 | `pebble-driver/src/*` | `3bccd59` |
| [第 8 章](ch08-解析器错误恢复.md) | 解析器错误恢复：同步点、级联错误、阶段门控 | `pebble-parser/src/{lexer,parser}.rs`、`pebble-diagnostic/src/lib.rs` | 见 git log |
| [第 9 章](ch09-语义层错误恢复.md) | 语义层错误恢复：毒化，让坏消息静默传播 | `pebble-semantics/src/lib.rs` | 见 git log |
| [第 10 章](ch10-codegen融合.md)（历史） | codegen 融合：不是每个算子都要一层子查询（DuckDB 已移除，融合为历史） | — | 见 git log |
| [第 11 章](ch11-having与cast.md)（历史） | having 与受限 cast：给语言加一个特性的完整路径（v0.1.1；语义部分仍有效，SQL 部分为历史） | `pebble-{parser,hir,semantics}`、`tests/differential.rs` | 见 git log |
| ~~第 12 章~~ | ~~M2 证据签名与独立 verifier~~（已移至特性分支 `feature/approval-signing`，主干不包含） | —— | —— |
| [第 13 章](ch13-资源配额.md) | M3 资源配额与威胁模型：从「必然终止」到「有界资源」 | `pebble-driver/src/budget.rs`、`docs/threat-model.md` | 见 git log |
| [第 14 章](ch14-mlir初探.md) | M4 MLIR 原生后端初探：Physical Plan 与 canonical MLIR 文本 | `pebble-hir/src/physical.rs`、`pebble-mlir/src/lib.rs` | 见 git log |
| [第 15 章](ch15-native执行与差分.md) | M4 Native 执行与跨后端差分：P0 语义的 Rust 运行时 | `pebble-mlir/src/{eval,exec}.rs`、`tests/differential.rs` | 见 git log |
| [第 16 章](ch16-native后端落地.md) | M4 Native 后端落地：`--backend native` 与实时差分 | `pebble-driver/src/lib.rs`、`tests/realtime_diff.rs` | 见 git log |
| [第 17 章](ch17-melior接入.md) | M4 melior 接入：从文本到 IR 对象 + MLIR 预编译发布管道 | `pebble-mlir/src/jit.rs`、`.github/workflows/mlir-release.yml` | 见 git log |
| [第 18 章](ch18-jit执行与机器码差分.md) | M4 JIT 执行：checked-null 编码进机器码，与解释器全量对拍 | `pebble-mlir/src/jit.rs`（`CheckedAddJit`） | 见 git log |
| [第 19 章](ch19-jit接入管道.md) | M4 JIT 接进管道：`--backend native-jit`、骨架可插拔、解释器≡机器码闭环（DuckDB 部分为历史） | `pebble-mlir/src/{jit_expr,exec}.rs`、`tests/jit_pipeline.rs` | 见 git log |
| [第 20 章](ch20-aot骨架.md) | M4 AOT 骨架：`.o` 落盘 + `pebble-runtime` + rustc 链接出 `pipeline.exe`，三方差分 | `pebble-mlir/src/{aot_compile,jit_expr}.rs`、`crates/pebble-runtime/`、`tests/aot_pipeline.rs` | 见 git log |
| [第 21 章](ch21-join硬化与native哈希连接.md) | join 硬化：DAG 执行、native HashJoin、四个语义分叉的修复 | `pebble-hir/src/physical.rs`、`pebble-runtime/src/exec.rs`、`tests/{physical_dag,join_differential}.rs` | 见 git log |
| [第 22 章](ch22-lower-upper语义定稿.md)（历史 SQL 部分） | lower/upper 语义定稿：Unicode 16.0 简单映射表、语义版本绑定；运行时实现仍有效，DuckDB 守卫为历史 | `pebble-hir/src/case_map.rs`、`pebble-runtime/src/eval.rs` | 见 git log |
| [第 23 章](ch23-语义边界矩阵与distinct硬化.md)（历史 SQL 部分） | 语义边界矩阵 + distinct 硬化：Kleene 9 格、checked-null 动态用例；语义测试仍有效，DuckDB 守卫为历史 | `pebble-driver/tests/semantics_matrix.rs`、`pebble-runtime/src/eval.rs` | 见 git log |
| [第 24 章](ch24-write终端硬化.md) | write 终端硬化：native 真落盘、CSV 输出逐字节三方对拍、输入侧缺口记录 | `pebble-runtime/src/csv_out.rs`、`pebble-driver/tests/write_diff.rs` | 见 git log |
| [第 25 章](ch25-CSV输入解析硬化.md) | CSV 输入解析硬化：`""` 语义定稿、解析器状态机重写、JIT 两个 bug、工件版本 v4 | `pebble-runtime/src/exec.rs`（`parse_csv`）、`pebble-driver/tests/csv_input_diff.rs` | 见 git log |
| [第 26 章](ch26-表达式全集IR编码.md) | 表达式全集 IR 编码：i64 算术、f64、if、cast 全进机器码（搬空 ch19 诚实边界） | `pebble-mlir/src/jit_expr.rs`、`pebble-runtime/src/aot.rs` | 见 git log |
| [第 27 章](ch27-行级算子进IR.md) | 行级算子进 IR：filter/extend/select 变 `scf.for` 批函数 + 列缓冲 ABI | `pebble-mlir/src/batch.rs`、`pebble-runtime/src/batch.rs` | 见 git log |
| [第 28 章](ch28-聚合状态机进IR.md) | 聚合状态机进 IR：开放寻址哈希表与累加全在机器码 | `pebble-mlir/src/agg.rs`、`pebble-mlir/src/jit_engine.rs` | 见 git log |
| [第 29 章](ch29-sort-take与print.md) | sort/take 接入批函数（键在 IR、排序在宿主）与 print 落 stdout | `pebble-mlir/src/batch.rs`、`pebble-driver/tests/batch_pipeline.rs` | 见 git log |
| [第 30 章](ch30-pebble-compile与证据链收口.md) | `pebble compile` 与证据链收口：exe 自证来源、回执绑 exe 哈希、AOT 三方差分 | `pebble-driver/src/lib.rs`、`pebble-mlir/src/aot_compile.rs` | 见 git log |
| [附录 A](appendix-ci-发布门禁.md) | CI 与发布门禁：把纪律变成机器 | `.github/workflows/*`、`docs_gate.rs` | 见 git log |

> M0 的实现以单个大提交 `3bccd59` 收口（教训：教程驱动应当「每章一 commit」）。从第 8 章起严格执行：一章一个 commit，读者 checkout 到该章的提交就能复现本章内容。

## 后续章节规划（实现一章、写一章）

M4-AOT 路线在第 30 章收口。下一阶段按 `design-decisions.md` 是 **M5 设计伙伴**——
把项目整理成能给外部人看/试的形态（README 快速上手、示例集、威胁模型、已知边界清单）。

> 排序说明：codegen 融合（第 10 章）原本排在 `having/cast` 之后，提前是因为它修的是已发布后端的一个真实限制，
> 而且它会改变全部 canonical SQL——越早做，需要重新审批的东西越少。

> ~~待定的设计决定：`lower` / `upper` 的 Unicode 全映射差集（第 11 章 §11）~~（✅ 第 22 章定稿：锁定 Unicode 16.0 + Pebble 内置简单映射表 + 双后端守卫 + 语义版本绑定）

> 路线调整（2026-11-25）：原计划第 8 章「补齐 §8.6」。实现时发现语义阶段的多错误报告依赖一项独立的技术（毒化类型），一堂课讲一个核心想法对新手更好，故单列为第 9 章，其后章节顺延一位。

> 路线调整（2026-12-04）：AOT 升为必达形态（M4-AOT 路线修订，见 design-decisions §3.3）。原「表达式全集」章顺延为第 21 章；AOT 骨架提前，因为它复用 ch19 的纯 arith/func IR 与 packed-i128 ABI，且最早给出「自己的编译器产出 .exe」的端到端证明——骨架先行是本系列传统（ch14 先文本、ch15 才执行）。

> 路线调整（2026-12-14）：join 硬化（v0.1.1 剩余项，原不在 M4-AOT 序列里）插为第 21 章——它修的是物理计划 id 退化 + CSV null/别名投影两处真分叉，越晚修下游章节越难绕开。原规划的 21–25 章顺延为 22–26。

> 路线调整（2026-12-14）：`lower`/`upper` 语义定稿（v0.1.1 剩余项）插为第 22 章——量化显示 254 个差异码点里 225 个是 Unicode 版本差异，「引擎原生映射」不可控，必须锁定表；越晚定稿，已发布语义与文档的差距越大。原规划的 22–26 章顺延为 23–27。

> 路线调整（2026-12-14）：语义边界矩阵 + distinct 硬化（v0.1.1 剩余项）插为第 23 章——矩阵第一轮就抓到 DuckDB 除法守卫的漏洞（`/` 是浮点除法，`MAX/1` 与 `MIN/-1` 都会溢出报错而非返回 null），并因此升了工件版本（v2 → v3）。测试网加密越早做，后面每一章的改动越有兜底。原规划的 23–27 章顺延为 24–28；`write`/`print` 硬化提为第 24 章。

> 路线调整（2026-12-14）：CSV 输入解析硬化插为第 25 章——ch24 把三个输入侧缺口记成边界后，本章实测发现 DuckDB 的 sniffer 读不了内嵌换行（要 `auto_detect = false` 才绕开）、引号空串默认读成 null（要 `allow_quoted_nulls = false` 才是空串）；native 解析器从「按行切分」重写为状态机（引号内换行不再切断记录、`""` 不再被吞掉）。codegen 因此升工件版本 v4。原规划的 25–29 章顺延为 26–30。

> 路线调整（2026-12-14）：ch26–ch28 按原计划推进 M4 的「控制流进 IR」主线——表达式全集（ch26）→ 行级算子批函数（ch27）→ 聚合状态机（ch28）。ch27 的探针发现 `convert-to-llvm` 不降级 `scf`（要先 `convert-scf-to-cf`），这条写进降级链后 ch28 直接复用；ch28 的探针则证伪了「哈希表留宿主、IR 回调查表」的方案（`#[no_mangle]` 的 Rust 函数在 exe 里不是导出符号），所以开放寻址探测与累加全在 IR 里，宿主只分配缓冲区。

## 阅读环境

```powershell
git clone https://github.com/javenleeCH/pebble.git
cd pebble
cargo test          # 全绿即可开始
```

运行测试不需要任何外部数据库：默认 `native` 后端无额外依赖；MLIR JIT / AOT 需要 MLIR/LLVM 23 与 `--features mlir-jit`（见 ch17 与新手入门 §1.3）。DuckDB 相关历史测试内容已随 `feature/duckdb-backend` 分支移除。
