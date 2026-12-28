//! ch24：write 终端硬化——原生执行器与（可选）MLIR JIT 写出的 CSV 必须逐字节一致。
//!
//! 覆盖 CSV 输出规则：null → 裸空、空串 → `""`、逗号/引号/换行加引号且内部引号翻倍、
//! 表头同样转义、行尾 LF、末尾带换行。
//! （原三方对拍的 DuckDB 一翼已随 DuckDB 后端移除；规则由 `pebble-runtime/src/csv_out.rs`
//! 的单元测试与 native/JIT 一致性共同保证。）

use pebble_driver::{cmd_build, cmd_run_native};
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

fn field(name: &str, ty: LockType, optional: bool) -> LockField {
    LockField {
        name: name.into(),
        ty,
        optional,
    }
}

/// 同一程序由解释器与（可选）JIT 执行 write，比对落盘文件。
fn write_and_compare(
    tag: &str,
    csv: &str,
    fields: Vec<LockField>,
    program: &str,
    with_jit: bool,
) -> String {
    set_repo_cwd();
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

    let program = program.replace("{CSV}", &locator).replace(
        "{OUT}",
        &dir.join("out.csv").to_string_lossy().replace('\\', "/"),
    );
    let src = dir.join("pipeline.pebble");
    std::fs::write(&src, program).unwrap();

    let out = dir.join("build");
    cmd_build(&src, &dir, &out, None).expect("build");

    let native = cmd_run_native(&out).expect("native run");
    assert!(native.ok, "native 执行失败: {:?}", native.output_summary);
    let native_text = std::fs::read_to_string(dir.join("out.csv")).expect("native 输出文件");

    #[cfg(feature = "mlir-jit")]
    if with_jit {
        std::fs::remove_file(dir.join("out.csv")).ok();
        let jit = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
        assert!(jit.ok, "JIT 执行失败: {:?}", jit.output_summary);
        let jit_text = std::fs::read_to_string(dir.join("out.csv")).expect("JIT 输出文件");
        assert_eq!(
            native_text, jit_text,
            "native 与机器码写出的文件不一致\n--- native ---\n{native_text}\n--- JIT ---\n{jit_text}"
        );
    }
    #[cfg(not(feature = "mlir-jit"))]
    let _ = with_jit;

    eprintln!("--- {tag} 落盘内容 ---\n{native_text}");
    native_text
}

#[test]
fn write_csv_escaping() {
    let csv = "id,s,i,f,b\n\
1,plain,10,1.5,true\n\
2,\"has,comma\",20,2.0,false\n\
3,,30,0.0,true\n\
4,with space,40,4.5,false\n\
5,dash-_,50,-1.5,true\n";

    // 字符串字面量绑定超出 JIT 表达式子集：只跑 native，输出转义规则由 csv_out 单测覆盖。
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

    let text = write_and_compare(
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
        false,
    );
    // null / 空串 / 引号转义都必须在落盘输出里可区分。
    assert!(text.starts_with("id,s,i,f,b,q,nl,tab,bs,empty\n"), "{text}");
    assert!(
        text.contains("\n3,,30,0.0,true,"),
        "null 渲染为裸空: {text}"
    );
    assert!(text.contains("\"has\"\"quote\""), "{text}");
    assert!(text.contains("\"has\nnewline\""), "{text}");
    assert!(text.ends_with('\n'), "{text}");
}

/// 空结果集：只写表头（+ 末尾换行）。
#[test]
fn write_empty_result() {
    let csv = "id,s\n1,a\n2,b\n";
    let program = r#"Table("{CSV}") as t
  .filter(t.id > 100)
  .select(t.id, t.s)
  .write("{OUT}")
"#;

    let text = write_and_compare(
        "empty",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("s", LockType::Str, false),
        ],
        program,
        true,
    );
    assert_eq!(text, "id,s\n");
}

/// 聚合 + write：验证聚合结果的落盘与 native/JIT 一致。
#[test]
fn write_after_aggregate() {
    let csv = "id,k,v\n1,a,10\n2,a,20\n3,b,30\n4,,40\n";
    let program = r#"Table("{CSV}") as t
  .group_by(t.k)
  .agg(n = count(), total = sum(t.v))
  .select(k, n, total)
  .sort(k)
  .write("{OUT}")
"#;

    let text = write_and_compare(
        "agg",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("k", LockType::Str, true),
            field("v", LockType::I64, false),
        ],
        program,
        true,
    );
    assert!(text.starts_with("k,n,total\n"), "{text}");
    assert!(text.contains("a,2,30\n"), "{text}");
    assert!(text.contains("b,1,30\n"), "{text}");
    assert!(text.contains(",1,40\n"), "{text}");
}
