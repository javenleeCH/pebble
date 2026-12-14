//! ch16 实时差分测试：同一 build 产物，DuckDB 和 native 各执行一次，结果逐行比对。
//!
//! 这是 ch15「已知值差分」的升级版——不再依赖预先硬编码的期望值，
//! 而是让两个后端在运行时各自独立执行，然后实时比对输出。
//!
//! 前提：需要 duckdb CLI（本地 tools/duckdb.exe 或 PATH）。

use pebble_driver::{RunOutcome, cmd_build, cmd_run, cmd_run_native};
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

fn find_duckdb() -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let exe = dir.join(if cfg!(windows) {
                "duckdb.exe"
            } else {
                "duckdb"
            });
            if exe.exists() {
                return Some(exe);
            }
        }
    }
    let tools = repo().join("tools");
    if tools.join("duckdb.exe").exists() {
        return Some(tools.join("duckdb.exe"));
    }
    if tools.join("duckdb").exists() {
        return Some(tools.join("duckdb"));
    }
    None
}

/// 从 output_summary 提取 CSV 行（去掉行数前缀和表头描述）。
fn parse_output_lines(out: &RunOutcome) -> Vec<String> {
    let summary = out.output_summary.as_deref().unwrap_or("");
    summary
        .lines()
        .skip_while(|l| l.contains("行结果")) // 跳过 "N 行结果：..." 行
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// M0 demo：paid + amount!=null → group → agg → revenue>=10000 → sort → take → collect
/// 两端预期：c2,2,12000 / c6,1,11000
#[test]
fn m0_demo_realtime_differential() {
    set_repo_cwd();
    let duckdb = match find_duckdb() {
        Some(d) => d,
        None => {
            eprintln!("跳过：未找到 duckdb CLI");
            return;
        }
    };

    let dir = repo().join("target").join("pebble-it-diff").join("m0");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("build");

    // 1. build（一次，两端共用）
    let src = repo().join("examples").join("00_m0_revenue.pebble");
    let locks = repo().join("tests").join("locks");
    cmd_build(&src, &locks, &out, None, None).expect("build");

    // 2. DuckDB 执行
    let duck_out = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(
        duck_out.ok,
        "DuckDB 执行失败: {:?}",
        duck_out.output_summary
    );

    // 3. native 执行（同一 build 目录）
    let native_out = cmd_run_native(&out).expect("native run");
    assert!(
        native_out.ok,
        "native 执行失败: {:?}",
        native_out.output_summary
    );

    // 4. 实时比对
    let duck_lines = parse_output_lines(&duck_out);
    let native_lines = parse_output_lines(&native_out);

    eprintln!("DuckDB 输出:\n{}", duck_lines.join("\n"));
    eprintln!("native 输出:\n{}", native_lines.join("\n"));

    assert_eq!(
        duck_lines.len(),
        native_lines.len(),
        "行数不一致：DuckDB={} native={}",
        duck_lines.len(),
        native_lines.len()
    );

    // 逐行比对（忽略类型格式差异：DuckDB CSV 与 native 输出的值格式）
    for (i, (d, n)) in duck_lines.iter().zip(native_lines.iter()).enumerate() {
        // DuckDB 输出：c2,2,12000 / c6,1,11000
        // native 输出：Str("c2"),I64(2),I64(12000) → 格式化为 c2,2,12000
        // 我们不比较格式，比较语义值
        let d_fields: Vec<&str> = d.split(',').collect();
        let n_fields: Vec<&str> = n.split(',').collect();
        assert_eq!(
            d_fields.len(),
            n_fields.len(),
            "行 {} 字段数不一致：DuckDB={} native={}",
            i,
            d_fields.len(),
            n_fields.len()
        );
        for (j, (df, nf)) in d_fields.iter().zip(n_fields.iter()).enumerate() {
            // 数值字段去掉引号和格式差异
            let dv = df.trim().trim_matches('"');
            let nv = nf.trim().trim_matches('"');
            // 数值比较：解析为数字再比
            if let (Ok(dn), Ok(nn)) = (dv.parse::<f64>(), nv.parse::<f64>()) {
                assert_eq!(
                    dn, nn,
                    "行 {} 字段 {} 数值不一致：DuckDB={} native={}",
                    i, j, dv, nv
                );
            } else {
                assert_eq!(
                    dv, nv,
                    "行 {} 字段 {} 不一致：DuckDB={} native={}",
                    i, j, dv, nv
                );
            }
        }
    }
}

/// ch19 三方闭环的最后一环：DuckDB ≡ MLIR 机器码（JIT 后端）。
/// 只在 `--features mlir-jit` 的构建里编译（CI 的 mlir gate 启用它）。
#[test]
#[cfg(feature = "mlir-jit")]
fn m0_demo_duckdb_vs_jit_backend() {
    set_repo_cwd();
    let duckdb = match find_duckdb() {
        Some(d) => d,
        None => {
            eprintln!("跳过：未找到 duckdb CLI");
            return;
        }
    };

    let dir = repo().join("target").join("pebble-it-diff").join("m0-jit");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("build");

    let src = repo().join("examples").join("00_m0_revenue.pebble");
    let locks = repo().join("tests").join("locks");
    cmd_build(&src, &locks, &out, None, None).expect("build");

    // DuckDB 执行
    let duck_out = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(duck_out.ok, "DuckDB 执行失败");

    // MLIR JIT 执行（同一 build 目录，机器码路径）
    let jit_out = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
    assert!(jit_out.ok, "JIT 执行失败: {:?}", jit_out.output_summary);

    // 逐行比对：DuckDB ≡ 机器码（三方闭环：ch16 已证 DuckDB≡解释器，
    // ch19 已证解释器≡机器码——本测试直接证两端）
    let duck_lines = parse_output_lines(&duck_out);
    let jit_lines = parse_output_lines(&jit_out);
    eprintln!("DuckDB 输出:\n{}", duck_lines.join("\n"));
    eprintln!("MLIR JIT 输出:\n{}", jit_lines.join("\n"));
    assert_eq!(duck_lines.len(), jit_lines.len(), "行数不一致");
    for (i, (d, j)) in duck_lines.iter().zip(jit_lines.iter()).enumerate() {
        assert_eq!(d.trim(), j.trim(), "行 {i} 不一致：DuckDB={d} JIT={j}");
    }
}

/// ch20：join 的端到端三方对拍（DuckDB ≡ 解释器 ≡ 机器码）。
///
/// fixture 现造（lock 的 schema_hash 需计算，不手写）：
/// - 左表 orders：order_id / customer_id / amount，**含 null 键行**
/// - 右表 customers：customer_id / name / tier，**含 null 键行 + 重复键**
///
/// 覆盖：等值键（字符串）、null 键永不匹配、重复键笛卡尔、join 后接 select 别名。
/// 排序键 order_id 唯一 → 两端顺序确定可逐行比。
#[test]
fn join_duckdb_vs_native_backends() {
    use pebble_hir::{LockField, LockSource, LockType, SchemaLock};

    set_repo_cwd();
    let duckdb = match find_duckdb() {
        Some(d) => d,
        None => {
            eprintln!("跳过：未找到 duckdb CLI");
            return;
        }
    };

    let dir = repo().join("target").join("pebble-it-diff").join("join");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // ---- 数据（左表含 null 键；右表含 null 键 + 重复键 c2）----
    let orders_csv =
        "order_id,customer_id,amount\n1,c1,100\n2,c2,200\n3,c2,300\n4,,400\n5,c9,500\n";
    let customers_csv =
        "customer_id,name,tier\ngold,GOLD,1\nc1,Alice,A\nc2,Bob,B\nc2,Carol,B\n,NULLKEY,Z\n";
    std::fs::write(dir.join("orders.csv"), orders_csv).unwrap();
    std::fs::write(dir.join("customers.csv"), customers_csv).unwrap();

    // ---- 路径（去 `\\?\` 前缀 + 反斜杠转正斜杠：DuckDB 路径惯例）----
    // repo() 走 canonicalize()，Windows 上会带 `\\?\` 扩展前缀——放进程序文本
    // 与 lock locator 之前必须剥掉（否则 identity 对不上、且 DuckDB 也不认）。
    let p = |name: &str| {
        dir.join(name)
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("//?/")
            .to_string()
    };
    let orders_path = p("orders.csv");
    let customers_path = p("customers.csv");

    // ---- lock（现算 schema_hash；locator 必须与程序里的 Table 路径逐字一致）----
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
            f("customer_id", LockType::Str, true), // 可空 → 空单元读成 NULL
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

    // ---- 程序 ----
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
    cmd_build(&src, &dir, &out, None, None).expect("build");

    // ---- DuckDB ----
    let duck_out = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(
        duck_out.ok,
        "DuckDB 执行失败: {:?}",
        duck_out.output_summary
    );

    // ---- 解释器 ----
    let native_out = cmd_run_native(&out).expect("native run");
    assert!(
        native_out.ok,
        "native 执行失败: {:?}",
        native_out.output_summary
    );

    let duck_lines = parse_output_lines(&duck_out);
    let native_lines = parse_output_lines(&native_out);
    eprintln!("DuckDB:\n{}", duck_lines.join("\n"));
    eprintln!("native:\n{}", native_lines.join("\n"));

    // 已知结果（手算）：c1→1 行；c2→2×2=4 行；null 键两侧都不匹配；c9 无匹配
    // 按 order_id 排序：1(c1,Alice,A) 2(c2,Bob,B) 2(c2,Carol,B) 3(c2,Bob,B) 3(c2,Carol,B)
    assert_eq!(duck_lines.len(), 5, "DuckDB 应有 5 行");
    assert_eq!(native_lines.len(), duck_lines.len(), "行数不一致");
    for (i, (d, n)) in duck_lines.iter().zip(native_lines.iter()).enumerate() {
        assert_eq!(d.trim(), n.trim(), "行 {i} 不一致：DuckDB={d} native={n}");
    }

    // ---- 机器码（--features mlir-jit）----
    #[cfg(feature = "mlir-jit")]
    {
        let jit_out = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
        assert!(jit_out.ok, "JIT 执行失败: {:?}", jit_out.output_summary);
        let jit_lines = parse_output_lines(&jit_out);
        eprintln!("JIT:\n{}", jit_lines.join("\n"));
        assert_eq!(jit_lines.len(), duck_lines.len(), "JIT 行数不一致");
        for (i, (d, j)) in duck_lines.iter().zip(jit_lines.iter()).enumerate() {
            assert_eq!(d.trim(), j.trim(), "行 {i} 不一致：DuckDB={d} JIT={j}");
        }
    }
}
