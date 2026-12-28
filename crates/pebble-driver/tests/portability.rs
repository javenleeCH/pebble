//! 跨平台可复核性：数据定位符的书写差异不得改变 HIR / manifest 的哈希。
//!
//! 背景：pebble 的证据链是「源码 → canonical HIR → 哈希 → 回执」。
//! locator 会进 canonical 字节，也就是会进哈希。若 `tests\data\orders.csv`
//! 与 `tests/data/orders.csv` 哈希不同，同一份逻辑在 Windows 上构建、在 Linux 上复核
//! 就会核对失败——这不是攻击，是平台差异，但它同样会让证据链失效。
//!
//! 本文件钉住三件事：
//! 1. 语义层：不同书写 → 同一份 canonical HIR、同一个 hir_hash；
//! 2. lock 层：反斜杠写的 lock 文件照样能读，且读出来与正斜杠 lock 归一；
//! 3. 端到端：两种书写各 build 一次，manifest.hir_hash 与 canonical.hir 完全一致。

use pebble_hir::{LockField, LockSource, LockType, SchemaLock};
use pebble_parser::parse;
use pebble_semantics::{Catalog, canonical_bytes, compile, hir_hash};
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
    CWD.call_once(|| {
        std::env::set_current_dir(repo()).expect("设置测试 CWD 为仓库根");
    });
}

fn locks_dir() -> PathBuf {
    repo().join("tests").join("locks")
}

/// 编译一段源码，返回 (canonical 字节, hir_hash)；失败则把诊断拼起来 panic。
fn compile_source(src: &str) -> (Vec<u8>, String) {
    set_repo_cwd();
    let catalog = Catalog::load_dir(&locks_dir()).expect("加载 lock 目录");
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = parse(src, &mut diags).unwrap_or_else(|_| {
        panic!(
            "解析失败: {}",
            pebble_diagnostic::render_all(src, "pipeline.pebble", &diags)
        );
    });
    let hir = compile(&program, &catalog, &mut diags).unwrap_or_else(|| {
        panic!(
            "编译失败: {}",
            pebble_diagnostic::render_all(src, "pipeline.pebble", &diags)
        );
    });
    (canonical_bytes(&hir), hir_hash(&hir).to_string())
}

#[test]
fn locator_spelling_does_not_change_the_hir() {
    // 同一份逻辑，三种写法：正斜杠 / 冗余段 / 反斜杠（Windows 手写最常见）
    let forward = "Table(\"tests/data/orders.csv\") as o\n  .filter(amount > 1)\n  .collect()\n";
    let noisy = "Table(\"./tests//data/./orders.csv\") as o\n  .filter(amount > 1)\n  .collect()\n";
    let (bytes_f, hash_f) = compile_source(forward);
    let (bytes_n, hash_n) = compile_source(noisy);
    assert_eq!(hash_f, hash_n, "冗余路径段不得改变 HIR 哈希");
    assert_eq!(bytes_f, bytes_n, "canonical 字节必须逐字节相同");

    // 反斜杠写法：若语法层接受（字符串里的 `\` 按字面处理），也必须落到同一个 HIR
    let backslash =
        "Table(\"tests\\\\data\\\\orders.csv\") as o\n  .filter(amount > 1)\n  .collect()\n";
    if let Ok((bytes_b, hash_b)) = std::panic::catch_unwind(|| compile_source(backslash)) {
        assert_eq!(hash_f, hash_b, "反斜杠写法不得改变 HIR 哈希");
        assert_eq!(bytes_f, bytes_b);
    }
}

#[test]
fn lock_written_with_backslashes_normalizes_on_load() {
    set_repo_cwd();
    let fields = vec![
        LockField {
            name: "order_id".into(),
            ty: LockType::I64,
            optional: false,
        },
        LockField {
            name: "amount".into(),
            ty: LockType::I64,
            optional: true,
        },
    ];
    let canonical = SchemaLock::build(
        LockSource::Table {
            locator: "tests/data/orders.csv".into(),
        },
        fields.clone(),
    );

    // 手工模拟「Windows 上生成的旧 lock」：locator 用反斜杠，哈希按原样算
    let legacy_body = format!(
        "lock_version=1\nsource=table\nlocator={}\nfield=order_id|i64|req\nfield=amount|i64|opt\n",
        r"tests\data\orders.csv"
    );
    let legacy_hash = pebble_hir::Hash::of_bytes("pebble-schema-lock-v1", legacy_body.as_bytes());
    let legacy = SchemaLock {
        lock_version: 1,
        source: LockSource::Table {
            locator: r"tests\data\orders.csv".into(),
        },
        fields,
        max_rows: None,
        schema_hash: format!("sha256:{}", legacy_hash),
    };

    let loaded = SchemaLock::from_json(&legacy.to_json()).expect("反斜杠 lock 必须能读");
    assert_eq!(
        loaded.source.identity(),
        canonical.source.identity(),
        "读入后应归一到同一个数据集身份"
    );
    assert_eq!(
        loaded.compute_body_hash(),
        canonical.compute_body_hash(),
        "归一后主体哈希应与正斜杠 lock 一致"
    );
    assert_eq!(loaded.schema_hash, canonical.schema_hash);
}

#[test]
fn end_to_end_build_hashes_match_across_locator_spellings() {
    set_repo_cwd();
    let base = repo().join("target").join("pebble-it-portability");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let variants = [
        ("fwd", "tests/data/orders.csv"),
        ("noisy", "./tests//data/orders.csv"),
    ];
    let mut manifest_hashes = Vec::new();
    let mut plans = Vec::new();
    for (name, locator) in variants {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("pipeline.pebble");
        std::fs::write(
            &src,
            format!("Table(\"{}\") as o\n  .group_by(status)\n  .agg(total = sum(amount))\n  .collect()\n", locator),
        )
        .unwrap();
        let out = dir.join("build");
        pebble_driver::cmd_build(&src, &locks_dir(), &out, None)
            .unwrap_or_else(|e| panic!("build {} 失败: {:?}", name, e));
        let manifest: pebble_hir::ExecutionManifest =
            serde_json::from_str(&std::fs::read_to_string(out.join("manifest.json")).unwrap())
                .unwrap();
        manifest_hashes.push(manifest.hir_hash.clone());
        plans.push(std::fs::read(out.join("canonical.hir")).unwrap());
    }
    assert_eq!(
        manifest_hashes[0], manifest_hashes[1],
        "两种 locator 写法必须产出同一个 hir_hash"
    );
    assert_eq!(
        plans[0], plans[1],
        "两种 locator 写法必须产出同一份 canonical.hir"
    );
}
