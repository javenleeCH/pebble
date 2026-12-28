//! ch20：AOT 编译——同一份 jit_expr IR 落成 `.o`，生成 Rust shim，rustc 直驱链接。
//!
//! 三步：
//! 1. [`compile_pipeline`]：PhysicalPlan 的表达式全集（`expr_sites` 确定性遍历）
//!    → 一个多函数 MLIR 模块（`pebble_expr_<i>`）→ convert-to-llvm →
//!    `ExecutionEngine::dump_to_object_file` 落盘 `query.o`（宿主对象文件，
//!    Windows = x64 COFF）；同时生成 `pipeline.rs`（shim 源码）并把
//!    canonical.hir 复制进输出目录。
//! 2. [`link_pipeline`]：`rustc pipeline.rs -Clink-arg=query.o …` 链出
//!    `pipeline.exe`——链接由 rustc 驱动（clang 也调链接器；msvc/gnu 的
//!    CRT 细节由 rustc 吸收）。
//! 3. 运行：exe 读 CSV → 反序列化嵌入的 canonical.hir → lower 成 PhysicalPlan
//!    → `pebble_runtime::run_plan`（与解释器/JIT 同一骨架）。
//!
//! ## 为什么调 packed 符号而不是 C 接口符号
//!
//! MLIR 对每个 `llvm.emit_c_interface` 函数发出多层符号：
//! 裸名/`_mlir_ciface_<name>`（C ABI 包装）、`_mlir_<name>`（**packed 包装**：
//! 单参数指针数组，参数指针在前、结果槽在后）。ch20 探针实测：C ABI 包装的
//! i128 返回走 RAX:RDX（SysV 风格），rustc 的 windows-msvc 期望 sret 隐藏指针
//! （Win64 风格）——直接 extern 声明会拿到未写过的栈内存。packed 只传指针，
//! 天然规避，且与 `invoke_packed`（JIT 路径）同约定——shim 与 JIT 的差别
//! 只剩「函数指针哪里来」。
//!
//! ## 诚实边界
//!
//! - 表达式子集与 ch19 相同（无 f64/Sub/Mul/Div/cast/if）——第 21 章补全；
//! - 算子骨架在 pebble-runtime（宿主）——第 22/23 章逐章搬进 IR；
//! - 逐行编组（每行一次 marshal + 调用），无向量化批处理——第 21 章；
//! - 机器码非 bit 稳定：`query.o`/`pipeline.exe` 是**派生工件**，被审哈希对象
//!   仍是 canonical MLIR 文本；`pebble compile` 命令与 receipt 集成在第 25 章。

use crate::jit_expr::{codegen_func, module_text, with_lowered_module};
use pebble_hir::PhysicalPlan;
use pebble_runtime::aot::{BaseType, ParamKind};
use std::path::{Path, PathBuf};

/// 编译产物：一个可链接的 AOT 目录。
pub struct AotArtifact {
    /// 查询专属机器码（宿主对象文件）。**纯字段程序（表达式集为空）没有
    /// 机器码**：`None` 时 shim 不含 extern 声明，链接也不传 `-Clink-arg`——
    /// exe 只剩骨架与数据搬运，照样执行、照样差分。
    pub object_path: Option<PathBuf>,
    /// 生成的 shim 源码（extern 声明 + 元数据表 + main）
    pub shim_path: PathBuf,
    /// 复制进输出目录的 canonical HIR（exe 经 include_bytes! 嵌入）
    pub hir_path: PathBuf,
    /// 表达式数量（shim 与计划的一致性由 AotEngine::new 校验）
    pub expr_count: usize,
}

/// 第 1 步：编译。`out_dir` 不存在则创建；产物全部落在其中。
///
/// `canonical_hir` 是已审计划字节——exe 嵌入的是**同一份字节**，
/// 第 25 章由此把「exe 自证来源」接进证据链。
///
/// `hir_hash`（ch30）写进 shim 的 `PLAN_HIR_HASH` 常量——exe 运行时自报
/// 「我执行的是哪个计划」，与宿主侧 receipt 的绑定互相印证。
pub fn compile_pipeline(
    plan: &PhysicalPlan,
    canonical_hir: &[u8],
    hir_hash: &str,
    out_dir: &Path,
) -> Result<AotArtifact, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("创建 AOT 输出目录失败 {}: {e}", out_dir.display()))?;

    // 1. 表达式全集 → 每个一个 `pebble_expr_<i>`（与运行时侧同一次遍历）
    let sites = pebble_runtime::aot::expr_sites(plan);
    let codes = sites
        .iter()
        .enumerate()
        .map(|(i, expr)| codegen_func(&format!("pebble_expr_{i}"), expr))
        .collect::<Result<Vec<_>, _>>()?;
    let expr_count = codes.len();

    // 2. 多函数模块 → 降级 → dump 成宿主对象文件。
    //
    //    **纯字段程序跳过整个机器码环节**（expr_sites 为空——distinct/纯投影/
    //    纯字段排序键这类程序没有可编的表达式）：MLIR 的 dumpToObjectFile 在
    //    对象缓存为空时是空指针解引用（SimpleObjectCache 直接崩，不是报错）
    //    ——2026-12-18 全量 AOT 巡检里 04_select_distinct 的编译崩溃。
    //    省掉 .o 不减损证据链：exe 的被审对象本来就是整颗 exe（哈希绑回执）。
    let object_path = if codes.is_empty() {
        None
    } else {
        let funcs: Vec<String> = codes.iter().map(|c| c.func_text.clone()).collect();
        let text = module_text(&funcs);
        let object_path = out_dir.join("query.o");
        let object_path_str = object_path
            .to_str()
            .ok_or_else(|| format!("对象路径非 UTF-8: {}", object_path.display()))?
            .to_string();
        let dump_path = object_path.clone();
        with_lowered_module(&text, |module| {
            // enable_object_dump=true：允许引擎把编译产物落盘。
            // 顺便：引擎创建即完成翻译——这里等于「翻译一次，两头用」的活体。
            let engine = melior::ExecutionEngine::new(module, 2, &[], true, false)
                .map_err(|e| format!("AOT ExecutionEngine 创建失败: {e:?}"))?;
            engine.dump_to_object_file(dump_path.to_str().expect("路径转 UTF-8"));
            Ok(())
        })?;
        if !object_path.exists() {
            return Err(format!(
                "query.o 未生成：{object_path_str}（dump_to_object_file 静默失败——MLIR 工具链异常？）"
            ));
        }
        Some(object_path)
    };

    // 3. 生成 shim + 复制 canonical.hir
    let shim_path = out_dir.join("pipeline.rs");
    std::fs::write(&shim_path, generate_shim(&codes, hir_hash))
        .map_err(|e| format!("写出 pipeline.rs 失败: {e}"))?;
    let hir_path = out_dir.join("canonical.hir");
    std::fs::write(&hir_path, canonical_hir)
        .map_err(|e| format!("复制 canonical.hir 失败: {e}"))?;

    Ok(AotArtifact {
        object_path,
        shim_path,
        hir_path,
        expr_count,
    })
}

/// 第 2 步：链接。`rustc` 直驱（从 `work_dir` 解析 rust-toolchain，保证与
/// rlibs 同一编译器版本）；`search_dirs` 是 rlib 搜索路径（含 pebble-runtime
/// 及其传递依赖）；`runtime_rlib` 是 pebble-runtime 的 rlib。
///
/// 产物：`out_exe`（如 `pipeline.exe`）。
///
/// 参数走 **`@` 响应文件**：`-Ldependency` 会有几十个（每个 feature 变体一个
/// 目录），Windows 命令行长度上限（32K）实际会被撑爆——os error 206，
/// 实测于 clippy 构建出多余变体之后。响应文件一行一个参数，路径不含换行即可。
pub fn link_pipeline(
    art: &AotArtifact,
    work_dir: &Path,
    search_dirs: &[PathBuf],
    runtime_rlib: &Path,
    out_exe: &Path,
) -> Result<(), String> {
    let mut lines: Vec<String> = vec![
        art.shim_path.display().to_string(),
        "--edition=2021".into(),
        "--crate-name".into(),
        "pebble_pipeline".into(),
        "-o".into(),
        out_exe.display().to_string(),
        format!("--extern=pebble_runtime={}", runtime_rlib.display()),
    ];
    // 纯字段程序没有 query.o——不传对象参数，链接照常（exe 只有 runtime）
    if let Some(obj) = &art.object_path {
        lines.push(format!("-Clink-arg={}", obj.display()));
    }
    for dir in search_dirs {
        lines.push(format!("-Ldependency={}", dir.display()));
    }
    let args_file = art
        .shim_path
        .parent()
        .map(|p| p.join("rustc-args.txt"))
        .ok_or_else(|| "输出目录无父路径".to_string())?;
    std::fs::write(&args_file, lines.join("\n"))
        .map_err(|e| format!("写出 rustc 参数文件失败: {e}"))?;

    let output =
        std::process::Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
            .current_dir(work_dir)
            .arg(format!("@{}", args_file.display()))
            .output()
            .map_err(|e| format!("启动 rustc 失败: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "rustc 链接失败（{}）:\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if !out_exe.exists() {
        return Err(format!("exe 未生成: {}", out_exe.display()));
    }
    Ok(())
}

// ---------- shim 生成 ----------

/// 生成 shim 源码：extern 声明（packed 符号 `_mlir_pebble_expr_<i>`）+
/// 每表达式的元数据静态表 + 包装函数 + main（读 CSV → 嵌入计划 → 执行 → 渲染）。
///
/// ch30：`hir_hash` 作为常量嵌进 shim——exe 启动时自报计划来源（stderr），
/// stdout 仍只有 CSV 数据（便于与其它后端逐字对拍）。
fn generate_shim(codes: &[crate::jit_expr::ExprCode], hir_hash: &str) -> String {
    let mut externs = String::new();
    let mut statics = String::new();
    let mut wrappers = String::new();
    let mut list = String::new();

    for (i, c) in codes.iter().enumerate() {
        externs.push_str(&format!("    fn _mlir_pebble_expr_{i}(_: *mut *mut ());\n"));

        let params = c
            .params
            .iter()
            .map(param_kind_source)
            .collect::<Vec<_>>()
            .join(", ");
        let lits = c
            .literals
            .iter()
            .map(|s| format!("{s:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        let result = match c.result_base {
            BaseType::I64 => "rt::BaseType::I64",
            BaseType::F64 => "rt::BaseType::F64",
            BaseType::Bool => "rt::BaseType::Bool",
            BaseType::Str => "rt::BaseType::Str",
        };
        statics.push_str(&format!(
            "static PARAMS_{i}: &[rt::ParamKind] = &[{params}];\n"
        ));
        if c.literals.is_empty() {
            statics.push_str(&format!("static LITS_{i}: &[&str] = &[];\n"));
        } else {
            statics.push_str(&format!("static LITS_{i}: &[&str] = &[{lits}];\n"));
        }
        statics.push_str(&format!("static RESULT_{i}: rt::BaseType = {result};\n"));

        wrappers.push_str(&format!(
            "fn eval_{i}(row: &Row) -> Result<Value, String> {{\n    unsafe {{ rt::call_expr_fn(_mlir_pebble_expr_{i}, PARAMS_{i}, LITS_{i}, RESULT_{i}, row) }}\n}}\n"
        ));
        list.push_str(&format!("    eval_{i},\n"));
    }

    format!(
        r#"//! 由 pebble-mlir AOT 编译器生成（ch20）——请勿手改。
//!
//! 组成：extern 声明指向 query.o 的 packed 符号（`_mlir_<name>`，指针数组
//! ABI——与 JIT 的 invoke_packed 同约定）；元数据静态表驱动编组；
//! canonical.hir 以 include_bytes! 嵌入（计划是数据，不是代码）。
use pebble_runtime::aot as rt;
use pebble_runtime::{{Row, Value}};

extern "C" {{
{externs}}}

/// ch30：内嵌的计划哈希——exe 自证「我执行的是哪个计划」。
/// 宿主侧的 receipt 用它与 compile.json 互相印证。
const PLAN_HIR_HASH: &str = {hir_hash:?};

{statics}
{wrappers}
fn main() {{
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {{
        eprintln!("用法: pipeline.exe <csv-path>");
        std::process::exit(2);
    }}
    // 自证来源走 stderr——stdout 只有数据，便于与其它后端逐字对拍
    eprintln!("pebble-aot plan_hash = {{PLAN_HIR_HASH}}");
    let csv = std::fs::read_to_string(&args[1])
        .unwrap_or_else(|e| {{ eprintln!("读取 CSV 失败: {{e}}"); std::process::exit(2); }});
    let hir: &[u8] = include_bytes!("canonical.hir");
    let plan = rt::load_plan(hir)
        .unwrap_or_else(|e| {{ eprintln!("canonical HIR 加载失败: {{e}}"); std::process::exit(2); }});
    let engine = rt::AotEngine::new(&plan, vec![
{list}    ])
        .unwrap_or_else(|e| {{ eprintln!("AOT 引擎构建失败: {{e}}"); std::process::exit(2); }});
    let result = rt::run_plan(&engine, &plan, &csv)
        .unwrap_or_else(|e| {{ eprintln!("执行失败: {{e}}"); std::process::exit(3); }});
    print!("{{}}", pebble_runtime::render_csv(&result));
}}
"#
    )
}

/// ParamKind 的源码字面量（shim 里的静态表条目）。
fn param_kind_source(p: &ParamKind) -> String {
    match p {
        ParamKind::FieldPacked(f) => format!("rt::ParamKind::FieldPacked({f})"),
        ParamKind::FieldStrPtr(f) => format!("rt::ParamKind::FieldStrPtr({f})"),
        ParamKind::FieldStrLen(f) => format!("rt::ParamKind::FieldStrLen({f})"),
        ParamKind::LitStrPtr(k) => format!("rt::ParamKind::LitStrPtr({k})"),
        ParamKind::LitStrLen(k) => format!("rt::ParamKind::LitStrLen({k})"),
    }
}
