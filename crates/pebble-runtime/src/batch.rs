//! ch27：行级批处理的**列缓冲编组**（JIT 与 AOT 共用——单一事实源）。
//!
//! 批函数（`pebble-mlir/src/batch.rs`）的 ABI 是 packed i128 行主序的列缓冲；
//! 这里是宿主侧与它对接的唯一一层：
//!
//! ```text
//! rows ──pack_rows──▶ Vec<i128>（行主序）──批函数──▶ Vec<i128> ──unpack_rows──▶ rows
//! ```
//!
//! packed 的编码与 `aot::pack_value` 完全一致（null 标志在高位、值零扩展 / f64 位模式）——
//! 批函数体内直接复用表达式 codegen，两边的 packed 解释必须相同。

use crate::aot::BaseType;
use crate::eval::{Row, Value};

/// packed 编码（与 `aot::pack_value` 同一约定）。
pub fn pack_cell(v: Option<&Value>) -> Result<i128, String> {
    match v {
        Some(Value::I64(x)) => Ok((*x as u64 as u128) as i128),
        Some(Value::Bool(b)) => Ok(i128::from(*b as u8)),
        Some(Value::F64(f)) => Ok(f.to_bits() as i128),
        Some(Value::Null) | None => Ok(1i128 << 64),
        other => Err(format!("批编组：字段值类型不符 {other:?}")),
    }
}

/// packed 解码（与 `aot::unmarshal` 同一约定）。
pub fn unpack_cell(packed: i128, ty: BaseType) -> Result<Value, String> {
    if (packed >> 64) != 0 {
        return Ok(Value::Null);
    }
    let low = packed as i64;
    Ok(match ty {
        BaseType::Bool => Value::Bool(low & 1 == 1),
        BaseType::I64 => Value::I64(low),
        BaseType::F64 => Value::F64(f64::from_bits(low as u64)),
        BaseType::Str => return Err("批编组：字符串不在批函数子集".into()),
    })
}

/// 行 → 列缓冲（行主序：每行按 `fids` 顺序连续排列）。
pub fn pack_rows(rows: &[Row], fids: &[u32]) -> Result<Vec<i128>, String> {
    let mut buf = Vec::with_capacity(rows.len() * fids.len());
    for row in rows {
        for fid in fids {
            buf.push(pack_cell(row.get(fid))?);
        }
    }
    Ok(buf)
}

/// 列缓冲 → 行（行主序）。
///
/// `row_width` 是**缓冲的实际行宽**（可能大于 `fids.len()`——ch29 的排序键列
/// 接在业务列之后）。偏移按 `row_width` 算，`fids`/`types` 只描述要取的前几列。
pub fn unpack_rows(
    buf: &[i128],
    n_rows: usize,
    fids: &[u32],
    types: &[BaseType],
    row_width: usize,
) -> Result<Vec<Row>, String> {
    let mut rows = Vec::with_capacity(n_rows);
    for r in 0..n_rows {
        let mut row = Row::new();
        for (c, fid) in fids.iter().enumerate() {
            let idx = r * row_width + c;
            let packed = *buf
                .get(idx)
                .ok_or_else(|| format!("批输出缓冲越界：行 {r} 列 {c}"))?;
            let ty = types.get(c).copied().ok_or("批解包：类型表长度不符")?;
            row.insert(*fid, unpack_cell(packed, ty)?);
        }
        rows.push(row);
    }
    Ok(rows)
}
