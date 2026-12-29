//! pebble-driver：学习精简版的命令行编排。
//!
//! 只保留编译器的核心四幕：
//! - `build`：源码 → 词法/语法 → 语义检查 → HIR → 写出可读的 plan.txt
//! - `run`：源码 → ... → HIR → PhysicalPlan → Rust 解释器执行 → 输出结果
//! - `lock`：为数据源生成 Schema lock（字段名/类型/可空性）
//!
//! 已移除：MLIR JIT / LLVM AOT / 证据链（manifest、receipt、verify、哈希、预算配额）。
//! 这些在 main 分支的完整版里。

use pebble_hir::{
    Hir, HirNode, LockField, LockSource, LockType, SchemaLock, SourceKind, TerminalKind,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const COMPILER_VERSION: &str = concat!("pebble ", env!("CARGO_PKG_VERSION"));
pub const EXIT_INTERNAL_ERROR: i32 = 70;

/// 一次失败的统一表示：退出码 + 完整报告文本（诊断可能不止一条）。
#[derive(Debug)]
pub struct Failure {
    pub code: i32,
    pub report: String,
}

impl Failure {
    fn env(message: impl std::fmt::Display) -> Self {
        Failure {
            code: 1,
            report: format!("[pebble] {message}"),
        }
    }

    fn diagnostics(source: &str, filename: &str, diags: &pebble_diagnostic::DiagBag) -> Self {
        Failure {
            code: 2,
            report: pebble_diagnostic::render_all(source, filename, diags),
        }
    }

    fn runtime(message: impl std::fmt::Display) -> Self {
        Failure {
            code: 3,
            report: format!("[pebble] {message}"),
        }
    }
}

/// 安装单行 panic hook：编译器自身 bug 不应把 backtrace 糊到用户脸上。
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("[pebble] 内部错误: {}", info);
    }));
}

/// 兜住 panic：正常返回 `f` 的退出码，panic 时返回 70。
pub fn guard_internal<F: FnOnce() -> i32>(f: F) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(EXIT_INTERNAL_ERROR)
}

/// 编译前端：源码 → AST → 语义检查 → HIR。
///
/// 所有编译器阶段都在这里按顺序发生，读这个函数就能看到整条前端流水线。
pub fn compile_frontend(
    src: &Path,
    locks_dir: &Path,
) -> Result<(Hir, pebble_semantics::Catalog), Failure> {
    let source =
        std::fs::read_to_string(src).map_err(|e| Failure::env(format!("读取源文件失败: {e}")))?;
    let filename = src
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("pipeline.pebble")
        .to_string();

    // 1. 词法 + 语法 → AST
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = match pebble_parser::parse(&source, &mut diags) {
        Ok(p) => p,
        Err(_partial) => return Err(Failure::diagnostics(&source, &filename, &diags)),
    };

    // 2. 加载 Schema lock（表结构声明）
    let catalog = pebble_semantics::Catalog::load_dir(locks_dir).map_err(Failure::env)?;

    // 3. 类型检查 + lowering → HIR
    let hir = match pebble_semantics::compile(&program, &catalog, &mut diags) {
        Some(h) => h,
        None => return Err(Failure::diagnostics(&source, &filename, &diags)),
    };

    Ok((hir, catalog))
}

/// `pebble build <file> --locks <dir> [--out <dir>]`
#[derive(Debug)]
pub struct BuildSummary {
    pub out_dir: PathBuf,
    pub plan_path: PathBuf,
    pub nodes: usize,
}

pub fn cmd_build(src: &Path, locks_dir: &Path, out_dir: &Path) -> Result<BuildSummary, Failure> {
    let (hir, _catalog) = compile_frontend(src, locks_dir)?;
    std::fs::create_dir_all(out_dir).map_err(|e| Failure::env(format!("创建输出目录失败: {e}")))?;
    let plan_path = out_dir.join("plan.txt");
    std::fs::write(&plan_path, hir.dump())
        .map_err(|e| Failure::env(format!("写出 plan.txt 失败: {e}")))?;
    Ok(BuildSummary {
        out_dir: out_dir.to_path_buf(),
        plan_path,
        nodes: hir.nodes.len(),
    })
}

/// `pebble run <file> --locks <dir>`：编译并立即用 Rust 解释器执行。
#[derive(Debug)]
pub struct RunSummary {
    pub text: String,
}

pub fn cmd_run(src: &Path, locks_dir: &Path) -> Result<RunSummary, Failure> {
    let (hir, catalog) = compile_frontend(src, locks_dir)?;

    // 1. 收集数据源（Table 的 locator 就是文件路径；MemoryTable 的 data_file 来自 lock）
    let mut sources: HashMap<String, String> = HashMap::new();
    for node in &hir.nodes {
        if let HirNode::Source { kind, .. } = node {
            let (key, file) = match kind {
                SourceKind::Table { locator } => (locator.clone(), locator.clone()),
                SourceKind::MemoryTable { name } => {
                    let lock = catalog
                        .get(&format!("memory:{name}"))
                        .ok_or_else(|| Failure::env(format!("数据源 memory:{name} 缺少 lock")))?;
                    let file = match &lock.source {
                        LockSource::MemoryTable { data_file, .. } => data_file.clone(),
                        _ => None,
                    }
                    .ok_or_else(|| {
                        Failure::env(format!("数据源 memory:{name} 未声明 data_file"))
                    })?;
                    (name.clone(), file)
                }
            };
            let text = std::fs::read_to_string(&file)
                .map_err(|e| Failure::runtime(format!("读取数据文件 {file} 失败: {e}")))?;
            sources.insert(key, text);
        }
    }

    // 2. Logical HIR → PhysicalPlan → 解释器执行
    let plan = pebble_hir::lower_to_physical(&hir);
    let native = pebble_runtime::execute_plan_sources(&plan, &sources).map_err(Failure::runtime)?;

    // 3. 终端输出：collect / print / write
    let root = &hir.nodes[hir.root as usize];
    let terminal = match root {
        HirNode::Terminal { kind, .. } => kind,
        _ => return Err(Failure::runtime("内部错误：HIR 根不是终端节点")),
    };
    let text = match terminal {
        TerminalKind::Write { path } => {
            let csv = pebble_runtime::render_csv(&native);
            std::fs::write(path, csv)
                .map_err(|e| Failure::runtime(format!("写出 {path} 失败: {e}")))?;
            format!("write → {path}（{} 行）", native.rows.len())
        }
        TerminalKind::Print => {
            let csv = pebble_runtime::render_csv(&native);
            print!("{csv}");
            format!("print → stdout（{} 行）", native.rows.len())
        }
        TerminalKind::Collect => {
            let lines: Vec<String> = native
                .rows
                .iter()
                .map(|row| pebble_runtime::csv_out::render_row(row, &native.columns))
                .collect();
            let shown: Vec<String> = lines.iter().take(11).cloned().collect();
            if lines.len() > shown.len() {
                format!("{} 行结果（前 11 行）：\n{}", lines.len(), shown.join("\n"))
            } else {
                format!("{} 行结果：\n{}", lines.len(), shown.join("\n"))
            }
        }
    };
    Ok(RunSummary { text })
}

/// `pebble lock <table|memory> <locator|name> [--data-file f] name:type[?]...`
///
/// 生成一个 Schema lock JSON 文件（学习版 lock 只有字段声明，不含哈希/配额）。
pub fn cmd_lock(args: &[String], out: &Path) -> Result<(), String> {
    if args.len() < 2 {
        return Err(
            "用法: pebble lock <table|memory> <locator|name> [--data-file f] name:type[?]..."
                .into(),
        );
    }
    let kind = args[0].as_str();
    let rest = &args[1..];
    let (source, field_args) = match kind {
        "table" => (
            LockSource::Table {
                locator: rest[0].clone(),
            },
            rest[1..].to_vec(),
        ),
        "memory" => {
            let name = rest[0].clone();
            let mut data_file = None;
            let mut fields = Vec::new();
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--data-file" {
                    data_file = rest.get(i + 1).cloned();
                    i += 2;
                } else {
                    fields.push(rest[i].clone());
                    i += 1;
                }
            }
            (LockSource::MemoryTable { name, data_file }, fields)
        }
        _ => return Err(format!("未知 lock 类型 `{kind}`（table|memory）")),
    };
    let mut fields = Vec::new();
    for spec in &field_args {
        let optional = spec.ends_with('?');
        let base = spec.trim_end_matches('?');
        let Some((name, ty)) = base.split_once(':') else {
            return Err(format!("字段 `{spec}` 缺少类型（name:type[?]）"));
        };
        let ty = match ty {
            "i64" => LockType::I64,
            "f64" => LockType::F64,
            "bool" => LockType::Bool,
            "str" | "string" => LockType::Str,
            other => return Err(format!("未知类型 `{other}`（i64|f64|bool|string）")),
        };
        fields.push(LockField {
            name: name.to_string(),
            ty,
            optional,
        });
    }
    if fields.is_empty() {
        return Err("至少需要一个字段定义 name:type[?]".into());
    }
    let lock = SchemaLock::build(source, fields);
    std::fs::write(out, lock.to_json()).map_err(|e| format!("写出 lock 失败: {e}"))?;
    Ok(())
}

pub fn default_out_dir(src: &Path) -> PathBuf {
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("pipeline");
    PathBuf::from("target/pebble").join(stem)
}
