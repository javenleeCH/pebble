//! examples 01–05 引用的 parquet 数据集（`users.parquet` / `orders.parquet`）钉住测试。
//!
//! 缘起（design-decisions §7.19 巡检）：样例引用的数据文件不在仓库——哪条
//! 路径都跑不了。本测试随数据集一起入库，钉住四件事：
//! 1. 数据集与锁的 schema 对得上（否则 build 就红）；
//! 2. 04（distinct）与 05（分组聚合）的 DuckDB 端到端输出——数据是**手工验算
//!    过的**：null amount 的行、无匹配用户的孤儿订单（uid=9）、重复城市，
//!    每个语义分叉（null 过滤、join 丢弃、去重）都有对应行；
//! 3. 02（join + having + write）写出的 `top_users.csv` 与手算逐字节一致；
//! 4. 01（字符串拼接 + write）写出的 `adult_users.csv` 同上。
//!
//! 注意：01/03 的表达式（字符串拼接、字符串结果的 if）是 ch25 的诚实边界——
//! 只在 DuckDB 路径可跑；native/aot/jit 编译期诚实报错，不是缺陷。
//! write 终端写的是**相对路径**（CWD=仓库根）——断言完即删，开头也删一遍
//! 防上次失败残留。

mod support;

use pebble_driver::{cmd_build, cmd_run};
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

fn data_lines(out: &pebble_driver::RunOutcome) -> Vec<String> {
    out.output_summary
        .as_deref()
        .unwrap_or("")
        .lines()
        .skip_while(|l| l.contains("行结果"))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn build_and_run(tag: &str, duckdb: &std::path::Path) -> pebble_driver::RunOutcome {
    set_repo_cwd();
    let out = repo().join("target").join("pebble-it-parquet").join(tag);
    let _ = std::fs::remove_dir_all(&out);
    cmd_build(
        &repo().join("examples").join(format!("{tag}.pebble")),
        &repo().join("tests").join("locks"),
        &out,
        None,
        None,
    )
    .expect("build");
    let outcome = cmd_run(&out, Some(duckdb), None).expect("run");
    assert!(outcome.ok, "{tag} run 失败: {:?}", outcome.output_summary);
    outcome
}

/// 04：distinct over city，asc。数据集三城，Beijing 出现 4 次只留一行。
#[test]
fn example04_distinct_over_parquet() {
    if support::duckdb_or_skip("04 distinct").is_none() {
        return;
    }
    let duckdb = support::find_duckdb().unwrap();
    assert_eq!(
        data_lines(&build_and_run("04_select_distinct", &duckdb)),
        vec!["Beijing", "Shanghai", "Shenzhen"],
        "去重 + 升序"
    );
}

/// 05：分组聚合统计。手算（orders.parquet 全量，含 null amount 行——count()
/// 数行、min/max/avg 只吃非空）：books 4 行 {800,1500,300}、electronics 3 行
/// {500,2000}、toys 3 行 {900,700,9999}。
#[test]
fn example05_group_stats_over_parquet() {
    if support::duckdb_or_skip("05 group stats").is_none() {
        return;
    }
    let duckdb = support::find_duckdb().unwrap();
    // f64 字面量是 DuckDB CLI 的浮点打印（866.66… = 2600/3）——版本升级若变，
    // 这里会红，更新即可（诚实钉住，不做归一化）
    assert_eq!(
        data_lines(&build_and_run("05_aggregate_stats", &duckdb)),
        vec![
            "books,4,300,1500,866.6666666666666",
            "electronics,3,500,2000,1250.0",
            "toys,3,700,9999,3866.3333333333335",
        ],
        "count() 含 null 行；min/max/avg 只吃非空值"
    );
}

/// 02：join + null 过滤 + having>=1000 + sum desc + write。手算：
/// Alice 500+800=1300（2 单）、Carol 1500（null 单被滤）、Frank 2000；
/// uid=9 的孤儿订单无匹配用户，join 直接丢弃。
#[test]
fn example02_join_and_write_over_parquet() {
    if support::duckdb_or_skip("02 join+write").is_none() {
        return;
    }
    let duckdb = support::find_duckdb().unwrap();
    let target = repo().join("top_users.csv");
    let _ = std::fs::remove_file(&target); // 防上次失败残留
    build_and_run("02_join_group_agg", &duckdb);

    let written = std::fs::read_to_string(&target).expect("write 终端应落盘 top_users.csv");
    std::fs::remove_file(&target).expect("清理");
    assert_eq!(
        written,
        "first,last,order_count,total_amount\n\
         Frank,Qian,1,2000\n\
         Carol,Wang,1,1500\n\
         Alice,Zhang,2,1300\n",
        "join 语义：孤儿行丢弃、null 单被滤、having 与排序"
    );
}

/// 01：字符串拼接 + birth_year 派生 + 排序 + write（DuckDB 路径专属——
/// 字符串拼接是 ch25 诚实边界）。手算：6 个成年用户按 birth_year 降序。
#[test]
fn example01_string_concat_and_write_over_parquet() {
    if support::duckdb_or_skip("01 concat+write").is_none() {
        return;
    }
    let duckdb = support::find_duckdb().unwrap();
    let target = repo().join("adult_users.csv");
    let _ = std::fs::remove_file(&target);
    build_and_run("01_filter_extend_sort", &duckdb);

    let written = std::fs::read_to_string(&target).expect("write 终端应落盘 adult_users.csv");
    std::fs::remove_file(&target).expect("清理");
    assert_eq!(
        written,
        "id,first,last,age,city,full_name,birth_year\n\
         8,Henry,Wu,19,Shenzhen,Henry Wu,2007\n\
         3,Carol,Wang,25,Beijing,Carol Wang,2001\n\
         7,Grace,Zhou,28,Beijing,Grace Zhou,1998\n\
         1,Alice,Zhang,30,Beijing,Alice Zhang,1996\n\
         6,Frank,Qian,35,Shanghai,Frank Qian,1991\n\
         4,Dave,Sun,42,Shenzhen,Dave Sun,1984\n",
        "age>=18 过滤、拼接、2026-age 派生、birth_year 降序"
    );
}
