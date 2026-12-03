//! melior JIT 编译（ch17）：用 MLIR C API 构建 MLIR IR 对象并验证。
//!
//! ch14 生成了 MLIR **文本**（审计工件）；本章构建**真正的 MLIR IR 对象**。
//! 这是「melior 接入」的实质性一步：证明 IR 构建路径在 Windows 上可走通。

#[cfg(feature = "melior")]
pub mod jit {
    use melior::{
        Context,
        dialect::{DialectRegistry, arith, func},
        ir::{
            attribute::{StringAttribute, TypeAttribute},
            operation::OperationLike,
            r#type::IntegerType,
            Block, BlockLike, Location, Module, Region, RegionLike,
        },
        utility::register_all_dialects,
    };

    fn create_context() -> Context {
        let registry = DialectRegistry::new();
        register_all_dialects(&registry);
        let context = Context::new();
        context.append_dialect_registry(&registry);
        context.load_all_available_dialects();
        context
    }

    /// 构建一个 `(i64, i64) -> i64` 的加法函数——melior 版「Hello World」。
    /// 返回模块的 MLIR 文本表示。
    pub fn build_add_function() -> Result<String, String> {
        let context = create_context();
        let location = Location::unknown(&context);
        let module = Module::new(location);

        let i64_type = IntegerType::new(&context, 64);

        let block = Block::new(
            &[i64_type.into(), i64_type.into()],
            &[location, location],
        )
        .map_err(|e| format!("Block::new 失败: {:?}", e))?;

        let sum = block
            .append_operation(arith::addi(
                block.argument(0).unwrap().into(),
                block.argument(1).unwrap().into(),
                location,
            ))
            .result(0)
            .unwrap();

        block.append_operation(func::r#return(&[sum.into()], location));

        let region = Region::new();
        region.append_block(block);

        module.body().append_operation(func::func(
            &context,
            StringAttribute::new(&context, "add"),
            TypeAttribute::new(
                melior::ir::r#type::FunctionType::new(
                    &context,
                    &[i64_type.into(), i64_type.into()],
                    &[i64_type.into()],
                )
                .into(),
            ),
            region,
            &[],
            location,
        ));

        if !module.as_operation().verify() {
            return Err("MLIR IR 验证失败".to_string());
        }

        Ok(format!("{}", module.as_operation()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn build_and_verify_add() {
            let text = build_add_function().expect("构建 MLIR add 函数");
            println!("{}", text);
            assert!(text.contains("arith.addi"), "应含 addi:\n{}", text);
            assert!(text.contains("func.func"), "应含 func.func:\n{}", text);
        }
    }
}

#[cfg(not(feature = "melior"))]
pub mod jit {
    pub fn melior_not_enabled() -> ! {
        panic!(
            "melior feature 未启用。运行:\n  cargo build -p pebble-mlir --features melior\n\
             并确保 LLVM_CONFIG_PATH 指向 llvm-config（或其在 PATH 中）"
        )
    }
}
