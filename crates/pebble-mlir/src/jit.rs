//! melior JIT（ch17/18）：构建 MLIR IR 对象（ch17）→ LLVM lowering → 机器码执行（ch18）。
//!
//! ch14 生成了 MLIR **文本**（审计工件）；ch17 把它变成**真正的 MLIR IR 对象**；
//! ch18 走完最后一公里：IR → LLVM 方言 → 机器码 → 执行，与 ch15 解释器差分。
//!
//! 前提：`--features mlir-jit` 且系统上有 MLIR C 库
//! （Windows: tools/llvm/install；Linux: apt install libmlir-dev）

#[cfg(feature = "mlir-jit")]
mod melior_impl {
    use melior::{
        Context,
        dialect::{DialectRegistry, arith, func},
        ir::{
            Block, BlockLike, Location, Module, Region, RegionLike,
            attribute::{StringAttribute, TypeAttribute},
            operation::OperationLike,
            r#type::IntegerType,
        },
        pass,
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

        let block = Block::new(&[i64_type.into(), i64_type.into()], &[location, location])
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

    /// ch18：checked-add 的 MLIR 文本。P0 语义（i64 溢出 → null）全部编码在 IR 里：
    ///
    /// - 溢出检测用 xor-符号位惯用法：`(sum^a) & (sum^b) < 0` ⟺ 加法溢出
    /// - null 的物理表示 = i128 打包 ABI：**高 64 位是 null 标志，低 64 位是值**。
    ///   值必须用 extui 零扩展（不能 extsi）——符号扩展会把负值的高 64 位全部填 1，
    ///   淹没 null 标志位。这是 ABI 设计决定：高位只属于标志。
    ///   （ch14 文本里的 `!pebble.opt<i64>` 到了可执行层就是这个 (flag, value) 对——
    ///   「null 在原生后端怎么传播」的具体答案，invoke_packed 单 result 槽即可承载。）
    ///
    /// `llvm.emit_c_interface` 是 ExecutionEngine::invoke_packed 的调用约定要求。
    const CHECKED_ADD_MLIR: &str = r#"
        module {
          func.func @checked_add(%a: i64, %b: i64) -> i128
              attributes { llvm.emit_c_interface } {
            %c0 = arith.constant 0 : i64
            %sum = arith.addi %a, %b : i64
            %xa = arith.xori %sum, %a : i64
            %xb = arith.xori %sum, %b : i64
            %bad = arith.andi %xa, %xb : i64
            %ovf = arith.cmpi slt, %bad, %c0 : i64
            %val = arith.select %ovf, %c0, %sum : i64
            %valw = arith.extui %val : i64 to i128
            %flagw = arith.extui %ovf : i1 to i128
            %c64 = arith.constant 64 : i128
            %shifted = arith.shli %flagw, %c64 : i128
            %res = arith.ori %shifted, %valw : i128
            return %res : i128
          }
        }
    "#;

    /// ch18：checked-add 的 JIT 实例——**编译一次，调用多次**（JIT 的意义所在）。
    ///
    /// 所有权论证：`ExecutionEngine` 创建时已把 MLIR 模块翻译成自持有的 LLVM IR
    /// （机器码随之 JIT 完成），不回引用 MLIR Context/Module——所以引擎可以脱离
    /// 那些短命对象存活。这正是 melior 把 `ExecutionEngine` 设计成无生命周期参数的原因。
    pub struct CheckedAddJit {
        engine: melior::ExecutionEngine,
    }

    impl CheckedAddJit {
        /// 全链路：MLIR 文本 → IR 对象 → convert-to-llvm → OrcJIT 编译成机器码。
        pub fn new() -> Result<Self, String> {
            // 1. 文本 → IR 对象（与 ch14 的 canonical 文本同一条解析路径）
            let context = create_context();
            let mut module = Module::parse(&context, CHECKED_ADD_MLIR)
                .ok_or("MLIR 文本解析失败（parse 返回 None）")?;
            if !module.as_operation().verify() {
                return Err("checked_add IR 验证失败".to_string());
            }

            // 2. convert-to-llvm：arith.addi/xori/andi/cmpi/select/extui/shli/ori
            //    + func.func/return 全部降为 LLVM 方言。
            let pass_manager = pass::PassManager::new(&context);
            pass_manager.add_pass(pass::conversion::create_to_llvm());
            pass_manager
                .run(&mut module)
                .map_err(|e| format!("convert-to-llvm 失败: {:?}", e))?;

            // 3. OrcJIT：翻译成自持有的 LLVM IR + 编译成机器码。
            //    此后 context/module 可以被释放（见所有权论证）。
            let engine = melior::ExecutionEngine::new(&module, 2, &[], false, false)
                .map_err(|e| format!("ExecutionEngine 创建失败: {:?}", e))?;

            Ok(Self { engine })
        }

        /// 调用已编译的机器码。返回 `(值, 是否为null)`；溢出时 `(0, true)`——
        /// 与解释器 `eval_arith(Add, I64(a), I64(b))` 的 `Value::Null` 对齐。
        pub fn call(&self, a: i64, b: i64) -> Result<(i64, bool), String> {
            // packed 调用约定：参数指针在前，result 槽在后。
            let mut arg_a = a;
            let mut arg_b = b;
            let mut packed: i128 = 0;
            unsafe {
                self.engine
                    .invoke_packed(
                        "checked_add",
                        &mut [
                            &mut arg_a as *mut i64 as *mut (),
                            &mut arg_b as *mut i64 as *mut (),
                            &mut packed as *mut i128 as *mut (),
                        ],
                    )
                    .map_err(|e| format!("invoke_packed 失败: {:?}", e))?;
            }
            // 解包：高 64 位 = null 标志（值零扩展，高位只可能来自标志），低 64 位 = 值。
            Ok((packed as i64, (packed >> 64) != 0))
        }
    }

    /// ch18：单发便捷函数（每次重建引擎——仅测试/演示用；热路径请持 `CheckedAddJit`）。
    pub fn jit_checked_add(a: i64, b: i64) -> Result<(i64, bool), String> {
        let jit = CheckedAddJit::new()?;
        jit.call(a, b)
    }
}

#[cfg(feature = "mlir-jit")]
pub use melior_impl::{CheckedAddJit, build_add_function, jit_checked_add};

#[cfg(test)]
#[cfg(feature = "mlir-jit")]
mod tests {
    use super::*;

    #[test]
    fn build_and_verify_add() {
        let text = build_add_function().expect("构建 MLIR add 函数");
        println!("{}", text);
        assert!(text.contains("arith.addi"), "应含 addi:\n{}", text);
        assert!(text.contains("func.func"), "应含 func.func:\n{}", text);
    }

    /// ch18 差分第一课：常规值。
    #[test]
    fn jit_add_basic() {
        assert_eq!(jit_checked_add(1, 2), Ok((3, false)));
        assert_eq!(jit_checked_add(-5, 3), Ok((-2, false)));
        assert_eq!(jit_checked_add(0, 0), Ok((0, false)));
    }

    /// ch18 差分第二课：溢出边界——i64 溢出必须产生 null 标志（P0 checked-null）。
    #[test]
    fn jit_add_overflow() {
        let max = i64::MAX;
        let min = i64::MIN;
        assert_eq!(jit_checked_add(max, 1), Ok((0, true)), "上溢");
        assert_eq!(jit_checked_add(min, -1), Ok((0, true)), "下溢");
        assert_eq!(jit_checked_add(max, max), Ok((0, true)), "MAX+MAX");
        assert_eq!(jit_checked_add(min, min), Ok((0, true)), "MIN+MIN");
        // 不溢出的边界值必须保持原值（MIN+0 合法）
        assert_eq!(jit_checked_add(min, 0), Ok((min, false)), "MIN+0 不溢出");
        assert_eq!(jit_checked_add(-1, 1), Ok((0, false)), "-1+1");
    }

    /// ch18 差分第三课：JIT 与解释器全量对拍——P0 语义封闭到机器码层。
    /// 编译一次、调用 1033 次（JIT 的正确姿势），覆盖边界 + 确定性伪随机 1024 组。
    #[test]
    fn jit_matches_interpreter() {
        use crate::eval::{Row, Value, eval_expr};
        use pebble_hir::{BinOp, Literal, THirExpr, Type};

        let dummy_span = pebble_diagnostic::Span::new(0, 0);

        // 解释器侧：eval_arith(Add, I64(a), I64(b)) —— checked_add 失败 → Null
        let interpreter = |a: i64, b: i64| -> Value {
            let expr = THirExpr::Binary {
                op: BinOp::Add,
                left: Box::new(THirExpr::Literal {
                    value: Literal::Int(a),
                    ty: Type::I64,
                    span: dummy_span,
                }),
                right: Box::new(THirExpr::Literal {
                    value: Literal::Int(b),
                    ty: Type::I64,
                    span: dummy_span,
                }),
                ty: Type::I64,
                span: dummy_span,
            };
            eval_expr(&expr, &Row::new()).expect("解释器求值失败")
        };

        let mut cases: Vec<(i64, i64)> = vec![
            (1, 2),
            (i64::MAX, 1),
            (i64::MIN, -1),
            (i64::MAX, i64::MAX),
            (i64::MIN, i64::MIN),
            (i64::MAX, 0),
            (i64::MIN, 0),
            (-1, 1),
            (4611686018427387904, 4611686018427387903), // MAX/2 + (MAX/2-1)，不溢出
        ];
        // LCG 确定性伪随机：64 位全空间探索
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..1024 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            cases.push((seed as i64, (seed >> 32) as i64));
        }

        // 编译一次（JIT 的意义所在），全部用例共用同一份机器码
        let jit = CheckedAddJit::new().expect("JIT 编译失败");

        for (a, b) in cases {
            let expected = interpreter(a, b);
            let (val, null) = jit
                .call(a, b)
                .unwrap_or_else(|e| panic!("JIT 失败 ({a}, {b}): {e}"));
            match expected {
                Value::I64(e) => {
                    assert!(!null, "({a}, {b}): 解释器={e} 非 null，但 JIT 给了 null");
                    assert_eq!(val, e, "({a}, {b}): 值不一致 JIT={val} 解释器={e}");
                }
                Value::Null => {
                    assert!(null, "({a}, {b}): 解释器=null，但 JIT 给了值 {val}");
                }
                other => panic!("解释器返回了意外类型: {other:?}"),
            }
        }
    }

    /// ch20 前置探针：AOT 的两个未证环节一次验完。
    ///
    /// 1. `dump_to_object_file` 能把 LLVM 方言模块落成宿主对象文件（Windows=x64 COFF）；
    /// 2. `rustc -C link-arg=<obj>` 能把它链进独立 exe，i128 结果按 C ABI 正确往返
    ///    （MSVC x64 下 i128 经 sret 指针传递——两侧同为 LLVM ABI 降级，应一致）。
    ///
    /// 探针跑通才动工正式实现（aot.rs + pebble-runtime）——这是「骨架先行」纪律
    /// 在编译器自己身上的应用：先证明发射与链接的最窄路径，再铺全。
    ///
    /// **只跑 Windows**：断言写死了 COFF 魔数（0x8664）、`.exe` 名字与 MSVC 的 i128
    /// 传递约定。Linux 上是 ELF + 无后缀可执行文件，另一套字节与 ABI——不是同一件事，
    /// 不在这里假装通用；真要在 Linux 上守 AOT，得写一份 ELF 版断言。
    #[cfg(windows)]
    #[test]
    fn probe_dump_object_and_rustc_link() {
        use melior::{
            Context, dialect::DialectRegistry, ir::Module, ir::operation::OperationLike, pass,
            utility::register_all_dialects,
        };

        // 与 CHECKED_ADD_MLIR 同体，但符号名独立（探针不污染正式名字空间）
        const PROBE_MLIR: &str = r#"
        module {
          func.func @pebble_probe_add(%a: i64, %b: i64) -> i128
              attributes { llvm.emit_c_interface } {
            %c0 = arith.constant 0 : i64
            %sum = arith.addi %a, %b : i64
            %xa = arith.xori %sum, %a : i64
            %xb = arith.xori %sum, %b : i64
            %bad = arith.andi %xa, %xb : i64
            %ovf = arith.cmpi slt, %bad, %c0 : i64
            %val = arith.select %ovf, %c0, %sum : i64
            %valw = arith.extui %val : i64 to i128
            %flagw = arith.extui %ovf : i1 to i128
            %c64 = arith.constant 64 : i128
            %shifted = arith.shli %flagw, %c64 : i128
            %res = arith.ori %shifted, %valw : i128
            return %res : i128
          }
        }
        "#;

        let registry = DialectRegistry::new();
        register_all_dialects(&registry);
        let context = Context::new();
        context.append_dialect_registry(&registry);
        context.load_all_available_dialects();

        let mut module = Module::parse(&context, PROBE_MLIR).expect("探针模块解析失败");
        assert!(module.as_operation().verify(), "探针 IR 验证失败");

        let pass_manager = pass::PassManager::new(&context);
        pass_manager.add_pass(pass::conversion::create_to_llvm());
        pass_manager
            .run(&mut module)
            .expect("探针 convert-to-llvm 失败");

        // enable_object_dump=true：允许引擎把编译产物落盘
        let engine = melior::ExecutionEngine::new(&module, 2, &[], true, false)
            .expect("探针 ExecutionEngine 创建失败");

        // 先 invoke 一次（触发编译；不同 MLIR 版本的 dump 语义可能依赖「已编译」）
        let mut a = 1i64;
        let mut b = 2i64;
        let mut packed: i128 = 0;
        unsafe {
            engine
                .invoke_packed(
                    "pebble_probe_add",
                    &mut [
                        &mut a as *mut i64 as *mut (),
                        &mut b as *mut i64 as *mut (),
                        &mut packed as *mut i128 as *mut (),
                    ],
                )
                .expect("探针 invoke 失败");
        }
        assert_eq!((packed as i64, (packed >> 64) != 0), (3, false));

        // （lookup 实验的结论，已验证：`engine.lookup(name)` 返回的是裸名
        //   符号（ciface 体，SysV 风格 i128 返回），不是 packed 包装——
        //   所以 AOT 侧只能直接 extern 声明 `_mlir_<name>` 符号，无法借
        //   lookup 拿到与 invoke_packed 相同的入口。）

        // 1. 落盘对象文件
        let out_dir = std::env::temp_dir().join("pebble-aot-probe");
        std::fs::create_dir_all(&out_dir).expect("创建探针目录失败");
        let obj = out_dir.join("probe.o");
        let _ = std::fs::remove_file(&obj);
        engine.dump_to_object_file(obj.to_str().expect("路径转 UTF-8"));
        assert!(
            obj.exists(),
            "对象文件未生成：{}（dump_to_object_file 静默失败？）",
            obj.display()
        );
        let bytes = std::fs::read(&obj).expect("读取对象文件失败");
        assert!(bytes.len() > 64, "对象文件过小：{} 字节", bytes.len());
        // 宿主是 Windows x64：COFF，机器类型 0x8664（小端 64 86）
        assert_eq!(&bytes[0..2], &[0x64, 0x86], "不是 x64 COFF 对象文件");

        // 2. 生成独立 exe 的源码并 rustc 直驱链接。
        //
        //    **ABI 教训（本探针的第一个发现）**：MLIR 的 C 接口包装
        //    （`_mlir_ciface_*` / 裸名 `pebble_probe_add`）对 i128 返回走
        //    RAX:RDX 寄存器对（SysV 风格）；rustc 的 windows-msvc 目标对
        //    extern "C" i128 返回走 sret 隐藏指针（Win64 风格）——两侧
        //    LLVM 降级不一致，直接声明 extern "C" -> i128 会拿到未写过的
        //    栈内存（探针实测：三组边界全错）。
        //
        //    正确入口是 **packed ABI**：`_mlir_<name>` 符号，单参数 = 指针
        //    数组（参数指针在前、结果槽在后）——`invoke_packed` 调用的就是
        //    它，ch18/19 已在进程内证明可靠。AOT 与 JIT 共用同一 ABI：
        //    编组代码只有一份，才不会出现「同一坑踩两次」。
        let main_rs = out_dir.join("probe_main.rs");
        std::fs::write(
            &main_rs,
            r#"
extern "C" {
    fn _mlir_pebble_probe_add(args: *mut *mut ());
}
fn call(a: i64, b: i64) -> (i64, bool) {
    let mut r: i128 = 0;
    let mut a = a;
    let mut b = b;
    let mut slots: [*mut (); 3] = [
        &mut a as *mut i64 as *mut (),
        &mut b as *mut i64 as *mut (),
        &mut r as *mut i128 as *mut (),
    ];
    unsafe { _mlir_pebble_probe_add(slots.as_mut_ptr()) };
    (r as i64, (r >> 64) != 0)
}
fn main() {
    let (v1, n1) = call(1, 2);
    let (v2, n2) = call(i64::MAX, 1);
    let (v3, n3) = call(i64::MIN, 0);
    println!("{v1} {n1}\n{v2} {n2}\n{v3} {n3}");
}
"#,
        )
        .expect("写出探针 main 失败");

        let exe = out_dir.join("probe.exe");
        let _ = std::fs::remove_file(&exe);
        let link_arg = format!("-Clink-arg={}", obj.display());
        let status = std::process::Command::new("rustc")
            .arg(&main_rs)
            .arg("-o")
            .arg(&exe)
            .arg(&link_arg)
            .arg("--edition=2021")
            .status()
            .expect("启动 rustc 失败");
        assert!(status.success(), "rustc 链接探针 exe 失败：{status:?}");
        assert!(exe.exists(), "exe 未生成：{}", exe.display());

        // 3. 运行 exe：i128 C ABI 的三组边界（普通 / 上溢→null / MIN+0 不溢出）
        let output = std::process::Command::new(&exe)
            .output()
            .expect("运行探针 exe 失败");
        assert!(
            output.status.success(),
            "探针 exe 退出码异常：{:?}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines,
            vec!["3 false", "0 true", "-9223372036854775808 false"],
            "AOT 探针 exe 输出与 checked-null 语义不符：{stdout:?}"
        );
    }
}
