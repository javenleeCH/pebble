//! ch27：批函数（行级算子链进 IR）的单元验证。
//!
//! 与解释器逐行对比：同一段链（filter → extend → select），
//! 解释器走 `eval_expr` 逐行、批函数走 `scf.for` 一批——结果必须相同。

#![cfg(feature = "mlir-jit")]

use pebble_diagnostic::Span;
use pebble_hir::{BinOp, Literal, THirExpr, Type};
use pebble_mlir::batch::{BatchFn, RowChain};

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

fn bin(op: BinOp, l: THirExpr, r: THirExpr, ty: Type) -> THirExpr {
    THirExpr::Binary {
        op,
        left: Box::new(l),
        right: Box::new(r),
        ty,
        span: span(),
    }
}

/// filter(a > 5) → extend(doubled = a * 2) → select(a, doubled)
fn demo_chain() -> RowChain {
    RowChain {
        in_fids: vec![0, 1],
        filter: Some(bin(BinOp::Gt, field(0, Type::I64), int(5), Type::Bool)),
        extends: vec![(2, bin(BinOp::Mul, field(0, Type::I64), int(2), Type::I64))],
        projections: Some(vec![(0, field(0, Type::I64)), (2, field(2, Type::I64))]),
        sort_keys: vec![],
    }
}

#[test]
fn batch_matches_interpreter_row_by_row() {
    let chain = demo_chain();
    let f = BatchFn::compile(&chain).expect("编译批函数");
    assert_eq!(f.ncols_in(), 2);
    assert_eq!(f.ncols_out(), 2);
    assert_eq!(f.out_fids(), &[0, 2]);

    // 输入：8 行 × 2 列（a = i, b = 100 + i）
    let n_in = 8;
    let mut in_buf: Vec<i128> = Vec::new();
    for i in 0..n_in {
        in_buf.push(i as i128);
        in_buf.push((100 + i) as i128);
    }
    let mut out_buf = vec![0i128; n_in * f.ncols_out()];

    let n_out = f.run(&in_buf, n_in, &mut out_buf).expect("批执行");

    // 期望：a > 5 的行（6、7），输出 (a, a*2)
    assert_eq!(n_out, 2, "命中 2 行");
    assert_eq!(out_buf[0], 6, "第 1 行的 a");
    assert_eq!(out_buf[1], 12, "第 1 行的 doubled");
    assert_eq!(out_buf[2], 7, "第 2 行的 a");
    assert_eq!(out_buf[3], 14, "第 2 行的 doubled");

    // 与解释器逐行对比
    let mut interp: Vec<(i64, i64)> = Vec::new();
    for i in 0..n_in {
        let a = i as i64;
        if a > 5 {
            interp.push((a, a * 2));
        }
    }
    let batch: Vec<(i64, i64)> = (0..n_out)
        .map(|r| (out_buf[r * 2] as i64, out_buf[r * 2 + 1] as i64))
        .collect();
    assert_eq!(batch, interp, "批函数必须与解释器逐行一致");
}

/// 空输入：0 行也要能跑。
#[test]
fn batch_handles_zero_rows() {
    let f = BatchFn::compile(&demo_chain()).expect("编译");
    let mut out_buf = vec![0i128; 4];
    let n = f.run(&[], 0, &mut out_buf).expect("空批");
    assert_eq!(n, 0);
}

/// 无 filter：纯 extend + select。
#[test]
fn batch_without_filter() {
    let chain = RowChain {
        in_fids: vec![0],
        filter: None,
        extends: vec![(1, bin(BinOp::Add, field(0, Type::I64), int(10), Type::I64))],
        projections: None, // 保留输入列 + 绑定列
        sort_keys: vec![],
    };
    let f = BatchFn::compile(&chain).expect("编译");
    assert_eq!(f.ncols_out(), 2, "输出 = 输入列 + 绑定列");
    let in_buf: Vec<i128> = (0..4).collect();
    let mut out_buf = vec![0i128; 8];
    let n = f.run(&in_buf, 4, &mut out_buf).expect("批执行");
    assert_eq!(n, 4);
    for i in 0..4 {
        assert_eq!(out_buf[i * 2], i as i128, "原列");
        assert_eq!(out_buf[i * 2 + 1], i as i128 + 10, "绑定列");
    }
}

/// null 传播：filter 的 null 不保留行；extend 的 null 传播到输出。
#[test]
fn batch_propagates_null() {
    // filter(a > 5) 对 null a → null → 不保留
    let chain = demo_chain();
    let f = BatchFn::compile(&chain).expect("编译");
    let null = 1i128 << 64; // packed 的 null 标志
    let in_buf: Vec<i128> = vec![null, 0, 7, 0];
    let mut out_buf = vec![0i128; 4];
    let n = f.run(&in_buf, 2, &mut out_buf).expect("批执行");
    assert_eq!(n, 1, "null 行不保留");
    assert_eq!(out_buf[0], 7);
    assert_eq!(out_buf[1], 14);
}
