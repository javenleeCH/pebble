//! Schema lock：不可变、版本化、带哈希的 Schema 快照。
//!
//! 编译只信任 lock；运行前校验实际输入与快照一致（SCH-005 / RUN-002）。
//! `data_file` 是 M0 CLI 运行期的数据定位（Table 的 locator 即路径；
//! MemoryTable 在宿主内注册，CLI 测试时由 data_file 物化）。

use crate::{Hash, Type};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockType {
    I64,
    F64,
    Bool,
    Str,
}

impl LockType {
    pub fn to_type(&self, optional: bool) -> Type {
        let base = match self {
            LockType::I64 => Type::I64,
            LockType::F64 => Type::F64,
            LockType::Bool => Type::Bool,
            LockType::Str => Type::Str,
        };
        if optional { base.opt() } else { base }
    }

    pub fn from_type(ty: &Type) -> Option<LockType> {
        match ty.base() {
            Type::I64 => Some(LockType::I64),
            Type::F64 => Some(LockType::F64),
            Type::Bool => Some(LockType::Bool),
            Type::Str => Some(LockType::Str),
            Type::Opt(_) => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            LockType::I64 => "i64",
            LockType::F64 => "f64",
            LockType::Bool => "bool",
            LockType::Str => "string",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LockSource {
    Table {
        locator: String,
    },
    MemoryTable {
        name: String,
        /// CLI 运行期数据定位（宿主嵌入时不需要）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data_file: Option<String>,
    },
}

impl LockSource {
    /// lock 的查找键：Table 用 locator，MemoryTable 用注册名。
    /// locator 先规范化——`tests\data\a.csv` 与 `tests/data/a.csv` 必须是同一个源。
    pub fn identity(&self) -> String {
        match self {
            LockSource::Table { locator } => {
                format!("table:{}", crate::locator::normalize_locator(locator))
            }
            LockSource::MemoryTable { name, .. } => format!("memory:{}", name),
        }
    }

    /// 规范化自身（Table 的 locator 转正斜杠并折叠冗余段；MemoryTable 的 data_file 同理）。
    pub fn normalized(&self) -> LockSource {
        match self {
            LockSource::Table { locator } => LockSource::Table {
                locator: crate::locator::normalize_locator(locator),
            },
            LockSource::MemoryTable { name, data_file } => LockSource::MemoryTable {
                name: name.clone(),
                data_file: data_file
                    .as_ref()
                    .map(|f| crate::locator::normalize_locator(f)),
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LockField {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: LockType,
    #[serde(default)]
    pub optional: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SchemaLock {
    pub lock_version: u32,
    pub source: LockSource,
    pub fields: Vec<LockField>,
    /// ch13（M3 资源配额）：数据集的**行数上界**（宿主声明，非统计值）。
    /// 进入主体哈希——虚报行数会破坏 lock 完整性。None = 不参与静态预算。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<u64>,
    /// 对 lock 主体（不含本字段自身）的 SHA-256。
    pub schema_hash: String,
}

impl SchemaLock {
    pub const LOCK_VERSION: u32 = 1;

    /// 计算 lock 主体哈希（顺序、命名、类型、可空性、行数上界全部进入哈希）。
    /// locator 走规范化形态：同一份数据在任何平台上写出的 lock 必须哈希一致。
    pub fn compute_body_hash(&self) -> Hash {
        self.body_digest(true)
    }

    /// 主体哈希的通用实现。`normalize_locator = false` 只用于兼容旧平台的 lock 文件
    /// （locator 用反斜杠、哈希按原样算），不作他用。
    fn body_digest(&self, normalize_locator: bool) -> Hash {
        let mut body = String::new();
        body.push_str(&format!("lock_version={}\n", self.lock_version));
        match &self.source {
            LockSource::Table { locator } => {
                let shown = if normalize_locator {
                    crate::locator::normalize_locator(locator)
                } else {
                    locator.clone()
                };
                body.push_str(&format!("source=table\nlocator={}\n", shown));
            }
            LockSource::MemoryTable { name, .. } => {
                body.push_str(&format!("source=memory\nname={}\n", name));
            }
        }
        if let Some(n) = self.max_rows {
            body.push_str(&format!("max_rows={}\n", n));
        }
        for f in &self.fields {
            body.push_str(&format!(
                "field={}|{}|{}\n",
                f.name,
                f.ty.as_str(),
                if f.optional { "opt" } else { "req" }
            ));
        }
        Hash::of_bytes("pebble-schema-lock-v1", body.as_bytes())
    }

    /// 校验存储的 schema_hash 与主体一致。
    ///
    /// 返回值恒为**规范形态**的主体哈希（locator 已规范化）：调用方拿它进 manifest，
    /// 于是跨平台比对的是同一个值。旧平台写的 lock（反斜杠 locator、按原样哈希）
    /// 完整性照样成立——先按规范形态比，不中再按原文比。
    pub fn validate(&self) -> Result<Hash, String> {
        if self.lock_version != Self::LOCK_VERSION {
            return Err(format!(
                "lock_version {} 不受支持（当前支持 {}）",
                self.lock_version,
                Self::LOCK_VERSION
            ));
        }
        let computed = self.compute_body_hash();
        let stored = self.schema_hash.trim_start_matches("sha256:");
        // hex 编码后比较（clippy format_collect：fold 而非 map+collect）
        let hex_of = |h: &Hash| -> String {
            h.0.iter().fold(String::with_capacity(64), |mut s, b| {
                use std::fmt::Write as _;
                let _ = write!(s, "{:02x}", b);
                s
            })
        };
        if hex_of(&computed).eq_ignore_ascii_case(stored) {
            return Ok(computed);
        }
        let legacy = self.body_digest(false);
        if hex_of(&legacy).eq_ignore_ascii_case(stored) {
            return Ok(computed);
        }
        Err(format!(
            "schema_hash 与 lock 主体不一致（stored={}, computed={}）",
            self.schema_hash, computed
        ))
    }

    /// 从字段定义生成 lock（自动计算哈希；max_rows 不参与静态预算时用 None）。
    pub fn build(source: LockSource, fields: Vec<LockField>) -> SchemaLock {
        Self::build_with_max_rows(source, fields, None)
    }

    /// ch13：带行数上界生成 lock。上界进主体哈希——**它是承诺，不是猜测**：
    /// 声明 max_rows=N 的宿主必须保证数据不超过 N 行（MemoryTable 由注册方负责；
    /// 文件源由数据管线负责），静态预算的可信度等于这个承诺的可信度。
    pub fn build_with_max_rows(
        source: LockSource,
        fields: Vec<LockField>,
        max_rows: Option<u64>,
    ) -> SchemaLock {
        let mut lock = SchemaLock {
            lock_version: Self::LOCK_VERSION,
            source: source.normalized(),
            fields,
            max_rows,
            schema_hash: String::new(),
        };
        let h = lock.compute_body_hash();
        lock.schema_hash = format!("sha256:{}", h);
        lock
    }

    /// 从 JSON 文本加载并校验。
    ///
    /// locator 可能是另一种平台的写法（`tests\data\a.csv`），这类 lock 在别的平台上
    /// 必须能读：先按原文校验完整性（防篡改不打折），再把 locator 规范化、按规范形态
    /// 重算哈希——之后无论谁读、在哪读，主体哈希都是同一个值。
    pub fn from_json(text: &str) -> Result<SchemaLock, String> {
        let lock: SchemaLock =
            serde_json::from_str(text).map_err(|e| format!("lock JSON 解析失败: {}", e))?;
        lock.validate()?;
        let normalized = lock.source.normalized();
        if normalized == lock.source {
            return Ok(lock);
        }
        Ok(SchemaLock::build_with_max_rows(
            normalized,
            lock.fields,
            lock.max_rows,
        ))
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("lock 序列化")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_hash_is_stable_and_validated() {
        let lock = SchemaLock::build(
            LockSource::MemoryTable {
                name: "orders".into(),
                data_file: Some("tests/data/orders.csv".into()),
            },
            vec![
                LockField {
                    name: "status".into(),
                    ty: LockType::Str,
                    optional: false,
                },
                LockField {
                    name: "amount".into(),
                    ty: LockType::I64,
                    optional: true,
                },
            ],
        );
        let json = lock.to_json();
        let reloaded = SchemaLock::from_json(&json).expect("roundtrip");
        assert_eq!(reloaded.compute_body_hash(), lock.compute_body_hash());

        // 篡改字段后校验失败
        let mut bad: SchemaLock = serde_json::from_str(&json).unwrap();
        bad.fields[0].name = "tampered".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn identity_distinguishes_sources() {
        let a = LockSource::Table {
            locator: "a.csv".into(),
        };
        let b = LockSource::MemoryTable {
            name: "a.csv".into(),
            data_file: None,
        };
        assert_ne!(a.identity(), b.identity());
    }
}
