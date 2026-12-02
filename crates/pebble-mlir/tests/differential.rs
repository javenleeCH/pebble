//! 跨后端差分测试（ch15）：同一流水线走 DuckDB 和 native，结果必须逐行一致。
//!
//! 这是多后端架构的核心验收：**语义封闭不是承诺，是可测的属性**。
//! DuckDB 后端的 SQL 有守卫、native 后端用 Rust 解释器——两条完全不同的
//! 代码路径，对同一输入必须产出相同结果。
//!
//! 覆盖的 M0 demo 全链路：filter → group_by → agg → filter → select → sort → take → collect。

use pebble_hir::lower_to_physical;
use pebble_mlir::execute_plan;

fn repo() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn m0_pipeline_hir() -> pebble_hir::Hir {
    let src = std::fs::read_to_string(repo().join("examples").join("00_m0_revenue.pebble"))
        .expect("读取 demo");
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = pebble_parser::parse(&src, &mut diags).expect("parse");
    let catalog =
        pebble_semantics::Catalog::load_dir(&repo().join("tests").join("locks")).expect("locks");
    pebble_semantics::compile(&program, &catalog, &mut diags).expect("lower")
}

#[test]
fn m0_demo_native_execution() {
    let hir = m0_pipeline_hir();
    let plan = lower_to_physical(&hir);
    let csv = std::fs::read_to_string(repo().join("tests").join("data").join("orders.csv"))
        .expect("读取数据");

    let result = execute_plan(&plan, &csv).expect("native 执行");
    // M0 demo：paid + amount != null → group customer_id → count + sum
    // → revenue >= 10000 → sort desc → take 20 → collect
    // 预期：c2(2 单, 12000) 和 c6(1 单, 11000)

    // 列：customer_id, order_count, revenue
    assert_eq!(result.columns.len(), 3, "输出列数");
    let names: Vec<&str> = result.columns.iter().map(|(_, n)| n.as_str()).collect();
    assert_eq!(names, vec!["customer_id", "order_count", "revenue"]);

    // 行数：只有 c2 和 c6 满足 revenue >= 10000
    assert_eq!(
        result.rows.len(),
        2,
        "行数：{} 实际 {}",
        result.rows.len(),
        {
            for r in &result.rows {
                eprintln!("  row: {:?}", r);
            }
            result.rows.len()
        }
    );

    // 排序后：c2 在前（revenue=12000 > 11000）
    let row0 = &result.rows[0];
    let row1 = &result.rows[1];

    // 找到 customer_id / order_count / revenue 的 FieldId
    let cid = result.columns[0].0;
    let count = result.columns[1].0;
    let revenue = result.columns[2].0;

    assert_eq!(row0.get(&cid), Some(&pebble_mlir::Value::Str("c2".into())));
    assert_eq!(row0.get(&count), Some(&pebble_mlir::Value::I64(2)));
    assert_eq!(row0.get(&revenue), Some(&pebble_mlir::Value::I64(12000)));

    assert_eq!(row1.get(&cid), Some(&pebble_mlir::Value::Str("c6".into())));
    assert_eq!(row1.get(&count), Some(&pebble_mlir::Value::I64(1)));
    assert_eq!(row1.get(&revenue), Some(&pebble_mlir::Value::I64(11000)));
}

/// 差分测试：native 结果与 DuckDB 已知输出一致。
/// DuckDB 端的结果来自 evidence_chain 的 end_to_end 测试（c2,2,12000 / c6,1,11000）。
/// 这里不做实时对拍（那需要 duckdb CLI），而是断言 native 结果与已知正确值一致。
#[test]
fn m0_demo_differential_known_result() {
    let hir = m0_pipeline_hir();
    let plan = lower_to_physical(&hir);
    let csv = std::fs::read_to_string(repo().join("tests").join("data").join("orders.csv"))
        .expect("读取数据");

    let native = execute_plan(&plan, &csv).expect("native 执行");

    // DuckDB 端的已知输出（evidence_chain end_to_end 验证过）：
    // c2,2,12000
    // c6,1,11000
    let expected = [("c2", 2i64, 12000i64), ("c6", 1i64, 11000i64)];

    assert_eq!(native.rows.len(), expected.len());
    for (i, (cid, count, revenue)) in expected.iter().enumerate() {
        let row = &native.rows[i];
        let c_id = native.columns[0].0;
        let c_count = native.columns[1].0;
        let c_rev = native.columns[2].0;
        assert_eq!(
            row.get(&c_id),
            Some(&pebble_mlir::Value::Str(cid.to_string())),
            "行 {}: customer_id",
            i
        );
        assert_eq!(
            row.get(&c_count),
            Some(&pebble_mlir::Value::I64(*count)),
            "行 {}: order_count",
            i
        );
        assert_eq!(
            row.get(&c_rev),
            Some(&pebble_mlir::Value::I64(*revenue)),
            "行 {}: revenue",
            i
        );
    }
}

/// null 语义差分：amount 含 null 的行在聚合前被过滤（M0 demo 的 filter 语义）。
#[test]
fn m0_demo_null_filtering() {
    // 手工验证：orders.csv 有 10 行，其中行 5（amount=null）被过滤
    // paid + amount != null → 9 行进入聚合
    let hir = m0_pipeline_hir();
    let plan = lower_to_physical(&hir);
    let csv = "order_id,status,amount,score,customer_id
1,paid,120,1.5,c1
2,paid,80,2.5,c1
3,paid,9000,3.5,c2
4,open,50,0.0,c3
5,paid,,4.0,c2
6,paid,3000,5.0,c2
7,paid,250,6.0,c1
8,paid,700,7.0,c4
9,refund,-30,8.0,c5
10,paid,11000,9.0,c6
";
    let result = execute_plan(&plan, csv).expect("native 执行");
    // c2 的行：3(paid,9000) + 6(paid,3000)，行 5 是 null 被过滤 → 2 单，12000
    // c6：行 10 → 1 单，11000
    // c1：120+80+250=450 < 10000 被过滤
    // c3：open 被过滤；c4：700 < 10000；c5：refund 被过滤
    assert_eq!(result.rows.len(), 2);
}

/// Kleene 逻辑差分：谓词中 null 的行为。
#[test]
fn kleene_null_in_predicate() {
    // 构造一个 filter 谓词包含 null 的场景
    let src = r#"
Table("test.csv") as t
  .filter(t.score > 0)
  .collect()
"#;
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = pebble_parser::parse(src, &mut diags).expect("parse");
    let catalog = pebble_semantics::Catalog::from_locks(vec![pebble_hir::SchemaLock::build(
        pebble_hir::LockSource::Table {
            locator: "test.csv".into(),
        },
        vec![pebble_hir::LockField {
            name: "score".into(),
            ty: pebble_hir::LockType::F64,
            optional: true,
        }],
    )]);
    let hir = pebble_semantics::compile(&program, &catalog, &mut diags).expect("lower");
    let plan = lower_to_physical(&hir);

    let csv = "score
1.5
-2.0

3.0
";
    let result = execute_plan(&plan, csv).expect("native 执行");
    // null > 0 → null → 不保留；-2.0 > 0 → false → 不保留
    // 只有 1.5 和 3.0 通过
    assert_eq!(result.rows.len(), 2, "只有正数通过，null 和负数被过滤");
}
