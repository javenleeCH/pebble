# 第 25 章 CSV 输入解析硬化：语义定稿、状态机重写与工件版本 v4

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-runtime/src/exec.rs`（`parse_csv` 状态机）、
> `crates/pebble-duckdb/src/lib.rs`（`read_csv` 方言显式化）、`crates/pebble-mlir/src/jit_expr.rs`
> （`is_null(str)` + 标记泄漏防御）、`crates/pebble-driver/tests/csv_input_diff.rs`。
> 前置阅读：ch21（CSV null 规则）、ch23（渲染分叉）、ch24（记录的三个输入侧缺口）。

## 本章目标

1. 给 ch24 记录的**三个输入侧缺口**收口：`""` 语义定稿 + native 解析器支持引号转义与引号内换行；
2. 让两端读复杂 CSV 的结果**三方对拍**一致（含机器码）；
3. 修掉过程中抓到的**两个 JIT bug**（字符串标记泄漏的第二种形态、摘要渲染分叉）；
4. 因为 codegen 改了 SQL，按纪律升工件版本（v3 → v4）。

## 为什么先实测再动手

ch24 留下的三个缺口里，有两个要靠 DuckDB 的参数才能判断可行性。**先问引擎，再写实现**：

```sql
read_csv('x.csv', header = true, auto_detect = false, delim = ',',
         quote = '"', escape = '"', allow_quoted_nulls = false,
         columns = {...})
```

实测结论：

| 问题 | 答案 |
|---|---|
| 给了显式方言就能读内嵌换行吗？ | **不能**——sniffer 仍然跑，且对内嵌换行报「无法检测方言」 |
| `auto_detect = false` 呢？ | **能**——跳过 sniffer，按显式方言解析 |
| `""` 读成什么？ | 默认读成 **NULL**；`allow_quoted_nulls = false` 后读成**空串** |

于是语义定稿（与 RFC 4180 一致，也正是 ch20/ch21 native 侧已有的规则）：

> **未加引号的空字段 = NULL；加引号的空字段 `""` = 空字符串；引号内的 `""` = 字面引号；引号内的分隔符与换行 = 字面。**

## 代码走读

### 1）native 解析器：从按行切分到状态机

旧实现用 `text.lines()` 逐行处理 + 引号 toggle：引号内的换行会把记录切断、`""` 会被吞掉——
复杂 CSV **静默读错**（不报错，错值）。新实现逐字符扫描：

```rust
// 引号内：逗号与换行都是字面；"" 是字面引号；单个 " 退出引号模式
if in_quotes {
    match ch {
        '"' if chars.peek() == Some(&'"') => { chars.next(); current.push('"'); }
        '"' => in_quotes = false,
        _ => current.push(ch),
    }
    continue;
}
// 引号外：字段开头的 " 进入引号模式；, 结束字段；\n / \r\n 结束记录
```

8 个单元测试钉住：普通字段、引号内逗号、`""` 转义、引号内换行、空串 vs NULL、CRLF（引号外吃掉、引号内原样）、空行跳过、末尾无换行的最后一条记录。

### 2）DuckDB codegen：方言显式化

```rust
format!("read_csv({}, header = true, auto_detect = false, delim = ',', quote = '\"', \
         escape = '\"', allow_quoted_nulls = false, columns = {{{}}})", path, spec)
```

**为什么不依赖引擎的自动检测**：方言是 Pebble 的语义决定，不该让引擎猜——猜错了就是分叉。
`auto_detect = false` 同时解决了 sniffer 拒绝复杂 CSV 的问题。

### 3）两个顺带抓到的 bug

**JIT 的 `is_null(str)`**：`is_null(t.s)` 的参数是字符串字段——`gen_expr` 返回 `ptr|len` 标记，
`IsNull` 分支直接 `unpack` 它，生成 `arith.shrui %p0|%p1`（非法 IR），报错是一大段内部文本。
ch24 加的标记泄漏检查只覆盖**返回值**，这是**中间子表达式**。两处修复：

- `IsNull` 支持字符串参数（null ⟺ `len < 0`）；
- `unpack` 遇到 `|` 标记直接报清晰错误——任何未处理的标记泄漏都会得到一行人话，而不是 IR 文本。

**摘要渲染分叉**：DuckDB 路径的摘要来自 `duckdb -csv` 的 stdout（**带** CSV 转义：
`"has,comma"`、`""`），native 用 `render_value` 裸拼（不带）。修复：native 摘要改用
`csv_out::render_row_duckdb`（ch24 为 write 落盘写的同一套规则）。`render_value` 随之删除。

### 4）工件版本 v3 → v4

`read_csv` 参数变了 → 所有程序的 canonical SQL 变 → 工件哈希变。
按 §7.1 升头标。docs_gate 当场抓到 ch10/ch11 的示例 SQL 过期（`read_csv` 参数 + 头标），
连 `single_operator_pipelines_keep_the_v1_text` 这条「单算子 SQL 与 v1 逐字相同」也失效——
它的参照物是 v1 的 scan 文本，而 ch25 显式化方言是**跨版本**的改变，与融合无关
（测试注释已说明这一点）。

## 跑起来

```powershell
# 解析器规则单元测试（8 个）
cargo test -p pebble-runtime --lib csv_tests

# 复杂 CSV 三方对拍（含机器码）
cargo test -p pebble-driver --test csv_input_diff
cargo test -p pebble-driver --features mlir-jit --test csv_input_diff

# 教程 SQL 与实现一致性（升版本后必须同步）
cargo test -p pebble-driver --test docs_gate tutorial_generated
```

## 诚实边界

- **非法 CSV 两端行为不同**：native 解析器**宽松**（引号未闭合等不报错），DuckDB `strict_mode` 会报错。
  合法 RFC 4180 输入两端一致——这是本章的验收范围；
- **只支持 RFC 4180**：不支持自定义分隔符/引号/转义（方言是 Pebble 固定的，不是 CSV 的可配置项）；
- **f64 科学计数法**的摘要渲染仍与 DuckDB 有字面差异（`1e307` vs `1e+307`）——数值相等，测试归一化；
- **含内嵌换行的值在摘要里跨两行**（摘要是文本，不是 CSV）——所以对拍断言不能按行数算。

## 练习

1. **严格模式对齐**：让 native 解析器对「引号未闭合」「引号关闭后还有字符」报错，与 DuckDB 的
   `strict_mode` 行为对拍——注意错误必须进回执（RUN-003），不能 panic；
2. **方言扩展**：给 CSV 源加 `delim`/`quote` 的 lock 字段（lock 要升版本吗？），验证三方仍一致；
3. **大文件**：用 100MB 的 CSV 测状态机解析器的吞吐，对比旧实现——逐字符扫描有性能代价吗？
4. **`\r` 单独作行尾**：老 Mac 风格（只有 CR）的文件当前怎么处理？DuckDB 的 `new_line` 自动检测会选什么？

---

## 下一章

P0 表达式全集 IR 编码（Sub/Mul/Div、f64 finite、cast、if）+ 向量化批处理入口 ABI——搬空 ch19 诚实边界清单。
