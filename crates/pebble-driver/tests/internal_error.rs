//! 内部错误的对外契约：panic 不裸奔。
//!
//! 编译器自己的 bug（断言失败、越界、`unreachable!`）不能让用户看到 backtrace 和退出码 101：
//! 用户的自动化脚本只认「0/1/2/3/4」，101 会被当成未知故障；而一屏 backtrace
//! 对用户没有任何可执行信息。这里钉住两件事——正常路径退出码原样返回，
//! 内部 panic 变成固定的 70（由 hook 打一行人话，`guard_internal` 定码）。

use pebble_driver::{EXIT_INTERNAL_ERROR, guard_internal, install_panic_hook};

#[test]
fn normal_path_keeps_the_exit_code() {
    assert_eq!(guard_internal(|| 0), 0);
    assert_eq!(guard_internal(|| 2), 2);
}

#[test]
fn internal_panic_becomes_exit_70() {
    install_panic_hook();
    let code = guard_internal(|| panic!("boom: 不变量被打破"));
    assert_eq!(
        code, EXIT_INTERNAL_ERROR,
        "内部 panic 必须以 70 退出，而不是 101"
    );
}
