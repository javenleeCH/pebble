//! ch25：CSV **输入**解析的三方对拍——复杂 CSV（RFC 4180 全特性）。
//!
//! 覆盖：引号内逗号、引号转义 `""`、引号内换行、`""` 空串 vs 裸空 NULL、CRLF 行尾。
//!
//! 这是 ch24 记录的三个输入侧缺口的收口：native 解析器重写为状态机、
//! DuckDB codegen 显式化方言（`auto_detect = false` + `allow_quoted_nulls = false`），
//! 工件版本因此升到 v4。
//!
//! 对拍方式：同一份 CSV、同一程序，三条路径各跑一次 collect，比对归一化后的输出行
//! （null 归一化：DuckDB `-csv` 空串 ≡ native `null`）。

use pebble_driver::{RunOutcome, cmd_build, cmd_run, cmd_run_native};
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

fn data_lines(out: &RunOutcome) -> Vec<String> {
    out.output_summary
        .as_deref()
        .unwrap_or("")
        .lines()
        .skip_while(|l| l.contains("行结果"))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// null 归一化：DuckDB `-csv` 的空串 ≡ native 的 `null`。
/// 注意：这里**不能**把 `""` 与空串混淆——输出侧空串与 null 的区分已由 ch24 的
/// write 对拍覆盖；本测试的输出是 collect 摘要，null 渲染格式两端不同。
fn norm(line: &str) -> String {
    line.split(',')
        .map(|f| {
            let t = f.trim();
            if t.is_empty() || t == "null" {
                "NULL"
            } else {
                t
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn field(name: &str, ty: LockType, optional: bool) -> LockField {
    LockField {
        name: name.into(),
        ty,
        optional,
    }
}

fn read_three_way(tag: &str, csv: &str, fields: Vec<LockField>, program: &str) -> Vec<String> {
    set_repo_cwd();
    let duckdb = match find_duckdb() {
        Some(d) => d,
        None => {
            eprintln!("跳过：未找到 duckdb CLI");
            return vec![];
        }
    };

    let dir = repo().join("target").join("pebble-it-csvin").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let csv_path = dir.join("a.csv");
    // 精确写字节（内嵌换行不能被 PowerShell/编辑器改写）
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

    let src = dir.join("pipeline.pebble");
    std::fs::write(&src, program.replace("{CSV}", &locator)).unwrap();

    let out = dir.join("build");
    cmd_build(&src, &dir, &out, None, None).expect("build");

    let duck = cmd_run(&out, Some(&duckdb), None).expect("DuckDB run");
    assert!(duck.ok, "DuckDB 执行失败: {:?}", duck.output_summary);
    let native = cmd_run_native(&out).expect("native run");
    assert!(native.ok, "native 执行失败: {:?}", native.output_summary);

    let duck_lines: Vec<String> = data_lines(&duck).iter().map(|l| norm(l)).collect();
    let native_lines: Vec<String> = data_lines(&native).iter().map(|l| norm(l)).collect();

    assert_eq!(
        duck_lines, native_lines,
        "DuckDB ≠ 解释器（CSV 输入解析分叉）\n  DuckDB={duck_lines:?}\n  native={native_lines:?}"
    );

    #[cfg(feature = "mlir-jit")]
    {
        let jit = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
        assert!(jit.ok, "JIT 执行失败: {:?}", jit.output_summary);
        let jit_lines: Vec<String> = data_lines(&jit).iter().map(|l| norm(l)).collect();
        assert_eq!(
            duck_lines, jit_lines,
            "DuckDB ≠ 机器码\n  DuckDB={duck_lines:?}\n  JIT={jit_lines:?}"
        );
    }

    eprintln!("--- {tag} ---\n{}", duck_lines.join("\n"));
    duck_lines
}

/// RFC 4180 全特性：逗号 / 转义引号 / 内嵌换行 / 空串 / NULL。
#[test]
fn rfc4180_complex_csv_three_way() {
    let csv = "id,s,n\n\
1,\"has,comma\",10\n\
2,\"has\"\"quote\",20\n\
3,\"has\nnewline\",30\n\
4,\"\",40\n\
5,,50\n\
6,plain,60\n";

    let program = r#"Table("{CSV}") as t
  .select(t.id, t.s, t.n)
  .sort(t.id)
  .collect()
"#;

    let rows = read_three_way(
        "rfc4180",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("s", LockType::Str, true),
            field("n", LockType::I64, false),
        ],
        program,
    );
    if rows.is_empty() {
        return;
    }
    // 注意：含内嵌换行的值在摘要里**跨两行**（data_lines 按 \n 切），
    // 所以不能断言 rows.len()——三方对拍本身（read_three_way 内的断言）
    // 已经保证两边解析一致；这里只断言关键值确实被正确解析出来。
    // 摘要走 CSV 渲染：解析后的 `has"quote` 在摘要里是转义形式 `has""quote`。
    let joined = rows.join("\n");
    assert!(joined.contains("has,comma"), "引号内逗号：{joined}");
    assert!(joined.contains("has\"\"quote"), "转义引号：{joined}");
    assert!(joined.contains("newline"), "内嵌换行的后半：{joined}");
    assert!(joined.contains("6,plain,60"), "普通行：{joined}");
    assert!(joined.contains("4,\"\",40"), "空串渲染成 `\"\"`：{joined}");
}

/// `""` 是空串、裸空是 NULL——用 `is_null` 表达式把区分暴露到输出里。
///
/// 不用 `length()`：`length` 不在 JIT 引擎的表达式子集里（ch19 边界），
/// 而本用例要三方对拍（含机器码）。字段引用 `t.s` 由骨架短路，两端同语义。
#[test]
fn quoted_empty_string_is_not_null_three_way() {
    let csv = "id,s\n1,\"\"\n2,\n3,x\n";

    let program = r#"Table("{CSV}") as t
  .extend({ s_is_null = is_null(t.s) })
  .select(t.id, s_is_null, t.s)
  .sort(t.id)
  .collect()
"#;

    let rows = read_three_way(
        "empty-vs-null",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("s", LockType::Str, true),
        ],
        program,
    );
    if rows.is_empty() {
        return;
    }
    assert_eq!(
        rows,
        vec![
            "1,false,\"\"".to_string(), // "" → 空串：非 null，渲染成 `""`
            "2,true,NULL".to_string(),  // 裸空 → NULL
            "3,false,x".to_string(),
        ],
        "空串与 NULL 必须可区分：{rows:?}"
    );
}

/// CRLF 行尾 + 引号内 CRLF 原样保留。
#[test]
fn crlf_line_endings_three_way() {
    let csv = "id,s\r\n1,\"has,comma\"\r\n2,\"has\r\nnewline\"\r\n3,\r\n";

    let program = r#"Table("{CSV}") as t
  .select(t.id, t.s)
  .sort(t.id)
  .collect()
"#;

    let rows = read_three_way(
        "crlf",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("s", LockType::Str, true),
        ],
        program,
    );
    if rows.is_empty() {
        return;
    }
    // CRLF 行尾不应产生空行；引号内 CRLF 原样保留（值跨两行，摘要按 \n 切）
    let joined = rows.join("\n");
    assert!(joined.contains("has,comma"), "引号内逗号：{joined}");
    assert!(joined.contains("3,NULL"), "第 3 行是 NULL：{joined}");
    assert!(
        !rows.iter().any(|l| l.trim().is_empty()),
        "CRLF 不应产生空行：{rows:?}"
    );
}

/// 引号内逗号 + 后续 filter：解析正确性影响下游算子。
#[test]
fn quoted_comma_survives_filter_three_way() {
    let csv = "id,s,n\n1,\"a,b\",5\n2,\"c,d\",15\n3,plain,25\n";

    let program = r#"Table("{CSV}") as t
  .filter(t.n > 10)
  .select(t.id, t.s, t.n)
  .sort(t.id)
  .collect()
"#;

    let rows = read_three_way(
        "quoted-comma-filter",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("s", LockType::Str, false),
            field("n", LockType::I64, false),
        ],
        program,
    );
    if rows.is_empty() {
        return;
    }
    assert_eq!(rows.len(), 2, "只有 n>10 的两行：{rows:?}");
    assert!(rows[0].contains("c,d"), "引号内逗号必须是字面：{}", rows[0]);
}
