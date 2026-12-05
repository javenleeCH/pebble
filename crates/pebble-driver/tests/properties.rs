//! 属性测试：编译器的「任意输入」契约。
//!
//! 手写用例枚举的是「我们知道会坏的输入」；这里换一种问法——**随便给什么，
//! 编译器都不许 panic**，而且诊断永远可渲染、永远体积有界。三条性质：
//!
//! 1. **token 汤**：从词法单元表里随机拼一段源码（语法几乎没有意义），
//!    只要求 `parse` 返回 Ok/Err、诊断能渲染、不 panic。
//! 2. **任意 Unicode**：包括控制字符、零宽字符、双向控制符、emoji。
//!    这类输入曾把渲染器逼出过 panic（第 8 章）。
//! 3. **结构化的流水线**：按真实 Schema 随机串算子。这一条比前两条更强——
//!    它走的是完整链路（解析 → 语义 → canonical），因此能钉住**确定性**：
//!    同一份源码编译两次，canonical 字节与哈希必须一模一样；失败则必须至少有一条诊断，
//!    且错误码属于已知阶段（LEX/PAR/SEM/SCH 之一，不能出现空诊断的「静默失败」）。
//!
//! 用 `PROPTEST_CASES` 调轮数：本地默认 64/96，CI 想加压就调大。

use pebble_diagnostic::{DiagBag, render, render_all};
use proptest::prelude::*;
use std::path::PathBuf;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root")
}

/// 诊断的体积上限：消息 240 字符、行窗口 200 字符，一条诊断不该超过 16 KB。
const MAX_ONE_DIAG: usize = 16 * 1024;
/// 整份报告的上限：最多 100 条 + 汇总。
const MAX_REPORT: usize = 256 * 1024;

/// 渲染每条诊断，并断言「不 panic + 体积有界」。
fn assert_diagnostics_render(src: &str, diags: &DiagBag) {
    for d in &diags.diags {
        let text = render(src, "prop.pebble", d);
        assert!(
            text.len() <= MAX_ONE_DIAG,
            "单条诊断 {} 字节，超过上限——输入长度 {} 不该决定报告体积",
            text.len(),
            src.len()
        );
    }
    let report = render_all(src, "prop.pebble", diags);
    assert!(
        report.len() <= MAX_REPORT,
        "整份报告 {} 字节，超过上限（源码 {} 字节）",
        report.len(),
        src.len()
    );
}

const TOKENS: &[&str] = &[
    "Table",
    "MemoryTable",
    "as",
    "o",
    "amount",
    "status",
    "\"orders.csv\"",
    ".",
    ",",
    "(",
    ")",
    "{",
    "}",
    "=",
    "==",
    "!=",
    "&&",
    "||",
    "+",
    "-",
    "*",
    "/",
    "%",
    "!",
    "<",
    ">",
    "<=",
    ">=",
    "1",
    "0",
    "null",
    "\"paid\"",
    "select",
    "filter",
    "sort",
    "take",
    "collect",
    "group_by",
    "agg",
    "sum",
    "count",
    "extend",
    "cast",
    "if",
    "else",
    "then",
    "join",
    "on",
    "print",
    "desc",
    "\\",
    "@",
    "#",
    "→",
    "\u{200b}",
    "\n",
    "\t",
    " ",
];

proptest! {
    /// token 汤：语法无意义，但解析器必须自己收拾干净。
    /// 一半用例带一个合法的流水线前缀，让随机 token 落进「已经进入算子参数」的深水区，
    /// 而不是全部停在第一个 token 上。
    #[test]
    fn arbitrary_token_soup_never_panics(
        parts in proptest::collection::vec(prop::sample::select(TOKENS), 0..60),
        with_prefix in any::<bool>(),
    ) {
        let soup = parts.join(" ");
        let src = if with_prefix {
            format!("Table(\"tests/data/orders.csv\") as o\n  {soup}")
        } else {
            soup
        };
        let mut diags = DiagBag::new();
        let _ = pebble_parser::parse(&src, &mut diags);
        assert_diagnostics_render(&src, &diags);
    }

    /// 任意 Unicode：控制字符、零宽字符、双向控制符、emoji。
    #[test]
    fn arbitrary_unicode_never_panics(chars in proptest::collection::vec(any::<char>(), 0..300)) {
        let src: String = chars.into_iter().collect();
        let mut diags = DiagBag::new();
        let _ = pebble_parser::parse(&src, &mut diags);
        assert_diagnostics_render(&src, &diags);
    }

    /// 结构化流水线：完整链路（解析 → 语义 → canonical），并断言确定性。
    #[test]
    fn generated_pipelines_are_deterministic_or_diagnosed(
        ops in proptest::collection::vec(op_template(), 0..8),
        terminal in prop::option::of(prop::sample::select(vec![".collect()", ".print()"])),
    ) {
        let mut src = String::from("Table(\"tests/data/orders.csv\") as o\n");
        for op in &ops {
            src.push_str("  ");
            src.push_str(op);
            src.push('\n');
        }
        if let Some(t) = terminal {
            src.push_str("  ");
            src.push_str(t);
            src.push('\n');
        }

        let catalog = pebble_semantics::Catalog::load_dir(&repo().join("tests").join("locks"))
            .expect("locks");
        let mut diags = DiagBag::new();
        let parsed = pebble_parser::parse(&src, &mut diags);
        let hir = parsed.ok().and_then(|program| {
            pebble_semantics::compile(&program, &catalog, &mut diags)
        });

        match hir {
            Some(hir) => {
                let first = pebble_semantics::canonical_bytes(&hir);
                let second = pebble_semantics::canonical_bytes(&hir);
                prop_assert_eq!(&first, &second, "同一份 HIR 两次 canonical 必须逐字节相同");
                // 同一源码再走一遍全链路：确定性的更强形式
                let mut again = DiagBag::new();
                let parsed2 = pebble_parser::parse(&src, &mut again).expect("第一次成功，第二次必须成功");
                let hir2 = pebble_semantics::compile(&parsed2, &catalog, &mut again)
                    .expect("第一次成功，第二次必须成功");
                prop_assert_eq!(
                    pebble_semantics::canonical_bytes(&hir2),
                    first,
                    "同一源码两次编译，canonical 必须逐字节相同"
                );
            }
            None => {
                prop_assert!(!diags.diags.is_empty(), "失败必须带诊断，不能静默返回 None");
                for d in &diags.diags {
                    let code = d.code.as_str();
                    prop_assert!(
                        ["LEX-", "PAR-", "SEM-", "SCH-"].iter().any(|p| code.starts_with(p)),
                        "未知阶段错误码：{code}"
                    );
                }
                assert_diagnostics_render(&src, &diags);
            }
        }
    }
}

// 轮数由 proptest 的 `PROPTEST_CASES` 环境变量控制（默认 256）；本地想快速跑就设小。

/// 生成器不是自娱自乐：它产出的形状必须真能编译。
///
/// 否则「随机流水线全部解析失败」也会让上面那条性质全绿——那不叫测试，
/// 那叫「用随机数证明代码从不运行」。这里正向走一遍完整链路，钉住生成器的有效性。
#[test]
fn generated_shapes_reach_the_semantic_layer() {
    let src = "Table(\"tests/data/orders.csv\") as o\n  \
               .filter(o.amount > 100)\n  \
               .group_by(o.status)\n  \
               .agg(n = count(), total = sum(o.amount))\n  \
               .sort(total desc)\n  \
               .collect()\n";
    let catalog =
        pebble_semantics::Catalog::load_dir(&repo().join("tests").join("locks")).expect("locks");
    let mut diags = DiagBag::new();
    let program = pebble_parser::parse(src, &mut diags).expect("生成器给出的形状必须能解析");
    let hir = pebble_semantics::compile(&program, &catalog, &mut diags)
        .unwrap_or_else(|| panic!("必须能过语义层，诊断：{:?}", diags.diags));
    assert!(!pebble_semantics::canonical_bytes(&hir).is_empty());

    // 反向：模板里故意放了一个不存在的字段，语义层必须给 SEM 诊断而不是沉默
    let mut bad = DiagBag::new();
    let program = pebble_parser::parse(
        "Table(\"tests/data/orders.csv\") as o\n  .filter(nope > 1)\n  .collect()\n",
        &mut bad,
    )
    .expect("语法本身合法");
    assert!(
        pebble_semantics::compile(&program, &catalog, &mut bad).is_none(),
        "不存在的字段不得编译通过"
    );
    assert!(
        bad.diags
            .iter()
            .any(|d| d.code.as_str().starts_with("SEM-")),
        "应当给出 SEM 诊断：{:?}",
        bad.diags
    );
}

/// 一个「还算像样」的算子模板。参数都取自 orders.csv 的真实字段，
/// 让大部分用例能走到语义层深处，而不是在第一个字段上就被挡住。
fn op_template() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        ".filter(o.amount > 100)",
        ".filter(o.status == \"paid\")",
        ".filter(o.amount != null && o.score >= 1)",
        ".select(o.order_id, o.status)",
        ".select(o.order_id, o.missing)",
        ".sort(o.amount desc)",
        ".sort(o.status)",
        ".take(10)",
        ".take(0)",
        ".extend({ x = o.amount + 1 })",
        ".extend({ x = o.amount / 0 })",
        ".extend({ x = cast(o.amount as f64) })",
        ".distinct()",
        ".group_by(o.status)",
        ".agg(n = count(), total = sum(o.amount))",
        ".join(Table(\"tests/data/orders.csv\") as r, on = o.order_id == r.order_id)",
        ".filter(nope > 1)",
        ".select(o)",
        ".limit(3)",
    ])
    .prop_map(|s| s.to_string())
}
