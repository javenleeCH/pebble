//! pebble CLI：build / run / verify / lock / compile。

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "pebble",
    version,
    about = "Pebble 编译器学习项目：canonical HIR + native / MLIR JIT / LLVM AOT + 证据链"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 编译：源码 → canonical HIR/hash + manifest（被审工件即 canonical HIR）
    Build {
        /// Pebble 源文件
        file: PathBuf,
        /// Schema lock 目录（默认 locks）
        #[arg(long, default_value = "locks")]
        locks: PathBuf,
        /// 输出目录（默认 target/pebble/<stem>）
        #[arg(long)]
        out: Option<PathBuf>,
        /// ch13：静态预算配额——最坏情况输出行数超过 N 即拒绝构建（SEM-018）
        #[arg(long)]
        quota_rows: Option<u64>,
    },
    /// ch30：AOT 编译——build → 机器码 .o → rustc 链接出 exe + compile.json
    Compile {
        /// Pebble 源文件
        file: PathBuf,
        /// Schema lock 目录（默认 locks）
        #[arg(long, default_value = "locks")]
        locks: PathBuf,
        /// 输出目录（默认 target/pebble/<stem>）
        #[arg(long)]
        out: Option<PathBuf>,
        /// 静态预算配额（SEM-018）
        #[arg(long)]
        quota_rows: Option<u64>,
    },
    /// 执行：数据哈希核对 + canonical HIR 核对 + 原生后端执行 → receipt
    Run {
        /// build 输出目录（含 manifest.json / canonical.hir / plan.txt）
        build_dir: PathBuf,
        /// 执行后端：native（默认）| native-jit | aot
        #[arg(long, default_value = "native")]
        backend: String,
    },
    /// 核对：已审 manifest == 本次执行提交的工件？
    Verify {
        /// manifest.json
        manifest: PathBuf,
        /// receipt.json
        receipt: PathBuf,
    },
    /// 生成 Schema lock：pebble lock <table|memory> <locator|name> [--data-file f] name:type[?]...
    Lock {
        /// 输出 lock 文件路径
        #[arg(long, default_value = "lock.json")]
        out: PathBuf,
        args: Vec<String>,
    },
}

fn main() {
    // 先装 hook 再干活：兜住 panic → 单行消息 + 固定退出码（70），不给用户看 backtrace
    pebble_driver::install_panic_hook();
    let code = pebble_driver::guard_internal(dispatch);
    std::process::exit(code);
}

fn dispatch() -> i32 {
    // 用法错误不能借用 2（编译诊断）的码：脚本要能区分「命令敲错了」和「流水线有错」。
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let code = if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                0
            } else {
                1
            };
            let _ = err.print();
            return code;
        }
    };
    match cli.cmd {
        Cmd::Build {
            file,
            locks,
            out,
            quota_rows,
        } => {
            let out = out.unwrap_or_else(|| pebble_driver::default_out_dir(&file));
            match pebble_driver::cmd_build(&file, &locks, &out, quota_rows) {
                Ok(s) => {
                    println!("pebble build 完成");
                    println!("  out_dir        = {}", s.out_dir.display());
                    println!("  hir_hash       = {}", s.hir_hash);
                    println!("  artifact_hash  = {}", s.artifact_hash);
                    println!("  manifest_hash  = {}", s.manifest_hash);
                    0
                }
                Err(f) => {
                    // 编译诊断（可能不止一条）或环境消息：原样写到 stderr
                    eprint!("{}", f.report);
                    f.code as i32
                }
            }
        }
        Cmd::Run { build_dir, backend } => {
            let result = match backend.as_str() {
                "native" => pebble_driver::cmd_run_native(&build_dir),
                "native-jit" => pebble_driver::cmd_run_native_jit(&build_dir),
                "aot" => pebble_driver::cmd_run_aot(&build_dir),
                other => {
                    eprintln!(
                        "[pebble] 未知后端 `{other}`（可选：native | native-jit | aot；DuckDB 后端已移除）"
                    );
                    return 1;
                }
            };
            match result {
                Ok(out) => {
                    if let Some(summary) = &out.output_summary {
                        println!("{}", summary);
                    }
                    println!("receipt = {}", out.receipt_path.display());
                    if out.ok {
                        println!("run: OK");
                        0
                    } else {
                        println!("run: FAILED（详见 receipt.json）");
                        3
                    }
                }
                Err(e) => {
                    eprintln!("[pebble] {}", e);
                    1
                }
            }
        }
        Cmd::Compile {
            file,
            locks,
            out,
            quota_rows,
        } => {
            let out = out.unwrap_or_else(|| pebble_driver::default_out_dir(&file));
            match pebble_driver::cmd_compile(&file, &locks, &out, quota_rows) {
                Ok(s) => {
                    println!("pebble compile 完成");
                    println!("  out_dir        = {}", s.out_dir.display());
                    println!("  exe            = {}", s.exe_path.display());
                    println!("  exe_hash       = {}", s.record.exe_hash);
                    println!("  hir_hash       = {}", s.record.hir_hash);
                    println!("  expr_count     = {}", s.record.expr_count);
                    println!(
                        "  compile.json   = {}",
                        s.out_dir.join("compile.json").display()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("[pebble] {}", e);
                    1
                }
            }
        }
        Cmd::Verify { manifest, receipt } => match pebble_driver::cmd_verify(&manifest, &receipt) {
            Ok(()) => {
                println!("APPROVED PLAN == EXECUTED PLAN");
                0
            }
            Err(problems) => {
                for p in &problems {
                    eprintln!("[verify] {}", p);
                }
                println!("VERIFY FAILED");
                4
            }
        },
        Cmd::Lock { out, args } => match pebble_driver::cmd_lock(&args, &out) {
            Ok(()) => {
                println!("lock 写出: {}", out.display());
                0
            }
            Err(e) => {
                eprintln!("[pebble] {}", e);
                1
            }
        },
    }
}
