//! 工件目录的两条纪律：
//!
//! 1. **原子发布**：每个工件先写临时文件再 rename。这里能观察到的部分是——重复构建后
//!    目录里没有 `.tmp-*` 残骸，且覆盖写（Windows 上 rename 覆盖已存在文件）确实生效。
//! 2. **run 只跑已审工件**：`canonical.hir` 与 manifest 记录的 HIR 哈希不一致时，
//!    执行被拒绝并写出失败回执（RUN-003），verify 也不得 APPROVED。

use pebble_driver::{RunOutcome, cmd_build, cmd_run_native, cmd_verify};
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
fn run_refuses_hir_that_no_longer_matches_the_manifest() {
    let out = sandbox("tampered-hir");
    build_example(&out);

    // 造一份合法的、属于另一个程序的 canonical.hir，替换被审工件。
    let alt_dir = out.join("alt");
    std::fs::create_dir_all(&alt_dir).unwrap();
    let alt_src = alt_dir.join("alt.pebble");
    std::fs::write(
        &alt_src,
        "Table(\"tests/data/orders.csv\") as o\n  .select(o.order_id)\n  .collect()\n",
    )
    .unwrap();
    let alt_out = out.join("alt-build");
    cmd_build(&alt_src, &locks_dir(), &alt_out, None).expect("alt build");
    std::fs::copy(alt_out.join("canonical.hir"), out.join("canonical.hir"))
        .expect("tamper canonical.hir");

    // 工件哈希核对发生在执行之前，所以不会读数据/执行；直接返回失败回执。
    let outcome: RunOutcome = cmd_run_native(&out).expect("run 返回 outcome 而不是 Err");
    assert!(!outcome.ok, "篡改后的工件不得被执行");

    let receipt: pebble_hir::ExecutionReceipt =
        serde_json::from_str(&std::fs::read_to_string(out.join("receipt.json")).expect("receipt"))
            .expect("receipt json");
    match receipt.status {
        pebble_hir::ExecutionStatus::Failed { code, message } => {
            assert_eq!(code.as_str(), "RUN-003", "message: {message}");
            assert!(
                message.contains("canonical.hir"),
                "失败消息必须指出是工件不一致: {message}"
            );
        }
        pebble_hir::ExecutionStatus::Ok => panic!("篡改工件不可能执行成功"),
    }
    // 一致性核验也必须红：receipt 提交的是被篡改的 HIR 哈希，与 manifest 记录的不一致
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
