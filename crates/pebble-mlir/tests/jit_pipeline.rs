#![cfg(feature = "mlir-jit")]
//! ch19 差分：**同一个算子骨架，两种表达式引擎**，M0 全管道逐行一致。
//!
//! - `InterpreterEngine`：树遍历（ch15，一切的基准）
//! - `JitEngine`：表达式 → MLIR → LLVM → 机器码（ch19）
//!
//! 加上 ch16 的 DuckDB 实时差分（解释器 ≡ DuckDB 已证），机器码 ≡ 解释器
//! 在此证明后，三方闭环成立：DuckDB ≡ 解释器 ≡ MLIR 机器码。

use pebble_hir::lower_to_physical;
use pebble_mlir::{execute_plan, execute_plan_jit};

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

fn assert_same(a: &pebble_mlir::NativeResult, b: &pebble_mlir::NativeResult, ctx: &str) {
    assert_eq!(a.columns, b.columns, "{ctx}: 列不一致");
    assert_eq!(a.rows.len(), b.rows.len(), "{ctx}: 行数不一致");
    for (i, (ra, rb)) in a.rows.iter().zip(b.rows.iter()).enumerate() {
        assert_eq!(
            ra, rb,
            "{ctx}: 行 {i} 不一致\n  解释器={ra:?}\n  JIT={rb:?}"
        );
    }
}

/// M0 全管道：JIT 机器码引擎 ≡ 树遍历解释器。
#[test]
fn m0_pipeline_jit_matches_interpreter() {
    let hir = m0_pipeline_hir();
    let plan = lower_to_physical(&hir);
    let csv = std::fs::read_to_string(repo().join("tests").join("data").join("orders.csv"))
        .expect("读取数据");

    let interp = execute_plan(&plan, &csv).expect("解释器管道");
    let jit = execute_plan_jit(&plan, &csv).expect("JIT 管道");

    // 已知结果（ch15 差分 + ch16 DuckDB 实时差分共同钉住）
    assert_eq!(jit.rows.len(), 2, "M0 已知结果为 2 行");
    assert_same(&interp, &jit, "M0 标准数据");
}

/// null 密集变体：amount 含 null 的行必须在两引擎下同样被过滤。
#[test]
fn m0_pipeline_jit_matches_interpreter_null_variant() {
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
    let interp = execute_plan(&plan, csv).expect("解释器管道");
    let jit = execute_plan_jit(&plan, csv).expect("JIT 管道");
    assert_same(&interp, &jit, "null 密集变体");
}

/// 表达式级差分：M0 的第一个谓词（status=="paid" && amount!=null）逐行对拍。
/// 失败时能精确定位到哪一行的哪个值不一致——比整管道断言更细的诊断粒度。
#[test]
fn m0_filter_predicate_row_by_row() {
    use pebble_hir::{PhysicalOperator, THirExpr};

    let hir = m0_pipeline_hir();
    let plan = lower_to_physical(&hir);
    let csv = std::fs::read_to_string(repo().join("tests").join("data").join("orders.csv"))
        .expect("读取数据");

    let pred: &THirExpr = plan
        .operators
        .iter()
        .find_map(|op| match op {
            PhysicalOperator::VectorFilter { pred, .. } => Some(pred),
            _ => None,
        })
        .expect("M0 应有 VectorFilter 谓词");

    let jit = pebble_mlir::jit_expr::JitExpr::compile(pred).expect("编译谓词");

    // 构造测试行（与 exec.rs 的 CSV 读取同构）：金额给合法/溢出/null 混合
    use pebble_mlir::Value;
    let cases: Vec<(Value, Value)> = vec![
        (Value::Str("paid".into()), Value::I64(120)),
        (Value::Str("paid".into()), Value::Null),
        (Value::Str("open".into()), Value::I64(50)),
        (Value::Str("refund".into()), Value::Null),
        (Value::Str("PAID".into()), Value::I64(1)), // 大小写敏感：必须不等
        (Value::Str("pai".into()), Value::I64(1)),  // 前缀：len 不同必须不等
        (Value::Str("paid".into()), Value::I64(i64::MIN)),
        (Value::Str("paid".into()), Value::I64(-30)), // 负数（CSV 的 refund 行）
        (Value::Str("paid".into()), Value::I64(-1)),  // 最小非 MIN 负数
    ];

    for (i, (status, amount)) in cases.iter().enumerate() {
        let mut row = pebble_mlir::Row::new();
        row.insert(1, status.clone()); // Field 1 = status
        row.insert(2, amount.clone()); // Field 2 = amount

        let expected = pebble_mlir::eval_expr(pred, &row).expect("解释器求值");
        let got = jit.eval_row(&row).expect("JIT 求值");
        assert_eq!(
            expected, got,
            "用例 {i}（status={status:?}, amount={amount:?}）不一致"
        );
    }
}
