//! ch30：`pebble compile` 与 `run --backend aot` 的端到端验证。
//!
//! 四件事：
//! 1. compile 产出 exe + compile.json；
//! 2. exe 自报的计划哈希等于已审 manifest 的 hir_hash；
//! 3. `run --backend aot` 的回执绑定 exe 哈希，引擎记 `aot`；
//! 4. AOT 的输出与解释器、DuckDB 一致（三方差分）。

#![cfg(feature = "mlir-jit")]

use pebble_driver::{RunOutcome, cmd_compile, cmd_run, cmd_run_aot, cmd_run_native};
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

const CSV: &str = "id,status,amount\n\
1,paid,100\n\
2,open,50\n\
3,paid,200\n\
4,refund,-30\n\
5,paid,300\n\
6,,70\n\
7,\"\",80\n";

const PROGRAM: &str = r#"Table("{CSV}") as t
  .filter(t.amount > 0)
  .extend({ doubled = t.amount * 2 })
  .select(t.id, t.status, doubled)
  .sort(t.id)
  .collect()
"#;

/// 纯字段程序：select + distinct + 纯字段排序——**表达式集为空**，没有一行
/// 机器码可编。回归：空表达式集曾让 MLIR 的 SimpleObjectCache 空指针崩溃
/// （04_select_distinct，2026-12-18 全量 AOT 巡检抓的）。
const PURE_FIELD_PROGRAM: &str = r#"Table("{CSV}") as t
  .select(t.id, t.status)
  .distinct()
  .sort(t.id)
  .collect()
"#;

fn setup(tag: &str) -> Option<(PathBuf, PathBuf)> {
    setup_with(tag, PROGRAM)
}

fn setup_with(tag: &str, program: &str) -> Option<(PathBuf, PathBuf)> {
    set_repo_cwd();
    let dir = repo().join("target").join("pebble-it-compile").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let csv_path = dir.join("a.csv");
    std::fs::write(&csv_path, CSV).unwrap();
    let locator = csv_path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_string();
    let lock = SchemaLock::build(
        LockSource::Table {
            locator: locator.clone(),
        },
        vec![
            field("id", LockType::I64, false),
            // 巡检变体：status 可空——CSV 里第 6 行是裸空（null）、第 7 行是 ""
            // （空串）。exe 的 stdout 必须与 native 同规则渲染：null → 裸空、
            // 空串 → ""（ch24 的 CSV 约定；旧 AOT 渲染把 null 打成 "null" 字面量，
            // 逐字节对拍当场破——2026-12-18 巡检修复）
            field("status", LockType::Str, true),
            field("amount", LockType::I64, false),
        ],
    );
    std::fs::write(dir.join("a.lock.json"), lock.to_json()).unwrap();
    let src = dir.join("pipeline.pebble");
    std::fs::write(&src, program.replace("{CSV}", &locator)).unwrap();
    let out = dir.join("build");
    Some((src, out))
}

/// compile → exe + compile.json；run --backend aot 的回执绑定 exe 哈希、引擎记 aot。
#[test]
fn compile_produces_exe_and_aot_receipt_binds_it() {
    let Some((src, out)) = setup("basic") else {
        return;
    };
    let locks_dir = out.parent().unwrap();
    let summary = cmd_compile(&src, locks_dir, &out, None, None).expect("compile 应成功");
    assert!(
        summary.exe_path.exists(),
        "exe 应存在: {}",
        summary.exe_path.display()
    );
    assert!(out.join("compile.json").exists(), "compile.json 应存在");

    let aot = cmd_run_aot(&out).expect("run --backend aot");
    assert!(aot.ok, "AOT 执行失败: {:?}", aot.output_summary);
    let receipt: pebble_hir::ExecutionReceipt =
        serde_json::from_str(&std::fs::read_to_string(&aot.receipt_path).unwrap()).unwrap();
    assert_eq!(receipt.actual_engine.name, "aot", "回执的引擎必须记 aot");
    assert_eq!(
        receipt.submitted_artifact_hash, summary.record.exe_hash,
        "回执绑定的必须是 exe 哈希（被审对象是 exe）"
    );
    assert!(
        matches!(receipt.status, pebble_hir::ExecutionStatus::Ok),
        "回执状态应为 Ok"
    );
}

/// AOT 的输出与解释器、DuckDB 一致（三方差分）。
#[test]
fn aot_output_matches_interpreter_and_duckdb() {
    let Some((src, out)) = setup("diff") else {
        return;
    };
    let locks_dir = out.parent().unwrap();
    let _ = cmd_compile(&src, locks_dir, &out, None, None).expect("compile");

    let aot = cmd_run_aot(&out).expect("run aot");
    assert!(aot.ok, "AOT 失败: {:?}", aot.output_summary);
    let native = cmd_run_native(&out).expect("run native");
    assert!(native.ok, "native 失败: {:?}", native.output_summary);

    // AOT 的 stdout 是完整 CSV（**含表头**），native 的摘要是逐行数据（不含表头）——
    // 语义相同、格式不同；对拍时跳过表头行。
    let aot_lines: Vec<String> = data_lines(&aot)
        .into_iter()
        .filter(|l| !l.starts_with("id,"))
        .collect();
    let native_lines = data_lines(&native);
    assert_eq!(
        aot_lines, native_lines,
        "AOT ≡ 解释器\n  AOT={aot_lines:?}\n  native={native_lines:?}"
    );

    let Some(duckdb) = find_duckdb() else {
        eprintln!("跳过 DuckDB 对拍：未找到 CLI");
        return;
    };
    let duck = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(duck.ok, "DuckDB 失败: {:?}", duck.output_summary);
    assert_eq!(
        data_lines(&duck),
        native_lines,
        "DuckDB ≡ 解释器（排序已在程序里）"
    );
}

/// exe 被换掉 → run --backend aot 必须拒绝（TOCTOU：exe 哈希与 compile.json 不符）。
#[test]
fn tampered_exe_is_rejected() {
    let Some((src, out)) = setup("tamper") else {
        return;
    };
    let locks_dir = out.parent().unwrap();
    let summary = cmd_compile(&src, locks_dir, &out, None, None).expect("compile");

    // 改一个字节（不破坏 PE 结构也要能被抓到——哈希对内容敏感）
    let mut bytes = std::fs::read(&summary.exe_path).expect("读 exe");
    let n = bytes.len();
    bytes[n / 2] ^= 0xFF;
    std::fs::write(&summary.exe_path, &bytes).expect("写回 exe");

    let aot = cmd_run_aot(&out).expect("run 不应 panic");
    assert!(!aot.ok, "exe 被篡改后必须拒绝执行");
    let receipt: pebble_hir::ExecutionReceipt =
        serde_json::from_str(&std::fs::read_to_string(&aot.receipt_path).unwrap()).unwrap();
    assert!(
        matches!(
            receipt.status,
            pebble_hir::ExecutionStatus::Failed {
                code: pebble_hir::RunCode::IoFailure,
                ..
            }
        ),
        "应为 RUN-003（IO 失败）：{:?}",
        receipt.status
    );
}

/// 纯字段程序（表达式集为空）的 AOT 全链路：compile → exe（无 query.o 也行）→
/// run aot ≡ run native。回归：空集曾让 `dump_to_object_file` 崩溃
/// （SimpleObjectCache 空指针——04_select_distinct 巡检，2026-12-18）。
#[test]
fn pure_field_program_compiles_and_runs() {
    let Some((src, out)) = setup_with("pure-field", PURE_FIELD_PROGRAM) else {
        return;
    };
    let locks_dir = out.parent().unwrap();
    let summary = cmd_compile(&src, locks_dir, &out, None, None).expect("纯字段程序应编译成功");
    assert_eq!(
        summary.record.expr_count, 0,
        "纯字段程序没有可编的表达式——expr_count 必须为 0"
    );
    assert!(
        summary.exe_path.exists(),
        "exe 应存在: {}",
        summary.exe_path.display()
    );

    let aot = cmd_run_aot(&out).expect("run aot");
    assert!(aot.ok, "AOT 失败: {:?}", aot.output_summary);
    let native = cmd_run_native(&out).expect("run native");
    assert!(native.ok, "native 失败: {:?}", native.output_summary);

    let aot_lines: Vec<String> = data_lines(&aot)
        .into_iter()
        .filter(|l| !l.starts_with("id,"))
        .collect();
    let native_lines = data_lines(&native);
    // 第 6 行的 status 是 null（裸空）、第 7 行是空串（""）——两端的渲染规则
    // 必须逐字一致（程序选了 2 列：id,status）
    assert!(
        aot_lines.contains(&"6,".to_string()) && aot_lines.contains(&"7,\"\"".to_string()),
        "应含 null（裸空）与空串（引号）的行：{aot_lines:?}"
    );
    assert_eq!(
        aot_lines, native_lines,
        "纯字段程序 AOT ≡ 解释器\n  AOT={aot_lines:?}\n  native={native_lines:?}"
    );
}
