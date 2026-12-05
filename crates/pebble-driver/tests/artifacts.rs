//! 工件目录的两条纪律：
//!
//! 1. **原子发布**：每个工件先写临时文件再 rename。这里能观察到的部分是——重复构建后
//!    目录里没有 `.tmp-*` 残骸，且覆盖写（Windows 上 rename 覆盖已存在文件）确实生效；
//!    观察不到的部分（旁路进程永远看不到半截文件）由实现方式本身保证。
//! 2. **run 只跑已审工件**：`plan.sql` 与 manifest 记录的工件哈希不一致时，
//!    引擎根本不会被启动——这条校验代码早就存在，这里第一次把它钉成回归。

use pebble_driver::{RunOutcome, cmd_build, cmd_run, cmd_verify};
use std::path::{Path, PathBuf};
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
    CWD.call_once(|| {
        std::env::set_current_dir(repo()).expect("设置测试 CWD 为仓库根");
    });
}

fn locks_dir() -> PathBuf {
    repo().join("tests").join("locks")
}

fn sandbox(name: &str) -> PathBuf {
    set_repo_cwd();
    let dir = repo().join("target").join("pebble-it-artifacts").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn build_example(out: &Path) {
    cmd_build(
        &repo().join("examples").join("00_m0_revenue.pebble"),
        &locks_dir(),
        out,
        None,
        None,
    )
    .expect("build 应当成功");
}

fn temp_leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("out dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp-"))
        .collect()
}

#[test]
fn rebuilding_replaces_artifacts_without_leftovers() {
    let out = sandbox("rebuild");
    build_example(&out);
    let first = std::fs::read_to_string(out.join("manifest.json")).expect("manifest");
    // 第二次构建写的是同一批文件名：在 Windows 上这是「rename 覆盖已存在文件」的实测
    build_example(&out);
    let second = std::fs::read_to_string(out.join("manifest.json")).expect("manifest");
    assert_eq!(first, second, "同一计划重复构建，manifest 必须逐字节一致");
    assert!(
        temp_leftovers(&out).is_empty(),
        "原子写的临时文件不得残留: {:?}",
        temp_leftovers(&out)
    );
}

#[test]
fn run_refuses_plan_sql_that_no_longer_matches_the_manifest() {
    let out = sandbox("tampered-plan");
    build_example(&out);
    // 篡改工件：run 的哈希核对发生在启动引擎之前，所以这里不需要真的 duckdb
    std::fs::write(out.join("plan.sql"), "SELECT 1;\n").expect("tamper plan.sql");
    let missing_engine = out.join("no-such-duckdb.exe");

    let outcome: RunOutcome =
        cmd_run(&out, Some(&missing_engine), None).expect("run 返回 outcome 而不是 Err");
    assert!(!outcome.ok, "篡改后的工件不得被执行");

    let receipt: pebble_hir::ExecutionReceipt =
        serde_json::from_str(&std::fs::read_to_string(out.join("receipt.json")).expect("receipt"))
            .expect("receipt json");
    match receipt.status {
        pebble_hir::ExecutionStatus::Failed { code, message } => {
            assert_eq!(code.as_str(), "RUN-003", "message: {message}");
            assert!(
                message.contains("plan.sql"),
                "失败消息必须指出是工件不一致: {message}"
            );
        }
        pebble_hir::ExecutionStatus::Ok => panic!("篡改工件不可能执行成功"),
    }
    // 一致性核验也必须红：receipt 提交的是实际执行工件，与 manifest 记录的不一致
    assert!(
        cmd_verify(&out.join("manifest.json"), &out.join("receipt.json")).is_err(),
        "篡改工件后 verify 不得 APPROVED"
    );
}

#[test]
fn build_does_not_leave_a_receipt_behind() {
    let out = sandbox("no-receipt");
    build_example(&out);
    assert!(
        !out.join("receipt.json").exists(),
        "build 不该产出 receipt——它只描述「审了什么」，不描述「跑了什么」"
    );
}
