//! 证据链集成测试（无 DuckDB 版本）：
//! 1. examples 可编译，hash 确定性；
//! 2. manifest/receipt 绑定与篡改检测；
//! 3. 原生后端端到端：build → run（native）→ verify；
//! 4. TOCTOU 数据篡改 → RUN-002；
//! 5. 语义版本不匹配 → RUN-005；
//! 6. 首算子（extend/join）与融合/顺序语义在 native 上仍正确。
//!
//! 注意：Pebble 的数据路径按调用进程 CWD 解析；测试统一将 CWD 固定为仓库根。

use pebble_driver::{cmd_build, cmd_run_native, cmd_verify};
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

fn out_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("pebble-it").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn example(name: &str) -> PathBuf {
    repo().join("examples").join(name)
}

#[test]
fn all_examples_compile() {
    set_repo_cwd();
    for ex in ["00_m0_revenue.pebble", "06_memory_table.pebble"] {
        let out = out_dir(&format!("compile-{}", ex.trim_end_matches(".pebble")));
        let result = cmd_build(&example(ex), &locks_dir(), &out, None);
        assert!(result.is_ok(), "编译 {} 失败", ex);
    }
}

#[test]
fn build_is_deterministic() {
    set_repo_cwd();
    let a = out_dir("det-a");
    let b = out_dir("det-b");
    let r1 = cmd_build(&example("00_m0_revenue.pebble"), &locks_dir(), &a, None).expect("build 1");
    let r2 = cmd_build(&example("00_m0_revenue.pebble"), &locks_dir(), &b, None).expect("build 2");
    assert_eq!(r1.hir_hash, r2.hir_hash, "重复编译的 HIR hash 必须一致");
    assert_eq!(r1.artifact_hash, r2.artifact_hash);
    assert_eq!(r1.manifest_hash, r2.manifest_hash);
    assert_eq!(r1.artifact_hash, r1.hir_hash, "被审工件是 canonical HIR");
    assert!(a.join("canonical.hir").exists());
    assert!(a.join("plan.txt").exists());
    assert!(!a.join("plan.sql").exists(), "DuckDB SQL 工件已移除");
}

#[test]
fn verify_binds_receipt_to_manifest_and_detects_tamper() {
    set_repo_cwd();
    let out = out_dir("verify-binding");
    cmd_build(&example("00_m0_revenue.pebble"), &locks_dir(), &out, None).expect("build");
    let manifest: pebble_hir::ExecutionManifest = serde_json::from_str(
        &std::fs::read_to_string(out.join("manifest.json")).expect("manifest"),
    )
    .expect("解析 manifest");

    let receipt = pebble_hir::ExecutionReceipt {
        receipt_version: pebble_hir::ExecutionReceipt::RECEIPT_VERSION,
        manifest_hash: format!("sha256:{}", manifest.compute_hash()),
        submitted_artifact_hash: manifest.artifact_hash.clone(),
        actual_engine: pebble_hir::BackendIdentity {
            name: "native-rust".into(),
            version: pebble_driver::COMPILER_VERSION.into(),
        },
        status: pebble_hir::ExecutionStatus::Ok,
        output_summary: None,
    };
    let receipt_path = out.join("receipt.json");
    std::fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();
    assert!(cmd_verify(&out.join("manifest.json"), &receipt_path).is_ok());

    // 篡改 receipt 的工件哈希 → verify Err
    let mut tampered = receipt.clone();
    tampered.submitted_artifact_hash = "sha256:tampered".into();
    let tampered_path = out.join("receipt-tampered.json");
    std::fs::write(
        &tampered_path,
        serde_json::to_vec_pretty(&tampered).unwrap(),
    )
    .unwrap();
    assert!(cmd_verify(&out.join("manifest.json"), &tampered_path).is_err());

    // 篡改 manifest 本体 → 与 receipt 绑定断裂
    let mut m2 = manifest.clone();
    m2.hir_hash = "sha256:evil".into();
    let m2_path = out.join("manifest-evil.json");
    std::fs::write(&m2_path, serde_json::to_vec_pretty(&m2).unwrap()).unwrap();
    assert!(cmd_verify(&m2_path, &receipt_path).is_err());
}

#[test]
fn end_to_end_native_demo() {
    set_repo_cwd();
    let out = out_dir("e2e-native");
    cmd_build(&example("00_m0_revenue.pebble"), &locks_dir(), &out, None).expect("build");
    let outcome = cmd_run_native(&out).expect("run native");
    assert!(
        outcome.ok,
        "端到端执行必须成功: {:?}",
        outcome.output_summary
    );
    let summary_text = outcome.output_summary.clone().expect("collect 输出摘要");
    // 预期：c2 = 9000+3000 = 12000（2 单），c6 = 11000（1 单）；
    // c3 只有 open、c5 只有 refund 被过滤；c2 的 null amount 行被过滤；c1 收入 450 < 10000
    assert!(
        summary_text.contains("c2,2,12000"),
        "实际输出:\n{summary_text}"
    );
    assert!(
        summary_text.contains("c6,1,11000"),
        "实际输出:\n{summary_text}"
    );
    assert!(
        !summary_text.contains("c1"),
        "c1 的收入 450 < 10000，不得出现"
    );
    assert!(!summary_text.contains("c3"), "c3 只有 open 订单，不得出现");

    // verify：APPROVED PLAN == EXECUTED PLAN
    assert!(cmd_verify(&out.join("manifest.json"), &outcome.receipt_path).is_ok());
    let receipt: pebble_hir::ExecutionReceipt =
        serde_json::from_str(&std::fs::read_to_string(&outcome.receipt_path).unwrap()).unwrap();
    assert_eq!(receipt.actual_engine.name, "native-rust");
    assert_eq!(receipt.submitted_artifact_hash, receipt_submitted(&out));
}

fn receipt_submitted(out: &Path) -> String {
    let m: pebble_hir::ExecutionManifest =
        serde_json::from_str(&std::fs::read_to_string(out.join("manifest.json")).unwrap()).unwrap();
    m.artifact_hash
}

#[test]
fn toctou_data_tamper_fails_run002() {
    set_repo_cwd();
    let tmp = repo().join("target").join("pebble-it-toctou");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let data = tmp.join("orders_t.csv");
    std::fs::copy(repo().join("tests/data/orders.csv"), &data).unwrap();
    // Windows 路径统一为正斜杠：既是 Pebble 字符串合法内容，也保证 lock/pipeline 身份一致
    let data_path = data.to_string_lossy().replace('\\', "/");
    let lock = pebble_hir::SchemaLock::build(
        pebble_hir::LockSource::Table {
            locator: data_path.clone(),
        },
        vec![
            pebble_hir::LockField {
                name: "order_id".into(),
                ty: pebble_hir::LockType::I64,
                optional: false,
            },
            pebble_hir::LockField {
                name: "status".into(),
                ty: pebble_hir::LockType::Str,
                optional: false,
            },
            pebble_hir::LockField {
                name: "amount".into(),
                ty: pebble_hir::LockType::I64,
                optional: true,
            },
            pebble_hir::LockField {
                name: "score".into(),
                ty: pebble_hir::LockType::F64,
                optional: false,
            },
            pebble_hir::LockField {
                name: "customer_id".into(),
                ty: pebble_hir::LockType::Str,
                optional: false,
            },
        ],
    );
    std::fs::write(tmp.join("orders_t.lock.json"), lock.to_json()).unwrap();

    let src = tmp.join("pipeline.pebble");
    std::fs::write(
        &src,
        format!(
            "Table(\"{}\") as o\n  .filter(o.status == \"paid\")\n  .collect()\n",
            data_path
        ),
    )
    .unwrap();

    let out = tmp.join("build");
    cmd_build(&src, &tmp, &out, None).expect("build");
    let first = cmd_run_native(&out).expect("run 1");
    assert!(first.ok, "首次执行应成功");

    // 篡改数据 → RUN-002（TOCTOU 检测）
    let rows = std::fs::read_to_string(&data).unwrap().replace("c2", "c9");
    std::fs::write(&data, rows).unwrap();
    let second = cmd_run_native(&out).expect("run 2");
    assert!(!second.ok, "数据被篡改后必须失败");
    let receipt: pebble_hir::ExecutionReceipt =
        serde_json::from_str(&std::fs::read_to_string(out.join("receipt.json")).unwrap()).unwrap();
    match receipt.status {
        pebble_hir::ExecutionStatus::Failed { code, message } => {
            assert_eq!(code.as_str(), "RUN-002", "message: {message}");
        }
        pebble_hir::ExecutionStatus::Ok => panic!("TOCTOU 检测失败"),
    }
    // 失败回执仍绑定已审工件
    assert!(cmd_verify(&out.join("manifest.json"), &out.join("receipt.json")).is_ok());
}

#[test]
fn extend_and_join_directly_on_source_run_native() {
    set_repo_cwd();
    let tmp = repo().join("target").join("pebble-it-first-op");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let orders: Vec<Vec<String>> = std::fs::read_to_string(repo().join("tests/data/orders.csv"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .skip(1)
        .map(|l| l.split(',').map(str::to_string).collect())
        .collect();
    assert!(orders.len() >= 2, "测试数据至少两行");
    let mut by_order = orders.clone();
    by_order.sort_by(|a, b| {
        a[0].parse::<i64>()
            .unwrap()
            .cmp(&b[0].parse::<i64>().unwrap())
    });

    fn body(summary: &str) -> Vec<&str> {
        summary.lines().skip(1).collect()
    }
    let expected_summary_lines = format!("{} 行结果：", orders.len());

    // 1. extend 是第一个算子：常量列对每一行都成立
    let extend_src = tmp.join("extend_first.pebble");
    std::fs::write(
        &extend_src,
        "Table(\"tests/data/orders.csv\") as o\n  .extend({ tag = \"x\", one = 1 })\n  .select(order_id, tag, one)\n  .collect()\n",
    )
    .unwrap();
    let out = tmp.join("extend");
    cmd_build(&extend_src, &locks_dir(), &out, None).expect("build");
    let outcome = cmd_run_native(&out).expect("run");
    assert!(
        outcome.ok,
        "extend 首算子必须能执行: {:?}",
        outcome.output_summary
    );
    let summary = outcome.output_summary.expect("collect 输出摘要");
    assert!(summary.starts_with(&expected_summary_lines), "{summary}");
    for line in body(&summary) {
        let parts: Vec<&str> = line.split(',').collect();
        assert_eq!(parts.len(), 3, "{line}");
        assert_eq!(parts[1], "x", "{line}");
        assert_eq!(parts[2], "1", "{line}");
    }
    assert!(cmd_verify(&out.join("manifest.json"), &outcome.receipt_path).is_ok());

    // 2. join 是第一个算子（按 order_id 自连接）
    let join_src = tmp.join("join_first.pebble");
    std::fs::write(
        &join_src,
        "Table(\"tests/data/orders.csv\") as a\n  .join(Table(\"tests/data/orders.csv\") as b, on = a.order_id == b.order_id)\n  .select(a.order_id, b.customer_id)\n  .sort(a.order_id)\n  .collect()\n",
    )
    .unwrap();
    let out = tmp.join("join");
    cmd_build(&join_src, &locks_dir(), &out, None).expect("build");
    let outcome = cmd_run_native(&out).expect("run");
    assert!(
        outcome.ok,
        "join 首算子必须能执行: {:?}",
        outcome.output_summary
    );
    let summary = outcome.output_summary.expect("collect 输出摘要");
    assert!(summary.starts_with(&expected_summary_lines), "{summary}");
    let got = body(&summary);
    for (line, order) in got.iter().zip(by_order.iter()) {
        let expected = format!("{},{}", order[0], order[4]);
        assert_eq!(*line, expected, "自连接后每一行都应来自同一条订单");
    }
    assert_eq!(got.len().min(11), orders.len().min(11), "{summary}");
    assert!(cmd_verify(&out.join("manifest.json"), &outcome.receipt_path).is_ok());
}

/// 顺序语义：连续算子/长流水线在原生后端上仍保持正确（原 DuckDB 融合回归的语义部分）。
#[test]
fn pipeline_order_semantics_native() {
    set_repo_cwd();
    let tmp = repo().join("target").join("pebble-it-order");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let orders: Vec<Vec<String>> = std::fs::read_to_string(repo().join("tests/data/orders.csv"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .skip(1)
        .map(|l| l.split(',').map(str::to_string).collect())
        .collect();

    let run = |name: &str, src: &str| -> Vec<String> {
        let path = tmp.join(format!("{name}.pebble"));
        std::fs::write(&path, src).unwrap();
        let out = tmp.join(name);
        cmd_build(&path, &locks_dir(), &out, None).expect("build");
        let outcome = cmd_run_native(&out).expect("run");
        assert!(outcome.ok, "{name}: {:?}", outcome.output_summary);
        assert!(cmd_verify(&out.join("manifest.json"), &outcome.receipt_path).is_ok());
        outcome
            .output_summary
            .expect("collect 输出摘要")
            .lines()
            .skip(1)
            .map(str::to_string)
            .collect()
    };

    // filter + extend + select + sort
    let got = run(
        "filter_extend",
        "Table(\"tests/data/orders.csv\") as o\n  .filter(o.status == \"paid\")\n  .extend({ doubled = o.amount * 2 })\n  .select(order_id, customer_id, doubled)\n  .sort(customer_id, order_id)\n  .collect()\n",
    );
    let mut expected: Vec<String> = orders
        .iter()
        .filter(|r| r[1] == "paid")
        .map(|r| {
            let doubled = if r[2].is_empty() {
                String::new()
            } else {
                (r[2].parse::<i64>().unwrap() * 2).to_string()
            };
            format!("{},{},{}", r[0], r[4], doubled)
        })
        .collect();
    expected.sort_by(|a, b| {
        let key = |l: &str| -> (String, i64) {
            let p: Vec<&str> = l.split(',').collect();
            (p[1].to_string(), p[0].parse().unwrap())
        };
        key(a).cmp(&key(b))
    });
    assert_eq!(got, expected);

    // filter 紧跟在算出新列的 extend 之后：顺序必须保持
    let got = run(
        "filter_on_new_column",
        "Table(\"tests/data/orders.csv\") as o\n  .extend({ doubled = o.amount * 2 })\n  .filter(doubled > 100)\n  .select(order_id, doubled)\n  .sort(order_id)\n  .collect()\n",
    );
    let expected: Vec<String> = orders
        .iter()
        .filter(|r| !r[2].is_empty() && r[2].parse::<i64>().unwrap() * 2 > 100)
        .map(|r| format!("{},{}", r[0], r[2].parse::<i64>().unwrap() * 2))
        .collect();
    assert_eq!(got, expected);

    // take 之后的 filter：必须先截取再过滤
    let got = run(
        "filter_after_take",
        "Table(\"tests/data/orders.csv\") as o\n  .sort(o.amount desc)\n  .take(3)\n  .filter(o.amount < 10000)\n  .select(order_id)\n  .collect()\n",
    );
    let mut amounts: Vec<i64> = orders
        .iter()
        .filter(|r| !r[2].is_empty())
        .map(|r| r[2].parse().unwrap())
        .collect();
    amounts.sort_unstable_by(|a, b| b.cmp(a));
    let top3: Vec<i64> = amounts.into_iter().take(3).collect();
    let expected: Vec<String> = top3
        .iter()
        .filter(|a| **a < 10000)
        .map(|a| {
            orders
                .iter()
                .find(|r| r[2] == a.to_string())
                .map(|r| r[0].clone())
                .unwrap()
        })
        .collect();
    assert_eq!(expected.len(), 2);
    assert_eq!(got, expected);
}

/// ch22：语义版本绑定——用不同语义版本的二进制执行已审 manifest 必须被拒绝（RUN-005）。
#[test]
fn run_rejects_manifest_from_a_different_semantics_version() {
    set_repo_cwd();
    let out = out_dir("semantics-mismatch");
    cmd_build(&example("00_m0_revenue.pebble"), &locks_dir(), &out, None).expect("build");

    let manifest_path = out.join("manifest.json");
    let text = std::fs::read_to_string(&manifest_path).expect("manifest");
    let mut value: serde_json::Value = serde_json::from_str(&text).expect("解析 manifest");
    value["semantics_version"] = serde_json::Value::String("pebble-semantics-0.1".into());
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let native = cmd_run_native(&out).expect("run 不应 panic");
    assert!(!native.ok, "语义版本不匹配时必须拒绝执行");
    let receipt: pebble_hir::ExecutionReceipt =
        serde_json::from_str(&std::fs::read_to_string(&native.receipt_path).unwrap()).unwrap();
    match receipt.status {
        pebble_hir::ExecutionStatus::Failed { code, message } => {
            assert_eq!(
                code,
                pebble_hir::RunCode::SemanticsMismatch,
                "必须是 RUN-005"
            );
            assert!(
                message.contains("pebble-semantics-0.1"),
                "消息应指出旧版本：{message}"
            );
        }
        other => panic!("应为失败回执，得到 {other:?}"),
    }
    // 失败回执仍绑定 manifest
    assert!(cmd_verify(&out.join("manifest.json"), &native.receipt_path).is_ok());
}
