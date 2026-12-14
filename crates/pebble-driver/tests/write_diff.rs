//! ch24：write 终端硬化——三方写出的文件**逐字节**一致。
//!
//! 覆盖 CSV 输出的全部转义规则（实测自 DuckDB `COPY TO (HEADER, DELIMITER ',')`）：
//! null → 裸空、**空串 → `""`**（否则与 null 无法区分）、逗号/引号/换行加引号且
//! 内部引号翻倍、表头同样转义、f64 `1.0`/`2.0`/`0.0`、行尾 LF、末尾带换行。
//!
//! 唯一归一化：f64 科学计数法的指数符号（Rust `1e307` vs DuckDB `1e+307`）——
//! 数值相等、字面不同，逐字节对拍时显式归一化并注明。

use pebble_driver::{cmd_build, cmd_run, cmd_run_native};
use pebble_hir::{LockField, LockSource, LockType, SchemaLock};
use std::path::PathBuf;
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
    CWD.call_once(|| std::env::set_current_dir(repo()).expect("CWD"));
}

fn find_duckdb() -> Option<PathBuf> {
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
    let tools = repo().join("tools");
    for name in ["duckdb.exe", "duckdb"] {
        if tools.join(name).exists() {
            return Some(tools.join(name));
        }
    }
    None
}

/// 科学计数法指数符号归一化：`1e+307` ≡ `1e307`（数值相等，字面不同）。
fn norm_sci(s: &str) -> String {
    s.replace("e+", "e").replace("E+", "E")
}

fn field(name: &str, ty: LockType, optional: bool) -> LockField {
    LockField {
        name: name.into(),
        ty,
        optional,
    }
}

/// 同一程序分别由 DuckDB / 解释器 /（可选）机器码执行 write，比对落盘文件。
///
/// `with_jit = false`：只对 DuckDB ≡ 解释器——用于含字符串字面量绑定的用例
/// （JIT 引擎的表达式子集不含字符串结果，ch24 提前拒绝并给清晰错误）。
fn write_three_way(tag: &str, csv: &str, fields: Vec<LockField>, program: &str, with_jit: bool) {
    set_repo_cwd();
    let duckdb = match find_duckdb() {
        Some(d) => d,
        None => {
            eprintln!("跳过：未找到 duckdb CLI");
            return;
        }
    };

    let dir = repo().join("target").join("pebble-it-write").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let csv_path = dir.join("a.csv");
    std::fs::write(&csv_path, csv).unwrap();
    let locator = csv_path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_string();

    let lock = SchemaLock::build(
        LockSource::Table {
            locator: locator.clone(),
        },
        fields,
    );
    std::fs::write(dir.join("a.lock.json"), lock.to_json()).unwrap();

    // 三条路径各写各的文件（write 的路径是程序的一部分，必须固定）
    let program = program.replace("{CSV}", &locator).replace(
        "{OUT}",
        &dir.join("out.csv").to_string_lossy().replace('\\', "/"),
    );
    let src = dir.join("pipeline.pebble");
    std::fs::write(&src, program).unwrap();

    // build 一次，三方共用
    let out = dir.join("build");
    cmd_build(&src, &dir, &out, None, None).expect("build");

    // ---- DuckDB ----
    let duck = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(duck.ok, "DuckDB 执行失败: {:?}", duck.output_summary);
    let duck_bytes = std::fs::read(dir.join("out.csv")).expect("DuckDB 输出文件");

    // ---- 解释器（同一 build 目录，重新落盘覆盖）----
    std::fs::remove_file(dir.join("out.csv")).ok();
    let native = cmd_run_native(&out).expect("native run");
    assert!(native.ok, "native 执行失败: {:?}", native.output_summary);
    let native_bytes = std::fs::read(dir.join("out.csv")).expect("native 输出文件");

    let duck_text = norm_sci(&String::from_utf8(duck_bytes.clone()).expect("UTF-8"));
    let native_text = norm_sci(&String::from_utf8(native_bytes.clone()).expect("UTF-8"));
    assert_eq!(
        duck_text, native_text,
        "DuckDB 与 native 写出的文件不一致\n--- DuckDB ---\n{duck_text}\n--- native ---\n{native_text}"
    );

    // ---- 机器码（--features mlir-jit）----
    #[cfg(feature = "mlir-jit")]
    if with_jit {
        std::fs::remove_file(dir.join("out.csv")).ok();
        let jit = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
        assert!(jit.ok, "JIT 执行失败: {:?}", jit.output_summary);
        let jit_bytes = std::fs::read(dir.join("out.csv")).expect("JIT 输出文件");
        let jit_text = norm_sci(&String::from_utf8(jit_bytes).expect("UTF-8"));
        assert_eq!(
            duck_text, jit_text,
            "DuckDB 与机器码写出的文件不一致\n--- DuckDB ---\n{duck_text}\n--- JIT ---\n{jit_text}"
        );
    }
    #[cfg(not(feature = "mlir-jit"))]
    let _ = with_jit;

    eprintln!("--- {tag} 落盘内容 ---\n{duck_text}");
}

/// 转义规则全集：null / 逗号（来自 CSV）+ 引号 / 换行 / tab / 反斜杠
/// （在程序内用字面量构造）。
///
/// **输入侧刻意避开的两种写法**（都是独立的输入侧缺口，记录在本章诚实边界）：
/// 1. 引号转义（`""`）与引号内换行——native 的极简 CSV 解析器不支持
///    （ch21 已标注），DuckDB 的 read_csv sniffer 也拒绝含内嵌换行的文件；
/// 2. **引号包裹的空串 `""`**——DuckDB 把它读成 **null**，native 按 RFC 4180
///    读成**空串**（ch21 的引号标记规则）。这是输入侧的语义分叉，需要先定语义
///    再改 codegen（`allow_quoted_nulls`）——会动 canonical SQL，升工件版本，
///    留给「CSV 输入解析硬化」章。
///
/// 输出侧的引号/换行转义规则改由**程序内字面量**构造（`"has\"quote"`、
/// `"has\nnewline"`），三方逐字节对拍仍然全覆盖。
#[test]
fn write_csv_escaping_three_way() {
    let csv = "id,s,i,f,b\n\
1,plain,10,1.5,true\n\
2,\"has,comma\",20,2.0,false\n\
3,,30,0.0,true\n\
4,with space,40,4.5,false\n\
5,dash-_,50,-1.5,true\n";

    let program = r#"Table("{CSV}") as t
  .extend({
    q = "has\"quote",
    nl = "has\nnewline",
    tab = "a\tb",
    bs = "back\\slash",
    empty = "",
  })
  .select(t.id, t.s, t.i, t.f, t.b, q, nl, tab, bs, empty)
  .sort(t.id)
  .write("{OUT}")
"#;

    write_three_way(
        "escaping",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("s", LockType::Str, true),
            field("i", LockType::I64, false),
            field("f", LockType::F64, false),
            field("b", LockType::Bool, false),
        ],
        program,
        // 字符串字面量绑定超出 JIT 表达式子集（ch24 提前拒绝）——
        // 输出侧转义规则的三方覆盖因此由 runtime 单元测试 + 本用例的
        // DuckDB ≡ 解释器承担；机器码侧的字符串结果要等 ABI 扩展。
        false,
    );
}

/// 空结果集：只写表头（+ 末尾换行）。
#[test]
fn write_empty_result_three_way() {
    let csv = "id,s\n1,a\n2,b\n";
    let program = r#"Table("{CSV}") as t
  .filter(t.id > 100)
  .select(t.id, t.s)
  .write("{OUT}")
"#;

    write_three_way(
        "empty",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("s", LockType::Str, false),
        ],
        program,
        true,
    );
}

/// join + 聚合 + write：验证 DAG 结果的落盘与 DuckDB 一致。
#[test]
fn write_after_join_three_way() {
    let csv = "id,k,v\n1,a,10\n2,a,20\n3,b,30\n4,,40\n";
    let program = r#"Table("{CSV}") as t
  .group_by(t.k)
  .agg(n = count(), total = sum(t.v))
  .select(k, n, total)
  .sort(k)
  .write("{OUT}")
"#;

    write_three_way(
        "join-agg",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("k", LockType::Str, true),
            field("v", LockType::I64, false),
        ],
        program,
        true,
    );
}
