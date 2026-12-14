//! ch20 回归测试：Physical Plan 的 DAG 结构必须是真的。
//!
//! ch19 之前 `physical_walk` 在**递归子节点之前**取 `physical_id = ops.len()`，
//! 于是线性链上所有算子 id=0、input=0、root=0——id/input 字段完全退化，
//! 执行器只能靠 push 顺序 + 单线程状态硬撑。join 是第一个需要「按 id 取输入」
//! 的算子，这个 bug 必须先修，本测试是它的钉子。

use pebble_hir::{PhysicalOperator, lower_to_physical};

fn repo() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn compile(src: &str) -> pebble_hir::Hir {
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = pebble_parser::parse(src, &mut diags).expect("parse");
    let catalog =
        pebble_semantics::Catalog::load_dir(&repo().join("tests").join("locks")).expect("locks");
    pebble_semantics::compile(&program, &catalog, &mut diags).expect("lower")
}

/// 算子的 (id, 输入 id 列表)。
fn id_and_inputs(op: &PhysicalOperator) -> (u32, Vec<u32>) {
    match op {
        PhysicalOperator::Scan { id, .. } => (*id, vec![]),
        PhysicalOperator::VectorFilter { id, input, .. }
        | PhysicalOperator::VectorExtend { id, input, .. }
        | PhysicalOperator::Project { id, input, .. }
        | PhysicalOperator::HashDistinct { id, input }
        | PhysicalOperator::Sort { id, input, .. }
        | PhysicalOperator::Limit { id, input, .. }
        | PhysicalOperator::HashAggregate { id, input, .. }
        | PhysicalOperator::Collect { id, input }
        | PhysicalOperator::Write { id, input, .. }
        | PhysicalOperator::Print { id, input } => (*id, vec![*input]),
        PhysicalOperator::HashJoin {
            id, left, right, ..
        } => (*id, vec![*left, *right]),
    }
}

/// 线性链：id 唯一且等于下标，每个输入都指向**真实存在且更早**的算子，root 是终端。
#[test]
fn linear_plan_ids_are_distinct_and_inputs_valid() {
    // 直接用仓库里的 M0 示例（不手抄——手抄会让测试与被测程序漂移）
    let src = std::fs::read_to_string(repo().join("examples").join("00_m0_revenue.pebble"))
        .expect("读取 M0 示例");
    let hir = compile(&src);
    let plan = lower_to_physical(&hir);

    let mut seen = std::collections::BTreeSet::new();
    for (i, op) in plan.operators.iter().enumerate() {
        let (id, inputs) = id_and_inputs(op);
        assert_eq!(id as usize, i, "算子 id 必须等于它在 operators 里的下标");
        assert!(seen.insert(id), "id 重复：{id}");
        for inp in inputs {
            assert!(
                seen.contains(&inp),
                "算子 {i} 的输入 {inp} 不存在或不是更早的算子（DAG 拓扑序被破坏）"
            );
        }
    }

    // root 是终端（Collect），且是最后一个算子
    let last = plan.operators.last().expect("非空计划");
    assert!(matches!(last, PhysicalOperator::Collect { .. }));
    assert_eq!(
        plan.root as usize,
        plan.operators.len() - 1,
        "root 必须指向终端算子"
    );
}

/// join：HashJoin 的 left/right 指向两个**不相交**的子树根，两个子树都非空。
#[test]
fn join_plan_has_two_disjoint_subtrees() {
    let hir = compile(
        r#"
Table("tests/data/orders.csv") as a
  .join(Table("tests/data/orders.csv") as b, on = a.order_id == b.order_id)
  .select(a.order_id, b.customer_id)
  .sort(a.order_id)
  .collect()
"#,
    );
    let plan = lower_to_physical(&hir);

    let (join_id, left, right) = plan
        .operators
        .iter()
        .find_map(|op| match op {
            PhysicalOperator::HashJoin {
                id, left, right, ..
            } => Some((*id, *left, *right)),
            _ => None,
        })
        .expect("计划里应有 HashJoin");

    assert_ne!(left, right, "左右输入必须是两个不同的算子");
    assert!(left < join_id && right < join_id, "输入必须先于 join emit");

    // 从 left / right 各自反向可达的算子集合必须不相交
    let reach = |start: u32| -> std::collections::BTreeSet<u32> {
        let mut set = std::collections::BTreeSet::new();
        let mut stack = vec![start];
        while let Some(cur) = stack.pop() {
            if !set.insert(cur) {
                continue;
            }
            let (_, inputs) = id_and_inputs(&plan.operators[cur as usize]);
            stack.extend(inputs);
        }
        set
    };
    let l = reach(left);
    let r = reach(right);
    assert!(
        l.is_disjoint(&r),
        "左右子树共享算子（不是真 DAG）：left={l:?} right={r:?}"
    );
    assert_eq!(l.len(), 1, "本例左子树就是一个 Scan");
    assert_eq!(r.len(), 1, "本例右子树就是一个 Scan");
}
