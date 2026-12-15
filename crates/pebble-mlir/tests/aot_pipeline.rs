#![cfg(all(feature = "mlir-jit", windows))]
//! ch20 差分：**同一个算子骨架，三种引擎 + 一个独立 exe**。
//!
//! **只在 Windows 上跑**：AOT 链路的 ABI 是按 MSVC x64 验证的（i128 经 sret 隐藏指针，
//! 见 `aot.rs` 的 ABI 注释）。Linux 上同一个 exe 会在运行期被信号杀死——SysV 的 i128
//! 走 RAX:RDX 寄存器对，shim 与生成代码对不上。这不是「测试挑剔」：AOT 目前只对
//! Windows x64 承诺过，Linux 要支持得先有 SysV 版 shim 与 ELF 断言，那是另一件事。
//! Linux 的 MLIR job 照常跑 JIT（`jit_pipeline.rs`），AOT 不进 CI。
//!
//! - `InterpreterEngine`：树遍历（ch15，一切的基准）
//! - `JitEngine`：表达式 → MLIR → LLVM → 进程内机器码（ch19）
//! - **AOT exe**：`query.o` + pebble-runtime + 生成的 shim，rustc 链接成
//!   `pipeline.exe`，作为独立进程跑同一份 CSV——机器码离开编译器进程仍算对
//!
//! 三者输出（同一渲染函数）必须逐字一致；加上 ch16/19 已证的
//! DuckDB ≡ 解释器、DuckDB ≡ JIT，四方闭环：DuckDB ≡ 解释器 ≡ JIT ≡ AOT。

use pebble_hir::lower_to_physical;
use pebble_mlir::aot_compile::{compile_pipeline, link_pipeline};
use pebble_mlir::{execute_plan, execute_plan_jit};
use pebble_runtime::render_csv;
use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn m0_pipeline_hir() -> pebble_hir::Hir {
    let src = std::fs::read_to_string(repo().join("examples").join("00_m0_revenue.pebble"))
        .expect("读取 demo");
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = pebble_parser::parse(&src, &mut diags).expect("parse");
    let catalog =
        pebble_semantics::Catalog::load_dir(&repo().join("tests").join("locks")).expect("locks");
    pebble_semantics::compile(&program, &catalog, &mut diags).expect("lower")
}

/// 构建 + 链接 + 运行 pipeline.exe，返回 stdout。
/// （一次编译、多次运行——exe 对 CSV 是纯函数，这是差分的基本盘。）
fn build_and_run_aot(plan: &pebble_hir::PhysicalPlan, canonical: &[u8], tag: &str) -> String {
    let out_dir = std::env::temp_dir()
        .join("pebble-aot-it")
        .join(tag)
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir().join("pebble-aot-it").join(tag));
    let _ = std::fs::remove_dir_all(&out_dir);

    let art = compile_pipeline(plan, canonical, "sha256:test", &out_dir).expect("AOT 编译");

    // rlib 定位：本测试由 cargo 构建——pebble-runtime 及传递依赖都在 target 里。
    // 新布局有两种形态：`build/<pkg>/<hash>/out` 与 `build/<pkg>-<hash>/out`
    // （同名 crate 的多 feature 变体会拆成带哈希后缀的目录）。
    // 根拷贝（target/debug/libpebble_runtime.rlib）可能滞后于最新的变体构建
    // ——在根 + 全部变体里取 mtime 最新者。
    let target_dir = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo().join("target"));
    let debug = target_dir.join("debug");
    let runtime_rlib = newest_runtime_rlib(&debug);
    assert!(
        runtime_rlib.is_some(),
        "未找到 pebble-runtime rlib（target/debug 或 build/pebble-runtime/*/out）——先 cargo build -p pebble-runtime"
    );
    let runtime_rlib = runtime_rlib.unwrap();
    let mut search_dirs = vec![debug.clone()];
    collect_out_dirs(&debug.join("build"), &mut search_dirs);

    let exe = out_dir.join("pipeline.exe");
    link_pipeline(&art, &repo(), &search_dirs, &runtime_rlib, &exe).expect("AOT 链接");
    assert!(exe.exists(), "exe 应存在: {}", exe.display());

    run_exe(&exe, &repo().join("tests").join("data").join("orders.csv"))
}

/// 根拷贝 + `build/pebble-runtime/<hash>/out` 变体里，取 mtime 最新的 rlib。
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

/// 运行 exe（输入 CSV 路径），断言成功并返回 stdout。
fn run_exe(exe: &Path, csv: &Path) -> String {
    let output = std::process::Command::new(exe)
        .arg(csv)
        .output()
        .unwrap_or_else(|e| panic!("运行 exe 失败: {e}"));
    assert!(
        output.status.success(),
        "exe 退出码异常 {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// M0 全管道：解释器 ≡ JIT ≡ AOT exe（标准数据），且已知结果为 2 行。
#[test]
fn m0_pipeline_aot_exe_matches_interpreter_and_jit() {
    let hir = m0_pipeline_hir();
    let plan = lower_to_physical(&hir);
    let canonical = pebble_semantics::canonical_bytes(&hir);
    let csv = std::fs::read_to_string(repo().join("tests").join("data").join("orders.csv"))
        .expect("读取数据");

    let interp = execute_plan(&plan, &csv).expect("解释器管道");
    let jit = execute_plan_jit(&plan, &csv).expect("JIT 管道");
    let aot = build_and_run_aot(&plan, &canonical, "m0");

    assert_eq!(interp.rows.len(), 2, "M0 已知结果为 2 行");
    assert_eq!(interp.columns, jit.columns, "列不一致（解释器 vs JIT）");
    assert_eq!(interp.rows, jit.rows, "行不一致（解释器 vs JIT）");
    assert_eq!(
        render_csv(&interp),
        render_csv(&jit),
        "渲染不一致（解释器 vs JIT）"
    );
    assert_eq!(
        render_csv(&jit),
        aot,
        "AOT exe 输出与 JIT 不一致\nJIT:\n{}\nAOT:\n{}",
        render_csv(&jit),
        aot
    );
}

/// null 密集变体：amount 含 null 的行必须在三方下同样被过滤——
/// 编组里的 null 语义（len=-1 / packed 标志位）在独立进程里同样成立。
#[test]
fn m0_pipeline_aot_exe_null_variant() {
    let hir = m0_pipeline_hir();
    let plan = lower_to_physical(&hir);
    let canonical = pebble_semantics::canonical_bytes(&hir);
    let csv = "order_id,status,amount,score,customer_id
1,paid,120,1.5,c1
2,paid,80,2.5,c1
3,paid,9000,3.5,c2
4,open,50,0.0,c3
5,paid,,4.0,c2
6,paid,3000,5.0,c2
7,paid,250,6.0,c1
8,paid,700,7.0,c4
9,refund,-30,8.0,c5
10,paid,11000,9.0,c6
";

    let interp = execute_plan(&plan, csv).expect("解释器管道");
    let jit = execute_plan_jit(&plan, csv).expect("JIT 管道");
    let aot = build_and_run_aot(&plan, &canonical, "m0-null");

    assert_eq!(
        render_csv(&interp),
        render_csv(&jit),
        "null 变体：解释器 vs JIT"
    );
    assert_eq!(render_csv(&jit), aot, "null 变体：JIT vs AOT exe");
}
