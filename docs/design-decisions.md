# Pebble 设计定稿（目标 / 边界 / 功能 / 语法）

> 状态：**v3 设计记录**（2026-11-23 定稿）；实现已推进到 M4-AOT 收口。**2026-12-28 更新：DuckDB 后端、审批签名/独立 verifier、LaTeX 审计视图均已从主干移除**（分别保存在 `feature/duckdb-backend` / `feature/approval-signing` 或历史提交）；下文涉及 DuckDB SQL/codegen/parquet、签名、LaTeX 的段落保留为设计历史，当前主线为 native / MLIR JIT / LLVM AOT + canonical HIR 证据链（见 README 与 docs/新手入门.md）。
> 评审依据：`docs/review-2026-11-23.md`、`docs/review-r2-2026-11-23.md`。
> 设计目标与已验证能力的边界以 §7 的记录为准。
> 原则：每个保留特性必须有唯一语义；「可信」必须拆成可验证性质、明确假设与信任基。

---

## 0. 定位（收窄后的世界级主张）

> **Pebble 是面向离线批结构化数据的可信变换语言与嵌入式编译器 SDK：把源码、Schema 快照、规范化逻辑计划、生成的执行工件和运行回执连接成可独立核对的证据链。**

Pebble 不与 DuckDB 比速度、不与 Polars 比算子数量，也不宣称哈希能证明业务结果正确。它是编译器学习项目：以唯一且可测试的数据语义、可复核的逻辑计划、多后端（native / MLIR JIT / LLVM AOT）为主线，掌握编译器开发流程与架构。

一句话理论方向（目标而非既成事实）：**最小的一阶、带依赖细化、具有可判定等价片段的有限多重集查询语言。**

---

## 1. 目标与保证矩阵

### 1.1 项目目标与定位（2026-12-26 修订）

- **第一目标**：通过从 0 到 1 的编译器实现，理解并掌握编译器开发流程与架构，以及具体的 MLIR / LLVM 工程实践。
- **教学载体**：一门小型数据变换 DSL + 手写前端 + canonical HIR + 三后端（Rust 解释器 / MLIR JIT / LLVM AOT）+ 哈希证据链。
- **工程形态**：工作区多 crate 编译器与教程；`docs/tutorial/` 章节与实现、测试互锁。
- **不做**：产品化功能堆料；DuckDB 外部引擎后端（在特性分支 `feature/duckdb-backend`）、审批签名与独立 verifier（在特性分支 `feature/approval-signing`）、LaTeX 审计视图、Cranelift/back-end 占位目录等非主线内容不进入主干；不做代理服务、通用查询引擎、容器/微虚拟机替代品。

### 1.2 保证矩阵（禁止混用「终止 / 安全 / 完整性 / 正确性」）

| 性质 | MVP 能保证什么 | 信任基 / 边界 |
|---|---|---|
| 语法与类型安全 | 保留语法有唯一静态类型；字段/作用域/Schema 错误编译期拒绝 | 编译器实现需测试与审计 |
| 终止性 | 无用户无界控制流；迭代由有限集合算子完成 | **不等于有界时间/内存，不等于沙箱** |
| 计划确定性 | 相同源码、Schema lock、语义与编译器版本产生相同 canonical HIR/hash | 规范序列化，禁止时间戳/HashMap 顺序进入摘要 |
| 审批完整性 | HIR、Schema、生成 SQL、后端版本等可绑定到 manifest；篡改可检测 | 真实性需签名与可信分发；审批签名与独立 verifier 已移至特性分支，主干只保证完整性/一致性 |
| 执行请求一致性 | receipt 可核对本次提交的执行工件与已审 manifest | DuckDB 可自行重写逻辑/物理计划 |
| 计划可读性 | 同一 HIR 可导出 `plan.txt`（HIR dump）与 canonical SQL，用于人读调试 | **可读视图不是执行正确性证明**（原 LaTeX 审计视图已于 2026-12-26 移除） |
| 结果正确性 | 不证明业务逻辑「算对了」；仅以语义一致性测试降低编译/后端差集 | 编译器与指定版本 DuckDB 在 TCB 内 |
| 安全嵌入 | MVP 只缩小不可信代码面，不承诺进程内硬隔离 | 取消、OOM、配额、故障隔离与恶意负载测试未完成 |

对外措辞固定为：

> **「审的 HIR、Schema、生成 SQL与本次执行请求可密码学绑定；执行语义由指定版本的 DuckDB 承担。」**

不得宣称「已审 HIR 就是实际执行的物理计划」或「跨 DuckDB 版本结果必然一致」。

---

## 2. 边界与红线

### 2.1 适用 / 不适用

- **适合**：离线批过滤、派生、投影、关联、分组聚合；需静态校验、计划审计和确定性证据的变换。
- **不适合**：实时无限流、通用算法/递归、任意 IO/网络、异构文本抽取、业务状态机、复杂半结构与窗口分析（后置）。

### 2.2 五条红线

1. **总性红线**：无用户递归/循环/无界迭代；数据源必须有限。终止性不冒充资源安全。
2. **一阶纯函数红线**：无一等/高阶函数；MVP 无任意 UDF。未来仅考虑带契约与预算的受信函数，任意代码放在 Pebble 外隔离执行。
3. **线性数据流红线**：单入口单出口；`if` 只能值选择，不能选择流水线结构。
4. **受控效应红线**：变换核心无用户可见任意副作用；输入输出只能经显式宿主能力边界，`Table` 是输入能力，`write/print` 是受控终端效应。
5. **语义封闭红线**：表达式取值和算子行为由规范唯一确定；禁止「由实现定义」。

---

## 3. 功能与交付路线

### 3.1 M0：杀手级 Demo——审批后不可偷换

用固定 MemoryTable 数据走通：

```pebble
MemoryTable("orders") as o
  .filter(o.status == "paid" && o.amount != null)
  .group_by(o.customer_id)
  .agg(
    order_count = count(),
    revenue = sum(o.amount),
  )
  .filter(revenue >= 10000)
  .select(customer_id, order_count, revenue)
  .sort(revenue desc)
  .take(20)
  .collect()
```

四幕验收：

1. `pebble build`：输出 canonical HIR hash、DuckDB SQL、HIR dump（`plan.txt`）与 manifest/receipt 工件。（原 LaTeX 审计视图已于 2026-12-26 移除。）
2. `pebble run --receipt run.json`：指定 DuckDB 执行，记录 manifest、实际 SQL hash、引擎版本和输入校验结果。
3. `pebble verify`：核对已审工件与本次执行请求一致。
4. 反例：只改格式/注释，hash 不变；改 `10000→9999` 或篡改 receipt，verify 失败；字段拼错则编译期拒绝且不生成计划。

### 3.2 MVP v0.1：2–4 周可验证最小核

**保留**

- 流水线：`MemoryTable`（`Table` 稳定则保留）→ `filter` → `extend` → `group_by + agg` / 全局 `agg` → `select + as` → `sort + take` → `collect`。
- 聚合：`count/sum/min/max/avg`。
- 严格字符串函数：`lower/upper/trim/length/contains`；`length` 明确定义为 Unicode 标量值数量还是字素簇，MVP 只能选一种并测试。
- 全部保留语法的 P0/P1 语义、编译期诊断、canonical HIR/hash、Schema lock、manifest、DuckDB SQL codegen、receipt、verify。
- 空表、全 null、除零、溢出、Unicode、重复编译、语义扰动与回执篡改测试。

**延期**

- v0.1.1：~~`having`、少量有明确转换矩阵的 `cast`~~（已完成，教程第 11 章）、更多字符串函数、join/distinct/write/print 硬化、完整 Schema 版本仓库。
- 更晚：通用 `cast`、全部时间函数、`coalesce/nullif/ifnull`、`substr`、`split`（必须与数组一起）、完整资源配额/沙箱。MLIR/LLVM 原生后端按 §3.3、§6.4 路线持续推进。
- **路线修订（2026-11-28）**：Polars 第二外部后端**取消**——原生后端直上 MLIR；跨后端语义差集测试矩阵改由「DuckDB 后端 vs 差分参考实现」承担，并在 MLIR 后端落地时扩展为「DuckDB vs MLIR」对拍。

原则：**砍功能，不砍保留功能的语义。**

### 3.3 后续里程碑

- ~~**M2**~~（2026-12-26 从主干移除，保存在特性分支 `feature/approval-signing`）：证据工件签名（ed25519）与独立 verifier；canonical HIR 反序列化 roundtrip 保留在主干。
- **M3**：宿主 SDK、取消/配额/输出限制、恶意查询测试；Arrow 仅作为必要的宿主交换格式引入。
- **M4：MLIR 原生执行后端（主路线）**：`HIR → Pebble Physical Plan → native BackendArtifact`（工件哈希对象为 canonical 物理计划文本，非机器码）；先完成表达式 JIT 与受控执行原型，再按真实负载和可信性需求决定是否建设完整原生执行器；届时引入列式内核与 storage。~~Cranelift 研究对照~~（2026-12-26 起主干移除占位目录，不再保留 crate；专注 MLIR / LLVM）。
- **M4-AOT 路线修订（2026-12-04）**：原生执行器的建设决定启动，**AOT 升为必达形态**——`pebble compile` 产出 `pipeline.exe = 查询专属机器码（.o）+ pebble-runtime 静态库`，与 clang 链接 CRT 同构。JIT 保留为交互模式与差分神谕（对标 CPython/PyPy/Nuitka 三形态并存）。落地顺序：AOT 骨架先行（复用 jit_expr 的纯 arith/func IR 与 packed-i128 ABI，降级为 LLVM IR 后发射 `.o` 落盘）→ 表达式全集 + 批处理入口 ABI → 行级算子进 IR（`scf.for` 列式批循环）→ 聚合状态机进 IR → sort/take 与输出 → `pebble compile` 与证据链收口。审计边界不变：**被审工件仍是 canonical MLIR 文本（bit-stable）；机器码是派生工件**，运行时经 receipt 绑定实际 exe 哈希，二进制内嵌计划哈希自证来源。
- **M5**：2–3 个设计伙伴共创，以证据链或安全嵌入的单一必杀指标验收。

---

## 4. 语法与作用域

### 4.1 已定语法

1. 保留 `.` 方法链，不换管道符。
2. `map` 改名 `extend`，是扩展算子 ε；`select` 是投影 π。
3. `extend` 唯一接受记录字面量：`extend({ a = expr, b = expr, })`；记录字面量不得出现在其他表达式位置。
4. 绑定统一 `=`：`join(..., on = expr)`；`on` 是 join 固定绑定名，不是任意命名参数。
5. `select(expr as name, ...)` 支持派生命名；无 `as` 项只能是字段引用，复合表达式必须命名。
6. 多行列表和记录统一允许尾逗号。
7. 废除 Lambda `|u|`：单源可裸字段，多源用源别名限定。
8. 修复 `ifExpr`：文法必须是 `if expr { expr } else { expr }`，不得把条件放进 `{}`。

### 4.2 静态解析域

- 源别名与输出字段名属于不同命名空间；裸字段只有当前可见 Schema 中名称唯一时才能解析，否则报歧义，禁止默认取左表。
- join 保留字段来源身份；进入不允许重名的输出边界前必须用 `select as` 消除重名。
- `extend` 的所有 RHS 同时对输入行求值，兄弟绑定互不可见；覆盖后旧值不可再按原名访问。
- `select` 后可见 Schema 恰好等于输出字段；被裁字段不得再经源别名访问。
- `agg` 内部：聚合参数引用组内输入行，分组键是组级值；同一 agg 的输出绑定互不可见。
- `agg` 后：只能引用分组键与聚合输出，不得再引用 `o.amount` 等输入行字段。
- MVP 的 `group_by` 键只接受字段引用；`group_by(u.first)` 默认输出 `first`，去限定后重名必须显式经前置派生/投影消除或拒绝，禁止自动改名。表达式分组键及 `as` 命名后置。
- 全局 agg 中，聚合函数之外不得引用输入行字段。

### 4.3 文法同步要求

新版 EBNF 至少包含：`extend(recordLiteral)`、`filter(expr)`、`selectItem = expr [as ident]`、`join(..., on = expr)`、全局 agg、`having(expr)` 与 `cast(expr as T)`（v0.1.1）、统一尾逗号及正确 ifExpr。旧 `|` 运算符和 Lambda 小节删除。

---

## 5. P0/P1 语义规范（必须完整落入正式 Spec）

### 5.1 null、比较与谓词

- 除判空测试和逻辑连接词外，普通算术/比较是严格运算：任一输入 null，结果 null；普通比较静态类型为 `?bool`。
- `x == null` / `x != null` 是独立判空形式，恒返回非空 `bool`，等价 `is_null(x)` / `!is_null(x)`；不得按普通相等解释。
- 强 Kleene 三值逻辑：`!null=null`；`false && x=false`、`true && x=x`；`true || x=true`、`false || x=x`；其余含空情况按真值表。`&&`/`||` 是严格 null 传播的显式例外。
- `filter`、`having`、join `on`、`if` 条件及聚合接受 `bool/?bool`；只有 `true` 成立，`false/null` 均不成立。if 只选择条件为 true 的分支。

### 5.2 值同一性、join、分组与排序

- join 仅保留 on=true 的行对，普通等值 join 不匹配 null 键。
- `group_by` 与 `distinct` 使用独立「值同一性」：null 与自身同一，非空值按类型规则比较；不得复用普通 `==`。
- `sort` 所有键统一 `nulls last`，不随 asc/desc 反转；asc/desc 只反转非空值顺序。
- f64 必须另行定义 NaN、±∞、±0.0 的比较、确定性排序全序和 group/distinct 值同一性；未定义前不得让后端自行决定。

### 5.3 流敏非空收缩

对谓词做「求值为 true 时的必要非空条件」分析：

- 识别 `f != null`、`!(f == null)`、`!is_null(f)`，先消除括号并解析为稳定字段身份。
- 合取的非空保证取并集；析取取交集；if 仅当所有可能产生 true 的路径均保证非空时传播。
- 分析可靠但不完备；无法证明就保持 `?T`，不追求布尔公式完全等价。
- 收缩只作用于当前 filter（及 having）的输出 Schema，不跨 extend/select/join/agg 自动逆向传播。

### 5.4 部分函数：checked-null，不饱和、不抛用户异常

- 整数溢出、`abs(i64::MIN)`、`-i64::MIN`、`i64::MIN / -1`、`/0`、`%0` 均返回 null。
- 所有可能失败的运算，其静态返回类型必须包含可空性；禁止返回类型为 `i64` 而运行时临时产生 null。
- 禁止饱和值静默代替精确结果；编译期可确定的非法常量直接报编译错误。
- 用户表达式定义域失败统一以 null 表示并体现在类型中；IO、OOM、取消、配额耗尽是执行状态，不得静默转换为字段 null。

### 5.5 聚合签名与空输入

- `group_by + agg` 是单个聚合节点，输入是完整分组关系，输出为「分组键 + 聚合字段」。
- 分组聚合：空输入产生零组、零行；不存在人为创造的空分组。
- 全局聚合：任意输入恰好一行；空输入形成空全局组。
- `count()`/`count(x)` 恒 `i64`，空全局组均为 0；`count(x)` 只计非空值。
- `avg` 无非空输入时 null，可能无值时类型 `?f64`；`min/max` 同理。
- `sum` 空集合默认 null；checked 整数 sum 可能溢出，因此结果可空。
- 可空性由「全局组是否可能为空 × 参数是否可能全 null × 是否可能溢出」决定，不按函数名一刀切。
- 可空聚合结果可直接比较、运算和 sort；需要非空时由用户显式判空/未来 coalesce，不提供隐式或异常式强制解包。

### 5.6 HIR 与 Schema 一致性

- 删除 `FieldSchema.nullable`，可空性只由 `Type::Opt` 表达。
- 明确 extend 覆盖落位、select 输出顺序、join 字段身份、group 键命名；禁止隐藏自动改名。
- `sort/take` 是代数外表示层和顺序哨兵；自由重排只适用于无顺序依赖的代数片段。
- 采用多重集关系代数；`extend`=扩展投影 ε，`select`=π。可判定等价与半环 provenance 只对明确限定片段主张，不外推到完整 MVP。

---

## 6. 技术路线与证据链

### 6.1 分阶段多后端架构

**统一语义边界始终是 canonical typed HIR；每个后端生成独立、可审计的 BackendArtifact。**

首发路径：

```text
Pebble source
  → typed canonical HIR (Logical)
  → BackendArtifact::DuckDbSql
  → specified DuckDB version executes
  → ExecutionReceipt
```

分阶段扩展：

1. **M0/M1：DuckDB SQL 首发后端**，先闭环证据链与语义一致性，不另写解释器。
2. **M4：MLIR 原生后端（主路线）**，引入 Pebble Physical Plan；`artifact_hash` 对 canonical 物理计划文本（MLIR 的输入）计算，不对机器码（LLVM/MLIR 输出非 bit 稳定）。原生后端可直接控制物理执行，因此审计边界与外部引擎后端分别定义。
3. ~~**Cranelift：研究对照**~~（2026-12-26 起主干移除占位目录，不保留 crate；仅保留 MLIR / LLVM 路线）。

M0/M1 不做：多后端同时首发、另写解释器、Arrow 全栈、自研 parquet/storage。外部引擎观测到的 EXPLAIN 只能作为 receipt 附件，不冒充 Pebble 决策层。MLIR 原型在 M4 前可独立构建与跑基准，不阻塞首发后端。

### 6.2 Schema lock 工作流

```text
pebble schema lock
  读取数据源元数据 → 生成 schema.lock（字段顺序/类型/nullability/映射/规范版本/hash）

pebble build/run --locked
  编译只信任 lock；运行前验证实际 Schema 精确一致；不一致即失败
```

路径只是定位符，不是版本。MVP 限单文件、无 glob、无隐式 widening/union_by_name。需要结果复现时必须绑定不可变 dataset version/内容身份，并防 TOCTOU；MemoryTable 同样需要宿主注册的不可变 Schema。

### 6.3 Execution Manifest / Receipt

```text
manifest_hash = H(
  canonical_HIR + schema_lock_hash + dataset_identity
  + semantics_version + canonical_SQL
  + backend_name/version + engine_config + terminal_options
)
```

receipt 记录 manifest hash、实际提交 SQL hash、引擎版本、输入校验与执行状态。主干保证完整性与可核对性；审批签名与独立 verifier 保存在特性分支 `feature/approval-signing`。

### 6.4 Crate 取舍

保留 parser、semantics、hir、diagnostic、driver、可插拔 backend 接口；新增 `pebble-duckdb`，Schema lock 先为模块。`pebble-mlir` 在 workspace 中按 M4 路线逐步接入 Physical Plan、原生 BackendArtifact 和性能/语义基准。（2026-12-26 注：`pebble-latex`、`pebble-cranelift`、`pebble-backend` 占位目录已从主干移除。）

---

## 7. 下一步执行顺序

1. 写威胁模型与恶意查询测试集，明确 Pebble 与宿主各自防什么。
2. 按 §5 重写类型/语义/算子规范，并以第二轮反例做规范验收测试。**规范文本已同步，测试待实现。**
3. 同步 EBNF、AST/HIR 和 6 个样例，删除 Lambda、map、on:、错误 ifExpr 等旧债。**本轮已完成文档同步。**
4. 实现 canonical HIR/hash + Schema lock + DuckDB codegen + manifest/receipt/verify。
5. 用 M0 四幕 Demo 验收：重复编译一致、语义变更审批失效、篡改可发现、保留语法边界行为唯一。
6. 在单后端证据链闭环前，不扩展函数库、多后端或自研执行器。

### 7.1 执行状态（2026-11-23）

**M0 最小可验证核已实现并验收通过**（`cargo test` 全绿；端到端在 DuckDB 1.4.1 验证）：

- `pebble-diagnostic`：Span/错误码（LEX-001~004、PAR-001~007、SEM-001~017、SCH-001~006、RUN-001~004）与源码级渲染。
- `pebble-parser`：手写递归下降（原型实现选择；Chumsky 属路线草案），全部 P0 文法（extend/select as/on =/尾逗号/if 修正）。
- `pebble-hir`：typed HIR + 稳定 FieldId/SourceId + canonical 序列化/SHA-256 + Schema lock + BackendArtifact/Manifest/Receipt/verify。
- `pebble-semantics`：解析域、严格 null 传播、判空 lowering、Kleene、NN(p) 收缩、checked-null 与 SEM-016 常量定义域、聚合签名、历史作用域区分 SEM-001/012；多错误报告与毒化（第 9 章）。
- `pebble-duckdb`：canonical SQL（threads=1）、IS NOT NULL、HUGEINT checked 守卫、f64 isfinite/+0.0 规范化、round ties-to-even、NULLS LAST、group/distinct 值同一性。
- ~~`pebble-latex`：最小单向 σ/ε/π/γ/τ/topN 审计视图~~（2026-12-26 移除）。
- `pebble-driver`：`build` / `run` / `verify` / `lock` 四个子命令与四幕验收（含 TOCTOU 数据哈希、RUN-001 f64 预检、RUN-003 工件缺失）。
- `pebble-parser` + `pebble-diagnostic`（第 8 章）：解析器错误恢复——同步点 + 括号栈，多错误一次报告且一个根因只报一次（残骸模式下试探解析，恢复本身不制造诊断）；词法错误占位 token；`parse() -> Result<Program, PartialAst>` 以类型执行「带伤的 AST 不进语义层」；提示只说与所遇 token 相容的话；表达式嵌套（64 层）与原子数（256 个）上限，避免栈溢出；诊断按源码位置排序并附汇总行（行号二分查找，最多显示 100 条）；Span 统一为 UTF-8 字节偏移（修复中文注释导致的定位漂移/崩溃）。

四幕验收结果：重复编译三哈希一致；语义变更（10000→9999）旧审批失效；注释变更哈希不变；数据篡改（RUN-002）与非有限输入（RUN-001）均被拒绝；SEM-011 歧义诊断带候选提示。

工件版本 v2（2026-11-27，教程第 10 章）：v1 的 DuckDB 后端为每个算子生成一层嵌套子查询，实测连续约 300 个算子以上引擎无法执行（350–450 层时 DuckDB 自身栈溢出，500 层以上解析器报 `Max expression depth limit of 1000`）。v2 把连续的行级算子并进同一层 SELECT：`filter` → `WHERE`（AND 合成平衡树）、`extend` / `select` → 选择列表、`sort` → `ORDER BY`；`distinct` / `take` / 聚合是屏障，`join` 开新层但吸收其后的行级算子。版本标在 SQL 文件头（`artifact v2`）与工件哈希的域分隔前缀上，v1 与 v2 的工件哈希不可能相同，旧审批不会被误用。验证：44 个程序在新旧实现、同一 DuckDB 上输出逐字相同；单个算子的流水线 SQL 正文与 v1 逐字相同；2 000 个 `filter` 的端到端与独立计算一致。

语义阶段（第 9 章）一次报出全部独立的错误；定义失败的名字被毒化，其后果不再重复报告。

v0.1.1（2026-11-27，教程第 11 章）：`having` 是语法糖，lowering 成紧跟聚合的 `filter`，HIR 哈希与 `.agg(…).filter(…)` 相同；紧跟聚合的 `filter` 在 SQL 里并进聚合层的 `HAVING`（聚合屏障唯一的例外；HAVING 中的聚合输出引用替换为表达式，不依赖方言的别名引用）。这改变了「聚合后接 filter」的程序生成的 SQL——工件哈希随之改变，HIR 哈希不变。v2 尚未随任何发布固化，所以没有再升版本号；发布之后再发生这种形态改变，必须升版本。
`cast` 只允许 `i64→f64`、`f64→i64`（取偶取整，越界为 null）、`string→i64`、`string→f64`（严格文法）；可能失败的转换结果一律可空。取值规则的参考实现在 `pebble_semantics::cast`，后端 SQL 用守卫把引擎行为收敛到规范，二者在真实 DuckDB 上逐格对拍。新 HIR 表达式 `Cast` 以新标签 `V` 编码，既有编码不变，旧程序哈希不变。
同批修复（都是「对的程序编译不过」或「语义差集」）：常量表达式里的内置函数调用被误报为 SEM-016；混合类型的常量除零（`1.5 / 0`）未被诊断；`trim` 沿用 DuckDB 默认行为、不去制表符。
~~已知语义差集~~（**2026-12-14 已定稿并消除**，见 §7.10）：`lower` / `upper` 原规范写 Unicode 全映射、DuckDB 实现为简单映射。量化后决策为「锁定 Unicode 版本 + Pebble 内置简单映射表 + 双后端从表实现」。

下一步（按序，2026-11-28 修订）：~~M2~~（已完成，2026-12-26 移至特性分支 `feature/approval-signing`）→ ~~威胁模型与恶意查询测试集~~（✅ ch13）→ 更多语义边界测试（Kleene 反例矩阵、除零/溢出动态用例）→ v0.1.1 剩余项（字符串函数、join/distinct/write/print 硬化、Schema 版本仓库）与 `lower`/`upper` 差集的决定 → ~~M3 宿主 SDK 与资源配额~~（✅ ch13）→ M4 MLIR/LLVM 原生后端（主路线；Cranelift 占位已移除）→ M5 设计伙伴。Polars 第二后端已取消。M4 增补 AOT 必达目标并重排章节地图（2026-12-04），见 §3.3「M4-AOT 路线修订」。

### 7.2 M2 执行状态（2026-11-28；2026-12-26 移至特性分支）

**审批签名与独立 verifier 已从主干移除**，完整实现与教程第 12 章保存在特性分支 `feature/approval-signing`（`git switch feature/approval-signing`）：

- 移除内容：`pebble-hir::sign`（ed25519 密钥/签名/验签）、`ExecutionManifest.signature` 字段、CLI `keygen` / `sign` / `verify --pubkey`、`crates/pebble-verifier` 独立核验器、`approver.json` 演示密钥、教程第 12 章、CI 的 verifier 攻防矩阵与 signed-evidence 冒烟；
- 主干保留：哈希一致性证据链（build → run → verify）、`canonical.rs` 反序列化 roundtrip（native/JIT/AOT 运行仍依赖）、M3 预算与配额构建期检查；`verify` 不再做密码学真实性核验，也不再做独立读盘的工件/HIR/数据快照/预算第七项复核；
- 迁移方式：需要审批签名或独立核验时切到 `feature/approval-signing`；主干升级 `Cargo.lock` 后已移除 `ed25519-dalek` / `rand` 等签名依赖。

### 7.3 M3 执行状态（2026-11-28，教程第 13 章）

**资源配额与威胁模型已实现并验收**（budget 9 测全绿）：

- Schema lock 新增 `max_rows`（宿主行数上界承诺，进主体哈希）：`pebble lock --max-rows N`。
- 静态成本模型（`pebble-driver/src/budget.rs`）：从源 max_rows 推导最坏情况输出行数；join 是唯一乘法算子（saturating u128）；take/聚合收窄；全局聚合=1。预算与配额进 manifest，**审批者在审阅时就能看到最坏情况**。
- 配额：`build --quota-rows N` 超限即拒绝（SEM-018，span 指向肇事 join）；缺 max_rows 的源 + 配额 → 同样拒绝（不静默降级）。
- 超时：`run --timeout-secs N`，到期杀引擎 → RUN-004（轮询 try_wait + kill）。
- 内存上限：`SET memory_limit = '512MB';` 进 canonical SQL 前言 + `engine_config.memory_limit_mb` 进 manifest——运行时资源上限是被审内容。
- OOM 分类：DuckDB 报 "Out of Memory"/"memory limit" → RUN-004；其余引擎错误 → RUN-003。
- 威胁模型：`docs/threat-model.md`——12 格攻防矩阵，每行至少一个自动化测试；「明确不防」列了四条，不吹。
- 原独立 verifier 的第七项检查（预算↔配额一致性读盘复核）随 M2 移至特性分支 `feature/approval-signing`；主干由 build 端连同 `manifest.verify` 的哈希绑定保证，不提供独立读盘复核。

### 7.4 M4 执行状态（2026-11-30，教程第 14 章）

**MLIR 原生后端初探已实现**（pebble-mlir 5 测全绿）：

- Physical Plan 层（`pebble-hir/src/physical.rs`）：HIR 的执行决策具体化——扫描格式、哈希 join、向量化谓词、批大小 1024。**不反向污染 Logical HIR**。
- HIR → Physical Plan lowering：纯翻译——语义在 HIR 层全部确定，这里只添加执行属性。
- canonical MLIR 文本（`pebble-mlir/src/lib.rs`）：标准 `arith` 方言的 SSA 形式。FieldId 即函数参数身份（`%f0`），与 canonical HIR 一脉相承。
- `BackendArtifact::NativeMlir`：工件哈希对象是 MLIR 文本（MLIR 输入），非机器码（输出非 bit 稳定）。域分隔防止与 SQL 工件碰撞。
- 尚不能执行（初探产物）：melior + MLIR C 库是 ch15 的前置依赖。`pebble build --backend mlir` 加入时机在 MLIR 编译可用之后。
- 诚实边界：无向量化循环、无 null 传播 SSA 守卫、字符串函数以 `!pebble.` 前缀占位——全部写进 ch14「尚未做的事」。

### 7.5 v0.2 发布（2026-12-04，tag `v0.2.0`）

**本版冻结 v2 工件形态**（§7.1 的承诺兑现：发布之后再发生形态改变，必须升版本）：

- 工件形态基准：codegen 融合 v2 + HAVING 并层 + `SET memory_limit` 前言（ch10/11/13）。
- 里程碑快照：M0 证据链 + M3 资源配额（ch13）+ M4 native 落地与 melior IR 对象（ch14–17）；M2 签名/verifier 已移至特性分支。
- 原生后端状态（诚实标注）：`--backend native` 为 Rust 解释器（差分验证与 DuckDB 一致）；MLIR 侧只到 IR 对象构建 + verify，**JIT 执行不在本版**。
- CI（门禁 + melior job）：MSRV 1.100.1 locked / fmt / clippy / 全测试 / DuckDB e2e / docs_gate / MLIR+melior 双 OS。（原 verifier 攻防门禁随 M2 移至特性分支。）
- MLIR 预编译依赖经 CI 源码构建自动发布（`mlir-deps` Release），无本地上传产物；同版本重跑经产物缓存约 3 分钟。
- 发布产物：三平台二进制（linux/windows/macOS-aarch64）+ SHA256SUMS，由 `release.yml` 自动出。

### 7.6 M4 JIT 执行（2026-12-04，教程第 18 章）

**MLIR → LLVM → 机器码的执行链路已打通**（pebble-mlir JIT 4 测全绿，含 1033 例机器码↔解释器差分）：

- checked-null 编码进 IR：加法溢出用 xor-符号位惯用法（`xori/andi/cmpi/select`）在数据通路内检测；null 的物理 ABI = i128 打包（高 64 位标志、低 64 位值）——ch14 的 `!pebble.opt<T>` 在可执行层的具体答案。
- 差分：9 个边界（MAX+1、MIN-1、**MIN+0 必须不溢出**……）+ LCG 确定性 1024 例，JIT 机器码与解释器 `eval_arith` 逐例一致。P0 语义封闭到机器码层。
- API 形态：`CheckedAddJit` 编译一次、调用多次（1033 例测试从 20.2s 降到 0.17s——JIT 价值的直接体现）；`ExecutionEngine` 自持有翻译后的 LLVM IR，脱离 MLIR Context 存活。
- 血泪细节（已写进源码注释）：值必须 `extui` 零扩展——`extsi` 符号扩展让负值高位全 1，淹没 null 标志位，MIN+0 被差分当场抓出。
- 诚实边界：只 hardened 了 `+`；未接进 exec.rs 管道（`execute_plan` 仍走解释器）；i128 打包 ABI 优先单 result 槽可承载而非极致性能。

### 7.7 M4 JIT 接进执行管道（2026-12-04，教程第 19 章）

**`pebble run --backend native-jit` 已落地**（机器码差分 3+1 测全绿，双平台 CI 门禁化）：

- 骨架参数化：`ExprEngine` trait——解释器（ch15）与 MLIR JIT 共用同一 `execute_plan` 骨架；差分形态升级为「同骨架双引擎」。
- `jit_expr.rs`：THirExpr → MLIR 文本编译器。统一 packed-i128 ABI（ch18）；字符串 = (ptr,len) 参数 + null⟺len<0；字面量由宿主传参不嵌 IR（保持纯 arith/func 方言）；字符串相等 = 外部 `memcmp` + 长度核对（ExecutionEngine 自带进程符号解析）；Kleene And/Or 的 IR 惯用法 = 定义性值吸收 null。
- 三方闭环：DuckDB ≡ 解释器（ch16）+ 解释器 ≡ 机器码（本章）+ **DuckDB ≡ 机器码端到端**（`realtime_diff` 新测试直证两端）。
- 表达式级差分抓出第二个真 bug：`i64 as u128` 符号扩展让负数金额被编组成 null——两个整管道差分均未发现（`&&` 定义性 false 恰好吸收了同错），逐行细粒度测试抓到。修复 `as u64 as u128`。结论入教程：管道差分证结果一致，表达式差分证路径一致。
- receipt：`actual_engine.name = native-jit`——机器码执行进入证据链；非 feature 构建诚实报错。
- 诚实边界（ch22 逐项搬空）：表达式子集（无 f64/Sub/Mul/Div/cast/if）、聚合状态机在宿主（与主流引擎的 codegen 边界一致）、逐行编组无向量化。

### 7.8 M4-AOT 执行状态（2026-12-04，教程第 20 章）

**AOT 骨架已落地**（三方差分 2 测全绿，随 mlir gate 双平台门禁化）：`00_m0_revenue` 可编译成独立 `pipeline.exe` 运行，与解释器/JIT 逐行一致（含 null 密集变体）。

- 形态：`pipeline.exe = query.o（表达式机器码）+ pebble-runtime（骨架静态库）+ 生成的 shim`——与 clang 链 CRT 同构；链接由 rustc 直驱（`-Clink-arg` 传对象文件）。
- 新 crate `pebble-runtime`：骨架（exec）、解释器（eval）、编组（aot）迁入——单一事实源，pebble-mlir 依赖并 re-export 维持旧路径；jit_engine（melior 侧）留编译器侧。三个引擎（解释器/JIT/AOT）实现同一 `ExprEngine`。
- **packed ABI 教训（实测）**：MLIR 的 C 接口包装对 i128 返回走 RAX:RDX（SysV 风格），rustc 的 windows-msvc 期望 sret（Win64 风格）——直接 extern 声明拿到未写过的栈内存。AOT 调 `_mlir_<name>` packed 符号（指针数组 ABI，与 invoke_packed 同约定），编组与 JIT 共一份。
- 计划是数据：exe 以 `include_bytes!` 嵌入 canonical.hir，启动时反序列化 + lower；被编译的只有行级表达式（ch19 边界的 AOT 化）。
- 顺手修复两个 ch19 潜伏 bug（均为「静默错」）：VectorExtend 吞引擎错误（字符串绑定整列无声消失）→ `eval_field_or` 短路 + 错误传播；count(x) 把 Err 当非空计数 → 显式传播。
- 诚实边界（ch22+ 搬空）：表达式子集同 ch19、算子骨架在宿主、逐行编组、`pebble compile` CLI 与 receipt 集成在 ch26、机器码为派生工件（被审哈希对象仍是 canonical MLIR 文本）。

### 7.9 join 硬化与 native HashJoin（2026-12-14，教程第 21 章）

**join 在三条执行路径上都可信了**（join 差分 10 用例 + DAG 回归 2 + 端到端三方对拍全绿）：

- **前置 bug 修复**：物理计划 id 退化——`physical_walk` 在递归子节点**之前**取 `physical_id = ops.len()`，线性链上所有算子 id/input/root 全是 0（探针实证），执行器只靠 push 顺序硬撑。修复为「子节点 emit 之后取 id」，`physical_dag.rs` 钉住不变量（id 唯一=下标、输入指向更早算子、root 是终端、join 子树不相交）。
- **骨架 DAG 化**：从「单状态顺序线程」改为「`results[id]` 按 id 索引 + `take_result` 取走」，数据源从单个 CSV 改为 `HashMap<locator, csv>`；单源便捷入口保留但诚实检查（多源时报错不静默取第一个）。AOT 的 `run_plan` 走单源入口（多源 join 在 AOT 侧未支持，诚实标注）。
- **HashJoin**：语义对齐 DuckDB `INNER JOIN … ON`（`on` 为 `true` 才保留行对）。两级实现——顶层合取项的 `Field(l)==Field(r)` 提取为哈希键（build 右表/probe 左表），候选行对**合并后全谓词复核**；null 键永不匹配；提取不到时诚实退化为嵌套循环（正确性不依赖提取）。
- **四个语义分叉**（前两个是真 bug，此前无测试覆盖所以一路绿）：
  1. native CSV 把空单元读成 `Str("")`、DuckDB 读成 NULL → 可空字符串列的 null 语义分叉，**join 的 null 键竟匹配 null 键**。修复：`parse_csv` 记录引号标记，未加引号的空单元 = NULL，`""` = 空串。
  2. `Project` 只按 fid 拷贝不求值投影表达式 → 带 `as` 别名的投影（语义层分配新 id）静默变 NULL。修复：投影求值 `expr` 写入 `output`。
  3. `select` 同时取 `a.id` 和 `b.id` 被 SCH-003 拒绝——正确行为，测试改用别名。
  4. 物理计划 id 退化（见上）。
- 诚实边界：只有 inner join；等值键提取只认顶层合取项的直接形式；join 输出顺序未定义（与 SQL 一致，测试靠 sort 对齐）；聚合状态机仍在宿主。

### 7.10 `lower` / `upper` 语义定稿（2026-12-14，教程第 22 章）

**决策：锁定 Unicode 版本 + Pebble 内置简单映射表 + 两个后端都从表实现。** 规范从「Unicode 16.0 全映射」改为「Unicode 16.0 **逐码点简单**映射」。

量化（全量 1,112,064 码点，Rust 全映射 vs DuckDB 1.4.1）改变了问题的性质：

| 类别 | lower | upper | 合计 |
|---|---|---|---|
| 语义差异（简单 vs 全映射） | 1 | 28 | 29 |
| **Unicode 版本差异**（DuckDB 表旧、恒等未映射） | 75 | 150 | **225** |
| 合计 | 76 | 178 | **254** |

三条决定性事实：
1. **版本差异占 225/254**——原文档记的「百余个特殊码点」低估了，且没意识到更根本的问题：规范承诺某个 Unicode 版本，但引擎与语言运行时自带的表**都不可控**（DuckDB 升级会漂移；native 侧 Rust 的 `to_lowercase` 还随 rustc 漂移）。
2. **全映射在 SQL 里无法正确实现**——词尾 sigma 需要 lookahead，DuckDB 的 `regexp_replace` 用 RE2 不支持。选全映射等于放弃 DuckDB 后端的一致性。
3. **native 与 DuckDB 早已分叉**（Rust 全映射 vs DuckDB 简单映射）且从未被对拍覆盖。

定稿内容：
- **语义**：逐码点、一对一、无上下文规则（`lower("ΣΑΣ")` = `"σασ"`）、无区域特化（`lower("İ")` = `"i"`）、无映射即恒等（`upper("ß")` = `"ß"`——UnicodeData 的 `Simple_Uppercase_Mapping` 为空，全映射的 `SS` 只在 SpecialCasing 里，不采用）。
- **单一事实源**：`pebble-hir/src/case_map.rs`（Unicode 16.0.0，2933 条，从 UCD `UnicodeData.txt` 字段 13/14 可复现生成；含 6 个自检测试）。
- **DuckDB 守卫**：`translate(s, from, to)` 宏，from/to 是全部非恒等项（lower 1460 / upper 1477 码点）。**不用引擎的 `lower()`/`upper()`**——「事后修正差异码点」会误伤本来正确的字符（把 A→B 的修正应用到原本就是 B 的输入上）。宏定义进 canonical 前言，是被审内容。**验收：全量码点对拍，Pebble 表 vs DuckDB 宏，差异 0。**
- **native 侧**：查表（`pebble_hir::case_map::lower/upper`），解释器与常量折叠同源——不再用 Rust std 的全映射。
- **语义版本绑定**：`SEMANTICS_VERSION` 升到 `pebble-semantics-0.2`（进 canonical HIR → 所有程序的 HIR 哈希改变，这是语义变更的诚实表现）；**run 时核对 manifest 的语义版本，不一致则拒绝执行（RUN-005）**——否则「按旧语义审批的 manifest」会被新二进制悄悄重新解释。两条 run 路径都拒绝，已测。
- ch11 的三处 special case 差集随之删除；`string_builtins_on_duckdb_match_the_spec` 的期望值改为直接取 Pebble 表。

### 7.11 语义边界矩阵与 distinct 硬化（2026-12-14，教程第 23 章）

**v0.1.1 剩余项里的「测试网加密」完成**（矩阵 4 测全绿，含机器码路径）：

- **Kleene 9 格反例矩阵**：9 行数据覆盖 (T/F/N)×(T/F/N)，强 Kleene 的两条吸收律（`F&&N=F`、`T||N=T`）逐格钉住——它们是与弱 Kleene（Bochvar）的分界。
- **checked-null 动态用例**：`MAX+1`、`MIN/-1`、`MIN%-1`、`MIN*-1`、除零、`1e308*10`（f64 非有限）。
- **distinct 硬化**：null 键归组（null 与 null 相同）、f64 零值同一性（`-0.0` ≡ `0.0`）、多列去重、屏障语义。
- **抓到 DuckDB 端守卫漏洞**（ch06 论证过 HUGEINT 够宽，但没验证 `/` 的返回类型）：DuckDB 的 `/` 是**浮点**除法，HUGEINT 相除返回 DOUBLE，53 位尾数让 `MAX/1` 与 `MIN/-1` 在 BETWEEN 判断中通过、CAST 回 BIGINT 时报错。修复：改用整数除法 `//`（返回 HUGEINT、向零截断，与 Rust 一致）；`MOD(MIN,-1)` 补显式特判（DuckDB 原生报 Overflow，Pebble 语义是 null）。
- **抓到两个渲染/规范化分叉**：native 的 CSV 读入未做 f64 零值规范化（`-0.0` 保留 → distinct 输出 `-0`，DuckDB 输出 `0.0`）；`render_value` 用 `to_string()` 把 `1.0` 渲染成 `"1"`（DuckDB 输出 `"1.0"`）。修复：读入时 `-0.0 → +0.0`，渲染改 `{:?}`。
- **工件版本 v2 → v3**：守卫改了 canonical SQL 正文 → 所有程序的工件哈希改变；按 §7.1「发布之后的形态改变必须升版本」升头标。docs_gate 当场抓到 ch10/ch11 的示例 SQL 头还写着 v2。
- 诚实边界：算术全集不含 JIT（Sub/Mul/Div/Mod/f64 不在 JIT 表达式子集，显式报错）；null 与科学计数法指数符号两处归一化是**摘要渲染**差异（已在测试注释说明）；`write`/`print` 仍未硬化（native 只物化不落盘）。

### 7.12 write 终端硬化（2026-12-14，教程第 24 章）

**native 的 `write` 终端真落盘了**（渲染 5 单测 + 三方逐字节对拍 3 用例全绿）：

- **落盘在宿主层**：runtime 保持纯计算（物化 `NativeResult`），driver 负责渲染 + `write_atomic`——符合受控效应红线（变换核心无用户可见任意副作用）。
- **CSV 渲染规则全部实测自 DuckDB `COPY TO (HEADER, DELIMITER ',')`**（`pebble-runtime/src/csv_out.rs`）：null → 裸空、**空串 → `""`**（否则与 null 无法区分）、含 `,` `"` `\n` `\r` 加引号且内部引号翻倍、空格/tab/反斜杠不需引号、f64 `{:?}`、行尾 LF 且末尾带换行、表头同样转义。
- **三方逐字节对拍**（`write_diff.rs`）：转义全集 / 空结果集 / join+聚合后落盘——DuckDB 与 native（及机器码）写出的文件字节一致。唯一归一化是 f64 科学计数法指数符号（`1e307` vs `1e+307`）。
- **JIT 字符串结果缺口（修了最误导人的部分）**：字符串节点的 `ptr|len` 标记泄漏成返回值会生成非法 IR，报错是一大段内部 IR 文本。修复：`codegen_func` 提前拒绝标记泄漏 / 字符串结果 / f64 结果，给一句人能看懂的话。
- **输入侧三个缺口（记录边界，留给下一章）**：引号转义 `""`（native 解析器不支持）、引号内换行（native 不支持，DuckDB sniffer 拒绝整份文件）、**`""` 的 null/空串语义分叉**（DuckDB 读成 null，native 按 RFC 4180 读成空串——对齐要改 codegen 的 `allow_quoted_nulls`，会动 canonical SQL 并升工件版本，且需先定语义）。
- 诚实边界：print 仍是摘要（≡ collect）；路径不做沙箱（路径进 canonical SQL 是被审内容，但 Pebble 不限制可写位置）；JIT 不支持字符串结果（输出侧转义的三方覆盖由 runtime 单测 + DuckDB≡解释器承担）；AOT 的 write 未接（`run_plan` 仍只物化）。

### 7.13 CSV 输入解析硬化（2026-12-14，教程第 25 章）

**ch24 记录的三个输入侧缺口全部收口**（解析器 8 单测 + 三方对拍 4 用例全绿，含机器码）：

- **语义定稿**（与 RFC 4180 一致，正是 ch20/ch21 native 侧已有的规则）：未加引号的空字段 = NULL；加引号的空字段 `""` = 空字符串；引号内的 `""` = 字面引号；引号内的分隔符与换行 = 字面。
- **先实测再动手**：DuckDB 的 sniffer 读不了含内嵌换行的文件（给了显式方言也照跑）——`auto_detect = false` 才能绕开；`""` 默认读成 NULL——`allow_quoted_nulls = false` 才是空串。两者都写进 codegen：方言是 Pebble 的语义决定，不该让引擎猜。
- **native 解析器重写为状态机**：旧实现按 `text.lines()` 逐行处理，引号内换行会切断记录、`""` 会被吞掉——复杂 CSV **静默读错**（不报错，错值）。新实现逐字符扫描，8 个单测钉住普通字段/引号内逗号/转义引号/引号内换行/空串 vs NULL/CRLF/空行跳过/末尾无换行。
- **两个顺带抓到的 bug**：
  1. JIT 的 `is_null(str)`——字符串参数的 `ptr|len` 标记被直接 `unpack`，生成非法 IR（ch24 的标记泄漏检查只覆盖返回值，这是中间子表达式）。修复：`IsNull` 支持字符串（null ⟺ `len < 0`）+ `unpack` 遇到标记直接报清晰错误。
  2. 摘要渲染分叉——DuckDB 摘要来自 `duckdb -csv`（带 CSV 转义），native 用 `render_value` 裸拼。修复：native 摘要改用 `csv_out::render_row_duckdb`；`render_value` 删除。
- **工件版本 v3 → v4**：`read_csv` 参数变了 → 所有程序 canonical SQL 变 → 哈希变。docs_gate 抓到 ch10/ch11 示例过期；`single_operator_pipelines_keep_the_v1_text` 的参照物是 v1 的 scan 文本，注释已说明这是跨版本的方言显式化、与融合无关。
- 诚实边界：非法 CSV 两端行为不同（native 宽松、DuckDB `strict_mode` 报错）——合法 RFC 4180 一致是验收范围；只支持固定方言（不可配置）；f64 科学计数法摘要仍有字面差异（数值相等）。

### 7.14 表达式全集 IR 编码（2026-12-14，教程第 26 章）

**ch19 诚实边界清单里「表达式」这一层搬空**（语义矩阵 6 用例三方对拍全绿，含机器码）：

- **i64 checked 算术全集**：Sub / Mul / Div / Mod / Negate。溢出判据取自 Rust `checked_*` 语义——Sub 用 `(a^b)&(a^r)<0`；**Mul 用 i128 精确相乘后查值域**（i64×i64 不溢出 i128，比 `mulhi` 的符号处理更不容易错）；Div/Mod 判除零与 `MIN / -1`。**除/模先保护再算**（`arith.divsi` 对 0 与 MIN/-1 是 UB）：除数 select 成 1 → 算 → 结果 select 成 0 → flag 置上。ch23 的矩阵就是这段的验收网。
- **f64 进 packed ABI**：低 64 位存**位模式**，`arith.bitcast i64 ↔ f64` 往返——不新增参数槽；编组只加 `f.to_bits()` / `f64::from_bits`（JIT 与 AOT 共用一份，两条路径同时受益）。语义逐条对应解释器：除零 → null、非有限 → null（`(r < +inf) && (r > -inf)`，NaN 两者皆 false）、零值规范化（`cmpf oeq` 对 ±0.0 都 true → select 成 +0.0）。
- **if / cast**：if 是纯表达式，两支都求值后 `arith.select`（条件仅 true 走 then，false 与 null 走 else）；cast 的 i64→f64 用 `arith.sitofp`，f64→i64 用 **`math.roundeven`**（arith 没有这个 op）+ 值域检查（越界 → null，`arith.fptosi` 对越界是 UB，所以先 select 到 0）。
- **一个顺序陷阱**：f64 分支最初放在 i64 算术分支**之后**——f64 的 Mul/Div/Sub/Add 全被 i64 分支截走，**位模式被当整数相乘**（1.5*10 的位模式相乘溢出 → null）。测试当场抓到（`fmul` 全 NULL、值乱成 `5e-324`）。教训：**两种类型共用同一 ABI 表示时，判别必须最先做**，否则「按表示解释」会静默算错。
- 仍不在子集里：字符串结果（packed 装不下 ptr+len）、string ↔ 数字的 cast（需运行时解析）、聚合调用（骨架在宿主）。遇到即提前拒绝并给清晰错误（ch24/ch25 的教训）。

### 7.15 行级算子进 IR：批函数与列缓冲 ABI（2026-12-14，教程第 27 章）

**ch19 立的边界「表达式编译、算子控制流在宿主」往前推了一格**——行循环本身进 IR（`scf.for`）：

- **批函数**：`filter → extend → select` 的行级链编译成一个函数，一次调用处理整批行。ABI：`@pebble_batch(%in, %n_in, %ncols, %out) -> i64`，输入/输出都是 packed i128 **行主序**列缓冲。循环体 = 加载被引用列 → 谓词（内联 ch26 的 `gen_expr`）→ `scf.if` 内求 extend 绑定与输出列并写 `out[o * n_out + col]`。
- **列缓冲编组在 runtime**（`pebble-runtime/src/batch.rs`），packed 编码与 `aot::pack_value` 同一约定——JIT 与 AOT 共用一份（ch19 的教训：编组有两份，差分就保不住 ABI 一致性）。
- **三个探针换来的事实**（不看就一定会踩）：① **`convert-to-llvm` 不降级 `scf`**——必须先跑 `convert-scf-to-cf`，否则留下 `unrealized_conversion_cast`，ExecutionEngine 创建失败（ch19 的纯 arith IR 一直用不上这条）；② `scf.for` 的归纳变量是 `index`；③ `invoke_packed` 的参数是「指向参数值的指针」——`%in: i64` 期望数据地址的整数值，传 `Vec` 结构体地址会访问违例。
- **命中与回退**（`try_execute_batch`）：链后直接是终端 → 走批函数；链后还有屏障算子（sort/distinct/join/agg）、链里有字符串列、没有行级链 → **回退行式**。回退不报错，所以测试显式断言「该命中时命中、该回退时回退」。
- **生成顺序的坑**：`gen_expr` 直接 push 到 `cg.lines`，`scf.if` 的开头必须在生成内容**之前**发出。
- 诚实边界：只覆盖「链后直接是终端」的形状；字符串列不进批函数；sort/distinct/join/aggregate 仍在宿主；**本轮不是性能优化**——省掉的是每行一次的 FFI 调用与编组，没有做真向量化（列主序 + SIMD 是下一步）。

### 7.16 聚合状态机进 IR（2026-12-14，教程第 28 章）

**ch19 边界里最后一块大的宿主控制流搬进机器码**（聚合批函数 5 单测 + 端到端 3 测全绿）：

- **探针证伪了「哈希表留宿主」的方案**：`#[no_mangle] extern "C"` 的 Rust 函数在 **exe 里不是导出符号**，JIT 的符号搜索器（`SearchForAddressOfSymbol`）解析不到 → `InvokeFunction` 失败。ch19 的 `memcmp` 能用是因为它在**已加载的 UCRT/libc DLL** 里。所以宿主只分配缓冲区，**开放寻址探测与累加全部在 IR 里**（`scf.while` + 算术）。
- **ABI**：`@pebble_agg(%in, %n_in, %ncols, %table, %mask, %acc) -> i64`。`%table` 每槽 `nkeys` 个 packed i128（分组键），`%acc` 每组 `2 × naggs` 个（累加器）；容量是 2 的幂、装载因子 ≤ 0.5（宿主保证线性探测不退化）。
- **空槽标记必须是 `2 << 64`，不能是 null 标志**：null 键本身是合法键（null 归一组），若空槽 = null 标志，null 键的行会把每个空槽都当成「未命中且空」→ 每次新建组。packed 高位只可能是 0/1，2 不可能由任何键产生。
- **第一版踩的两个坑**：① 写键与清零累加器必须用 `scf.if is_new` 保护（无条件写会清掉已有组的累加器）；② `scf.while` 退出时的 slot 必须是**命中的槽**（`select(found, %sl2, s_wrap)`）——第一版 yield 的是下一个槽，累加器写到了隔壁组。
- **avg 的 sum 恒为 f64**（解释器 `total += v as f64`）——即使参数是 i64 也要先 `sitofp`；第一版按参数类型走 i64 路径，解码出 `7.4e-323`（测试当场抓到）。
- **输入缓冲只含数值/布尔列**，但**读 CSV 用完整列映射、打包才用过滤后的列**——否则 `read_csv` 的 `field_ids[i] ↔ schema.fields[i]` 配对错位。
- 命中与回退：字符串分组键/参数、聚合后还有算子 → 回退行式（测试显式断言）。
- 诚实边界：字符串键不在子集；只覆盖「聚合后直接是终端」；聚合输出顺序未定义（对拍要排序）；`sum` 的 i64 溢出在 IR 里标成「槽 1 = 2」，宿主读到后报错（与解释器一致）。

### 7.17 sort/take 接入批函数与 print 落 stdout（2026-12-14，教程第 29 章）

**ch27 的「链后直接是终端」放宽到「链 → sort → take → 终端」**（批函数 4 测 + 语义矩阵 6 测全绿）：

- **分工：键在 IR、排序在宿主、take 在宿主**。ch28 的探针已证伪「IR 回调 Rust 函数」，排序要么全在 IR（自己实现排序算法），要么在宿主。选后者是因为代价与收益不对称——排序键的**计算**是表达式（ch26 已能内联，大头）；排序算法是「比较 + 交换」的控制流，写进 IR 要处理稳定性、nulls last、多键、desc，几百行 IR 换不来可读性与性能；宿主 `sort_by` 是一次 O(n log n)，批函数的收益（省掉每行 FFI 调用）不受影响。
- **排序键列接在输出缓冲末尾**（`RowChain.sort_keys`）——键与业务列同批求出，宿主拿到的是「已带键的行」。
- **偏移陷阱**：输出缓冲行宽是 `ncols_out`（业务列 + 排序键列），但解包只取业务列——`unpack_rows` 原按 `fids.len()` 算偏移，遇排序键列就错位（症状：id 列读出 amount 的值）。修法：`unpack_rows` 加 `row_width` 参数，偏移按缓冲实际行宽算。
- **宿主排序语义**与 `exec::compare_values` 一致：逐键比较、nulls last、desc 反转、稳定排序；跨类型按 Debug 串稳定排序（不 panic 是底线）。take 在排序**之后**（负数按 0）。
- **print 落 stdout**：受控终端效应——计算核心不打印，宿主层 `print!` 渲染好的 CSV（含表头，与 write 同一套规则）；摘要同时保留（回执要有证据）。
- **顺带修的输出列类型解码**：批函数输出列的 fid 是 extend/投影分配的新 id、不在 schema 里，按 schema 取类型会 fallback 成 i64——f64 被解成位模式、bool 被解成 0/1（`15.0` 变成 `4624633867356078080`）。修法与 ch28 的分组键同源：**类型取自表达式的静态类型**。
- 诚实边界：排序内核在宿主（刻意分工，不是没做完）；distinct/join 仍回退行式；聚合后接 sort 仍回退。

### 7.18 `pebble compile` 与证据链收口（2026-12-14，教程第 30 章）

**M4-AOT 路线收口**——ch20 的 AOT 骨架接成完整证据链（端到端 3 测全绿）：

- **被审对象从 plan.sql 换成 exe**：四条 run 路径的提交工件各不相同——duckdb 交 `plan.sql`、native/native-jit 交 `canonical.hir`、**aot 交 `pipeline.exe`**。AOT 的执行者是 exe，审批者批准的是「这个 exe 会跑出这个结果」，所以 `compile.json` 记 exe 内容哈希，`run --backend aot` 用它绑定回执。
- **exe 自证来源**：shim 里嵌 `PLAN_HIR_HASH` 常量，启动时经 **stderr** 自报（stdout 只有 CSV 数据，便于与其它后端逐字对拍）。
- **两道核对**（任一不符 → 写失败回执，失败也是证据）：① exe 内容哈希 == `compile.json`（防 exe 被换）；② exe 自报的计划哈希 == `compile.json` 的 hir_hash == 已审 manifest（防 exe 嵌入的不是已审计划）。篡改 exe 的测试已覆盖。
- **rlib 定位**：从 ch20 的测试搬进 driver——`target/debug/libpebble_runtime.rlib` 与 `build/pebble-runtime/<hash>/out/` 变体里取 mtime 最新者（根拷贝可能滞后于最新 feature 变体），`search_dirs` 收全部 `out` 目录。
- **三方差分**：AOT ≡ 解释器 ≡ DuckDB（跳过表头行——AOT 的 stdout 是完整 CSV 含表头，native 摘要不含）。
- 诚实边界：AOT 只吃一个 CSV 参数（多源 join 未接）；exe 不做数据 TOCTOU（那是宿主 `run` 的职责）；`compile` 需要 `--features mlir-jit`；exe 依赖本机 rustc 与 rlib，不跨机器。

**M4-AOT 形态至此完整**：同一份 canonical HIR，四条执行路径（DuckDB SQL / Rust 解释器 / MLIR JIT / AOT exe），三方差分；表达式、行循环、聚合状态机都已进机器码（ch26–ch28），证据链覆盖到 exe 本身。

### 7.19 全量 AOT 巡检与三处修复（2026-12-18）

**巡检范围**：examples 7 个样例 + codegen fixtures 3 个，逐一 `pebble compile` → `run --backend aot` → 与 native 逐行对照。修复三处真实问题（`compile_aot` 新增纯字段程序与 null/空串渲染两项回归测试）：

- **空表达式集崩溃**：纯字段程序（distinct/纯投影/纯字段排序键，`expr_sites` 为空）走到 `dump_to_object_file` 是 SimpleObjectCache 的空指针解引用——04_select_distinct **编译即崩**（不是报错）。修复：空集跳过整个机器码环节——无 `query.o`、无 extern 声明、链接不传 `-Clink-arg`；exe 只剩骨架与数据搬运，证据链不受损（AOT 的被审对象本来就是整颗 exe）。
- **exe 的 null 渲染分歧**：stdout 把 null 打成 `null` 字面量，而 native/write 按 ch24 的 CSV 约定打裸空——逐字节对拍当场破（fusion_demo 实测：`5,c2,null` vs `5,c2,`）。修复：`render_csv` 委托 `csv_out::render_csv_duckdb`（null → 裸空、空串 → `""`、分隔符转义——渲染规则单一事实源）。
- **DuckDB run 路径的 null 渲染**：CLI `-csv` 模式默认打 `NULL` 字面量，与 CSV 约定不符——此前测试数据无 null，一直没暴露。修复：`duckdb -nullvalue ''`（flag 只改输出渲染，不碰提交的 SQL 脚本，回执的提交哈希不受影响）。
- （2026-12-26 注：原「未签名 manifest 警告」随审批签名功能一起移除，四个后端不再打印该提示。）

巡检结论（诚实）：**AOT 机器链路在全部可运行程序上验证通过**（00_m0_revenue、cast/fusion/having fixtures、新增纯字段回归——编译、链接、双哈希核对、输出逐字一致）。五个样例的败因在数据与子集边界，非 AOT 缺陷：01/03 是字符串表达式子集（拼接、字符串结果的 if——ch25 诚实边界，编译期诚实报错）；06 是 memory 表（数据来自宿主注册，DAG 场景）。

**parquet fixtures 补齐（同日）**：`users.parquet` / `orders.parquet` 数据集入库（仓库根，匹配 locks 的 schema；`.gitattributes` 标记 binary 防行尾转换）。数据是**手工验算过的**——null amount、无匹配用户的孤儿订单（uid=9）、重复城市，每个语义分叉都有对应行。`parquet_examples.rs` 钉住 01/02/04/05 的 DuckDB 端到端：distinct/分组统计/join+having+write/字符串拼接+write，写出文件逐字节断言。native/aot/jit 对 parquet 扫描仍只支持 CSV（这些样例是 DuckDB 路径专属——诚实边界不变）。

### 7.20 性能基线（2026-12-19）

**首次量化**（`scripts/bench.ps1`，1M 行确定性数据，报告见 `docs/benchmark-2026-12-19.md`）：DuckDB 全场领先 2.6–4 倍——瓶颈是 `read_csv → BTreeMap` 行式物化（三引擎共用），不是表达式层。两个结构性发现：**杀手级 Demo 的形状碰不到批函数机器码**——`chain_has_string` 按整表列拒绝（字符串表上的数值查询也逐行），聚合批只认「聚合直接接终端」（having/select/sort/take 在后即拒）；命中的形状里机器码赢 16–19%（W3 行链批 / W5 聚合批，经探针验证命中状态）。测基准当天顺手修掉两个真性能 bug：`cmd_compile` 一律链 debug rlib（release exe 慢 2.7 倍——按 `cfg!(debug_assertions)` 匹配 profile）；`invoke_packed` 按行字符串查符号表（1M 行放大成 2.2 倍——编译期解析 packed 指针直调，差分全绿）。AOT 与解释器端到端打平：证据链的代价在毫秒级；AOT 的价值在摊销编译，不在引擎加速（逐行路径上编组开销 ≈ 解释开销）。下一步杠杆按性价比：列裁剪下推进批判定 → 聚合批接 post-agg 算子链 → AOT shim 批化 → 列式内存布局。
