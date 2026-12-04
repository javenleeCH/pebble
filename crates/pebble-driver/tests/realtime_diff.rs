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
