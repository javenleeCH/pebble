//! ch27：行级链走批函数的端到端验证。
//!
//! 两件事：
//! 1. **命中**：filter + extend + select 的链确实交给批函数（`try_execute_batch`
//!    返回 `Some`），而不是悄悄回退行式——回退不报错，不验证就会漏；
//! 2. **正确**：批函数的结果与 DuckDB、解释器三方一致。

#![cfg(feature = "mlir-jit")]

use pebble_driver::{RunOutcome, cmd_build, cmd_run, cmd_run_native};
use pebble_hir::{LockField, LockSource, LockType, SchemaLock};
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
    for name in ["duckdb.exe", "duckdb"] {
        if tools.join(name).exists() {
            return Some(tools.join(name));
        }
    }
    None
}

fn data_lines(out: &RunOutcome) -> Vec<String> {
    out.output_summary
        .as_deref()
        .unwrap_or("")
        .lines()
        .skip_while(|l| l.contains("行结果"))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn field(name: &str, ty: LockType, optional: bool) -> LockField {
    LockField {
        name: name.into(),
        ty,
        optional,
    }
}

const CSV: &str = "id,amount,flag\n\
1,50,true\n\
2,150,false\n\
3,,true\n\
4,250,false\n\
5,120,true\n";

/// 链后接 sort：ch29 起**命中批函数**——排序键在 IR 里内联计算（输出缓冲末尾列），
/// 排序内核在宿主（IR 回调 Rust 不可行，ch28 探针证伪）。
#[test]
fn chain_followed_by_sort_hits_batch_with_host_sort() {
    set_repo_cwd();
    let program = r#"Table("{CSV}") as t
  .filter(t.amount > 100)
  .extend({ doubled = t.amount * 2 })
  .select(t.id, doubled)
  .sort(doubled desc)
  .collect()
"#;
    let Some((plan, sources)) = build("sort-after-chain", program) else {
        return;
    };
    let hit = pebble_mlir::try_execute_batch(&plan, &sources)
        .expect("ch29：链后接 sort 必须命中批函数（键在 IR、排序在宿主）");
    let result = hit.expect("批函数执行成功");
    // amount > 100：150、250、120 → doubled 300、500、240；desc → 500、300、240
    // fid 由语义层分配——按列名取，不猜
    let id_fid = result
        .columns
        .iter()
        .find(|(_, n)| n == "id")
        .map(|(f, _)| *f)
        .expect("应有 id 列");
    let ids: Vec<i64> = result
        .rows
        .iter()
        .filter_map(|r| match r.get(&id_fid) {
            Some(pebble_mlir::Value::I64(v)) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(
        ids,
        vec![4, 2, 5],
        "按 doubled 降序：id 4(500)、2(300)、5(240)"
    );
}

/// take 在 sort 之后：先排序再截断（顺序不能反）。
#[test]
fn take_after_sort_keeps_the_order() {
    set_repo_cwd();
    let program = r#"Table("{CSV}") as t
  .filter(t.amount > 100)
  .select(t.id, t.amount)
  .sort(amount desc)
  .take(2)
  .collect()
"#;
    let Some((plan, sources)) = build("take-after-sort", program) else {
        return;
    };
    let result = pebble_mlir::try_execute_batch(&plan, &sources)
        .expect("链 → sort → take 必须命中")
        .expect("执行成功");
    // fid 由语义层分配——按列名取，不猜
    let id_fid = result
        .columns
        .iter()
        .find(|(_, n)| n == "id")
        .map(|(f, _)| *f)
        .expect("应有 id 列");
    let ids: Vec<i64> = result
        .rows
        .iter()
        .filter_map(|r| match r.get(&id_fid) {
            Some(pebble_mlir::Value::I64(v)) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec![4, 2], "最大的两行：250、150");
}

/// filter + extend + select 直接接终端 → 命中批函数，且结果与三方一致。
#[test]
fn chain_to_terminal_hits_batch_and_matches_duckdb() {
    set_repo_cwd();
    let program = r#"Table("{CSV}") as t
  .filter(t.amount > 100)
  .extend({ doubled = t.amount * 2, label = t.flag })
  .select(t.id, doubled, label)
  .collect()
"#;
    let Some((plan, sources)) = build("hit", program) else {
        return;
    };

    // 1. 命中批函数
    let batch = pebble_mlir::try_execute_batch(&plan, &sources)
        .expect("filter+extend+select 接终端必须命中批函数");
    let batch_result = batch.expect("批函数执行成功");
    let batch_rows: Vec<String> = batch_result
        .rows
        .iter()
        .map(|row| {
            batch_result
                .columns
                .iter()
                .map(|(fid, _)| {
                    pebble_runtime::csv_out::render_row_duckdb(row, &[(*fid, String::new())])
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    // amount > 100：行 2（150）、4（250）、5（120）= 3 行；行 3 是 null 不保留、
    // 行 1 是 50 不满足。doubled 分别是 300 / 500 / 240。
    assert_eq!(batch_rows.len(), 3, "批函数应保留 3 行：{batch_rows:?}");
    assert!(
        batch_rows[0].starts_with("2|300|"),
        "行 2：{}",
        batch_rows[0]
    );
    assert!(
        batch_rows[1].starts_with("4|500|"),
        "行 4：{}",
        batch_rows[1]
    );
    assert!(
        batch_rows[2].starts_with("5|240|"),
        "行 5：{}",
        batch_rows[2]
    );

    // 2. 与解释器一致
    let interp = pebble_mlir::execute_plan_sources(&plan, &sources).expect("解释器");
    assert_eq!(
        batch_result.rows.len(),
        interp.rows.len(),
        "批函数与解释器的行数必须一致"
    );

    // 3. 与 DuckDB 一致（需要 duckdb CLI）
    let Some(duckdb) = find_duckdb() else {
        eprintln!("跳过 DuckDB 对拍：未找到 CLI");
        return;
    };
    let dir = repo().join("target").join("pebble-it-batch").join("hit");
    let out = dir.join("build");
    let duck = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(duck.ok, "DuckDB 执行失败: {:?}", duck.output_summary);
    let native = cmd_run_native(&out).expect("native run");
    assert!(native.ok, "native 执行失败: {:?}", native.output_summary);

    let duck_lines = data_lines(&duck);
    let native_lines = data_lines(&native);
    assert_eq!(duck_lines, native_lines, "DuckDB ≡ 解释器");

    // JIT（批函数）与 DuckDB 的行数一致
    let jit = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
    assert!(jit.ok, "JIT 执行失败: {:?}", jit.output_summary);
    assert_eq!(
        data_lines(&jit).len(),
        duck_lines.len(),
        "批函数路径的输出行数必须与 DuckDB 一致"
    );
}

/// 含字符串字段的链 → 回退行式（批函数不支持字符串列）。
#[test]
fn chain_with_string_column_falls_back() {
    set_repo_cwd();
    let csv = "id,s,amount\n1,abc,150\n2,def,50\n";
    let program = r#"Table("{CSV}") as t
  .filter(t.amount > 100)
  .select(t.id, t.s)
  .collect()
"#;
    let Some((plan, sources)) = build_with_csv("string", csv, program, |f| {
        f("id", LockType::I64, false);
        f("s", LockType::Str, false);
        f("amount", LockType::I64, false);
    }) else {
        return;
    };
    assert!(
        pebble_mlir::try_execute_batch(&plan, &sources).is_none(),
        "含字符串列的链必须回退行式"
    );
}

// ---------- 辅助 ----------

fn build(
    tag: &str,
    program: &str,
) -> Option<(
    pebble_hir::PhysicalPlan,
    std::collections::HashMap<String, String>,
)> {
    build_with_csv(tag, CSV, program, |f| {
        f("id", LockType::I64, false);
        f("amount", LockType::I64, true);
        f("flag", LockType::Bool, false);
    })
}

fn build_with_csv(
    tag: &str,
    csv: &str,
    program: &str,
    mk_fields: impl FnOnce(&mut dyn FnMut(&str, LockType, bool)) + std::panic::UnwindSafe,
) -> Option<(
    pebble_hir::PhysicalPlan,
    std::collections::HashMap<String, String>,
)> {
    let dir = repo().join("target").join("pebble-it-batch").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let csv_path = dir.join("a.csv");
    std::fs::write(&csv_path, csv).unwrap();
    let locator = csv_path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_string();

    let mut fields = Vec::new();
    {
        let mut add = |name: &str, ty: LockType, optional: bool| {
            fields.push(field(name, ty, optional));
        };
        mk_fields(&mut add);
    }
    let lock = SchemaLock::build(
        LockSource::Table {
            locator: locator.clone(),
        },
        fields,
    );
    std::fs::write(dir.join("a.lock.json"), lock.to_json()).unwrap();

    let src = dir.join("pipeline.pebble");
    std::fs::write(&src, program.replace("{CSV}", &locator)).unwrap();
    let out = dir.join("build");
    cmd_build(&src, &dir, &out, None, None).expect("build");

    // canonical.hir → PhysicalPlan
    let hir_bytes = std::fs::read(out.join("canonical.hir")).ok()?;
    let hir = pebble_hir::canonical::canonical_hir(&hir_bytes).ok()?;
    let plan = pebble_hir::lower_to_physical(&hir);

    let mut sources = std::collections::HashMap::new();
    sources.insert(locator, csv.to_string());
    Some((plan, sources))
}
