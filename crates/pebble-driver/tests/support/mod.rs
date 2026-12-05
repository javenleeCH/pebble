//! 集成测试共用的小工具。
//!
//! 目前只有一件事：定位 DuckDB CLI。规则是「默认跳过，但跳过必须能被关掉」——
//! 缺引擎时跳过是为了让本地无依赖也能跑绿，可一旦 CI 也这样，端到端和对拍就会
//! 永远安静地跳过，绿灯是假的。所以提供 `PEBBLE_REQUIRE_DUCKDB=1`：
//! 设置后探测失败直接 panic，把「跳过」变成「失败」。

#![allow(dead_code)] // 每个测试二进制只用到其中一部分

use std::path::PathBuf;

/// 仓库根（`crates/pebble-driver/../..`）。
pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

/// PATH 与 `tools/` 里找 DuckDB CLI。
pub fn find_duckdb() -> Option<PathBuf> {
    let exe = if cfg!(windows) {
        "duckdb.exe"
    } else {
        "duckdb"
    };
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let bundled = repo_root().join("tools").join(exe);
    bundled.is_file().then_some(bundled)
}

/// 需要引擎的测试入口：`None` = 本轮跳过；设置了 `PEBBLE_REQUIRE_DUCKDB` 则直接失败。
pub fn duckdb_or_skip(context: &str) -> Option<PathBuf> {
    match find_duckdb() {
        Some(path) => Some(path),
        None if require_duckdb() => panic!(
            "{context}：PEBBLE_REQUIRE_DUCKDB 已设置，但找不到 duckdb CLI（PATH 或 tools/duckdb）"
        ),
        None => {
            eprintln!("跳过{context}：未找到 duckdb CLI");
            None
        }
    }
}

fn require_duckdb() -> bool {
    std::env::var("PEBBLE_REQUIRE_DUCKDB")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}
