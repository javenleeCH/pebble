//! 数据定位符的规范化。
//!
//! 为什么要有这一层：locator 会进入 HIR、进入 canonical 字节、进入 manifest 的
//! 数据集身份——也就是说**它会进哈希**。如果不先规范化，同一份源码在 Windows 上写
//! `tests\data\orders.csv`、在 Linux 上写 `tests/data/orders.csv` 会得到两个不同的
//! HIR 哈希，回执与证据链的跨平台可复核性直接失效。
//!
//! 规范化规则（纯词法，不碰文件系统，不解析 `..`）：
//! 1. `\` 一律转 `/`（Windows 源码、lock 文件、命令行参数都常见）；
//! 2. 折叠重复分隔符（`//`，UNC 前缀除外）；
//! 3. 丢掉空的和 `.` 段（`./a//b` → `a/b`）；
//! 4. 幂等：规范化后的结果再规范化不变。
//!
//! 不做的：不解析 `..`（需要知道真实路径，属于运行期校验的事）、不改大小写
//! （大小写敏感的文件系统上那是两回事）、不转绝对路径（会把结果钉死在本机）。

/// 规范化数据定位符。幂等。
pub fn normalize_locator(raw: &str) -> String {
    let unified = raw.replace('\\', "/");
    // 根前缀必须留住：`/abs/a.csv` 与 `abs/a.csv` 是两条不同的路径，
    // 在 POSIX 上把前导斜杠丢掉等于把绝对路径变成相对路径（数据集会找不到）。
    // `//server/share` 的 UNC 前缀同理。
    let (prefix, rest) = if let Some(r) = unified.strip_prefix("//") {
        ("//", r)
    } else if let Some(r) = unified.strip_prefix('/') {
        ("/", r)
    } else {
        ("", unified.as_str())
    };
    let body = rest
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/");
    format!("{}{}", prefix, body)
}

#[cfg(test)]
mod tests {
    use super::normalize_locator;

    #[test]
    fn windows_separators_become_forward_slashes() {
        assert_eq!(
            normalize_locator(r"tests\data\orders.csv"),
            "tests/data/orders.csv"
        );
        assert_eq!(normalize_locator(r"D:\data\a.parquet"), "D:/data/a.parquet");
    }

    #[test]
    fn normalization_is_idempotent() {
        for raw in [
            r"tests\data\orders.csv",
            "tests/data/orders.csv",
            "./tests//data/./orders.csv",
            r"\\server\share\a.csv",
            "",
            ".",
            "/abs/path.csv",
        ] {
            let once = normalize_locator(raw);
            assert_eq!(normalize_locator(&once), once, "raw={raw:?}");
        }
    }

    #[test]
    fn dot_and_duplicate_segments_collapse() {
        assert_eq!(
            normalize_locator("./tests//data/./orders.csv"),
            "tests/data/orders.csv"
        );
        assert_eq!(normalize_locator("a/b/"), "a/b");
    }

    #[test]
    fn rooted_paths_stay_rooted() {
        // 回归：曾经把前导 `/` 当空段丢掉，Linux 上 `/home/x/a.csv` 变成 `home/x/a.csv`，
        // build 时算不到内容哈希，run 直接报 RUN-002（数据在 build 时不存在）。
        assert_eq!(normalize_locator("/home/x/a.csv"), "/home/x/a.csv");
        assert_eq!(normalize_locator("/home//x/./a.csv"), "/home/x/a.csv");
        assert_eq!(normalize_locator("/"), "/");
        assert_eq!(normalize_locator(r"\home\x\a.csv"), "/home/x/a.csv");
        assert_eq!(normalize_locator("D:/data/a.csv"), "D:/data/a.csv");
    }

    #[test]
    fn unc_prefix_is_preserved() {
        assert_eq!(
            normalize_locator(r"\\server\share\a.csv"),
            "//server/share/a.csv"
        );
    }

    #[test]
    fn parent_traversal_is_left_alone() {
        // `..` 不解析：词法层没有足够信息，留给运行期校验去判断越界
        assert_eq!(normalize_locator(r"..\data\a.csv"), "../data/a.csv");
    }

    #[test]
    fn both_spellings_meet_in_the_same_identity() {
        let a = format!("table:{}", normalize_locator(r"tests\data\orders.csv"));
        let b = format!("table:{}", normalize_locator("tests/data/orders.csv"));
        assert_eq!(a, b, "两种写法必须落到同一个数据集身份上");
    }
}
