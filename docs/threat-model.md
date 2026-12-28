# 威胁模型（主干，DuckDB / 签名移除后）

> 回答：**Pebble 防什么、不防什么、谁防剩下的？**
> 2026-12-28：DuckDB 外部引擎后端、审批签名与独立 verifier 已移至特性分支；下表只描述主干（native / MLIR JIT / LLVM AOT + canonical HIR 证据链）。

## 攻击面与防线

| # | 攻击 | 构建期（build） | 运行期（run） | 核验（verify） | 码 |
|---|---|---|---|---|---|
| 1 | 重造 manifest + receipt（自洽伪造） | — | — | —（**主干不认证来源**：纯哈希只核对一致性；审批签名在 `feature/approval-signing`） | — |
| 2 | 篡改 canonical.hir | HIR 哈希写入 manifest | 重算 HIR 哈希 ≠ manifest → 拒绝并写失败回执 | receipt 的工件哈希 ≠ manifest | RUN-003 |
| 3 | 篡改数据文件（TOCTOU） | 数据内容哈希写入 manifest | 重算内容哈希 ≠ manifest → 拒绝 | —（run 已有失败回执；独立读盘复核在特性分支） | RUN-002 |
| 4 | 篡改 receipt / manifest | — | — | receipt.manifest_hash / submitted_artifact_hash 与 manifest 不一致 | — |
| 5 | 篡改 AOT exe | compile.json 记录 exe 哈希 | exe 哈希 ≠ compile.json，或 exe 自报计划哈希 ≠ 已审 HIR → 拒绝 | —（compile.json 记录实际 exe 哈希） | RUN-003 |
| 6 | 语义版本漂移（旧语义 manifest 被新二进制执行） | semantics_version 进入 canonical HIR 与 manifest | 不匹配 → 拒绝并写失败回执 | 失败回执仍绑定 manifest | RUN-005 |
| 7 | 深层表达式炸栈 / 病态输入 | 递归与长度上限、错误恢复测试（PAR/LEX） | — | — | PAR-001 等 |
| 8 | 静态资源超限 | `--quota-rows` + lock 的 `max_rows` 成本模型超限即拒绝构建 | — | — | SEM-018 |
| 9 | 非有限 f64 结果 | 编译期常量定义域检查 | 运行时 checked-null：非有限结果 → null | — | SEM-016 / null |

## 明确不防（诚实边界）

- **审批真实性 / 不可抵赖**：主干只保证哈希一致性；ed25519 签名与独立 verifier 在 `feature/approval-signing`。
- **业务结果正确性**：类型检查与测试只降低编译器/运行时缺陷概率，不证明业务逻辑正确。
- **恶意数据内容**：输入 CSV 可能包含任意字符串；写出路径来自程序文本（`write`），不是沙箱。
- **DuckDB SQL 引擎行为**：DuckDB 后端已移除；相关历史语义守卫见 `feature/duckdb-backend` 与教程历史章节。
- **跨版本一致性与 AOT 跨机分发**：AOT exe 依赖本机 rustc / rlib，不承诺跨机器分发。

## 信任基（TCB）

| 层 | 信任什么 | 不信任什么 |
|---|---|---|
| 前端（parser/semantics） | 代码自身正确性（有测试矩阵） | 编译器被入侵后仍诚实 |
| canonical HIR + manifest | 内容寻址的确定性与哈希绑定 | 哈希能证明业务正确性 |
| native 运行时 / MLIR / LLVM | 各后端按语义执行（差分测试约束） | 无 bug 的完美实现 |
| 数据文件 | build 时内容哈希已记录 | build 后不被篡改（run 做 TOCTOU 复核） |
