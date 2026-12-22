#[test]
fn only_publishable_verification_groups_can_be_embedded() {
    assert!(valid("verify01abcdef"));
    assert!(valid("verify0123456789abcdef0123456789abcdef"));
    for invalid in [
        "verify01abcdeF",
        "Verify01abcdef",
        "verify0123456",
        "verify0123456789abcdef0123456789abcdef0",
        "verify01234567/other",
    ] {
        assert!(!valid(invalid), "{invalid}");
    }
}

/// 与发布工具的隔离坐标一致；路径区分大小写，不替调用方改写组名。
pub(crate) fn valid(group: &str) -> bool {
    group.strip_prefix("verify").is_some_and(|id| {
        (8..=32).contains(&id.len())
            && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}
