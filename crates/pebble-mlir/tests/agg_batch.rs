//! ch28：聚合批函数与解释器逐组对比。
//!
//! 状态机全在 IR 里（开放寻址探测 + 累加器更新），宿主只分配缓冲区。

#![cfg(feature = "mlir-jit")]

use pebble_diagnostic::Span;
use pebble_hir::{AggFunc, BinOp, Literal, THirExpr, Type};
use pebble_mlir::Value;
use pebble_mlir::agg::{AggChain, AggFn, EMPTY_SLOT};
use pebble_mlir::aot::BaseType;

fn span() -> Span {
    Span::new(0, 0)
}

fn field(fid: u32, ty: Type) -> THirExpr {
    THirExpr::Field {
        field: fid,
        ty,
        span: span(),
    }
}

fn int(v: i64) -> THirExpr {
    THirExpr::Literal {
        value: Literal::Int(v),
        ty: Type::I64,
        span: span(),
    }
}

/// 跑聚合并解码成「分组键 + 聚合值」的行列表。
fn run_agg(chain: &AggChain, in_buf: &[i128], n_in: usize) -> Vec<Vec<Value>> {
    let f = AggFn::compile(chain).expect("编译聚合批函数");
    let nkeys = f.nkeys();
    let naggs = f.naggs();
    // 表容量：2 的幂且 ≥ 2 × n_in
    let mut cap = 4usize;
    while cap < n_in * 2 {
        cap *= 2;
    }
    let mut table = vec![EMPTY_SLOT; cap * nkeys.max(1)];
    let mut acc = vec![0i128; cap * naggs * 2];
    let groups = f.run(in_buf, n_in, &mut table, &mut acc).expect("批执行");

    let mut out = Vec::new();
    for slot in 0..cap {
        // 空槽跳过（组数之外的槽）
        let key0 = table[slot * nkeys.max(1)];
        if nkeys > 0 && key0 == EMPTY_SLOT {
            continue;
        }
        let mut row = Vec::new();
        for k in 0..nkeys {
            row.push(
                pebble_runtime::batch::unpack_cell(table[slot * nkeys + k], BaseType::I64)
                    .expect("解包键"),
            );
        }
        for a in 0..naggs {
            let v0 = acc[slot * naggs * 2 + a * 2];
            let v1 = acc[slot * naggs * 2 + a * 2 + 1];
            row.push(decode_agg(chain.aggs[a].1, v0, v1, f.agg_types()[a]));
        }
        out.push(row);
    }
    assert_eq!(out.len(), groups, "解码出的组数必须等于返回的组数");
    out
}

fn decode_agg(func: AggFunc, v0: i128, v1: i128, ty: BaseType) -> Value {
    let seen = (v1 as i64) & 0xFF;
    match func {
        AggFunc::Count => Value::I64(v0 as i64),
        AggFunc::Sum | AggFunc::Min | AggFunc::Max => {
            if seen == 0 {
                Value::Null // 没见过的值 → null
            } else if seen == 2 {
                Value::Str("<溢出>".into()) // sum 溢出标记
            } else {
                match ty {
                    BaseType::F64 => Value::F64(f64::from_bits(v0 as u64)),
                    _ => Value::I64(v0 as i64),
                }
            }
        }
        AggFunc::Avg => {
            let count = v1 as i64;
            if count == 0 {
                Value::Null
            } else {
                let sum = f64::from_bits(v0 as u64);
                Value::F64(sum / count as f64)
            }
        }
    }
}

fn pack_i64(v: i64) -> i128 {
    (v as u64 as u128) as i128
}

/// 单键分组 + count/sum/min/max。
#[test]
fn group_by_single_key_with_aggregates() {
    // 输入：key, amount
    let rows: Vec<(i64, i64)> = vec![(1, 10), (2, 20), (1, 30), (3, 40), (2, 50), (1, 60)];
    let n_in = rows.len();
    let mut in_buf = Vec::new();
    for (k, a) in &rows {
        in_buf.push(pack_i64(*k));
        in_buf.push(pack_i64(*a));
    }

    let chain = AggChain {
        in_fids: vec![0, 1],
        filter: None,
        group_keys: vec![(0, field(0, Type::I64))],
        aggs: vec![
            (2, AggFunc::Count, None),
            (3, AggFunc::Sum, Some(field(1, Type::I64))),
            (4, AggFunc::Min, Some(field(1, Type::I64))),
            (5, AggFunc::Max, Some(field(1, Type::I64))),
        ],
    };

    let got = run_agg(&chain, &in_buf, n_in);
    // 按 key 排序后与期望对比
    let mut sorted = got.clone();
    sorted.sort_by_key(|r| match r[0] {
        Value::I64(k) => k,
        _ => 0,
    });

    let expected: Vec<(i64, i64, i64, i64, i64)> = vec![
        // key, count, sum, min, max
        (1, 3, 100, 10, 60),
        (2, 2, 70, 20, 50),
        (3, 1, 40, 40, 40),
    ];
    for (i, (k, c, s, mn, mx)) in expected.iter().enumerate() {
        assert_eq!(sorted[i][0], Value::I64(*k), "key：{:?}", sorted[i]);
        assert_eq!(sorted[i][1], Value::I64(*c), "count：{:?}", sorted[i]);
        assert_eq!(sorted[i][2], Value::I64(*s), "sum：{:?}", sorted[i]);
        assert_eq!(sorted[i][3], Value::I64(*mn), "min：{:?}", sorted[i]);
        assert_eq!(sorted[i][4], Value::I64(*mx), "max：{:?}", sorted[i]);
    }
}

/// count(x) 只数非 null；sum 的 null 跳过。
#[test]
fn null_values_are_skipped() {
    let null = 1i128 << 64;
    // key=1: amount = 10, null, 30
    let in_buf: Vec<i128> = vec![
        pack_i64(1),
        pack_i64(10),
        pack_i64(1),
        null,
        pack_i64(1),
        pack_i64(30),
    ];

    let chain = AggChain {
        in_fids: vec![0, 1],
        filter: None,
        group_keys: vec![(0, field(0, Type::I64))],
        aggs: vec![
            (2, AggFunc::Count, Some(field(1, Type::I64))),
            (3, AggFunc::Sum, Some(field(1, Type::I64))),
        ],
    };
    let got = run_agg(&chain, &in_buf, 3);
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0][1],
        Value::I64(2),
        "count(x) 只数非 null：{:?}",
        got[0]
    );
    assert_eq!(got[0][2], Value::I64(40), "sum 跳过 null：{:?}", got[0]);
}

/// null 分组键：null 归一组（不是每次新建组——空槽标记与 null 标志必须可区分）。
#[test]
fn null_group_key_forms_one_group() {
    let null = 1i128 << 64;
    let in_buf: Vec<i128> = vec![
        null,
        pack_i64(10),
        pack_i64(1),
        pack_i64(20),
        null,
        pack_i64(30),
    ];
    let chain = AggChain {
        in_fids: vec![0, 1],
        filter: None,
        group_keys: vec![(0, field(0, Type::I64))],
        aggs: vec![(2, AggFunc::Count, None)],
    };
    let got = run_agg(&chain, &in_buf, 3);
    assert_eq!(got.len(), 2, "null 键归一组 + key=1 一组：{got:?}");
    let null_group = got
        .iter()
        .find(|r| matches!(r[0], Value::Null))
        .expect("应有 null 键的组");
    assert_eq!(null_group[1], Value::I64(2), "null 组 2 行：{null_group:?}");
}

/// avg = sum / count；空组 → null。
#[test]
fn avg_divides_sum_by_count() {
    let in_buf: Vec<i128> = vec![pack_i64(1), pack_i64(10), pack_i64(1), pack_i64(20)];
    let chain = AggChain {
        in_fids: vec![0, 1],
        filter: None,
        group_keys: vec![(0, field(0, Type::I64))],
        aggs: vec![(2, AggFunc::Avg, Some(field(1, Type::I64)))],
    };
    let got = run_agg(&chain, &in_buf, 2);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0][1], Value::F64(15.0), "avg(10,20) = 15：{:?}", got[0]);
}

/// 前置 filter：不满足的行不进聚合。
#[test]
fn filter_before_aggregate() {
    // amount > 25 才进聚合
    let in_buf: Vec<i128> = vec![
        pack_i64(1),
        pack_i64(10),
        pack_i64(1),
        pack_i64(30),
        pack_i64(1),
        pack_i64(40),
    ];
    let pred = THirExpr::Binary {
        op: BinOp::Gt,
        left: Box::new(field(1, Type::I64)),
        right: Box::new(int(25)),
        ty: Type::Bool,
        span: span(),
    };
    let chain = AggChain {
        in_fids: vec![0, 1],
        filter: Some(pred),
        group_keys: vec![(0, field(0, Type::I64))],
        aggs: vec![
            (2, AggFunc::Count, None),
            (3, AggFunc::Sum, Some(field(1, Type::I64))),
        ],
    };
    let got = run_agg(&chain, &in_buf, 3);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0][1], Value::I64(2), "只数过滤后的 2 行：{:?}", got[0]);
    assert_eq!(got[0][2], Value::I64(70), "30+40：{:?}", got[0]);
}
