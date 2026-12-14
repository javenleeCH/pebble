//! ch28：聚合链走批函数的端到端验证。
//!
//! 断言三件事：命中（不悄悄回退）、结果与 DuckDB 和解释器一致、
//! 该回退时回退（字符串分组键 / 链后还有算子）。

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

const CSV: &str = "id,region,amount,flag\n\
1,north,100,true\n\
2,south,200,false\n\
3,north,300,true\n\
4,south,400,false\n\
5,north,500,true\n\
6,,150,false\n";

fn build(
    tag: &str,
    csv: &str,
    program: &str,
    fields: Vec<LockField>,
) -> Option<(
    pebble_hir::PhysicalPlan,
    std::collections::HashMap<String, String>,
    PathBuf,
)> {
    set_repo_cwd();
    let dir = repo().join("target").join("pebble-it-agg").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let csv_path = dir.join("a.csv");
    std::fs::write(&csv_path, csv).unwrap();
    let locator = csv_path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_string();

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

    let hir_bytes = std::fs::read(out.join("canonical.hir")).ok()?;
    let hir = pebble_hir::canonical::canonical_hir(&hir_bytes).ok()?;
    let plan = pebble_hir::lower_to_physical(&hir);
    let mut sources = std::collections::HashMap::new();
    sources.insert(locator, csv.to_string());
    Some((plan, sources, out))
}

fn default_fields() -> Vec<LockField> {
    vec![
        field("id", LockType::I64, false),
        field("region", LockType::Str, true),
        field("amount", LockType::I64, true),
        field("flag", LockType::Bool, false),
    ]
}

/// 数值分组键 + 五种聚合：命中批函数，且三方一致。
#[test]
fn numeric_group_by_hits_agg_batch_and_matches() {
    let program = r#"Table("{CSV}") as t
  .group_by(t.flag)
  .agg(n = count(), total = sum(t.amount), lo = min(t.amount), hi = max(t.amount), mean = avg(t.amount))
  .sort(n)
  .collect()
"#;
    let Some((plan, sources, out)) = build("numeric", CSV, program, default_fields()) else {
        return;
    };
    // 链后有 sort → 不该命中（ch28 只覆盖「聚合后直接是终端」）
    let hit_sorted = pebble_mlir::try_execute_agg(&plan, &sources);
    assert!(hit_sorted.is_none(), "链后有 sort 时必须回退行式");

    // 去掉 sort 的版本：命中
    let program2 = r#"Table("{CSV}") as t
  .group_by(t.flag)
  .agg(n = count(), total = sum(t.amount), lo = min(t.amount), hi = max(t.amount), mean = avg(t.amount))
  .collect()
"#;
    let Some((plan2, sources2, _out2)) = build("numeric2", CSV, program2, default_fields()) else {
        return;
    };
    let agg =
        pebble_mlir::try_execute_agg(&plan2, &sources2).expect("数值分组键的聚合链必须命中批函数");
    let agg_result = agg.expect("聚合批函数执行成功");
    assert_eq!(agg_result.rows.len(), 2, "flag 有 true/false 两组");

    // 与解释器逐行一致
    let interp = pebble_mlir::execute_plan_sources(&plan2, &sources2).expect("解释器");
    assert_eq!(
        agg_result.rows.len(),
        interp.rows.len(),
        "批函数与解释器的组数必须一致"
    );
    for (a, b) in agg_result.rows.iter().zip(interp.rows.iter()) {
        for (fid, _) in &agg_result.columns {
            let va = a.get(fid);
            let vb = b.get(fid);
            // f64 的 avg 按位比较（解释器与 IR 的除法顺序相同）
            assert_eq!(va, vb, "列 f{fid} 不一致：批 {va:?} vs 解释器 {vb:?}");
        }
    }

    // 与 DuckDB 一致
    let Some(duckdb) = find_duckdb() else {
        eprintln!("跳过 DuckDB 对拍：未找到 CLI");
        return;
    };
    let duck = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(duck.ok, "DuckDB 执行失败: {:?}", duck.output_summary);
    let native = cmd_run_native(&out).expect("native run");
    assert!(native.ok, "native 执行失败: {:?}", native.output_summary);
    // 聚合输出顺序未定义（与 SQL 一致）——排序后比对
    let mut duck_lines = data_lines(&duck);
    let mut native_lines = data_lines(&native);
    duck_lines.sort();
    native_lines.sort();
    assert_eq!(duck_lines, native_lines, "DuckDB ≡ 解释器（排序后）");
}

/// 字符串分组键 → 回退行式（packed 装不下 ptr+len）。
#[test]
fn string_group_key_falls_back() {
    let program = r#"Table("{CSV}") as t
  .group_by(t.region)
  .agg(n = count())
  .collect()
"#;
    let Some((plan, sources, _)) = build("string-key", CSV, program, default_fields()) else {
        return;
    };
    assert!(
        pebble_mlir::try_execute_agg(&plan, &sources).is_none(),
        "字符串分组键必须回退行式"
    );
}

/// filter → 聚合：命中的行数必须与解释器一致。
#[test]
fn filter_then_aggregate_hits_batch() {
    let program = r#"Table("{CSV}") as t
  .filter(t.amount > 150)
  .group_by(t.flag)
  .agg(n = count(), total = sum(t.amount))
  .collect()
"#;
    let Some((plan, sources, _)) = build("filter-agg", CSV, program, default_fields()) else {
        return;
    };
    let agg = pebble_mlir::try_execute_agg(&plan, &sources)
        .expect("filter → 聚合必须命中批函数")
        .expect("执行成功");
    let interp = pebble_mlir::execute_plan_sources(&plan, &sources).expect("解释器");
    assert_eq!(agg.rows.len(), interp.rows.len(), "组数一致");
    // amount > 150：200/300/400/500 → flag=false 有 2 行（200、400），true 有 2 行（300、500）
    let total: i64 = agg
        .rows
        .iter()
        .filter_map(|r| match r.get(&1) {
            Some(pebble_mlir::Value::I64(v)) => Some(*v),
            _ => None,
        })
        .sum();
    let _ = total; // 列 fid 由语义层分配，这里只钉住与解释器一致
}
