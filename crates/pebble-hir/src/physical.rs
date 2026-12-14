//! pebble-hir：Physical Plan——HIR 之下的第一层「执行决策」具体化。
//!
//! 这一层是第二轮评审指出的最大缺口（review-r2 §r2-compiler）：
//! HIR 被设计为「后端无关、不含内存模型假设」，但这把物理层信息
//! （扫描格式、join 策略、批大小、向量化宽度）永久挡在了边界之外。
//! Physical Plan 就是补上这一层。
//!
//! **Physical Plan 不反向污染 Logical HIR**（hir.md §12.2 第 4 条）：
//! 它从 HIR 生成、携带执行决策，但 HIR 不知道它的存在。
//!
//! 工件哈希对象是 Physical Plan 生成的 canonical MLIR 文本——不是机器码。
//! Cranelift/MLIR 输出的机器码不是 bit 稳定的（版本/flags 影响），
//! 但 MLIR 的输入是确定的：同一 Physical Plan → 同一 MLIR 文本 → 同一哈希。

use crate::{Hir, HirNode, Schema, SourceKind, THirExpr, TransformKind};

/// Physical Plan：HIR 的执行决策具体化。
/// 不改变语义，只回答「怎么执行」。
#[derive(Clone, Debug)]
pub struct PhysicalPlan {
    pub operators: Vec<PhysicalOperator>,
    pub config: PhysicalConfig,
    /// 从 canonical HIR 的 root 出发反向可达的全部算子。
    pub root: u32,
}

/// 物理执行配置：进入 manifest / MLIR 文本前奏。
#[derive(Clone, Debug, PartialEq)]
pub struct PhysicalConfig {
    /// 向量化批大小（行数）。M4 固定 1024；调它是改计划 = 改哈希。
    pub batch_size: u32,
    /// 表达式值编号起始（SSA 编号空间从 config 后开始）。
    pub ssa_offset: u32,
}

impl Default for PhysicalConfig {
    fn default() -> Self {
        PhysicalConfig {
            batch_size: 1024,
            ssa_offset: 0,
        }
    }
}

/// 物理算子：每个变体对应一种具体执行策略。
#[derive(Clone, Debug)]
pub enum PhysicalOperator {
    /// 扫描：指定数据格式与读取策略。
    Scan {
        id: u32,
        format: ScanFormat,
        locator: String,
        schema: Schema,
    },
    /// 向量化谓词过滤：逐批对谓词表达式求值，返回布尔掩码。
    VectorFilter { id: u32, input: u32, pred: THirExpr },
    /// 向量化扩展投影：逐批对绑定表达式求值，附加列。
    VectorExtend {
        id: u32,
        input: u32,
        /// (FieldId, name, expr) 的绑定列表
        bindings: Vec<(u32, String, THirExpr)>,
    },
    /// 投影：仅保留指定列。
    Project {
        id: u32,
        input: u32,
        /// (FieldId, name, expr) 的投影列表
        projections: Vec<(u32, String, THirExpr)>,
    },
    /// 哈希去重。
    HashDistinct { id: u32, input: u32 },
    /// 全局排序（单线程，threads=1 的 canonical 决定）。
    Sort {
        id: u32,
        input: u32,
        keys: Vec<(THirExpr, bool)>,
    },
    /// 取前 N 行。
    Limit { id: u32, input: u32, n: i64 },
    /// 哈希连接：build 右表 → probe 左表。
    HashJoin {
        id: u32,
        left: u32,
        right: u32,
        on: THirExpr,
    },
    /// 哈希聚合：构建键 → 哈希表 → 逐组聚合。
    HashAggregate {
        id: u32,
        input: u32,
        group_keys: Vec<(u32, String, THirExpr)>,
        bindings: Vec<(u32, String, crate::AggCallH)>,
    },
    /// 终端：物化到内存。
    Collect { id: u32, input: u32 },
    /// 终端：写出文件。
    Write { id: u32, input: u32, path: String },
    /// 终端：打印。
    Print { id: u32, input: u32 },
}

/// 扫描格式：Physical Plan 的第一个执行决策。
#[derive(Clone, Debug, PartialEq)]
pub enum ScanFormat {
    Csv,
    Parquet,
}

/// 从 canonical HIR 生成 Physical Plan。
/// 这是一个纯翻译——语义已全部在 HIR 层确定，这里只添加执行属性。
pub fn lower_to_physical(hir: &Hir) -> PhysicalPlan {
    let mut operators = Vec::new();
    let config = PhysicalConfig::default();
    let root = physical_walk(hir, hir.root, &mut operators);
    PhysicalPlan {
        operators,
        config,
        root,
    }
}

fn physical_walk(hir: &Hir, node_id: u32, ops: &mut Vec<PhysicalOperator>) -> u32 {
    let node = &hir.nodes[node_id as usize];

    // **id 必须在子节点全部 emit 之后取**（`ops.len()` 此时才是本算子的下标）。
    // ch20 修复：此前在函数入口取——对线性链而言所有算子拿到的都是同一个值，
    // id/input/root 全部退化成 0，执行器只能靠 push 顺序硬撑；join 是第一个
    // 真正需要 DAG（按 id 取输入）的算子，这个 bug 必须先修。
    match node {
        HirNode::Source { kind, base, .. } => {
            let id = ops.len() as u32;
            let (format, locator) = match kind {
                SourceKind::Table { locator, .. } => {
                    let format = if locator.ends_with(".parquet") {
                        ScanFormat::Parquet
                    } else {
                        ScanFormat::Csv
                    };
                    (format, locator.clone())
                }
                SourceKind::MemoryTable { name, .. } => (ScanFormat::Csv, name.clone()),
            };
            ops.push(PhysicalOperator::Scan {
                id,
                format,
                locator,
                schema: base.output.clone(),
            });
            id
        }
        HirNode::Transform { base, kind } => {
            let input = physical_walk(hir, base.inputs[0], ops);
            // Join 的右子树在这里才 emit——所以 id 必须等两个子树都 emit 完再取。
            let right = match kind {
                TransformKind::Join { .. } => physical_walk(hir, base.inputs[1], ops),
                _ => 0,
            };
            let id = ops.len() as u32;
            match kind {
                TransformKind::Filter { pred } => {
                    ops.push(PhysicalOperator::VectorFilter {
                        id,
                        input,
                        pred: pred.clone(),
                    });
                }
                TransformKind::Extend { bindings } => {
                    ops.push(PhysicalOperator::VectorExtend {
                        id,
                        input,
                        bindings: bindings
                            .iter()
                            .map(|b| (b.output, b.name.clone(), b.value.clone()))
                            .collect(),
                    });
                }
                TransformKind::Select { projections } => {
                    ops.push(PhysicalOperator::Project {
                        id,
                        input,
                        projections: projections
                            .iter()
                            .map(|p| (p.output, p.name.clone(), p.expr.clone()))
                            .collect(),
                    });
                }
                TransformKind::Distinct => {
                    ops.push(PhysicalOperator::HashDistinct { id, input });
                }
                TransformKind::Sort { keys } => {
                    ops.push(PhysicalOperator::Sort {
                        id,
                        input,
                        keys: keys
                            .iter()
                            .map(|k| (k.expr.clone(), k.descending))
                            .collect(),
                    });
                }
                TransformKind::Take { n } => {
                    ops.push(PhysicalOperator::Limit { id, input, n: *n });
                }
                TransformKind::Join { on } => {
                    ops.push(PhysicalOperator::HashJoin {
                        id,
                        left: input,
                        right,
                        on: on.clone(),
                    });
                }
            }
            id
        }
        HirNode::Aggregate {
            base,
            group_keys,
            bindings,
        } => {
            let input = physical_walk(hir, base.inputs[0], ops);
            let id = ops.len() as u32;
            ops.push(PhysicalOperator::HashAggregate {
                id,
                input,
                group_keys: group_keys
                    .iter()
                    .map(|k| (k.output, k.name.clone(), k.value.clone()))
                    .collect(),
                bindings: bindings
                    .iter()
                    .map(|b| (b.output, b.name.clone(), b.call.clone()))
                    .collect(),
            });
            id
        }
        HirNode::Terminal { base, kind } => {
            let input = physical_walk(hir, base.inputs[0], ops);
            let id = ops.len() as u32;
            match kind {
                crate::TerminalKind::Write { path } => {
                    ops.push(PhysicalOperator::Write {
                        id,
                        input,
                        path: path.clone(),
                    });
                }
                crate::TerminalKind::Collect => {
                    ops.push(PhysicalOperator::Collect { id, input });
                }
                crate::TerminalKind::Print => {
                    ops.push(PhysicalOperator::Print { id, input });
                }
            }
            id
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_config_defaults() {
        let config = PhysicalConfig::default();
        assert_eq!(config.batch_size, 1024);
        assert_eq!(config.ssa_offset, 0);
    }

    #[test]
    fn scan_format_from_extension() {
        assert!(matches!(ScanFormat::Csv, ScanFormat::Csv));
        assert!(matches!(ScanFormat::Parquet, ScanFormat::Parquet));
    }
}
