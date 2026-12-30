# 学习文档导读

这套文档只讲 `learn-lite` 分支保留的核心主线，目标：**能顺着源码读懂一个能跑的编译器**。

| 文档 | 内容 | 建议 |
|---|---|---|
| [架构总览](架构总览.md) | 全局图、crate 分工、核心数据结构、设计取舍 | 先读这篇 |
| [01 词法与诊断](教程/01-词法与诊断.md) | 字节 Span、Token、错误码与诊断渲染 | 按顺序读 |
| [02 语法与 AST](教程/02-语法与AST.md) | 文法、递归下降、运算符优先级、错误恢复 | 按顺序读 |
| [03 语义分析与 HIR](教程/03-语义分析与HIR.md) | 类型/可空性检查、Kleene、lowering、多错误与毒化 | 核心 |
| [04 物理计划与解释器](教程/04-物理计划与解释器.md) | HIR→PhysicalPlan、表达式求值、算子骨架、CSV | 核心 |
| [05 端到端走查与扩展](教程/05-端到端走查与扩展.md) | 用 M0 样例逐行走完，以及练习/扩展入口 | 最后读 |

## 先跑起来

```powershell
cargo test --workspace --all-targets --locked

cargo build -p pebble-driver
.\target\debug\pebble.exe build examples/00_m0_revenue.pebble --locks tests/locks
.\target\debug\pebble.exe run   examples/00_m0_revenue.pebble --locks tests/locks
```

预期输出：

```text
2 行结果：
c2,2,12000
c6,1,11000
```

> 读源码时建议开着 `crates/` 与本文档并排看；每章末尾都有「对应源码 + 自测 + 练习」。
