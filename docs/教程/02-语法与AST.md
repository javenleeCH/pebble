# 02 语法与 AST

目标：递归下降把手写 Token 流解析成 AST，并在出错时尽量继续解析、报出所有独立错误。

对应源码：`crates/pebble-parser/src/parser.rs`、`ast.rs`

## 语法长什么样

一个程序 = 一个数据源 + 若干链式算子 + 一个终端：

```text
Program   := Pipeline EOF
Pipeline  := SourceOp ( '.' OpName '(' args ')' )* '.' TerminalOp '(' args ')'?
SourceOp  := Table(string) 'as' ident
           | MemoryTable(string) 'as' ident
OpName    := filter | extend | select | distinct | sort | join
           | group_by | agg | having
Terminal  := collect | print | write(string)

表达式优先级（从低到高）：
  or  →  and  →  not  →  比较(== != < <= > >=)  →  + -  →  * / %  →  一元 -  →  postfix(cast/if) → primary
primary   := 字面量 | null | 字段引用 | 函数调用 | '(' expr ')' | if(...)
```

例子（M0 样例节选）：

```pebble
Table("tests/data/orders.csv") as o
  .filter(o.status == "paid" && o.amount != null)
  .group_by(o.customer_id)
  .agg(order_count = count(), revenue = sum(o.amount),)
  .select(customer_id, order_count, revenue,)
  .sort(revenue desc,)
  .take(20)
  .collect()
```

## 解析器结构

```mermaid
flowchart TD
    A["parse(source, diags)"] --> B["lex(source, diags)"]
    B --> C["parse_program()"]
    C --> D["parse_pipeline()"]
    D --> E["parse_source()"]
    D --> F["循环 '.' → parse_element()"]
    F --> G["parse_operator(name)"]
    F --> H["parse_terminal(name)"]
    G --> I["parse_expr() 递归下降"]
    I --> J["parse_or → parse_and → ... → parse_primary"]
    E & F & I --> K{"遇到错误?"}
    K -->|是| L["diag.error(PAR-xxx)<br/>sync_to(...) 跳到安全点"]
    K -->|否| M["继续下一个算子"]
    L --> M
    M --> N["返回 Result<Program, PartialAst>"]
```

- **AST 只存语法**：`Expr::Field { alias, name, span }` 还不解析字段是否存在；`Op` 只记录算子形状；
- `parse` 返回 `Result<Program, PartialAst>`：`Err` 表示解析期间发生过错误、AST 是“带伤的”部分树，**不再进入语义层**（诊断已经收集完整）；
- 每个节点都带 `Span`，供后续诊断指回源码。

## 两个代表性解析点

### 1. 列表解析 `parse_list`

Pebble 的列表（select 项、agg 绑定、sort 键）容忍可选的尾逗号，并且每一项独立：

```text
.select(customer_id, order_count, revenue,)   → 3 个 SelectItem
.sort(revenue desc,)                          → 1 个 SortKey
.agg(order_count = count(), revenue = sum(o.amount),) → 2 个 AggBinding
```

某一项出错只跳过这一项，不会把整张列表判死——这正是“多个独立错误都能报出来”的基础。

### 2. 表达式优先级爬升

`parse_expr` 自己不做优先级判断，而是层层调用：

```text
parse_or ──▶ parse_and ──▶ parse_not ──▶ parse_cmp ──▶ parse_add
         ──▶ parse_mul ──▶ parse_unary ──▶ parse_postfix ──▶ parse_primary
```

因此 `a + b * c == 7 && flag` 会自然解析成 `((a + (b * c)) == 7) && flag`。

## 错误恢复：同步点

解析器出错后用 `sync_to` / `sync_pipeline` 跳到安全点：

```text
安全点：下一个 '.'（下一个算子） / 下一个 ','（下一项） / ')' / EOF
```

```mermaid
flowchart LR
    E["解析某算子出错"] --> R["报告 1 条错误<br/>（带准确 Span）"]
    R --> S["跳到下一个 '.'"]
    S --> C["继续解析后面算子"]
    C --> E2["后面独立错误照样能报出"]
```

设计要点：能报「缺括号」时不要误报后续为级联错误；同名/残渣 token 只报一次。

## 本章练习

1. 在 `parse_operator` 里找一个「未知算子名」的路径，看它如何跳过这个算子而不影响后续。
2. 增加一个 `take(0)` 的解析测试，确认真实语义层会怎么处理 `n <= 0`。
3. 用 `cargo test -p pebble-parser --lib` 跑一下 parser 单测，挑一个 `rejects_...` 看断言方式。

自测：`cargo test -p pebble-parser --lib`
