# 第 24 章 write 终端硬化（M4）：落盘、CSV 逐字节对拍与输入侧缺口

> **2026-12-28 历史说明**：DuckDB 后端已从主干移除（保存在特性分支 `feature/duckdb-backend`）。本章中涉及 DuckDB SQL / CLI / parquet 对比的内容仅作历史与语义参考；当前可运行主线为 `native`（默认）/ `native-jit`（MLIR）/ `aot`（LLVM），被审工件为 canonical HIR。

> 对应文件：`crates/pebble-runtime/src/csv_out.rs`、`crates/pebble-driver/src/lib.rs`（native 路径的
> Write 分支）、`crates/pebble-mlir/src/jit_expr.rs`（提前拒绝）、`crates/pebble-driver/tests/write_diff.rs`。
> 前置阅读：ch06（DuckDB 语义守卫）、ch21（CSV null 规则）、ch23（渲染格式分叉）。

## 本章目标

1. 让 native 后端的 `write` 终端**真的落盘**（此前只物化——能力缺口）；
2. 输出格式与 DuckDB `COPY TO` **逐字节一致**，三方对拍验收；
3. 落盘放在**宿主层**而非计算核心（受控效应红线）；
4. 把过程中暴露的**输入侧 CSV 缺口**与 **JIT 字符串结果缺口**诚实记录并修掉其中最误导人的那个。

## 为什么落盘不能在计算核心里

`design-decisions.md` 的受控效应红线：变换核心无用户可见任意副作用，输入输出只能经显式宿主能力边界。
`write` / `print` 是**受控终端效应**——所以 runtime 保持纯计算（只物化 `NativeResult`），
**driver 负责渲染与写文件**：

```text
native 执行 → NativeResult（纯数据）
           → pebble_runtime::csv_out::render_csv_duckdb（纯函数）
           → driver: write_atomic（宿主效应）
```

`write_atomic` 是现成的（工件原子发布用同一个）：先写同目录临时文件再 rename——
半截输出文件比没有更糟，它看起来像一个能读的文件。

## 代码走读

### 1）CSV 渲染规则：全部来自实测

先用 `tools/duckdb.exe` 探明 `COPY … TO … (HEADER, DELIMITER ',')` 的规则，再实现——不是猜的：

| 值 | 输出 |
|---|---|
| null | 裸空（无引号） |
| **空字符串** | **`""`**（加引号——否则与 null 无法区分） |
| 含 `,` `"` `\n` `\r` | 双引号包裹，内部 `"` 翻倍 |
| 其他字符串 | 原样（空格、tab、反斜杠都不需要引号） |
| i64 / bool | 十进制 / `true` `false` |
| f64 | `{:?}`（`1.0` → `1.0`；`-0.0` 已在读入时规范化） |
| 行尾 | LF，文件末尾带换行；表头同样走转义规则 |

`csv_out.rs` 用 5 个单元测试钉住每条规则（null vs 空串、引号/逗号/换行/回车、标量、整篇结构、表头转义）。

### 2）三方逐字节对拍

`write_diff.rs` 让同一程序由三条路径各写一次文件，比对**字节**：

```text
id,s,i,f,b,q,nl,tab,bs,empty
1,plain,10,1.5,true,"has""quote","has
newline",a	b,back\slash,""
3,,30,0.0,true,...          ← null 裸空 vs 空串 "" 的区分
```

三个用例：转义全集 / 空结果集（只写表头）/ join+聚合后落盘。唯一归一化是 f64 科学计数法的指数符号
（Rust `1e307` vs DuckDB `1e+307`——数值相等、字面不同，ch23 已建立同一归一化）。

### 3）两个缺口与它们的修法

**JIT 字符串结果（修了最误导人的部分）**：`extend({ q = "has\"quote" })` 的字符串字面量绑定让
`jit_expr` 生成了 `return %p0|%p1 : i128`——字符串节点的 `ptr|len` 标记泄漏成返回值，
MLIR 解析失败，**报错是一大段内部 IR 文本**。修复：`codegen_func` 在生成后立刻检查——
标记泄漏 / 字符串结果 / f64 结果都提前拒绝，给一句人能看懂的话。

**输入侧 CSV 三个缺口（记录边界，不在本章修）**：

| 缺口 | 现状 |
|---|---|
| 引号转义 `""` | native 解析器不支持（ch21 已标注） |
| 引号内换行 | native 不支持；DuckDB 的 sniffer 直接拒绝整份文件 |
| **`""` 的 null/空串语义** | **DuckDB 读成 null，native 按 RFC 4180 读成空串**——真分叉 |

第三个是语义分叉：要对齐就得改 DuckDB codegen（`allow_quoted_nulls`），那会动 canonical SQL、
升工件版本，且要先定「CSV 里 `""` 是空串还是 null」的语义——留给「CSV 输入解析硬化」章。
本章的测试数据刻意避开这三种写法（转义规则改由程序内字面量构造），输出侧覆盖不受影响。

## 跑起来

```powershell
# 渲染规则单元测试
cargo test -p pebble-runtime --lib csv_out

# 三方落盘对拍（需 duckdb CLI）
cargo test -p pebble-driver --test write_diff
cargo test -p pebble-driver --features mlir-jit --test write_diff

# native 真落盘（此前只物化）
pebble run <build_dir> --backend native    # write 终端 → 原子写文件
```

## 诚实边界

- **输入侧三个缺口未修**（见上表）——native 的 CSV 解析器仍是极简版；
- **print 终端仍是摘要**：native 与 DuckDB 都把结果渲染成 receipt 的 `output_summary`，
  不直接写 stdout——print ≡ collect 在 driver 层；
- **路径不做沙箱**：`write` 的路径来自程序文本（进 canonical SQL，是被审内容），
  但 Pebble 不阻止它指向任意可写位置——那是宿主的权限边界；
- **JIT 不支持字符串结果**：输出侧转义的三方覆盖由 runtime 单元测试 + DuckDB≡解释器承担；
- **AOT 的 write 未接**：`run_plan` 仍只物化（`pebble compile` 的 write 集成在规划的第 29 章）。

## 练习

1. **输入侧对齐**：给 DuckDB codegen 加 `allow_quoted_nulls = false`，让 `""` 读成空串——
   验证与 native 一致，然后按纪律升工件版本（v3 → v4），并把这条语义写进规范；
2. **native CSV 解析器升级**：支持引号转义与引号内换行（用状态机逐字符扫描，不按行切），
   与 DuckDB 在复杂 CSV 上对拍；
3. **print 落 stdout**：给 native 的 print 终端接真实的 stdout 输出，并让 DuckDB 端与之逐字节对拍；
4. **write 的原子性验证**：写一个测试，在写到一半时 panic（注入失败点），验证目标路径上
   要么是完整的旧文件、要么是完整的新文件——不是半截。

---

## 下一章

P0 表达式全集 IR 编码（Sub/Mul/Div、f64 finite、cast、if）+ 向量化批处理入口 ABI——搬空 ch19 诚实边界清单。
