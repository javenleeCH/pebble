//! 实时差分测试：同一 build 产物，解释器与 MLIR JIT（启用 feature 时）各执行一次并逐行比对。
//! （原 DuckDB 一翼已随 DuckDB 后端移除；预期值同时由手算断言钉住。）

use pebble_driver::{RunOutcome, cmd_build, cmd_run_native};
use std::path::PathBuf;
use std::sync::Once;

static CWD: Once = Once::new();

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn set_repo_cwd() {
    CWD.call_once(|| std::env::set_current_dir(repo()).expect("CWD"));
}

fn parse_output_lines(out: &RunOutcome) -> Vec<String> {
    let summary = out.output_summary.as_deref().unwrap_or("");
    summary
        .lines()
        .skip_while(|l| l.contains("行结果"))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// M0 demo：paid + amount!=null → group → agg → revenue>=10000 → sort → take → collect
/// 预期：c2,2,12000 / c6,1,11000。
#[test]
fn m0_demo_native_expected_output() {
    set_repo_cwd();
    let dir = repo().join("target").join("pebble-it-diff").join("m0");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("build");

    let src = repo().join("examples").join("00_m0_revenue.pebble");
    let locks = repo().join("tests").join("locks");
    cmd_build(&src, &locks, &out, None).expect("build");

    let native_out = cmd_run_native(&out).expect("native run");
    assert!(
        native_out.ok,
        "native 执行失败: {:?}",
        native_out.output_summary
    );
    assert_eq!(
        parse_output_lines(&native_out),
        vec!["c2,2,12000", "c6,1,11000"],
        "M0 demo 手算结果"
    );
}

/// ch19 闭环：解释器 ≡ MLIR 机器码（JIT 后端），只在 `--features mlir-jit` 下编译。
#[test]
#[cfg(feature = "mlir-jit")]
fn m0_demo_native_vs_jit_backend() {
    set_repo_cwd();
    let dir = repo().join("target").join("pebble-it-diff").join("m0-jit");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("build");

    let src = repo().join("examples").join("00_m0_revenue.pebble");
    let locks = repo().join("tests").join("locks");
    cmd_build(&src, &locks, &out, None).expect("build");

    let native_out = cmd_run_native(&out).expect("native run");
    assert!(native_out.ok, "native 执行失败");
    let jit_out = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
    assert!(jit_out.ok, "JIT 执行失败: {:?}", jit_out.output_summary);

    let native_lines = parse_output_lines(&native_out);
    let jit_lines = parse_output_lines(&jit_out);
    assert_eq!(native_lines, jit_lines, "解释器 ≠ MLIR JIT");
}

/// join 端到端：解释器输出与手算一致；启用 JIT 时机器码输出与解释器一致。
///
/// fixture 现造（lock 的 schema_hash 需计算）：
/// - 左表 orders：order_id / customer_id / amount，**含 null 键行**
/// - 右表 customers：customer_id / name / tier，**含 null 键行 + 重复键**
///
/// 覆盖：等值键（字符串）、null 键永不匹配、重复键笛卡尔、join 后接 select 别名。
#[test]
fn join_native_expected_and_jit() {
    use pebble_hir::{LockField, LockSource, LockType, SchemaLock};

    set_repo_cwd();
    let dir = repo().join("target").join("pebble-it-diff").join("join");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let orders_csv =
        "order_id,customer_id,amount\n1,c1,100\n2,c2,200\n3,c2,300\n4,,400\n5,c9,500\n";
    let customers_csv =
        "customer_id,name,tier\ngold,GOLD,1\nc1,Alice,A\nc2,Bob,B\nc2,Carol,B\n,NULLKEY,Z\n";
    std::fs::write(dir.join("orders.csv"), orders_csv).unwrap();
    std::fs::write(dir.join("customers.csv"), customers_csv).unwrap();

    // 路径（去 `\\?\` 前缀 + 反斜杠转正斜杠：lock locator 与程序里的路径必须一致）
    let p = |name: &str| {
        dir.join(name)
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("//?/")
            .to_string()
    };
    let orders_path = p("orders.csv");
    let customers_path = p("customers.csv");

    let f = |name: &str, ty: LockType, optional: bool| LockField {
        name: name.into(),
        ty,
        optional,
    };
    let orders_lock = SchemaLock::build(
        LockSource::Table {
            locator: orders_path.clone(),
        },
        vec![
            f("order_id", LockType::I64, false),
            f("customer_id", LockType::Str, true),
            f("amount", LockType::I64, false),
        ],
    );
    let customers_lock = SchemaLock::build(
        LockSource::Table {
            locator: customers_path.clone(),
        },
        vec![
            f("customer_id", LockType::Str, true),
            f("name", LockType::Str, false),
            f("tier", LockType::Str, false),
        ],
    );
    std::fs::write(dir.join("orders.lock.json"), orders_lock.to_json()).unwrap();
    std::fs::write(dir.join("customers.lock.json"), customers_lock.to_json()).unwrap();

    let src_text = format!(
        r#"Table("{}") as o
  .join(Table("{}") as c, on = o.customer_id == c.customer_id)
  .select(o.order_id, c.name, c.tier)
  .sort(o.order_id)
  .collect()
"#,
        orders_path, customers_path
    );
    let src = dir.join("pipeline.pebble");
    std::fs::write(&src, src_text).unwrap();

    let out = dir.join("build");
    cmd_build(&src, &dir, &out, None).expect("build");

    let native_out = cmd_run_native(&out).expect("native run");
    assert!(
        native_out.ok,
        "native 执行失败: {:?}",
        native_out.output_summary
    );
    let native_lines = parse_output_lines(&native_out);

    // 已知结果（手算）：c1→1 行；c2→2×2=4 行；null 键两侧都不匹配；c9 无匹配
    let expected = vec!["1,Alice,A", "2,Bob,B", "2,Carol,B", "3,Bob,B", "3,Carol,B"];
    assert_eq!(native_lines, expected, "join 手算结果");

    #[cfg(feature = "mlir-jit")]
    {
        let jit_out = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
        assert!(jit_out.ok, "JIT 执行失败: {:?}", jit_out.output_summary);
        let jit_lines = parse_output_lines(&jit_out);
        assert_eq!(native_lines, jit_lines, "解释器 ≠ JIT");
    }
}
