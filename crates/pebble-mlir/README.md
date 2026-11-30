# pebble-mlir

职责：M4 原生后端主路线——Physical Plan → canonical MLIR 文本（标准 arith/func 方言，SSA 形式）。工件哈希对象是 MLIR 文本（MLIR 的输入），不是机器码——Cranelift/MLIR 输出非 bit 稳定。

ch14 交付：HIR → Physical Plan（`pebble-hir::physical`）→ canonical MLIR 文本。标准 `arith` 方言映射整数/浮点表达式为 SSA；`func.func` 隔离每个谓词/绑定/投影为独立编译单元。尚未做实际 MLIR 编译（需 melior + C 库，ch15 议题）。

设计纪律：优先复用稳定上游方言，不自造 dialect 掩盖未定义语义。`!pebble.` 前缀仅为尚未上游化的字符串/可选类型占位。
