//! 端到端冒烟：学习精简版只保留两个最有代表性的测试。
//! - M0 样例：build 写 plan.txt，run 走通 源码→HIR→PhysicalPlan→解释器 全链路
//! - 错误诊断：语法错误返回退出码 2 且报告可读

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn m0_demo_build_and_run() {
    let root = repo_root();
    let src = root.join("examples/00_m0_revenue.pebble");
    let locks = root.join("tests/locks");

    let out = std::env::temp_dir().join(format!("pebble-learn-lite-{}", std::process::id()));
    let built = pebble_driver::cmd_build(&src, &locks, &out).expect("build 应成功");
    assert_eq!(built.nodes, 8);
    let plan = std::fs::read_to_string(&built.plan_path).expect("plan.txt 存在");
    assert!(plan.contains("Aggregate(keys=1)"));
    assert!(plan.contains("Take(20)"));

    // 默认 cwd 会影响相对数据路径 tests/data/orders.csv：切到仓库根目录运行
    let old = std::env::current_dir().unwrap();
    std::env::set_current_dir(&root).unwrap();
    let ran = pebble_driver::cmd_run(&src, &locks).expect("run 应成功");
    std::env::set_current_dir(old).unwrap();

    assert_eq!(ran.text, "2 行结果：\nc2,2,12000\nc6,1,11000");
    let _ = std::fs::remove_dir_all(out);
}

#[test]
fn syntax_error_reports_diagnostics() {
    let root = repo_root();
    let bad = std::env::temp_dir().join(format!("pebble-bad-{}.pebble", std::process::id()));
    std::fs::write(
        &bad,
        "Table(\"x.csv\") as t\n  .filter(t.a ==)\n  .collect()\n",
    )
    .unwrap();
    let err = pebble_driver::cmd_build(
        &bad,
        &root.join("tests/locks"),
        &root.join("target/pebble/bad"),
    )
    .expect_err("语法错误应失败");
    assert_eq!(err.code, 2);
    assert!(err.report.contains("PAR-"), "应包含诊断: {}", err.report);
    let _ = std::fs::remove_file(bad);
}
