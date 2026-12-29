//! Schema lock：数据源的字段声明（名字、类型、可空性）。
//!
//! 学习精简版：lock 只是「表结构声明」，由 `pebble lock` 生成、编译期加载；
//! 不做内容哈希/完整性校验（完整版见 main 分支）。

use crate::Type;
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data_file: Option<String>,
    },
}

impl LockSource {
    pub fn identity(&self) -> String {
        match self {
            LockSource::Table { locator } => {
                format!("table:{}", crate::locator::normalize_locator(locator))
            }
            LockSource::MemoryTable { name, .. } => format!("memory:{}", name),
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
}

impl SchemaLock {
    pub const LOCK_VERSION: u32 = 1;

    pub fn build(source: LockSource, fields: Vec<LockField>) -> SchemaLock {
        let source = match source {
            LockSource::Table { locator } => LockSource::Table {
                locator: crate::locator::normalize_locator(&locator),
            },
            LockSource::MemoryTable { name, data_file } => LockSource::MemoryTable {
                name,
                data_file: data_file.map(|f| crate::locator::normalize_locator(&f)),
            },
        };
        SchemaLock {
            lock_version: Self::LOCK_VERSION,
            source,
            fields,
        }
    }

    pub fn from_json(text: &str) -> Result<SchemaLock, String> {
        serde_json::from_str(text).map_err(|e| format!("lock JSON 解析失败: {}", e))
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("lock 序列化")
    }
}
