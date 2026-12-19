use super::*;

#[test]
fn valid_accepts_plain_single_line_names() {
    for name in ["demo123", "a", "A_B-1", "演示007", "user name"] {
        assert!(valid(name), "{name}");
    }
    // 恰好 256 个 UTF-16 单元（128 个代理对字符）仍可接受。
    assert!(valid(&"😀".repeat(128)));
}

#[test]
fn valid_rejects_identity_shaped_or_control_names() {
    for name in [
        "",
        " leading",
        "trailing ",
        "line\nbreak",
        "tab\tname",
        "DOMAIN\\demo",
        "demo/example",
        "demo@example.org",
        "\u{061c}demo",
        "\u{200b}demo",
        "\u{200e}demo",
        "\u{202e}demo",
        "\u{2066}demo",
        "\u{2069}demo",
    ] {
        assert!(!valid(name), "{name:?}");
    }
    assert!(!valid(&"a".repeat(257)));
    assert!(!valid(&"😀".repeat(129)));
}

#[test]
fn session_name_wins_and_invalid_session_falls_back_to_process_name() {
    assert_eq!(
        resolve_name(|| Some("远程用户".into()), || panic!("有效会话无需进程账号")),
        "远程用户"
    );
    assert_eq!(
        resolve_name(
            || Some("corp\\demo".into()),
            || process_string(|buffer, count| {
                buffer[..5].copy_from_slice(&[100, 101, 109, 111, 0]);
                *count = 5;
                1
            })
        ),
        "demo"
    );
    assert_eq!(resolve_name(|| None, || process_string(|_, _| 0)), "");
}

#[test]
fn session_releases_buffer_even_when_encoding_or_size_is_invalid() {
    for (name, bytes, expected) in [
        (vec![0x4f60, 0], 4, Some("你")),
        (vec![65], 2, Some("A")),
        (vec![0xd800, 0], 4, None),
        (vec![65, 0], 3, None),
        (vec![65, 0], 516, None),
    ] {
        let mut name = name;
        let pointer = name.as_mut_ptr();
        let mut freed = false;
        // SAFETY: 对于会被读取的长度，pointer 指向存活且足够长的 UTF-16 缓冲区。
        let actual = unsafe {
            session_string(
                |out, size| {
                    *out = pointer;
                    *size = bytes;
                    1
                },
                |returned| {
                    assert_eq!(returned, pointer);
                    freed = true;
                },
            )
        };
        assert!(freed);
        assert_eq!(actual.as_deref(), expected);
    }
    for status in [0, 1] {
        // SAFETY: 查询未返回缓冲区，解析器不得读取或释放它。
        assert!(unsafe {
            session_string(|_, _| status, |_| panic!("没有有效缓冲区"))
        }
        .is_none());
    }
}

#[test]
fn process_name_rejects_invalid_length_termination_encoding_and_identity() {
    for (name, size) in [
        (vec![65], 258),
        (vec![65], 1),
        (vec![0xd800, 0], 2),
        (vec![65, b'@'.into(), 65, 0], 4),
    ] {
        let actual = process_string(|buffer, count| {
            buffer[..name.len()].copy_from_slice(&name);
            *count = size;
            1
        });
        assert!(actual.is_none());
    }
}
