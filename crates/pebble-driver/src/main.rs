//! pebble CLI（学习精简版）：build / run / lock。

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "pebble",
    version,
    about = "Pebble 编译器学习版：源码 → 词法/语法 → 语义 → HIR → Rust 解释器"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 编译：源码 → 语法树 → 类型检查 → HIR（写出可读计划 plan.txt）
    Build {
        file: PathBuf,
        /// Schema lock 目录
        #[arg(long, default_value = "locks")]
        locks: PathBuf,
        /// 输出目录（默认 target/pebble/<stem>）
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 编译并执行：源码 → HIR → PhysicalPlan → Rust 解释器 → 输出
    Run {
        file: PathBuf,
        /// Schema lock 目录
        #[arg(long, default_value = "locks")]
        locks: PathBuf,
    },
    /// 生成 Schema lock：pebble lock <table|memory> <locator|name> [--data-file f] name:type[?]...
    Lock {
        #[arg(long, default_value = "lock.json")]
        out: PathBuf,
        args: Vec<String>,
    },
}

fn main() {
    pebble_driver::install_panic_hook();
    let code = pebble_driver::guard_internal(dispatch);
    std::process::exit(code);
}

fn dispatch() -> i32 {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let is_help = matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            let _ = err.print();
            return if is_help { 0 } else { 1 };
        }
    };
    match cli.cmd {
        Cmd::Build { file, locks, out } => {
            let out = out.unwrap_or_else(|| pebble_driver::default_out_dir(&file));
            match pebble_driver::cmd_build(&file, &locks, &out) {
                Ok(s) => {
                    println!("pebble build 完成");
                    println!("  out_dir = {}", s.out_dir.display());
                    println!(
                        "  plan    = {}（{} 个 HIR 节点）",
                        s.plan_path.display(),
                        s.nodes
                    );
                    0
                }
                Err(f) => {
                    eprint!("{}", f.report);
                    f.code
                }
            }
        }
        Cmd::Run { file, locks } => match pebble_driver::cmd_run(&file, &locks) {
            Ok(s) => {
                println!("{}", s.text);
                0
            }
            Err(f) => {
                eprint!("{}", f.report);
                f.code
            }
        },
        Cmd::Lock { out, args } => match pebble_driver::cmd_lock(&args, &out) {
            Ok(()) => {
                println!("lock 写出: {}", out.display());
                0
            }
            Err(e) => {
                eprintln!("[pebble] {e}");
                1
            }
        },
    }
}
