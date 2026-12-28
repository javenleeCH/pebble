//! ExecutionManifest、ExecutionReceipt 与证据链绑定。
//!
//! 承诺边界（design-decisions §1.2）：
//! - manifest/receipt 证明“本次执行请求与已审工件严格绑定”；
//! - 被审工件是 canonical HIR（artifact_hash 即 hir_hash），各原生后端
//!   （Rust 解释器 / MLIR JIT / LLVM AOT）消费同一份已审 HIR；
//! - 不证明业务结果正确；plan.txt（HIR dump）是同一 HIR 的可读视图，
//!   不是执行正确性证明。

use crate::Hash;
use serde::{Deserialize, Serialize};

/// 执行引擎身份：后端名 + 版本（由实际执行路径写入 receipt）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BackendIdentity {
    pub name: String,
    pub version: String,
}

/// 终端选项快照：进入 manifest，不得在编译/执行后另加未经审批的目标。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalTerminalOptions {
    Write { path: String },
    Collect,
    Print,
}

/// 数据集身份：定位符 + lock 哈希 + （可选）内容哈希。
/// 内容哈希在 build 时对存在的数据文件计算；run 时重算比对以防 TOCTOU。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DatasetIdentity {
    pub identity: String,
    pub lock_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// 数据文件路径（Table locator 或 MemoryTable data_file）；无则不能 run。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_file: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecutionManifest {
    pub manifest_version: u32,
    pub hir_hash: String,
    pub schema_lock_hashes: Vec<String>,
    pub dataset_identities: Vec<DatasetIdentity>,
    pub semantics_version: String,
    pub compiler_version: String,
    /// 被审工件的哈希：canonical HIR 的内容哈希（与 hir_hash 相同）。
    pub artifact_hash: String,
    pub terminal_options: CanonicalTerminalOptions,
    /// ch13（M3 资源配额）：静态成本模型的最坏情况输出行数上界。
    /// None = 有源未声明 max_rows，无法建立预算（此时配额检查无法执行）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_max_output_rows: Option<u64>,
    /// ch13：审批时批准的最坏情况输出行数（`build --quota-rows`）。
    /// None = 本次构建未设配额。它进入 manifest 哈希——**改配额 = 改计划**。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_rows: Option<u64>,
}

impl ExecutionManifest {
    /// v2（2026-12-28）：DuckDB 移除后，被审工件由 SQL 工件变为 canonical HIR。
    pub const MANIFEST_VERSION: u32 = 2;

    /// manifest 的规范字节。
    pub fn canonical_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("manifest 序列化")
    }

    pub fn compute_hash(&self) -> Hash {
        Hash::of_bytes("pebble-execution-manifest-v1", &self.canonical_bytes())
    }
}

/// RUN 诊断码（08-diagnostics §8.3）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunCode {
    /// f64 输入含 NaN/±∞（RUN-001；原 DuckDB 预检使用，DuckDB 移除后不再由 run 产生）
    NonFiniteInput,
    /// 输入 Schema 校验失败（RUN-002）
    SchemaValidation,
    /// 终端 IO / 宿主输出失败 / 工件不一致（RUN-003）
    IoFailure,
    /// 取消 / OOM / 资源耗尽（RUN-004，保留码）
    ResourceExhausted,
    /// 已审 manifest 的语义版本与本二进制不一致（RUN-005，ch22）
    SemanticsMismatch,
}

impl RunCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunCode::NonFiniteInput => "RUN-001",
            RunCode::SchemaValidation => "RUN-002",
            RunCode::IoFailure => "RUN-003",
            RunCode::ResourceExhausted => "RUN-004",
            RunCode::SemanticsMismatch => "RUN-005",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExecutionStatus {
    Ok,
    Failed { code: RunCode, message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub receipt_version: u32,
    pub manifest_hash: String,
    pub submitted_artifact_hash: String,
    /// 实际执行引擎及其版本：native-rust / native-jit / aot。
    pub actual_engine: BackendIdentity,
    pub status: ExecutionStatus,
    /// 终端回显：collect/print 的行数与写出文件；失败时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_summary: Option<String>,
}

impl ExecutionReceipt {
    /// v2（2026-12-28）：移除 DuckDB 预检专用的 input_validation 字段。
    pub const RECEIPT_VERSION: u32 = 2;
}

/// verify：核对“已审 manifest == 本次执行提交的工件”。
/// 返回 Ok(()) 或失败原因列表。
pub fn verify(manifest: &ExecutionManifest, receipt: &ExecutionReceipt) -> Result<(), Vec<String>> {
    // 哈希比较统一去掉可选的 "sha256:" 前缀
    fn norm(s: &str) -> &str {
        s.trim_start_matches("sha256:")
    }
    let mut problems = Vec::new();
    let expected_manifest = manifest.compute_hash().to_string();
    if norm(&receipt.manifest_hash) != expected_manifest {
        problems.push(format!(
            "manifest_hash 不一致：receipt 记录 {}，当前 manifest 计算为 {}",
            receipt.manifest_hash, expected_manifest
        ));
    }
    let expected_artifact = manifest.artifact_hash.trim_start_matches("sha256:");
    if norm(&receipt.submitted_artifact_hash) != expected_artifact {
        problems.push(format!(
            "执行提交的工件哈希 {} 与已审 manifest 的工件哈希 {} 不一致",
            receipt.submitted_artifact_hash, manifest.artifact_hash
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> ExecutionManifest {
        ExecutionManifest {
            manifest_version: ExecutionManifest::MANIFEST_VERSION,
            hir_hash: "sha256:aa".into(),
            schema_lock_hashes: vec!["sha256:bb".into()],
            dataset_identities: vec![DatasetIdentity {
                identity: "table:orders.csv".into(),
                lock_hash: "sha256:bb".into(),
                content_hash: Some("sha256:cc".into()),
                data_file: Some("orders.csv".into()),
            }],
            semantics_version: "pebble-semantics-0.2".into(),
            compiler_version: "pebble 0.2.0".into(),
            artifact_hash: "sha256:aa".into(),
            terminal_options: CanonicalTerminalOptions::Collect,
            estimated_max_output_rows: None,
            quota_rows: None,
        }
    }

    fn sample_receipt(manifest: &ExecutionManifest) -> ExecutionReceipt {
        ExecutionReceipt {
            receipt_version: ExecutionReceipt::RECEIPT_VERSION,
            manifest_hash: manifest.compute_hash().to_string(),
            submitted_artifact_hash: manifest.artifact_hash.clone(),
            actual_engine: BackendIdentity {
                name: "native-rust".into(),
                version: "pebble 0.2.0".into(),
            },
            status: ExecutionStatus::Ok,
            output_summary: None,
        }
    }

    #[test]
    fn verify_binds_receipt_to_manifest() {
        let m = sample_manifest();
        let r = sample_receipt(&m);
        assert!(verify(&m, &r).is_ok());

        // 篡改 manifest → manifest_hash 不再匹配
        let mut tampered_manifest = m.clone();
        tampered_manifest.hir_hash = "sha256:evil".into();
        assert!(verify(&tampered_manifest, &r).is_err());

        // 篡改工件哈希 → verify 失败
        let mut bad = r.clone();
        bad.submitted_artifact_hash = "sha256:tampered".into();
        assert!(verify(&m, &bad).is_err());
    }

    #[test]
    fn receipt_binds_to_one_manifest_only() {
        let m = sample_manifest();
        let mut r = sample_receipt(&m);
        let mut other = m.clone();
        other.quota_rows = Some(10);
        r.manifest_hash = other.compute_hash().to_string();
        assert!(verify(&m, &r).is_err());
    }

    #[test]
    fn artifact_hash_equals_canonical_hir_hash() {
        let m = sample_manifest();
        assert_eq!(m.artifact_hash, m.hir_hash);
    }
}
