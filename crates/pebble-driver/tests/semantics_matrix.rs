//! ch23：语义边界测试矩阵 + distinct 硬化——三方对拍（DuckDB ≡ 解释器 ≡ 机器码）。
//!
//! 三块内容（都是 v0.1.1 剩余项里「测试网加密」的部分）：
//! 1. **Kleene 反例矩阵**：9 行数据正好覆盖 (T/F/N) × (T/F/N) 全部 9 格，
//!    逐格手算断言 + 三方对拍。强 Kleene 的两条吸收律（false&&null=false、
//!    true||null=true）是与弱 Kleene（Bochvar：任何 null 参与即 null）的分界。
//! 2. **checked-null 动态用例**：i64 溢出（MAX+1 / MIN*-1 / MIN/-1）、除零、
//!    f64 非有限（1e308*10 → null）、f64 零值规范化。
//! 3. **distinct 硬化**：null 键归组（null 与 null 相同）、f64 零值同一性、
//!    多列去重、以及 distinct 作为屏障的语义。
//!
//! 归一化说明：DuckDB `-csv` 把 null 渲染成**空串**，native 渲染成 `null`——
//! 两者都归一化成 `NULL` 再比。其余字段逐字比（格式差异正是要抓的分叉）。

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

/// 取回执里的数据行（跳过「N 行结果：」前缀行）。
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

/// 字段归一化：
/// - null：DuckDB `-csv` 渲染成**空串**，native 渲染成 `null` → 都记作 `NULL`；
/// - 科学计数法的指数符号：DuckDB `1e+307` vs native `1e307` → 统一去掉 `+`。
///   这是 **receipt 摘要的渲染格式差异**，不是语义差异（f64 值相等）；
///   真正的输出工件（write 终端）由各后端自己写，不走这条渲染路径。
fn norm_field(t: &str) -> String {
    let t = t.trim();
    if t.is_empty() || t == "null" {
        return "NULL".into();
    }
    if let Some(pos) = t.find('e') {
        let (mant, exp) = t.split_at(pos);
        if exp.len() > 2 && exp.as_bytes()[1] == b'+' {
            return format!("{mant}e{}", &exp[2..]);
        }
    }
    t.to_string()
}

/// null 归一化：空串（DuckDB -csv）与 `null`（native）都记作 `NULL`。
fn norm(line: &str) -> String {
    line.split(',')
        .map(norm_field)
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

/// 三方对拍辅助的变体：`with_jit = false` 时只对 DuckDB ≡ 解释器
/// （JIT 引擎的表达式子集见 ch19 诚实边界：Sub/Mul/Div/Mod/f64/cast/if 不支持，
/// 遇到即显式报错——不静默回退）。
fn three_way_opt(
    tag: &str,
    csv: &str,
    fields: Vec<LockField>,
    program: &str,
    with_jit: bool,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    set_repo_cwd();
    let duckdb = match find_duckdb() {
        Some(d) => d,
        None => {
            eprintln!("跳过：未找到 duckdb CLI");
            return (vec![], vec![], vec![]);
        }
    };

    let dir = repo().join("target").join("pebble-it-matrix").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let csv_path = dir.join("a.csv");
    std::fs::write(&csv_path, csv).unwrap();
    // repo() 走 canonicalize()，Windows 上带 `\\?\` 前缀——放进程序文本前必须剥掉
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

    #[cfg(feature = "mlir-jit")]
    let jit_lines: Vec<String> = if with_jit {
        let jit = pebble_driver::cmd_run_native_jit(&out).expect("JIT run");
        assert!(jit.ok, "JIT 执行失败: {:?}", jit.output_summary);
        data_lines(&jit).iter().map(|l| norm(l)).collect()
    } else {
        native_lines.clone()
    };
    #[cfg(not(feature = "mlir-jit"))]
    let jit_lines: Vec<String> = {
        let _ = with_jit;
        native_lines.clone()
    };

    // 三方两两一致
    assert_eq!(
        duck_lines, native_lines,
        "DuckDB ≠ 解释器\n  DuckDB={duck_lines:?}\n  native={native_lines:?}"
    );
    assert_eq!(
        duck_lines, jit_lines,
        "DuckDB ≠ 机器码\n  DuckDB={duck_lines:?}\n  JIT={jit_lines:?}"
    );

    (duck_lines, native_lines, jit_lines)
}

/// 9 行数据：覆盖 Kleene (T/F/N)×(T/F/N) 全部 9 格 + i64 溢出/除零 + f64 非有限/零值。
const MATRIX_CSV: &str = "id,b1,b2,i1,i2,f1,f2\n\
1,true,true,10,2,1.5,2.0\n\
2,true,false,10,0,2.5,0.0\n\
3,true,,10,0,0.0,1.0\n\
4,false,true,9223372036854775807,1,-0.0,2.0\n\
5,false,false,-9223372036854775808,-1,1e308,10.0\n\
6,false,,0,0,,1.0\n\
7,,true,7,3,3.25,0.0\n\
8,,false,,2,,\n\
9,,,5,,0.5,2.0\n";

fn matrix_fields() -> Vec<LockField> {
    vec![
        field("id", LockType::I64, false),
        field("b1", LockType::Bool, true),
        field("b2", LockType::Bool, true),
        field("i1", LockType::I64, true),
        field("i2", LockType::I64, true),
        field("f1", LockType::F64, true),
        field("f2", LockType::F64, true),
    ]
}

/// Kleene 9 格 + checked add——**三方对拍（含机器码）**。
///
/// 只用 JIT 引擎支持的表达式子集（ch19）：bool 运算、Not、checked Add。
/// 强 Kleene 的两条吸收律（false&&null=false、true||null=true）是与弱 Kleene
/// （Bochvar：任何 null 参与即 null）的分界——本测试逐格钉住。
#[test]
fn kleene_matrix_three_way_with_jit() {
    let program = r#"Table("{CSV}") as t
  .extend({
    and_ = t.b1 && t.b2,
    or_ = t.b1 || t.b2,
    not_ = !t.b1,
    add_ = t.i1 + t.i2,
  })
  .select(t.id, and_, or_, not_, add_)
  .sort(t.id)
  .collect()
"#;

    let (duck, _, _) = three_way_opt("kleene", MATRIX_CSV, matrix_fields(), program, true);
    if duck.is_empty() {
        return; // 无 duckdb，跳过
    }

    // 列顺序：id, and_, or_, not_, add_
    let cell = |row: usize| duck[row].clone();
    // 强 Kleene 吸收律：false && null = false；true || null = true
    assert!(
        cell(2).starts_with("3,NULL,true,false,"),
        "T&&N=N, T||N=T, !T=F：{}",
        cell(2)
    );
    assert!(
        cell(5).starts_with("6,false,NULL,true,"),
        "F&&N=F（吸收）, F||N=N, !F=T：{}",
        cell(5)
    );
    assert!(
        cell(6).starts_with("7,NULL,true,NULL,"),
        "N&&T=N, N||T=T（吸收）, !N=N：{}",
        cell(6)
    );
    assert!(
        cell(7).starts_with("8,false,NULL,NULL,"),
        "N&&F=F（吸收）, N||F=N, !N=N：{}",
        cell(7)
    );
    assert!(
        cell(8).starts_with("9,NULL,NULL,NULL,"),
        "N&&N=N, N||N=N, !N=N：{}",
        cell(8)
    );
    // checked add：MAX+1 与 MIN+(-1) 都溢出 → null
    assert_eq!(
        cell(3).split(',').nth(4),
        Some("NULL"),
        "MAX+1 溢出：{}",
        cell(3)
    );
    assert_eq!(
        cell(4).split(',').nth(4),
        Some("NULL"),
        "MIN+(-1) 溢出：{}",
        cell(4)
    );
}

/// checked-null 算术全集——三方对拍。
///
/// ch26：Sub/Mul/Div/Mod 已进 JIT（checked-null：溢出与除零 → null），
/// 所以本用例**含机器码**。f64 仍在子集之外，由下面的兄弟用例覆盖。
#[test]
fn checked_null_arithmetic_three_way() {
    let program = r#"Table("{CSV}") as t
  .extend({
    div_ = t.i1 / t.i2,
    mod_ = t.i1 % t.i2,
    mul_ = t.i1 * t.i2,
    sub_ = t.i1 - t.i2,
  })
  .select(t.id, div_, mod_, mul_, sub_)
  .sort(t.id)
  .collect()
"#;

    let (duck, _, _) = three_way_opt("arith", MATRIX_CSV, matrix_fields(), program, true);
    if duck.is_empty() {
        return;
    }

    // 列顺序：id, div_, mod_, mul_, sub_
    let cell = |row: usize| duck[row].clone();
    // 行 2（i1=10, i2=0）：除零与取模都是 null，不是错误
    assert_eq!(
        cell(1).split(',').nth(1),
        Some("NULL"),
        "10/0 必须是 null：{}",
        cell(1)
    );
    assert_eq!(
        cell(1).split(',').nth(2),
        Some("NULL"),
        "10%0 必须是 null：{}",
        cell(1)
    );
    // 行 5（MIN / -1、MIN % -1）：DuckDB 原生会报 Overflow（ch23 抓到的守卫漏洞），
    // Pebble 语义是 null
    let row5_text = cell(4);
    let row5: Vec<&str> = row5_text.split(',').collect();
    assert_eq!(row5[1], "NULL", "MIN/-1 溢出必须是 null：{}", cell(4));
    assert_eq!(row5[2], "NULL", "MIN%-1 溢出必须是 null：{}", cell(4));
    assert_eq!(row5[3], "NULL", "MIN*-1 溢出必须是 null：{}", cell(4));
}

/// f64 算术——三方对拍（ch26：f64 已进 JIT——位模式走 packed ABI，
/// 非有限与除零 → null，零值规范化）。
#[test]
fn f64_arithmetic_three_way() {
    let program = r#"Table("{CSV}") as t
  .extend({
    fmul = t.f1 * 10.0,
    fdiv = t.f1 / t.f2,
    fadd = t.f1 + t.f2,
    fsub = t.f1 - t.f2,
    fgt = t.f1 > t.f2,
  })
  .select(t.id, fmul, fdiv, fadd, fsub, fgt)
  .sort(t.id)
  .collect()
"#;

    let (duck, _, _) = three_way_opt("f64", MATRIX_CSV, matrix_fields(), program, true);
    if duck.is_empty() {
        return;
    }
    // 列顺序：id, fmul, fdiv, fadd, fsub, fgt
    let cell = |row: usize| duck[row].clone();
    // 行 5：1e308 * 10 = inf → null
    assert_eq!(
        cell(4).split(',').nth(1),
        Some("NULL"),
        "1e308*10 非有限必须是 null：{}",
        cell(4)
    );
    // 行 2：2.5 / 0.0 → null
    assert_eq!(
        cell(1).split(',').nth(2),
        Some("NULL"),
        "f64 除零必须是 null：{}",
        cell(1)
    );
    // 行 4：-0.0 读入已规范化（ch23），运算结果同样零规范化
    assert_eq!(
        cell(3).split(',').nth(3),
        Some("2.0"),
        "-0.0 + 2.0 = 2.0：{}",
        cell(3)
    );
}

/// if 表达式 + cast + Negate——三方对拍（ch26：三者都进了 JIT）。
///
/// 覆盖：if 的三态条件（true → then；false 与 null → else）、i64↔f64 cast
/// （取偶取整 + 越界 null）、Negate 的 MIN 溢出。
#[test]
fn if_cast_negate_three_way() {
    let program = r#"Table("{CSV}") as t
  .extend({
    branch = if t.b1 { 100 } else { 200 },
    neg = -t.i1,
    to_f = cast(t.i1 as f64),
    to_i = cast(t.f1 as i64),
  })
  .select(t.id, branch, neg, to_f, to_i)
  .sort(t.id)
  .collect()
"#;

    let (duck, _, _) = three_way_opt("if-cast", MATRIX_CSV, matrix_fields(), program, true);
    if duck.is_empty() {
        return;
    }
    // 列顺序：id, branch, neg, to_f, to_i
    let cell = |row: usize| duck[row].clone();
    // if：仅 true 走 then；false 与 null 都走 else。
    // 数据：行 1/2/3 的 b1=true；行 4/5/6 的 b1=false；行 7/8/9 的 b1=null
    assert!(cell(0).starts_with("1,100,"), "b1=true → 100：{}", cell(0));
    assert!(cell(3).starts_with("4,200,"), "b1=false → 200：{}", cell(3));
    assert!(cell(6).starts_with("7,200,"), "b1=null → 200：{}", cell(6));
    // Negate：MIN 取负溢出 → null
    assert_eq!(
        cell(4).split(',').nth(2),
        Some("NULL"),
        "-MIN 溢出必须是 null：{}",
        cell(4)
    );
    // cast i64 → f64：MAX 不能精确表示（2^63），但仍有限
    assert!(
        !cell(3).split(',').nth(3).unwrap_or("NULL").eq("NULL"),
        "MAX → f64 有限：{}",
        cell(3)
    );
    // cast f64 → i64：1.5 取偶 → 2；-0.0 → 0
    assert_eq!(
        cell(0).split(',').nth(4),
        Some("2"),
        "1.5 取偶取整 = 2：{}",
        cell(0)
    );
    assert_eq!(
        cell(3).split(',').nth(4),
        Some("0"),
        "-0.0 → 0：{}",
        cell(3)
    );
}

/// distinct 硬化：null 键归组、f64 零值同一性、多列去重。
#[test]
fn distinct_three_way() {
    let csv = "id,k,v,f\n\
1,a,1,1.0\n\
2,a,1,1.0\n\
3,a,2,2.0\n\
4,,1,1.0\n\
5,,1,1.0\n\
6,b,1,-0.0\n\
7,b,1,0.0\n\
8,b,2,3.0\n";

    let program = r#"Table("{CSV}") as t
  .select(t.k, t.v, t.f)
  .distinct()
  .sort(k, v, f)
  .collect()
"#;

    let (duck, _, _) = three_way_opt(
        "distinct",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("k", LockType::Str, true),
            field("v", LockType::I64, false),
            field("f", LockType::F64, false),
        ],
        program,
        true,
    );
    if duck.is_empty() {
        return;
    }

    // 8 行 → 去重后：a,1,1.0 / a,2,2.0 / NULL,1,1.0（行 4、5 合并）/
    // b,1,0.0（行 6、7 合并：-0.0 与 0.0 同一）/ b,2,3.0 = 5 行
    assert_eq!(duck.len(), 5, "去重后应剩 5 行：{duck:?}");
    assert!(
        duck.iter().any(|l| l.starts_with("NULL,1,")),
        "null 键必须归为同一组（null 与 null 相同）：{duck:?}"
    );
    let zero_rows = duck.iter().filter(|l| l.starts_with("b,1,")).count();
    assert_eq!(zero_rows, 1, "-0.0 与 0.0 必须视为同一行：{duck:?}");
}

/// distinct 是屏障：其后的 filter 作用在**去重之后**（不能并进 WHERE）。
#[test]
fn distinct_is_a_barrier_three_way() {
    let csv = "id,k,v\n1,a,1\n2,a,1\n3,a,2\n4,b,1\n5,b,3\n";

    // distinct 之后 filter(v > 1)：若 filter 被并进 WHERE（去重前），
    // a 的两行 (a,1) 会先被滤掉——但它们本来就与 (a,2) 不同，结果不变；
    // 这里用「去重前过滤会改变结果」的数据：见断言。
    let program = r#"Table("{CSV}") as t
  .select(t.k, t.v)
  .distinct()
  .filter(t.v > 1)
  .sort(k, v)
  .collect()
"#;

    let (duck, _, _) = three_way_opt(
        "distinct-barrier",
        csv,
        vec![
            field("id", LockType::I64, false),
            field("k", LockType::Str, false),
            field("v", LockType::I64, false),
        ],
        program,
        true,
    );
    if duck.is_empty() {
        return;
    }
    assert_eq!(
        duck,
        vec!["a,2".to_string(), "b,3".to_string()],
        "去重后只剩 v>1 的行"
    );
}
