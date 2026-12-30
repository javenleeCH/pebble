# 03 语义分析与 HIR

目标：AST 只有名字拼写和语法树；语义层负责**解析域**（字段属于哪个源/别名）、**定类型**
（可空性跟着走）、**查错误**，最后把 AST 降级（lowering）成带 `FieldId` 和 `Type` 的 HIR。

对应源码：`crates/pebble-semantics/src/lib.rs`（约 2.2k 行，核心函数都有注释）

## 流程总图

```mermaid
flowchart TD
    P["Program (AST)"] --> C["Catalog<br/>加载 tests/locks/*.lock.json"]
    C --> L["Lowerer::run(pipeline)"]
    L --> S1["lower_source<br/>查 lock → 源 Schema"]
    S1 --> O["逐个算子 lower_*"]
    O --> T["终端 Terminal"]
    T --> V["hir.validate()"]
    V --> H["Some(Hir) / None (有诊断)"]
    O -.->|"任何一步出错"| D["diags.error(Code, msg, Span)"]
    O -.->|"名字失败"| X["毒化占位字段<br/>下游引用沉默失败"]
```

`compile(program, catalog, &mut diags)` 的契约：**有 Error 诊断 → 返回 None**，绝不输出带伤 HIR；
没有错误却拿不到 HIR 视为编译器 bug（会补一条内部错误诊断）。

## 1. 源与 Schema

`Table("tests/data/orders.csv") as o` 必须能在 `Catalog` 里找到 identity = `table:tests/data/orders.csv`
的 lock；否则报 `SCH-001`（缺 Schema lock）。lock 就是字段声明：

```json
{
  "lock_version": 1,
  "source": { "kind": "table", "locator": "tests/data/orders.csv" },
  "fields": [
    { "name": "order_id", "type": "i64", "optional": false },
    { "name": "amount",   "type": "i64", "optional": true }
  ]
}
```

描述符进 HIR 时被规范化（`normalize_locator` 把 `\` 转 `/`、折叠空段），
并生成带唯一 `FieldId` 的 `Schema`。

## 2. 表达式解析：名字 + 类型 + 可空性

`resolve_expr(expr, schema, ...) -> Option<THirExpr>` 是核心递归函数：

```text
字段引用 o.amount
   │ 找别名 o 对应哪个源
   │ 在可见 Schema 里找字段
   ├─ 找不到        → SEM-001 未知字段
   ├─ 裸名有歧义    → SEM-011
   └─ 找到 → THirExpr::Field { field: FieldId, ty: ?i64 }
```

**不变量：每个 `THirExpr` 都自带 `ty: Type`**，类型只有五种：

```rust
pub enum Type { I64, F64, Bool, Str, Opt(Box<Type>) }
```

可空性规则（读代码时对照）：

```mermaid
flowchart LR
    A["x: i64, y: i64"] --> B["x + y : i64"]
    C["x: ?i64, y: i64"] --> D["x + y : ?i64<br/>（严格 null 传播）"]
    E["x / y"] --> F["可能除零 → 结果 ?i64<br/>（checked-null）"]
    G["x == null"] --> H["IsNull(x) : Bool<br/>（恒 bool，不是可空）"]
    I["if (c) a else b"] --> J["两侧类型需统一<br/>→ union 可空性"]
```

几个容易混的点：
- **Kleene 三值逻辑**：`and/or` 短路规则不同（`true || null = true`，`false && null = false`），
  代码在 `resolve_binary` 与 `eval.rs` 各有一份实现（常量折叠也复用同一规则）；
- **谓词必须 base bool**：`filter`/`having` 的参数检查 `check_predicate`；
- **流敏非空收缩**：`narrow` 用 `nn_set` 收集「谓词为 true 时必然非空」的字段，filter 输出 Schema 把 `?T` 收窄为 `T`；
- **cast**：只允许四种安全转换，可能失败的转换返回 `Opt`。

## 3. 聚合与作用域

- `group_by` 必须紧跟 `agg`（否则 `SEM-005`）；分组键只接受字段引用；
- 聚合签名由 `agg_signature` 推导：`count() → i64`，`sum/min/max/avg(?T)` 参数可空则结果可空；
- `select` 产生新作用域：输出名替代原名，之后只能引用新名；
- `extend` 的多个绑定**互相不可见**（RHS 环境是输入行），同名覆盖保留原位置换新身份；
- `join` 右表必须是源节点；两表重名字段裸引用报歧义。

## 4. 多错误报告与毒化（读这段最提升功力）

一个复杂流水线里可能有多处独立错误。语义层不使用「遇错即停」，而是：

```mermaid
flowchart TD
    A["extend { a = 1 + true, b = 2 + 3 }"] --> B["a 解析失败<br/>报 SEM-002"]
    B --> C["a 写入 poisoned 集合<br/>占位字段 a: <error>"]
    D["b 独立检查"] --> E["2 + 3 : i64<br/>正常产生绑定"]
    C --> F["后续 filter(a > 0)"]
    F --> G["a 被毒化 → 沉默失败<br/>不再重复报错"]
```

- `poisoned: BTreeSet<FieldId>` 记下定义失败的名字；
- 下游引用这些字段时直接失败但不报错（根因只报一次）；
- 每个算子内部各个独立部分逐个检查，互不影响；
- 最后 `compile` 统一检查 `diags.has_error()`，有错就不返回 HIR。

## 5. HIR 长什么样

跑 `pebble build` 看 `target/pebble/00_m0_revenue/plan.txt`：

```text
HIR (root=7, semantics=pebble-semantics-0.2)
  node 0 <- []   | Source#0 Table(tests/data/orders.csv) | f0:order_id:i64, f1:status:string, f2:amount:?i64, f3:score:f64, f4:customer_id:string
  node 1 <- [0]  | Filter | f0:order_id:i64, f1:status:string, f2:amount:i64, ...
  node 2 <- [1]  | Aggregate(keys=1) | f5:customer_id:string, f6:order_count:i64, f7:revenue:?i64
  node 3 <- [2]  | Filter | ...
  node 4 <- [3]  | Select | ...
  node 5 <- [4]  | Sort | ...
  node 6 <- [5]  | Take(20) | ...
  node 7 <- [6]  | Terminal::Collect | ...
```

注意 node 1 的 `amount` 从 `?i64` 收缩成了 `i64`——正是 `o.amount != null` 的流敏收缩。

`Hir::validate()` 会检查结构不变量：终端可达、节点 id 与位置一致、字段引用闭合（输入 schema 里的字段才能被引用）。

## 本章练习

1. 写一条 `filter(o.amount > 0)` 然后用 `o.unknown`，看诊断是哪个错误码、有没有只报一次。
2. 在 `resolve_binary` 里找到除零可空性的推导位置，对照 runtime `eval.rs` 的除零处理。
3. 试着解释为什么 `x == null` 的结果类型是 `Bool` 而不是 `?Bool`。

自测：`cargo test --workspace --all-targets --locked`
