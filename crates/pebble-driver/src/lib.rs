//! pebble-driver：build / run / verify / lock 四幕证据链编排。
//!
//! build：源码 → canonical HIR + hash → DuckDB SQL 工件 → manifest（含静态预算与配额）。
//! run：TOCTOU 数据哈希核对 → RUN-001 f64 预检 → 提交工件 → ExecutionReceipt
//!      （ch13 起：超时杀引擎、OOM 归类 RUN-004）。
//! verify：核对「已审 manifest == 本次执行提交的工件」。
//! lock：生成 Schema lock（schema-as-code，含 max_rows 行数上界承诺）。

pub mod budget;

use pebble_hir::{
    BackendArtifact, BackendIdentity, CanonicalConfig, CanonicalTerminalOptions, DatasetIdentity,
    ExecutionManifest, ExecutionReceipt, ExecutionStatus, Hash, InputValidation, LockField,
    LockSource, LockType, RunCode, SchemaLock,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const COMPILER_VERSION: &str = concat!("pebble ", env!("CARGO_PKG_VERSION"));

/// 内部错误（panic 被兜住）的退出码。
///
/// 已有契约：0 成功 / 1 环境 / 2 编译诊断 / 3 执行失败 / 4 验证失败。
/// 70（sysexits 的 EX_SOFTWARE）留给「编译器自己的 bug」——用户看到这一条就该报 issue，
/// 而不是去改自己的流水线。
pub const EXIT_INTERNAL_ERROR: i32 = 70;

/// 安装单行 panic hook：用户不需要 backtrace，需要一句「这是编译器的问题」。
///
/// 默认 hook 会把 panic 位置、调用栈（若设置了 `RUST_BACKTRACE`）、线程名一起打到 stderr，
/// 与「单行 `[pebble]` 消息」的契约相冲突；这里换成一行，再由 [`guard_internal`] 定退出码。
pub fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            eprintln!("[pebble] 内部错误: {}", panic_line(info));
        }));
    });
}

/// 把一次 panic 渲染成一行：消息 + 位置，换行折成空格（保持「单行」）。
fn panic_line(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "未知 panic".to_string());
    let message = message.replace(['\n', '\r'], " ");
    match info.location() {
        Some(loc) => format!(
            "{message}（{}:{}，这是编译器缺陷，请附源码与命令反馈）",
            loc.file(),
            loc.line()
        ),
        None => format!("{message}（这是编译器缺陷，请附源码与命令反馈）"),
    }
}

/// 兜住内部 panic：正常返回 `f` 的退出码，panic 时返回 [`EXIT_INTERNAL_ERROR`]。
///
/// 与 [`install_panic_hook`] 配套：hook 负责说一句人话，这里负责不让进程以 101 退出。
pub fn guard_internal<F: FnOnce() -> i32>(f: F) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(EXIT_INTERNAL_ERROR)
}

/// 原子落盘：先写同目录的临时文件，再 rename 覆盖目标。
///
/// 直接 `fs::write` 在 Ctrl-C、CI 超时、断电时会留下半截工件。半截的 `manifest.json`
/// 比没有更糟——它看起来像一个能读的文件，下游会把「读到一半」当成「内容就是这样」。
/// 同目录是必须的：跨卷 rename 不是原子的。
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "artifact".to_string());
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub struct BuildSummary {
    pub out_dir: PathBuf,
    pub hir_hash: String,
    pub artifact_hash: String,
    pub manifest_hash: String,
}

// expect_err / assert_eq 需要 Debug；手写避免逐字段 derive 的噪音
impl std::fmt::Debug for BuildSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildSummary")
            .field("out_dir", &self.out_dir.display().to_string())
            .field("hir_hash", &self.hir_hash)
            .field("artifact_hash", &self.artifact_hash)
            .field("manifest_hash", &self.manifest_hash)
            .finish()
    }
}

/// 编译/构建失败。
///
/// - `report`：应当原样写到 stderr 的全部文本（编译诊断的渲染，或 `[pebble]` 开头的环境消息）；
/// - `code`：进程退出码。1 = 环境问题（文件、lock、IO），2 = 编译期诊断。
///
/// 库函数不直接打印，而是把报告作为**数据**返回：这样「用户到底看到了什么」才能被测试断言。
#[derive(Debug)]
pub struct CompileFailure {
    pub code: u16,
    pub report: String,
}

impl CompileFailure {
    /// 环境问题（读取失败、lock 目录缺失……）：单行 `[pebble] …` 消息。
    fn env(code: u16, message: impl std::fmt::Display) -> Self {
        CompileFailure {
            code,
            report: fail_msg(&message.to_string()),
        }
    }

    /// 编译期诊断：渲染**全部**诊断（按源码位置排序，末尾附汇总行）。
    fn diagnostics(source: &str, filename: &str, diags: &pebble_diagnostic::DiagBag) -> Self {
        CompileFailure {
            code: 2,
            report: pebble_diagnostic::render_all(source, filename, diags),
        }
    }
}

fn fail_msg(msg: &str) -> String {
    format!("[pebble] {}", msg)
}

/// ch13：配额要求静态预算，但有源缺 max_rows → 拒绝并指出缺承诺的源。
fn budget_unavailable_diag(
    program: &pebble_parser::Program,
    catalog: &pebble_semantics::Catalog,
    hir: &pebble_hir::Hir,
) -> pebble_diagnostic::DiagBag {
    let mut diags = pebble_diagnostic::DiagBag::new();
    for node in &hir.nodes {
        if let pebble_hir::HirNode::Source { kind, base, .. } = node {
            let identity = match kind {
                pebble_hir::SourceKind::Table { locator, .. } => format!("table:{}", locator),
                pebble_hir::SourceKind::MemoryTable { name, .. } => format!("memory:{}", name),
            };
            let missing = catalog
                .get(&identity)
                .map(|l| l.max_rows.is_none())
                .unwrap_or(true);
            if missing {
                diags.error(
                    pebble_diagnostic::Code::SemBudgetExceeded,
                    format!(
                        "配额检查需要全部源声明行数上界：`{}` 的 lock 缺 max_rows",
                        identity
                    ),
                    base.span,
                );
                return diags;
            }
        }
    }
    diags.error(
        pebble_diagnostic::Code::SemBudgetExceeded,
        "无法建立静态预算",
        program.pipeline.span,
    );
    diags
}

/// `pebble build <file> --locks <dir> [--out <dir>] [--pin-duckdb <ver>] [--quota-rows N]`
///
/// ch13（M3）：`--quota-rows` 触发静态预算检查——最坏情况输出超过配额即拒绝构建
/// （SEM-018，诊断指向肇事算子）；预算与配额都写入 manifest，成为被审内容。
pub fn cmd_build(
    src: &Path,
    locks_dir: &Path,
    out_dir: &Path,
    pin_duckdb: Option<String>,
    quota_rows: Option<u64>,
) -> Result<BuildSummary, CompileFailure> {
    let source = match std::fs::read_to_string(src) {
        Ok(s) => s,
        Err(e) => return Err(CompileFailure::env(1, format!("读取源文件失败: {}", e))),
    };
    let filename = src
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("pipeline.pebble")
        .to_string();

    // 1. parse。Err(部分 AST) 表示解析阶段发生过恢复：
    //    带伤的树不进入语义层（08-diagnostics §8.6 第 4 条），诊断已经全部收集完毕。
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = match pebble_parser::parse(&source, &mut diags) {
        Ok(p) => p,
        Err(_partial) => return Err(CompileFailure::diagnostics(&source, &filename, &diags)),
    };

    // 2. catalog
    let catalog = match pebble_semantics::Catalog::load_dir(locks_dir) {
        Ok(c) => c,
        Err(e) => return Err(CompileFailure::env(1, e)),
    };

    // 3. semantics → HIR。任一 Error 存在时不产出 HIR，更不会走到下面的 codegen。
    let hir = match pebble_semantics::compile(&program, &catalog, &mut diags) {
        Some(h) => h,
        None => return Err(CompileFailure::diagnostics(&source, &filename, &diags)),
    };
    let hir_hash = pebble_semantics::hir_hash(&hir);

    // 3.5 ch13 静态预算：从 lock 的 max_rows 承诺推导最坏情况输出行数。
    //     有配额但预算不可用（源缺 max_rows）→ 同样拒绝：宁可不放行，不静默降级。
    let max_rows_of = |kind: &pebble_hir::SourceKind| -> Option<u64> {
        let identity = match kind {
            pebble_hir::SourceKind::Table { locator, .. } => format!("table:{}", locator),
            pebble_hir::SourceKind::MemoryTable { name, .. } => format!("memory:{}", name),
        };
        catalog.get(&identity).and_then(|l| l.max_rows)
    };
    let budget = budget::estimate(&hir, &max_rows_of, quota_rows);
    let estimated = budget.bound.map(|b| b.min(u64::MAX as u128) as u64);
    if quota_rows.is_some() {
        match budget.bound {
            None => {
                return Err(CompileFailure::diagnostics(
                    &source,
                    &filename,
                    &budget_unavailable_diag(&program, &catalog, &hir),
                ));
            }
            Some(b) if b > quota_rows.unwrap_or(0) as u128 => {
                let mut diags2 = pebble_diagnostic::DiagBag::new();
                let span = budget
                    .culprit
                    .unwrap_or_else(|| program.pipeline.source.span());
                diags2.error(
                    pebble_diagnostic::Code::SemBudgetExceeded,
                    format!(
                        "静态预算超限：最坏情况输出约 {} 行 > 配额 {} 行",
                        b.min(9_999_999_999_999_999),
                        quota_rows.unwrap_or(0)
                    ),
                    span,
                );
                return Err(CompileFailure::diagnostics(&source, &filename, &diags2));
            }
            _ => {}
        }
    }

    // 4. codegen
    let lock_of = |kind: &pebble_hir::SourceKind| -> Option<SchemaLock> {
        let identity = match kind {
            pebble_hir::SourceKind::Table { locator, .. } => format!("table:{}", locator),
            pebble_hir::SourceKind::MemoryTable { name, .. } => format!("memory:{}", name),
        };
        catalog.get(&identity).cloned()
    };
    let artifact = match pebble_duckdb::compile_sql(&hir, &lock_of, 512) {
        Ok(a) => a,
        Err(e) => {
            return Err(CompileFailure::env(
                1,
                format!("DuckDB codegen 失败: {}", e),
            ));
        }
    };
    let artifact_hash = artifact.artifact_hash();

    // 5. dataset 身份 + 内容哈希（TOCTOU 证据）
    let mut schema_lock_hashes = Vec::new();
    let mut dataset_identities = Vec::new();
    for node in &hir.nodes {
        if let pebble_hir::HirNode::Source { kind, .. } = node {
            let (identity, data_file) = match kind {
                pebble_hir::SourceKind::Table { locator, .. } => {
                    (format!("table:{}", locator), Some(locator.clone()))
                }
                pebble_hir::SourceKind::MemoryTable { name, .. } => {
                    let df = lock_of(kind).and_then(|l| match &l.source {
                        LockSource::MemoryTable { data_file, .. } => data_file.clone(),
                        _ => None,
                    });
                    (format!("memory:{}", name), df)
                }
            };
            let lock = lock_of(kind).expect("语义层已校验 lock 存在");
            schema_lock_hashes.push(format!("sha256:{}", lock.validate().expect("已校验")));
            let content_hash = data_file
                .as_ref()
                .filter(|f| Path::new(f).exists())
                .map(|f| hash_file(Path::new(f)));
            dataset_identities.push(DatasetIdentity {
                identity,
                lock_hash: format!("sha256:{}", lock.validate().expect("已校验")),
                content_hash,
                data_file,
            });
        }
    }

    // 6. RUN-001 预检查询（build 时生成，run 时执行）
    let validations = pebble_duckdb::f64_validation_queries(&hir, &lock_of)
        .map_err(|e| CompileFailure::env(1, e))?
        .into_iter()
        .map(|(subject, sql)| serde_json::json!({"subject": subject, "sql": sql}))
        .collect::<Vec<_>>();

    // 7. manifest
    let terminal_options = match &hir.nodes[hir.root as usize] {
        pebble_hir::HirNode::Terminal { kind, .. } => match kind {
            pebble_hir::TerminalKind::Write { path } => {
                CanonicalTerminalOptions::Write { path: path.clone() }
            }
            pebble_hir::TerminalKind::Collect => CanonicalTerminalOptions::Collect,
            pebble_hir::TerminalKind::Print => CanonicalTerminalOptions::Print,
        },
        _ => unreachable!("root 是终端"),
    };
    let manifest = ExecutionManifest {
        manifest_version: ExecutionManifest::MANIFEST_VERSION,
        hir_hash: format!("sha256:{}", hir_hash),
        schema_lock_hashes,
        dataset_identities,
        semantics_version: hir.semantics_version.clone(),
        compiler_version: COMPILER_VERSION.to_string(),
        backend: artifact.backend_identity(),
        artifact_hash: format!("sha256:{}", artifact_hash),
        engine_config: CanonicalConfig {
            threads: 1,
            memory_limit_mb: 512,
        },
        terminal_options,
        engine_version_requirement: pin_duckdb.unwrap_or_default(),
        // M2（ch12）：build 只产未签名 manifest；签名是审批者的事（pebble sign）
        signature: String::new(),
        // ch13（M3）：预算与配额进入 manifest——审批者在签名前就能看到最坏情况
        estimated_max_output_rows: estimated,
        quota_rows,
    };
    let manifest_hash = manifest.compute_hash();

    // 8. 写出工件（M0/M1 只有 DuckDB SQL；NativeMlir 是 ch14 占位，尚不能执行）
    let canonical_sql = match &artifact {
        BackendArtifact::DuckDbSql { canonical_sql } => canonical_sql.clone(),
        BackendArtifact::NativeMlir { .. } => {
            return Err(CompileFailure::env(
                1,
                "M4 原生后端尚不能执行（ch14 初探产物）",
            ));
        }
    };
    std::fs::create_dir_all(out_dir)
        .map_err(|e| CompileFailure::env(1, format!("创建输出目录失败: {}", e)))?;
    let write = |name: &str, bytes: &[u8], note: &str| {
        write_atomic(&out_dir.join(name), bytes)
            .map_err(|e| CompileFailure::env(1, format!("写出 {} 失败: {}", note, e)))
    };
    write(
        "canonical.hir",
        &pebble_semantics::canonical_bytes(&hir),
        "canonical HIR",
    )?;
    write("plan.sql", canonical_sql.as_bytes(), "canonical SQL")?;
    write(
        "manifest.json",
        serde_json::to_vec_pretty(&manifest).unwrap().as_slice(),
        "manifest",
    )?;
    write(
        "validations.json",
        serde_json::to_vec_pretty(&validations).unwrap().as_slice(),
        "validations",
    )?;
    write("plan.txt", hir.dump().as_bytes(), "HIR dump")?;
    write(
        "plan.algebra.tex",
        pebble_latex::latex_document(&hir).as_bytes(),
        "algebra view",
    )?;

    Ok(BuildSummary {
        out_dir: out_dir.to_path_buf(),
        hir_hash: format!("sha256:{}", hir_hash),
        artifact_hash: format!("sha256:{}", artifact_hash),
        manifest_hash: format!("sha256:{}", manifest_hash),
    })
}

fn hash_file(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut h = Sha256::new();
            h.update(&bytes);
            format!("sha256:{}", Hash(h.finalize().into()))
        }
        Err(_) => "sha256:unavailable".to_string(),
    }
}

// ---------- run ----------

pub struct RunOutcome {
    pub receipt_path: PathBuf,
    pub ok: bool,
    pub output_summary: Option<String>,
}

// ---------- native run（ch16） ----------

/// `pebble run <build_dir> --backend native`
///
/// ch16（M4）：用 Rust 解释器执行 PhysicalPlan（ch15 的求值器/执行器）。
/// 不经过 DuckDB——canonical.hir → 反序列化 → PhysicalPlan → 逐行执行。
///
/// 与 DuckDB 路径的差异：
/// - 输入工件是 canonical.hir（HIR 哈希），不是 plan.sql（SQL 工件哈希）
/// - 执行者是 Rust 解释器（无外部引擎），engine version = 编译器自身版本
/// - TOCTOU 数据哈希核对照做（防数据被换）
pub fn cmd_run_native(build_dir: &Path) -> Result<RunOutcome, String> {
    run_native_impl(build_dir, false)
}

/// ch19：MLIR JIT 后端——谓词等真计算编译成机器码（`--features mlir-jit` 构建）。
/// 非 feature 构建给出明确错误（不静默降级到解释器——诚实拒绝）。
pub fn cmd_run_native_jit(build_dir: &Path) -> Result<RunOutcome, String> {
    run_native_impl(build_dir, true)
}

fn run_native_impl(build_dir: &Path, jit: bool) -> Result<RunOutcome, String> {
    let manifest: ExecutionManifest = load_json(&build_dir.join("manifest.json"))?;
    let manifest_hash = format!("sha256:{}", manifest.compute_hash());

    if manifest.signature.is_empty() {
        println!(
            "[警告] manifest 未签名：证据链只有一致性，没有真实性（先 `pebble sign` 再 run 可消除）"
        );
    }

    // ch22：语义版本绑定——旧 manifest 按旧语义审批，新二进制按新语义执行
    // 会让「审批即承诺」失效（例：lower/upper 的映射定义变了）。宁可拒绝。
    if let Some(outcome) = reject_semantics_mismatch(build_dir, &manifest, &manifest_hash) {
        return Ok(outcome);
    }

    // 1. 读取 canonical.hir（native 路径的输入工件）
    let hir_bytes = std::fs::read(build_dir.join("canonical.hir"))
        .map_err(|e| format!("读取 canonical.hir 失败: {}", e))?;

    // 2. 反序列化 → HIR
    let hir = pebble_hir::canonical::canonical_hir(&hir_bytes)
        .map_err(|e| format!("canonical.hir 解析失败: {}", e))?;

    // 3. HIR 哈希核对（与 manifest.hir_hash 一致）
    let hir_hash = format!("sha256:{}", pebble_semantics::hir_hash(&hir));
    if hir_hash != manifest.hir_hash {
        let receipt = failed_receipt(
            &manifest,
            &manifest_hash,
            &hir_hash,
            RunCode::IoFailure,
            "canonical.hir 哈希与 manifest.hir_hash 不一致（工件被篡改或损坏）",
        );
        return write_receipt(build_dir, receipt, false, None);
    }

    // 4. TOCTOU 数据哈希核对（与 DuckDB 路径相同）
    for ds in &manifest.dataset_identities {
        if let (Some(_expected), Some(file)) = (&ds.content_hash, &ds.data_file) {
            let current = hash_file(Path::new(file));
            if current != *ds.content_hash.as_ref().unwrap() {
                let receipt = failed_receipt(
                    &manifest,
                    &manifest_hash,
                    &hir_hash,
                    RunCode::SchemaValidation,
                    &format!("数据文件 {} TOCTOU 不一致", file),
                );
                return write_receipt(build_dir, receipt, false, None);
            }
        } else if ds.data_file.is_none() {
            let receipt = failed_receipt(
                &manifest,
                &manifest_hash,
                &hir_hash,
                RunCode::IoFailure,
                &format!("数据集 {} 无数据定位", ds.identity),
            );
            return write_receipt(build_dir, receipt, false, None);
        } else {
            let receipt = failed_receipt(
                &manifest,
                &manifest_hash,
                &hir_hash,
                RunCode::SchemaValidation,
                "数据文件在 build 时不存在，无法建立内容快照",
            );
            return write_receipt(build_dir, receipt, false, None);
        }
    }

    // 5. 读取**全部**数据源（ch20：join 流水线有多个源；键 = Scan locator）
    //    identity 形如 `table:{locator}` / `memory:{name}`——Scan 的 locator 正是
    //    去掉前缀后的那段（见 pebble-hir/src/physical.rs 的 Source → Scan 映射）。
    let mut sources: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for ds in &manifest.dataset_identities {
        let file = ds
            .data_file
            .as_ref()
            .ok_or_else(|| format!("数据集 {} 无数据定位", ds.identity))?;
        let key = ds
            .identity
            .strip_prefix("table:")
            .or_else(|| ds.identity.strip_prefix("memory:"))
            .unwrap_or(&ds.identity)
            .to_string();
        let text = std::fs::read_to_string(file)
            .map_err(|e| format!("读取数据文件 {} 失败: {}", file, e))?;
        sources.insert(key, text);
    }

    // 6. HIR → PhysicalPlan → 执行（引擎按 jit 分派；差分保证两者结果一致）
    let plan = pebble_hir::lower_to_physical(&hir);
    let result = if jit {
        #[cfg(feature = "mlir-jit")]
        let r = {
            // ch27：行级链（filter/extend/select）优先走**批函数**——
            // 行循环在机器码里（scf.for），宿主只做 CSV 解码与缓冲区分配。
            // ch28：聚合链（filter → HashAggregate）走**聚合批函数**——
            // 开放寻址探测与累加也在机器码里。
            // 形状不匹配（字符串列、链后还有屏障算子）时回退行式。
            match pebble_mlir::try_execute_agg(&plan, &sources) {
                Some(agg_result) => agg_result,
                None => match pebble_mlir::try_execute_batch(&plan, &sources) {
                    Some(batch_result) => batch_result,
                    None => pebble_mlir::execute_plan_jit_sources(&plan, &sources),
                },
            }
        };
        #[cfg(not(feature = "mlir-jit"))]
        let r: Result<pebble_mlir::NativeResult, String> =
            Err("此 pebble 二进制未启用 mlir-jit feature——重新构建：\
             cargo build -p pebble-driver --features mlir-jit（需 MLIR C 库）"
                .into());
        r
    } else {
        pebble_mlir::execute_plan_sources(&plan, &sources)
    };

    // 7. 生成 receipt 与输出
    // 7. 输出：write 终端真落盘（ch24），collect/print 走摘要
    let (status, output_summary) = match result {
        Ok(native) => {
            match &manifest.terminal_options {
                CanonicalTerminalOptions::Write { path } => {
                    // 受控终端效应：计算核心不落盘，宿主层负责写文件。
                    // 渲染与 DuckDB `COPY TO (HEADER, DELIMITER ',')` 逐字节一致
                    // （pebble_runtime::csv_out），原子写避免半截输出。
                    let csv = pebble_runtime::render_csv_duckdb(&native);
                    match write_atomic(Path::new(path), csv.as_bytes()) {
                        Ok(()) => (
                            ExecutionStatus::Ok,
                            Some(format!(
                                "write → {}（已写出，{} 行）",
                                path,
                                native.rows.len()
                            )),
                        ),
                        Err(e) => (
                            ExecutionStatus::Failed {
                                code: RunCode::IoFailure,
                                message: format!("写出 {} 失败: {}", path, e),
                            },
                            None,
                        ),
                    }
                }
                CanonicalTerminalOptions::Print => {
                    // ch29：print 是受控终端效应——真落 stdout（CSV 文本，含表头），
                    // 与 write 同一套渲染规则。摘要同时保留（回执里要有证据）。
                    let csv = pebble_runtime::render_csv_duckdb(&native);
                    print!("{csv}");
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    (
                        ExecutionStatus::Ok,
                        Some(format!("print → stdout（{} 行）", native.rows.len())),
                    )
                }
                _ => {
                    // 渲染输出（与 DuckDB 路径类似：行数 + 前几行）。
                    // ch25：行渲染走 CSV 规则——DuckDB 路径的摘要来自 `duckdb -csv`
                    // 的 stdout（带引号转义：`"has,comma"`、`""`），native 此前用
                    // render_value 裸拼，两端摘要对不上复杂值。null 渲染成裸空、
                    // 空串渲染成 `""`（与 write 落盘同一套规则）。
                    let lines: Vec<String> = native
                        .rows
                        .iter()
                        .map(|row| pebble_runtime::csv_out::render_row_duckdb(row, &native.columns))
                        .collect();
                    let body = lines
                        .iter()
                        .take(11)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    let summary = if lines.len() > 11 {
                        format!("{} 行结果（前 11 行）：\n{}", lines.len(), body)
                    } else {
                        format!("{} 行结果：\n{}", lines.len(), body)
                    };
                    (ExecutionStatus::Ok, Some(summary))
                }
            }
        }
        Err(e) => (
            ExecutionStatus::Failed {
                code: RunCode::IoFailure,
                message: e,
            },
            None,
        ),
    };

    let receipt = ExecutionReceipt {
        receipt_version: ExecutionReceipt::RECEIPT_VERSION,
        manifest_hash: manifest_hash.clone(),
        // native 路径的输入工件是 canonical HIR，不是 SQL
        submitted_artifact_hash: hir_hash,
        actual_engine: BackendIdentity {
            name: if jit {
                "native-jit".into()
            } else {
                "native-rust".into()
            },
            version: COMPILER_VERSION.to_string(),
        },
        input_validation: Vec::new(),
        status: status.clone(),
        output_summary: output_summary.clone(),
    };
    let ok = matches!(status, ExecutionStatus::Ok);
    write_receipt(build_dir, receipt, ok, output_summary)
}

/// `pebble run <build_dir> [--duckdb <path>] [--timeout-secs N]`
///
/// ch13（M3）：timeout_secs 到期即终止引擎进程 → RUN-004（宁可取消，不可失控）。
/// OOM（DuckDB 触发 memory_limit）同样归类 RUN-004。
pub fn cmd_run(
    build_dir: &Path,
    duckdb: Option<&Path>,
    timeout_secs: Option<u64>,
) -> Result<RunOutcome, String> {
    let manifest: ExecutionManifest = load_json(&build_dir.join("manifest.json"))?;
    // M2：未签名 manifest 照常执行（一致性证据链完整），但显式降级声明
    if manifest.signature.is_empty() {
        println!(
            "[警告] manifest 未签名：证据链只有一致性，没有真实性（先 `pebble sign` 再 run 可消除）"
        );
    }
    let plan_sql = std::fs::read_to_string(build_dir.join("plan.sql"))
        .map_err(|e| format!("读取 plan.sql 失败: {}", e))?;
    let validations: Vec<serde_json::Value> = load_json(&build_dir.join("validations.json"))?;

    let manifest_hash = format!("sha256:{}", manifest.compute_hash());

    // ch22：语义版本绑定（同 native 路径）——拒绝用不同语义的二进制执行已审 manifest
    if let Some(outcome) = reject_semantics_mismatch(build_dir, &manifest, &manifest_hash) {
        return Ok(outcome);
    }

    let artifact = BackendArtifact::DuckDbSql {
        canonical_sql: plan_sql.clone(),
    };

    // 1. 工件完整性：plan.sql 的哈希必须等于已审 manifest 的工件哈希
    let actual_artifact_hash = format!("sha256:{}", artifact.artifact_hash());
    if actual_artifact_hash != manifest.artifact_hash {
        let receipt = failed_receipt(
            &manifest,
            &manifest_hash,
            &actual_artifact_hash,
            RunCode::IoFailure,
            "plan.sql 与 manifest 工件哈希不一致（工件被篡改或损坏）",
        );
        return write_receipt(build_dir, receipt, false, None);
    }

    // 2. TOCTOU：数据内容哈希核对（RUN-002）
    for ds in &manifest.dataset_identities {
        if let (Some(_expected), Some(file)) = (&ds.content_hash, &ds.data_file) {
            let current = hash_file(Path::new(file));
            if current != *ds.content_hash.as_ref().unwrap() {
                let receipt = failed_receipt(
                    &manifest,
                    &manifest_hash,
                    &actual_artifact_hash,
                    RunCode::SchemaValidation,
                    &format!(
                        "数据文件 {} 内容与 build 时快照不一致（TOCTOU）：build={} run={}",
                        file,
                        ds.content_hash.as_ref().unwrap(),
                        current
                    ),
                );
                return write_receipt(build_dir, receipt, false, None);
            }
        } else if ds.data_file.is_none() {
            let receipt = failed_receipt(
                &manifest,
                &manifest_hash,
                &actual_artifact_hash,
                RunCode::IoFailure,
                &format!(
                    "数据集 {} 无 CLI 数据定位（宿主注册内存表），无法在 CLI 执行",
                    ds.identity
                ),
            );
            return write_receipt(build_dir, receipt, false, None);
        } else {
            // build 时数据文件不存在 → 无法做内容核对，直接失败（RUN-002）
            let receipt = failed_receipt(
                &manifest,
                &manifest_hash,
                &actual_artifact_hash,
                RunCode::SchemaValidation,
                &format!(
                    "数据文件 {} 在 build 时不存在，无法建立内容快照（SCH-005/RUN-002）",
                    ds.data_file.clone().unwrap_or_default()
                ),
            );
            return write_receipt(build_dir, receipt, false, None);
        }
    }

    // 3. 定位 DuckDB CLI
    let duckdb_path = match resolve_duckdb(duckdb) {
        Some(p) => p,
        None => {
            let receipt = failed_receipt(
                &manifest,
                &manifest_hash,
                &actual_artifact_hash,
                RunCode::IoFailure,
                "找不到 duckdb CLI（--duckdb 指定路径，或安装到 PATH / tools/duckdb.exe）",
            );
            return write_receipt(build_dir, receipt, false, None);
        }
    };

    // 4. 引擎版本
    let engine_version = run_duckdb_capture(&duckdb_path, "SELECT version;")
        .map(|s| s.trim().trim_matches('"').to_string())
        .unwrap_or_default();

    // 5. RUN-001 f64 预检（表达式求值前）
    let mut input_validation = Vec::new();
    let mut validation_failed = false;
    if !validations.is_empty() {
        let mut script = String::from("SET threads TO 1;\n");
        for v in &validations {
            let subject = v["subject"].as_str().unwrap_or("?");
            let sql = v["sql"].as_str().unwrap_or("SELECT 0");
            script.push_str(&format!(
                "SELECT '{}' AS subject, * FROM ({}) AS v;\n",
                subject.replace('\'', "''"),
                sql
            ));
        }
        let out = run_duckdb_capture(&duckdb_path, &script).unwrap_or_default();
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            let mut parts = line.split(',');
            let subject = parts.next().unwrap_or("?").to_string();
            let result = parts.next().unwrap_or("").to_string();
            let ok = result.contains("ok");
            if !ok {
                validation_failed = true;
            }
            input_validation.push(InputValidation {
                subject,
                ok,
                detail: result,
            });
        }
    }
    if validation_failed {
        let receipt = failed_receipt(
            &manifest,
            &manifest_hash,
            &actual_artifact_hash,
            RunCode::NonFiniteInput,
            "f64 输入含 NaN 或 ±∞，违反 MVP 有限值输入约束（RUN-001）",
        );
        // 保留已完成的 input_validation
        let mut r = receipt;
        r.input_validation = input_validation;
        return write_receipt(build_dir, r, false, None);
    }

    // 6. 提交工件执行（ch13：超时 → RUN-004；OOM → RUN-004）
    let timeout = timeout_secs.map(std::time::Duration::from_secs);
    let (status, output) = match run_duckdb_capture_status(&duckdb_path, &plan_sql, timeout) {
        RunResult::Ok(stdout) => (ExecutionStatus::Ok, Some(stdout)),
        RunResult::TimedOut => (
            ExecutionStatus::Failed {
                code: RunCode::ResourceExhausted,
                message: format!(
                    "执行超时（{} 秒），引擎进程已被终止——宁可取消，不可失控",
                    timeout_secs.unwrap_or(0)
                ),
            },
            None,
        ),
        RunResult::Err(stderr) => {
            let code = classify_engine_failure(&stderr);
            (
                ExecutionStatus::Failed {
                    code,
                    message: stderr,
                },
                None,
            )
        }
    };

    // 7. 输出摘要
    let output_summary = match (&status, &manifest.terminal_options) {
        (ExecutionStatus::Ok, CanonicalTerminalOptions::Write { path }) => {
            let written = Path::new(path).exists();
            Some(format!(
                "write → {} {}",
                path,
                if written {
                    "(已写出)"
                } else {
                    "(未发现输出文件！)"
                }
            ))
        }
        (ExecutionStatus::Ok, _) => output.as_ref().map(|csv| {
            let lines: Vec<&str> = csv.lines().filter(|l| !l.trim().is_empty()).collect();
            let body = lines
                .iter()
                .take(11)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            if lines.len() > 11 {
                format!("{} 行结果（前 11 行）：\n{}", lines.len(), body)
            } else {
                format!("{} 行结果：\n{}", lines.len(), body)
            }
        }),
        _ => None,
    };

    let receipt = ExecutionReceipt {
        receipt_version: ExecutionReceipt::RECEIPT_VERSION,
        manifest_hash: manifest_hash.clone(),
        submitted_artifact_hash: actual_artifact_hash,
        actual_engine: BackendIdentity {
            name: "duckdb".into(),
            version: engine_version,
        },
        input_validation,
        status: status.clone(),
        output_summary: output_summary.clone(),
    };
    let ok = matches!(status, ExecutionStatus::Ok);
    write_receipt(build_dir, receipt, ok, output_summary)
}

enum RunResult {
    Ok(String),
    Err(String),
    /// ch13：超时被杀。与 Err 分开——receipt 归类 RUN-004 而非 RUN-003。
    TimedOut,
}

fn run_duckdb_capture(duckdb: &Path, script: &str) -> Option<String> {
    match run_duckdb_capture_status(duckdb, script, None) {
        RunResult::Ok(s) => Some(s),
        _ => None,
    }
}

/// ch13：引擎失败归类。DuckDB 触发 memory_limit 的报错含 "Out of Memory"/
/// "memory limit"，归 RUN-004（资源）；其余（语法外的引擎错误、文件问题）归 RUN-003。
/// 公开导出供集成测试直接断言分类规则。
pub fn classify_engine_failure(stderr: &str) -> RunCode {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("out of memory") || lower.contains("memory limit") || lower.contains("oom") {
        RunCode::ResourceExhausted
    } else {
        RunCode::IoFailure
    }
}

fn run_duckdb_capture_status(
    duckdb: &Path,
    script: &str,
    timeout: Option<std::time::Duration>,
) -> RunResult {
    use std::io::Write as _;
    let mut child = match Command::new(duckdb)
        .arg("-batch")
        .arg("-csv")
        .arg("-noheader")
        // null → 裸空：CLI 的 csv 模式默认打 `NULL` 字面量，而 CSV 约定
        // （ch24，与 COPY TO 逐字节对拍定下）是裸空、空串 `""`。native/aot/
        // write 三条路径都按约定渲染——duckdb 路径曾是唯一的异类（2026-12-18
        // 全量 AOT 巡检抓到，此前测试数据无 null 一直没暴露）。flag 只改
        // 输出渲染，不碰提交的 SQL 脚本（回执哈希不受影响）。
        .arg("-nullvalue")
        .arg("")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return RunResult::Err(format!("启动 duckdb 失败: {}", e)),
    };
    // 写完脚本立即关闭 stdin：EOF 是「脚本完了」的信号；一直握着它引擎会等输入
    {
        let Some(mut stdin) = child.stdin.take() else {
            return RunResult::Err("duckdb stdin 不可用".into());
        };
        if stdin.write_all(script.as_bytes()).is_err() {
            return RunResult::Err("写入 duckdb stdin 失败".into());
        }
    }
    // ch13：带超时的等待。std 没有带超时的 wait——轮询 try_wait，
    // 到期 kill：宁可取消，不可失控（超时杀掉的进程没有有意义的 stdout/stderr）。
    let deadline = timeout.map(|t| std::time::Instant::now() + t);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                    let _ = child.kill();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return RunResult::Err(format!("等待 duckdb 失败: {}", e)),
        }
    };
    let Some(status) = status else {
        return RunResult::TimedOut;
    };
    // 进程已退出：排空管道再取状态（先 stdout 后 stderr，避免反序竞态丢字节）
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        use std::io::Read as _;
        let _ = pipe.read_to_end(&mut stdout);
    }
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read as _;
        let _ = pipe.read_to_end(&mut stderr);
    }
    if status.success() {
        RunResult::Ok(String::from_utf8_lossy(&stdout).to_string())
    } else {
        let err_text = String::from_utf8_lossy(&stderr).trim().to_string();
        RunResult::Err(if err_text.is_empty() {
            format!("duckdb 退出码 {}", status.code().unwrap_or(-1))
        } else {
            err_text
        })
    }
}

fn resolve_duckdb(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.exists() {
            return Some(p.to_path_buf());
        }
        return None;
    }
    // PATH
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
    // tools/
    let local = PathBuf::from("tools").join(if cfg!(windows) {
        "duckdb.exe"
    } else {
        "duckdb"
    });
    if local.exists() {
        return Some(local);
    }
    None
}

fn failed_receipt(
    manifest: &ExecutionManifest,
    manifest_hash: &str,
    artifact_hash: &str,
    code: RunCode,
    message: &str,
) -> ExecutionReceipt {
    ExecutionReceipt {
        receipt_version: ExecutionReceipt::RECEIPT_VERSION,
        manifest_hash: manifest_hash.to_string(),
        submitted_artifact_hash: artifact_hash.to_string(),
        actual_engine: manifest.backend.clone(),
        input_validation: Vec::new(),
        status: ExecutionStatus::Failed {
            code,
            message: message.to_string(),
        },
        output_summary: None,
    }
}

fn write_receipt(
    build_dir: &Path,
    receipt: ExecutionReceipt,
    ok: bool,
    summary: Option<String>,
) -> Result<RunOutcome, String> {
    let receipt_path = build_dir.join("receipt.json");
    write_atomic(
        &receipt_path,
        &serde_json::to_vec_pretty(&receipt).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写出 receipt 失败: {}", e))?;
    Ok(RunOutcome {
        receipt_path,
        ok,
        output_summary: summary,
    })
}

fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 {} 失败: {}", path.display(), e))?;
    serde_json::from_str(&text).map_err(|e| format!("解析 {} 失败: {}", path.display(), e))
}

/// ch22：语义版本绑定的守卫——manifest 声明的语义版本与本二进制不一致时拒绝执行，
/// 写失败回执（RUN-005）。返回 `Some(outcome)` 表示已拒绝。
///
/// 为什么必须拒绝：语义变更（如 lower/upper 的映射定义）会让「按旧语义审批的
/// manifest」在新二进制下跑出不同结果——证据链的「审批即承诺」当场失效。
/// 引擎版本绑定（engine_version_requirement）管不到这一层：native 路径的引擎
/// 版本是编译器版本，而语义表是 Pebble 自己的。
fn reject_semantics_mismatch(
    build_dir: &Path,
    manifest: &ExecutionManifest,
    manifest_hash: &str,
) -> Option<RunOutcome> {
    if manifest.semantics_version == pebble_hir::SEMANTICS_VERSION {
        return None;
    }
    let message = format!(
        "已审 manifest 的语义版本 {} 与本二进制的 {} 不一致——拒绝执行（用匹配的版本重新 build）",
        manifest.semantics_version,
        pebble_hir::SEMANTICS_VERSION
    );
    let receipt = failed_receipt(
        manifest,
        manifest_hash,
        &manifest.artifact_hash,
        RunCode::SemanticsMismatch,
        &message,
    );
    write_receipt(build_dir, receipt, false, None).ok()
}

// ---------- verify ----------

/// `pebble verify <manifest.json> <receipt.json>`：一致性 + 绑定核验；Ok(()) = APPROVED。
pub fn cmd_verify(manifest_path: &Path, receipt_path: &Path) -> Result<(), Vec<String>> {
    let manifest: ExecutionManifest = load_json(manifest_path).map_err(|e| vec![e])?;
    let receipt: ExecutionReceipt = load_json(receipt_path).map_err(|e| vec![e])?;
    pebble_hir::manifest::verify(&manifest, &receipt)
}

/// `pebble verify --pubkey ...`：在绑定核验之外加验 manifest 的 ed25519 签名（M2，ch12）。
pub fn cmd_verify_signed(
    manifest_path: &Path,
    receipt_path: &Path,
    pub_key: Option<&str>,
) -> Result<(), Vec<String>> {
    let manifest: ExecutionManifest = load_json(manifest_path).map_err(|e| vec![e])?;
    let receipt: ExecutionReceipt = load_json(receipt_path).map_err(|e| vec![e])?;
    let mut problems = pebble_hir::manifest::verify(&manifest, &receipt)
        .err()
        .unwrap_or_default();
    match pub_key {
        Some(p) => {
            let key = resolve_pubkey(p)?;
            if let Err(e) = pebble_hir::verify_manifest_signature(&manifest, &key) {
                problems.push(format!("签名核验失败：{}", e));
            }
        }
        None => {
            if !manifest.signature.is_empty() {
                problems.push(
                    "manifest 已签名但未提供 --pubkey：签名未核验（用 --pubkey 或 pebble-verifier）"
                        .into(),
                );
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// 公钥参数解析：64 位 hex 直接收，否则按密钥文件（JSON，取 public 字段）。
fn resolve_pubkey(arg: &str) -> Result<String, Vec<String>> {
    let arg_trimmed = arg.trim();
    let err = |msg: &str| vec![msg.to_string()];
    if arg_trimmed.len() == 64 && arg_trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(arg_trimmed.to_ascii_lowercase());
    }
    let path = Path::new(arg_trimmed);
    if path.exists() {
        let text =
            std::fs::read_to_string(path).map_err(|e| err(&format!("读取公钥文件失败: {}", e)))?;
        let key: pebble_hir::ApproverKey = serde_json::from_str(&text)
            .map_err(|e| err(&format!("公钥文件不是合法密钥 JSON: {}", e)))?;
        return Ok(key.public);
    }
    Err(err("--pubkey 需要 64 位 hex 或密钥文件路径"))
}

// ---------- keygen / sign（M2，ch12） ----------

/// `pebble keygen --out <key.json>`：生成审批密钥对。
/// **seed 是私钥**：文件必须保密；泄露即任何人都能签出「合法审批」。
pub fn cmd_keygen(out: &Path) -> Result<pebble_hir::ApproverKey, String> {
    let key = pebble_hir::ApproverKey::generate();
    write_atomic(out, key.to_json().as_bytes()).map_err(|e| format!("写出密钥文件失败: {}", e))?;
    Ok(key)
}

/// `pebble sign <manifest.json> --key <key.json>`：审批动作——把签名写进 manifest。
///
/// 顺序契约（重要）：**build → sign → run → verify**。
/// 签名改变 manifest 字节，manifest_hash 随之改变；receipt 绑定的是
/// 「run 时读到的 manifest」——所以必须先签名再执行，回执绑定的才是已审版本。
pub fn cmd_sign(manifest_path: &Path, key_path: &Path) -> Result<(String, String), String> {
    let key_text = std::fs::read_to_string(key_path).map_err(|e| format!("读取密钥失败: {}", e))?;
    let key = pebble_hir::ApproverKey::from_json(&key_text)?;
    let text =
        std::fs::read_to_string(manifest_path).map_err(|e| format!("读取 manifest 失败: {}", e))?;
    let manifest: ExecutionManifest =
        serde_json::from_str(&text).map_err(|e| format!("解析 manifest 失败: {}", e))?;
    let signature = pebble_hir::sign_manifest(&manifest, &key)?;
    let mut signed = manifest.clone();
    signed.signature = signature.clone();
    let manifest_hash = format!("sha256:{}", signed.compute_hash());
    write_atomic(
        manifest_path,
        &serde_json::to_vec_pretty(&signed).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写回 manifest 失败: {}", e))?;
    Ok((signature, manifest_hash))
}

// ---------- lock ----------

/// `pebble lock table <locator> <field>...` / `pebble lock memory <name> [--data-file f] <field>...`
/// 字段格式：`name:type` 或 `name:type?`（可选）。ch13：`--max-rows N` 声明行数上界
/// （宿主对数据规模的**承诺**，进 lock 主体哈希，参与静态预算）。
pub fn cmd_lock(args: &[String], out: &Path) -> Result<(), String> {
    if args.len() < 2 {
        return Err(
            "用法: pebble lock <table|memory> <locator|name> [--data-file f] [--max-rows N] name:type[?]..."
                .into(),
        );
    }
    let kind = args[0].as_str();
    let rest = &args[1..];
    // 通用旗标解析：--max-rows 对 table/memory 都合法
    let mut max_rows: Option<u64> = None;
    let mut filtered: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--max-rows" {
            let Some(v) = rest.get(i + 1) else {
                return Err("--max-rows 需要一个数值参数".into());
            };
            max_rows = Some(
                v.parse::<u64>()
                    .map_err(|_| format!("--max-rows 不是数字：{v}"))?,
            );
            i += 2;
        } else {
            filtered.push(rest[i].clone());
            i += 1;
        }
    }
    let rest = &filtered;
    let (source, mut field_args) = match kind {
        "table" => {
            let locator = rest[0].clone();
            (LockSource::Table { locator }, rest[1..].to_vec())
        }
        "memory" => {
            let name = rest[0].clone();
            let mut data_file = None;
            let mut rest2: Vec<String> = Vec::new();
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--data-file" {
                    data_file = rest.get(i + 1).cloned();
                    i += 2;
                } else {
                    rest2.push(rest[i].clone());
                    i += 1;
                }
            }
            (LockSource::MemoryTable { name, data_file }, rest2)
        }
        _ => return Err(format!("未知 lock 类型 `{}`（table|memory）", kind)),
    };
    field_args.retain(|a| !a.is_empty());
    if field_args.is_empty() {
        return Err("至少需要一个字段定义 name:type[?]".into());
    }
    let mut fields = Vec::new();
    for spec in &field_args {
        let optional = spec.ends_with('?');
        let base = spec.trim_end_matches('?');
        let Some((name, ty)) = base.split_once(':') else {
            return Err(format!("字段 `{}` 缺少类型（name:type[?]）", spec));
        };
        let ty = match ty {
            "i64" => LockType::I64,
            "f64" => LockType::F64,
            "bool" => LockType::Bool,
            "string" => LockType::Str,
            other => return Err(format!("未知类型 `{}`（i64|f64|bool|string）", other)),
        };
        fields.push(LockField {
            name: name.to_string(),
            ty,
            optional,
        });
    }
    let lock = SchemaLock::build_with_max_rows(source, fields, max_rows);
    write_atomic(out, lock.to_json().as_bytes()).map_err(|e| format!("写出 lock 失败: {}", e))?;
    Ok(())
}

// ---------- compile / run --backend aot（ch30）----------

/// `compile.json`——AOT 编译产物的元数据（被审对象从 plan.sql 换成 exe）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CompileRecord {
    pub compile_version: u32,
    /// 已审计划的 HIR 哈希（exe 内嵌同一份字节）
    pub hir_hash: String,
    pub manifest_hash: String,
    /// exe 路径（相对 build 目录）
    pub exe_path: String,
    /// exe 内容哈希——`run --backend aot` 的 receipt 用它作 submitted_artifact_hash
    pub exe_hash: String,
    pub expr_count: usize,
    pub backend: BackendIdentity,
}

impl CompileRecord {
    pub const COMPILE_VERSION: u32 = 1;
}

/// `pebble compile <src>`：build → AOT 编译 → 链接出 exe → 写 compile.json。
///
/// 需要 `--features mlir-jit`（AOT 走同一份 IR 生成器）。exe 嵌入 canonical.hir
/// 并自报计划哈希；`run --backend aot` 用 compile.json 的 exe_hash 绑定回执。
pub fn cmd_compile(
    src: &Path,
    locks: &Path,
    out_dir: &Path,
    pin_duckdb: Option<String>,
    quota_rows: Option<u64>,
) -> Result<CompileSummary, String> {
    #[cfg(not(feature = "mlir-jit"))]
    {
        let _ = (src, locks, out_dir, pin_duckdb, quota_rows);
        Err(
            "此 pebble 二进制未启用 mlir-jit feature——AOT 编译需要 MLIR C 库：\
             cargo build -p pebble-driver --features mlir-jit"
                .into(),
        )
    }
    #[cfg(feature = "mlir-jit")]
    {
        let summary = cmd_build(src, locks, out_dir, pin_duckdb, quota_rows)
            .map_err(|f| format!("build 失败：{}", f.report))?;

        // 1. 读 canonical.hir → PhysicalPlan
        let hir_bytes = std::fs::read(out_dir.join("canonical.hir"))
            .map_err(|e| format!("读取 canonical.hir 失败: {e}"))?;
        let hir = pebble_hir::canonical::canonical_hir(&hir_bytes)
            .map_err(|e| format!("canonical.hir 解析失败: {e}"))?;
        let plan = pebble_hir::lower_to_physical(&hir);

        // 2. AOT 编译（.o + shim + 嵌入的 canonical.hir）
        let aot_dir = out_dir.join("aot");
        let art = pebble_mlir::aot_compile::compile_pipeline(
            &plan,
            &hir_bytes,
            &summary.hir_hash,
            &aot_dir,
        )?;

        // 3. 链接（rustc 直驱）
        //
        // rlib 的 profile 必须与当前二进制一致：release 构建的 pebble 链 release
        // runtime——否则 exe 里的骨架与 CSV 解析跑在未优化代码上（性能基线
        // 实测 2.7 倍慢，2026-12-19 bench.ps1 抓的）；首选 profile 里没有 rlib
        // （只构建过另一种）时退回另一种。只用选中的 profile 做搜索——
        // 两种 profile 同时进 -L 会让同名 crate 出现两个候选。
        let target_dir = std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("target"));
        let preferred = target_dir.join(if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        });
        let fallback = target_dir.join(if cfg!(debug_assertions) {
            "release"
        } else {
            "debug"
        });
        let profile_dir = if newest_runtime_rlib(&preferred).is_some() {
            preferred
        } else {
            fallback
        };
        let runtime_rlib = newest_runtime_rlib(&profile_dir).ok_or_else(|| {
            "未找到 pebble-runtime rlib（target/{debug,release} 或 \
             build/pebble-runtime/*/out）——先 cargo build -p pebble-runtime"
                .to_string()
        })?;
        let mut search_dirs = vec![profile_dir.clone()];
        collect_out_dirs(&profile_dir.join("build"), &mut search_dirs);
        let exe = aot_dir.join(if cfg!(windows) {
            "pipeline.exe"
        } else {
            "pipeline"
        });
        pebble_mlir::aot_compile::link_pipeline(
            &art,
            Path::new("."),
            &search_dirs,
            &runtime_rlib,
            &exe,
        )?;

        // 4. compile.json
        let exe_hash = hash_file(&exe);
        let record = CompileRecord {
            compile_version: CompileRecord::COMPILE_VERSION,
            hir_hash: summary.hir_hash.clone(),
            manifest_hash: summary.manifest_hash.clone(),
            exe_path: exe
                .strip_prefix(out_dir)
                .unwrap_or(&exe)
                .to_string_lossy()
                .to_string(),
            exe_hash,
            expr_count: art.expr_count,
            backend: BackendIdentity {
                name: "aot".into(),
                version: COMPILER_VERSION.to_string(),
            },
        };
        write_atomic(
            &out_dir.join("compile.json"),
            &serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("写出 compile.json 失败: {e}"))?;

        Ok(CompileSummary {
            out_dir: out_dir.to_path_buf(),
            exe_path: exe,
            record,
        })
    }
}

pub struct CompileSummary {
    pub out_dir: PathBuf,
    pub exe_path: PathBuf,
    pub record: CompileRecord,
}

/// 根拷贝 + `build/pebble-runtime/<hash>/out` 变体里，取 mtime 最新的 rlib
/// （与 ch20 的 AOT 测试同一套定位逻辑）。
#[cfg(feature = "mlir-jit")]
fn newest_runtime_rlib(debug: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let root = debug.join("libpebble_runtime.rlib");
    if let Ok(m) = std::fs::metadata(&root).and_then(|meta| meta.modified()) {
        candidates.push((m, root));
    }
    if let Ok(hashes) = std::fs::read_dir(debug.join("build").join("pebble-runtime")) {
        for h in hashes.flatten() {
            let rlib = h.path().join("out").join(format!(
                "libpebble_runtime-{}.rlib",
                h.path().file_name().and_then(|n| n.to_str()).unwrap_or("")
            ));
            if let Ok(m) = std::fs::metadata(&rlib).and_then(|meta| meta.modified()) {
                candidates.push((m, rlib));
            }
        }
    }
    candidates.sort();
    candidates.pop().map(|(_, p)| p)
}

/// 收集 build/ 下全部 `out` 目录（两种布局形态都收）。
#[cfg(feature = "mlir-jit")]
fn collect_out_dirs(build: &Path, out: &mut Vec<PathBuf>) {
    let Ok(pkgs) = std::fs::read_dir(build) else {
        return;
    };
    for pkg in pkgs.flatten() {
        let p = pkg.path();
        if p.join("out").is_dir() {
            out.push(p.join("out"));
        }
        if let Ok(hashes) = std::fs::read_dir(&p) {
            for h in hashes.flatten() {
                let o = h.path().join("out");
                if o.is_dir() {
                    out.push(o);
                }
            }
        }
    }
}

/// `pebble run <build_dir> --backend aot`：跑 compile 产出的 exe，写回执。
///
/// 被审对象是 **exe**（receipt.submitted_artifact_hash = compile.json 的 exe_hash）；
/// exe 自报的计划哈希与 manifest 的 hir_hash 互相印证。
pub fn cmd_run_aot(build_dir: &Path) -> Result<RunOutcome, String> {
    let manifest: ExecutionManifest = load_json(&build_dir.join("manifest.json"))?;
    let manifest_hash = format!("sha256:{}", manifest.compute_hash());
    let record: CompileRecord = load_json(&build_dir.join("compile.json"))?;

    // M2：与 duckdb/native/native-jit 路径同一句话——AOT 不因为「执行者是 exe」
    // 就豁免签名提示（巡检抓到过 aot 路径漏打这条警告的不一致）
    if manifest.signature.is_empty() {
        println!(
            "[警告] manifest 未签名：证据链只有一致性，没有真实性（先 `pebble sign` 再 run 可消除）"
        );
    }

    if let Some(outcome) = reject_semantics_mismatch(build_dir, &manifest, &manifest_hash) {
        return Ok(outcome);
    }

    // TOCTOU：exe 内容哈希必须等于 compile.json 记录的（防 exe 被换）
    let exe = build_dir.join(&record.exe_path);
    let actual = hash_file(&exe);
    if actual != record.exe_hash {
        let receipt = failed_receipt(
            &manifest,
            &manifest_hash,
            &actual,
            RunCode::IoFailure,
            "exe 与 compile.json 记录的哈希不一致（exe 被篡改或重新编译过）",
        );
        return write_receipt(build_dir, receipt, false, None);
    }

    // exe 自报的计划哈希必须等于 manifest 的 hir_hash（exe 嵌入的是已审计划）
    let data_file = manifest
        .dataset_identities
        .iter()
        .find_map(|ds| ds.data_file.clone())
        .ok_or("manifest 无数据定位")?;
    let output = Command::new(&exe)
        .arg(&data_file)
        .output()
        .map_err(|e| format!("启动 exe 失败 {}: {e}", exe.display()))?;
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let receipt = failed_receipt(
            &manifest,
            &manifest_hash,
            &record.exe_hash,
            RunCode::IoFailure,
            &format!("exe 执行失败: {stderr}"),
        );
        return write_receipt(build_dir, receipt, false, None);
    }

    // exe 自报的 plan_hash 必须与已审 manifest 一致
    if !stderr.contains(&record.hir_hash) {
        let receipt = failed_receipt(
            &manifest,
            &manifest_hash,
            &record.exe_hash,
            RunCode::IoFailure,
            &format!(
                "exe 自报的计划哈希与 compile.json 不一致（stderr: {stderr}）——exe 嵌入的不是已审计划"
            ),
        );
        return write_receipt(build_dir, receipt, false, None);
    }

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    let summary = format!(
        "{} 行结果：\n{}",
        lines.len().saturating_sub(1),
        stdout.trim_end()
    );
    let receipt = ExecutionReceipt {
        receipt_version: ExecutionReceipt::RECEIPT_VERSION,
        manifest_hash,
        submitted_artifact_hash: record.exe_hash.clone(),
        actual_engine: record.backend.clone(),
        input_validation: Vec::new(),
        status: ExecutionStatus::Ok,
        output_summary: Some(summary.clone()),
    };
    write_receipt(build_dir, receipt, true, Some(summary))
}

// 供测试使用的小工具
pub fn default_out_dir(src: &Path) -> PathBuf {
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("pipeline");
    src.parent()
        .unwrap_or(Path::new("."))
        .join("target")
        .join("pebble")
        .join(stem)
}

#[allow(dead_code)]
pub fn unused(_: &BTreeMap<String, String>) {}
