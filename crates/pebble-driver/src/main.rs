//! pebble CLI：build / run / verify / lock。

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "pebble",
    version,
    about = "Pebble 可信数据变换编译器（M0）：canonical HIR + DuckDB SQL + 证据链"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 编译：源码 → canonical HIR/hash + DuckDB SQL 工件 + manifest
    Build {
        /// Pebble 源文件
        file: PathBuf,
        /// Schema lock 目录（默认 locks）
        #[arg(long, default_value = "locks")]
        locks: PathBuf,
        /// 输出目录（默认 target/pebble/<stem>）
        #[arg(long)]
        out: Option<PathBuf>,
        /// pin DuckDB 精确版本（run/verify 校验实际引擎版本）
        #[arg(long)]
        pin_duckdb: Option<String>,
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
        /// pin DuckDB 精确版本
        #[arg(long)]
        pin_duckdb: Option<String>,
        /// 静态预算配额（SEM-018）
        #[arg(long)]
        quota_rows: Option<u64>,
    },
    /// 执行：数据哈希核对 + f64 预检 + 提交工件 → receipt
    Run {
        /// build 输出目录（含 manifest.json / plan.sql / validations.json）
        build_dir: PathBuf,
        /// duckdb CLI 路径（默认 PATH 或 tools/duckdb.exe）
        #[arg(long)]
        duckdb: Option<PathBuf>,
        /// ch13：执行超时秒数，到期杀引擎 → RUN-004（宁可取消，不可失控）
        #[arg(long)]
        timeout_secs: Option<u64>,
        /// 执行后端：duckdb | native | native-jit | aot
        #[arg(long, default_value = "duckdb")]
        backend: String,
    },
    /// 核对：已审 manifest == 本次执行提交的工件？
    Verify {
        /// manifest.json
        manifest: PathBuf,
        /// receipt.json
        receipt: PathBuf,
        /// 审批公钥（64 位 hex 或 `pebble keygen` 的密钥文件）；提供则核验签名
        #[arg(long)]
        pubkey: Option<String>,
    },
    /// 生成审批密钥对（M2）：seed 是私钥，文件必须保密
    Keygen {
        /// 输出密钥文件路径
        #[arg(long, default_value = "approver-key.json")]
        out: PathBuf,
    },
    /// 审批：用私钥签署 manifest（build → sign → run → verify 的固定顺序）
    Sign {
        /// 待签的 manifest.json
        manifest: PathBuf,
        /// 审批私钥文件（`pebble keygen` 生成）
        #[arg(long)]
        key: PathBuf,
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
            pin_duckdb,
            quota_rows,
        } => {
            let out = out.unwrap_or_else(|| pebble_driver::default_out_dir(&file));
            match pebble_driver::cmd_build(&file, &locks, &out, pin_duckdb, quota_rows) {
                Ok(s) => {
                    println!("pebble build 完成");
                    println!("  out_dir        = {}", s.out_dir.display());
                    println!("  hir_hash       = {}", s.hir_hash);
                    println!("  artifact_hash  = {}", s.artifact_hash);
                    println!("  manifest_hash  = {}", s.manifest_hash);
                    println!(
                        "  审计视图        = {}",
                        s.out_dir.join("plan.algebra.tex").display()
                    );
                    0
                }
                Err(f) => {
                    // 编译诊断（可能不止一条）或环境消息：原样写到 stderr
                    eprint!("{}", f.report);
                    f.code as i32
                }
            }
        }
        Cmd::Run {
            build_dir,
            duckdb,
            timeout_secs,
            backend,
        } => {
            let result = if backend == "native" {
                pebble_driver::cmd_run_native(&build_dir)
            } else if backend == "native-jit" {
                pebble_driver::cmd_run_native_jit(&build_dir)
            } else if backend == "aot" {
                pebble_driver::cmd_run_aot(&build_dir)
            } else {
                pebble_driver::cmd_run(&build_dir, duckdb.as_deref(), timeout_secs)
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
            pin_duckdb,
            quota_rows,
        } => {
            let out = out.unwrap_or_else(|| pebble_driver::default_out_dir(&file));
            match pebble_driver::cmd_compile(&file, &locks, &out, pin_duckdb, quota_rows) {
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
        Cmd::Verify {
            manifest,
            receipt,
            pubkey,
        } => match pebble_driver::cmd_verify_signed(&manifest, &receipt, pubkey.as_deref()) {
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
        Cmd::Keygen { out } => match pebble_driver::cmd_keygen(&out) {
            Ok(key) => {
                println!("审批密钥已写出: {}", out.display());
                println!("  algorithm = {}", key.algorithm);
                println!("  public   = {}", key.public);
                println!("  ⚠ seed 即私钥：妥善保管，泄露即任何人都能伪造审批");
                0
            }
            Err(e) => {
                eprintln!("[pebble] {}", e);
                1
            }
        },
        Cmd::Sign { manifest, key } => match pebble_driver::cmd_sign(&manifest, &key) {
            Ok((signature, manifest_hash)) => {
                println!("manifest 已签名: {}", manifest.display());
                println!("  signature     = {}", signature);
                println!(
                    "  manifest_hash  = {}（run 将绑定此已审版本）",
                    manifest_hash
                );
                0
            }
            Err(e) => {
                eprintln!("[pebble] {}", e);
                1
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
