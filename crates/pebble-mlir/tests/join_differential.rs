//! ch20：join 的表达式级/管道级差分。
//!
//! 每个用例同时断言两件事：
//! 1. **手算的期望值**——防止两个引擎一起错（同错同对时差分抓不到）；
//! 2. **解释器 ≡ JIT**（feature 门控）——三方闭环里的「机器码 ≡ 解释器」一环。
//!
//! 覆盖的 join 语义（与 DuckDB `INNER JOIN … ON` 对齐）：
//! 等值键 / 字符串键 / null 键永不匹配 / 重复键笛卡尔 / 空右表 /
//! 非等值（嵌套循环退化）/ 等值+非等值混合（全谓词复核）/ 复合键 /
//! ON 求值为 null 的行对丢弃。

use pebble_hir::lower_to_physical;
use pebble_mlir::{Row, Value, execute_plan_sources};

/// 两侧的 lock：a.csv / b.csv，字段名固定，测试只换数据。
fn locks(k_nullable: bool, v_nullable: bool) -> Vec<pebble_hir::SchemaLock> {
    let field = |name: &str, ty: pebble_hir::LockType, optional: bool| pebble_hir::LockField {
        name: name.into(),
        ty,
        optional,
    };
    vec![
        pebble_hir::SchemaLock::build(
            pebble_hir::LockSource::Table {
                locator: "a.csv".into(),
            },
            vec![
                field("id", pebble_hir::LockType::I64, false),
                field("k", pebble_hir::LockType::Str, k_nullable),
                field("v", pebble_hir::LockType::I64, v_nullable),
            ],
        ),
        pebble_hir::SchemaLock::build(
            pebble_hir::LockSource::Table {
                locator: "b.csv".into(),
            },
            vec![
                field("id", pebble_hir::LockType::I64, false),
                field("k", pebble_hir::LockType::Str, k_nullable),
                field("w", pebble_hir::LockType::I64, false),
            ],
        ),
    ]
}

fn run(
    src: &str,
    lock_set: Vec<pebble_hir::SchemaLock>,
    a_csv: &str,
    b_csv: &str,
) -> pebble_mlir::NativeResult {
    let mut diags = pebble_diagnostic::DiagBag::new();
    let program = pebble_parser::parse(src, &mut diags).expect("parse");
    let catalog = pebble_semantics::Catalog::from_locks(lock_set);
    let hir = pebble_semantics::compile(&program, &catalog, &mut diags).expect("lower");
    let plan = lower_to_physical(&hir);

    let mut sources = std::collections::HashMap::new();
    sources.insert("a.csv".to_string(), a_csv.to_string());
    sources.insert("b.csv".to_string(), b_csv.to_string());

    let interp = execute_plan_sources(&plan, &sources).expect("解释器管道");

    // 机器码引擎（--features mlir-jit 时）：必须与解释器逐行一致
    #[cfg(feature = "mlir-jit")]
    {
        let jit = pebble_mlir::execute_plan_jit_sources(&plan, &sources).expect("JIT 管道");
        assert_eq!(interp.columns, jit.columns, "列不一致");
        assert_eq!(
            interp.rows.len(),
            jit.rows.len(),
            "行数不一致（解释器 vs JIT）"
        );
        for (i, (ri, rj)) in interp.rows.iter().zip(jit.rows.iter()).enumerate() {
            assert_eq!(ri, rj, "行 {i} 不一致\n  解释器={ri:?}\n  JIT={rj:?}");
        }
    }

    interp
}

/// 把结果渲染成可手算断言的字符串行：按列顺序取 `列名=值`。
fn render(res: &pebble_mlir::NativeResult) -> Vec<String> {
    res.rows
        .iter()
        .map(|row: &Row| {
            res.columns
                .iter()
                .map(|(fid, name)| {
                    let v = match row.get(fid) {
                        Some(Value::I64(n)) => n.to_string(),
                        Some(Value::Str(s)) => s.clone(),
                        Some(Value::Bool(b)) => b.to_string(),
                        Some(Value::F64(f)) => f.to_string(),
                        Some(Value::Null) | None => "NULL".to_string(),
                    };
                    format!("{name}={v}")
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

/// 基础等值键（i64）：只保留键相等的行对。
#[test]
fn equi_join_i64_key() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.id == b.id)
  .select(a.id, a.v, b.w)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,x,10\n2,y,20\n3,z,30\n",
        "id,k,w\n2,q,200\n3,r,300\n4,s,400\n",
    );
    assert_eq!(
        render(&res),
        vec!["id=2,v=20,w=200", "id=3,v=30,w=300"],
        "只保留键相等的行对"
    );
}

/// 字符串键：memcmp + 长度核对；前缀不算相等。
#[test]
fn equi_join_string_key() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.k == b.k)
  .select(a.id, a.k, b.w)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,abc,10\n2,ab,20\n3,x,30\n",
        "id,k,w\n1,abc,100\n2,abd,200\n3,x,300\n",
    );
    assert_eq!(
        render(&res),
        vec!["id=1,k=abc,w=100", "id=3,k=x,w=300"],
        "abc≠ab（前缀不等）、abc≠abd"
    );
}

/// null 键永不匹配——`NULL = NULL` 是 null 不是 true（strict null 传播）。
#[test]
fn null_key_never_matches() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.k == b.k)
  .select(a.id, b.w)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(true, false),
        // a 的第 1 行 k 为空（null）；b 的第 1 行 k 也为空
        "id,k,v\n1,,10\n2,x,20\n",
        "id,k,w\n1,,100\n2,x,200\n",
    );
    assert_eq!(
        render(&res),
        vec!["id=2,w=200"],
        "null 键对 null 键不匹配；只有 x=x 保留"
    );
}

/// 重复键：同键的行对全保留（每键笛卡尔）。
/// 注意 `select` 输出名必须唯一（SCH-003），所以 b.id 用别名。
#[test]
fn duplicate_keys_produce_all_pairs() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.k == b.k)
  .select(a.id, b.id as bid, a.k)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,x,10\n2,x,20\n",
        "id,k,w\n7,x,700\n8,x,800\n9,y,900\n",
    );
    // 2 × 2 = 4 对（按 a.id 排序；a.id 相同的行顺序由右表顺序决定）
    assert_eq!(
        render(&res),
        vec![
            "id=1,bid=7,k=x",
            "id=1,bid=8,k=x",
            "id=2,bid=7,k=x",
            "id=2,bid=8,k=x",
        ]
    );
}

/// 空右表：join 结果为空（inner join 无左外）。
#[test]
fn empty_right_side_yields_empty() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.id == b.id)
  .select(a.id, b.w)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,x,10\n2,y,20\n",
        "id,k,w\n", // 只有表头
    );
    assert!(res.rows.is_empty(), "空右表 → 空结果");
}

/// 非等值谓词：提取不到等值键 → 诚实退化为嵌套循环，全谓词复核。
#[test]
fn non_equi_predicate_falls_back_to_nested_loop() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.id < b.id)
  .select(a.id, b.id as bid)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,x,10\n2,y,20\n",
        "id,k,w\n2,q,200\n3,r,300\n",
    );
    // (1,2) (1,3) (2,3)；(2,2) 因 2<2 为 false 丢弃
    assert_eq!(render(&res), vec!["id=1,bid=2", "id=1,bid=3", "id=2,bid=3"]);
}

/// 等值 + 非等值混合：等值键走哈希，全谓词复核过滤掉不满足的候选。
#[test]
fn equi_plus_non_equi_conjunct() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.id == b.id && a.v > b.w)
  .select(a.id, a.v, b.w)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,x,10\n2,y,200\n",
        "id,k,w\n1,q,100\n2,r,50\n",
    );
    // id=1: 10>100 false 丢；id=2: 200>50 true 留
    assert_eq!(render(&res), vec!["id=2,v=200,w=50"]);
}

/// 复合等值键：两个等值合取项都作为哈希键。
#[test]
fn composite_equi_keys() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.id == b.id && a.k == b.k)
  .select(a.id, a.k, b.w)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,x,10\n1,y,20\n2,x,30\n",
        "id,k,w\n1,x,100\n1,z,200\n2,x,300\n",
    );
    assert_eq!(
        render(&res),
        vec!["id=1,k=x,w=100", "id=2,k=x,w=300"],
        "(1,y) 与 (1,z) 键不全等；只有两个键都相等才保留"
    );
}

/// ON 求值为 null 的行对丢弃（strict null 传播，null 不是 true）。
#[test]
fn on_evaluating_to_null_drops_pair() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.id == b.id && a.v > b.w)
  .select(a.id, b.w)
  .sort(a.id)
  .collect()
"#;
    let res = run(
        src,
        locks(false, true), // a.v 可空
        "id,k,v\n1,x,10\n2,y,\n",
        "id,k,w\n1,q,5\n2,r,50\n",
    );
    // id=1: 10>5 true 留；id=2: null>50 = null → 丢
    assert_eq!(render(&res), vec!["id=1,w=5"]);
}

/// join 之后接聚合：验证 DAG 结果能继续喂给下游算子。
#[test]
fn join_then_aggregate() {
    let src = r#"
Table("a.csv") as a
  .join(Table("b.csv") as b, on = a.id == b.id)
  .group_by(a.k)
  .agg(n = count(), total = sum(b.w))
  .select(k, n, total)
  .sort(k)
  .collect()
"#;
    let res = run(
        src,
        locks(false, false),
        "id,k,v\n1,x,10\n2,x,20\n3,y,30\n",
        "id,k,w\n1,q,100\n2,r,200\n3,s,300\n4,t,400\n",
    );
    assert_eq!(render(&res), vec!["k=x,n=2,total=300", "k=y,n=1,total=300"]);
}
