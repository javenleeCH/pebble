# 威胁模型（M3，ch13）

> 回答一个被两轮评审反复拷问的问题：**Pebble 防什么、不防什么、谁防剩下的？**
> 有防线的行对应至少一个自动化测试；签名与独立核验的攻防矩阵见特性分支 `feature/approval-signing`。
>
> **范围说明（2026-12-26）**：审批签名与独立 `pebble-verifier` 已整体移至特性分支 `feature/approval-signing`，主干不包含。下表是主干的防线；签名与独立核验相关的行已注明或移出。

## 攻击面与防线

| # | 攻击 | 静态防线（build 期） | 动态防线（run 期） | 审计防线（verify） | RUN/SEM 码 |
|---|---|---|---|---|---|
| 1 | 重造 manifest + receipt（自洽伪造） | — | — | —（**主干不防**：纯哈希只能核对一致性；ed25519 审批签名在特性分支 `feature/approval-signing`） | — |
| 2 | 篡改 plan.sql | — | 工件哈希比对（build 时写入 manifest） | ✅ 工件一致性（ch07） | RUN-003 |
| 3 | 篡改数据文件（TOCTOU） | 内容哈希进 manifest | ✅ run 重算内容哈希 | —（run 已拒绝写入失败回执；独立读盘复核在特性分支） | RUN-002 |
| 4 | 数据含 NaN/±∞ | — | ✅ RUN-001 f64 有限值预检 | receipt 记录失败状态 | RUN-001 |
| 5 | **cross join 爆内存** | ✅ 静态成本模型：`--quota-rows` 超限即拒绝构建 | ✅ `SET memory_limit` 进 canonical SQL 前言 | —（预算↔配额独立复核在特性分支） | SEM-018 / RUN-004 |
| 6 | **超时攻击（不走完就死循环不可能，但慢查询占资源）** | — | ✅ `--timeout-secs` 到期杀引擎 | receipt 记录 RUN-004 | RUN-004 |
| 7 | 深层表达式炸栈 | ✅ MAX_NESTING=64 递归上限（ch8） | — | — | PAR-001 |
| 8 | 超长流水线 | ✅ 流水线迭代化（ch10 修复） | — | — | — |
| 9 | 非有限 f64 结果（运算侧） | 编译期常量定义域检查 SEM-016 | ✅ codegen isfinite 守卫 | — | SEM-016 / 运行时 null |
| 10 | 引擎语义漂移 | — | — | — | **信任基：指定版本 DuckDB** |

> 原第 11 行「公钥替换」、第 12 行「私钥泄露」随审批签名功能一起移至 `feature/approval-signing`；主干没有密钥材料，也就没有这两类攻击面。

## 信任基（TCB）

| 层 | 信任什么 | 不信任什么 |
|---|---|---|
| 语言前端（parser/semantics） | 代码本身的正确性（有测试矩阵） | — |
| canonical HIR + manifest | 内容寻址的确定性 | 编译器不被入侵的假设 |
| DuckDB（指定版本） | 执行正确性 | 物理计划不被中途篡改（外部引擎） |
| 数据文件 | build 时内容哈希已记录 | build 后不被篡改（TOCTOU 复核） |
| 宿主 | max_rows 承诺 | —（私钥保管在特性分支） |

## 明确不防

- **分布式拒绝服务**（网络层的攻击面归部署平台）
- **操作系统级进程逃逸**（沙箱是 M4 原生后端的议题）
- **独立复核级审计**：不加载编译器的读盘复核（工件、HIR roundtrip、数据快照、预算↔配额）随独立 `pebble-verifier` 移至特性分支；主干依赖 run 的前置检查与 verify 的 manifest↔receipt 绑定
- **跨版本一致性**（DuckDB 升级后行为可能变；`--pin-duckdb` 显式 pin 引擎版本）

## 与 RUN 码的映射

| 码 | 含义 | 谁产生 | 触发条件 |
|---|---|---|---|
| RUN-001 | f64 输入含非有限值 | run 预检 | 表达式求值前 |
| RUN-002 | 数据 Schema/内容校验失败 | run 前置 | TOCTOU 复核不一致 |
| RUN-003 | 终端 IO / 工件完整性失败 | run / verify | 文件不存在 / 工件哈希不匹配 / OOM 之外的引擎报错 |
| RUN-004 | 取消 / OOM / 资源配额耗尽 | run 引擎分类 | 超时被杀 / DuckDB 报 memory limit |
