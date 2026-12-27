use super::*;

pub(super) fn item(path: &str) -> Item {
    Item {
        ip: "192.168.1.20".into(),
        path: path.into(),
        file: r"C:\reports\report.pdf".into(),
    }
}

#[test]
fn default_and_port_boundaries_produce_only_valid_urls() {
    assert_eq!(Config::default().port, 47863);
    assert_eq!(Item::default().ip, "127.0.0.1");
    assert!(Config::default().validate().is_ok());
    let mut config = Config { items: vec![item("/files/report.pdf")], ..Config::default() };
    assert_eq!(config.urls(0).unwrap(), (
        "http://192.168.1.20:47863/files/report.pdf".into(),
        "http://192.168.1.20:47863/files/report.pdf/updated-at".into(),
    ));
    for port in [1, 65535] {
        config.port = port;
        assert_eq!(config.urls(0).unwrap().0, format!("http://192.168.1.20:{port}/files/report.pdf"));
    }
    config.port = 0;
    assert!(config.validate().unwrap_err().contains("1 至 65535"));
    assert!(config.urls(0).is_err());
    config.port = 1;
    assert!(config.urls(1).is_err());
    for ip in ["", "::1", "192.168.1.21:80", "0.0.0.0", "224.1.1.1", "255.255.255.255"] {
        config.items[0].ip = ip.into();
        assert!(config.urls(0).unwrap_err().contains("IPv4"));
    }
}

#[test]
fn different_adapter_urls_round_trip_through_one_route_table() {
    let mut config = Config {
        items: vec![item("/中文 报告/"), item("/中文 报告"), item("/Case"), item("/case"), item("/")],
        ..Config::default()
    };
    // 这两项下载键不同，但时间键共享同一条路径，仍必须判重。
    assert!(routes(&config).unwrap_err().contains("冲突"));
    config.items[1].path = "/另一个 文件".into();
    config.items[1].ip = "10.24.1.4".into();
    let table = routes(&config).unwrap();
    let (download, query) = config.urls(0).unwrap();
    let encoded = "/%E4%B8%AD%E6%96%87%20%E6%8A%A5%E5%91%8A/";
    assert_eq!(download, format!("http://192.168.1.20:47863{encoded}"));
    assert_eq!(query, format!("http://192.168.1.20:47863{encoded}updated-at"));
    assert_eq!(config.urls(1).unwrap().0, "http://10.24.1.4:47863/%E5%8F%A6%E4%B8%80%E4%B8%AA%20%E6%96%87%E4%BB%B6");
    assert_eq!(config.urls(4).unwrap().1, "http://192.168.1.20:47863/updated-at");
    let match_target = |target: &str| table.get(&request_key(target).unwrap()).copied();
    assert_eq!(match_target(&format!("{encoded}?file=another.pdf")), Some((0, false)));
    assert_eq!(match_target(&format!("{}updated-at", encoded.to_ascii_lowercase())), Some((0, true)));
    assert_eq!(match_target(encoded.trim_end_matches('/')), None);
    assert_eq!(match_target("/Case"), Some((2, false)));
    assert_eq!(match_target("/case"), Some((3, false)));
    assert_eq!(match_target("/updated-at"), Some((4, true)));
}

#[test]
fn collisions_compare_decoded_download_and_query_keys_in_both_orders() {
    for (first, second) in [
        ("/a", "/a"),
        ("/a", "/%61"),
        ("/a", "/a/updated-at"),
        ("/a/updated-at", "/a"),
        ("/a/", "/a/%75pdated-at"),
    ] {
        let mut other = item(second);
        other.ip = "10.0.0.2".into();
        let config = Config { items: vec![item(first), other], ..Config::default() };
        let error = routes(&config).unwrap_err();
        assert!(error.contains("第 2 项") && error.contains("第 1 项冲突"), "{first} 与 {second}: {error}");
    }
}

#[test]
fn encoded_download_and_update_links_must_fit_the_minimum_http_request() {
    use crate::http::HEADER_LIMIT;
    let mut config = Config { items: vec![item("/")], ..Config::default() };
    let overhead = "GET  HTTP/1.1\r\nHost: 192.168.1.20:47863\r\n\r\n".len();
    let max_path = HEADER_LIMIT - overhead;
    let unicode = "文".repeat(900);
    let remainder = max_path - "/".len() - unicode.len() * 3 - "/updated-at".len();
    config.items[0].path = format!("/{unicode}{}", "x".repeat(remainder));
    let (_, query) = config.urls(0).unwrap();
    let (_, target) = query.split_once("192.168.1.20:47863").unwrap();
    assert_eq!(target.len(), max_path);
    config.items[0].path.push('x');
    assert!(config.urls(0).unwrap_err().contains("更新时间"));
    assert!(config.validate().unwrap_err().contains("第 1 项"));
    config.items[0].path.push_str("xxxxxxxxxxx");
    assert!(config.urls(0).unwrap_err().contains("下载"));
}

#[test]
fn invalid_paths_cannot_be_copied_or_resolved() {
    for path in [
        "", "a", "http://host/a", "/a#f", "/.", "/%2e.", "/x/../a",
        "/a%2fb", "/a%5Cb", r"/a\b", "/a%", "/a%1", "/%G0", "/%0G", "/a%ff",
        "/a\n", "/a%00", "/a%C2%85",
    ] {
        let config = Config { items: vec![item(path)], ..Config::default() };
        assert!(config.urls(0).is_err(), "不可复制 {path:?}");
        assert!(request_key(path).is_none(), "不可请求 {path:?}");
    }
    let config = Config { items: vec![item("/a?x=1")], ..Config::default() };
    assert!(config.urls(0).is_err());
    assert_eq!(request_key("/a?x=1").as_deref(), Some("/a"));
}

#[test]
fn one_decode_pass_preserves_literal_reserved_characters() {
    let config = Config { items: vec![item("/a%252f%b0"), item("/literal%25%23%3f+x")], ..Config::default() };
    assert!(config.urls(0).is_err());
    let (url, _) = config.urls(1).unwrap();
    assert_eq!(url, "http://192.168.1.20:47863/literal%25%23%3F%2Bx");
    assert_eq!(request_key("/literal%25%23%3F%2Bx?unrelated").as_deref(), Some("/literal%#?+x"));
    assert_eq!(request_key("/a%252f").as_deref(), Some("/a%2f"));
    assert!(request_key("/a%2f").is_none());
}

#[test]
fn draft_validation_rejects_non_local_file_syntax() {
    let mut invalid = item("/path");
    invalid.file = r"\\remote\share\file.pdf".into();
    let config = Config { items: vec![invalid], ..Config::default() };
    assert!(config.validate().unwrap_err().contains("第 1 项"));
}

#[test]
fn lost_receipt_is_reconciled_against_exact_saved_revision_and_draft() {
    let draft = Config { revision: 41, items: vec![item("/a"), item("/b")], ..Config::default() };
    let mut saved = draft.clone();
    assert!(!draft.is_committed(&saved));
    saved.revision = next_revision(41, draft.revision).unwrap();
    assert!(draft.is_committed(&saved));
    assert!(next_revision(saved.revision, draft.revision).unwrap_err().contains("当前修订 42"));
    saved.items.swap(0, 1);
    assert!(!draft.is_committed(&saved));
    saved.items.swap(0, 1);
    saved.port += 1;
    assert!(!draft.is_committed(&saved));
    let exhausted = Config { revision: u64::MAX, ..Config::default() };
    assert!(next_revision(exhausted.revision, exhausted.revision).is_err());
    assert!(!exhausted.is_committed(&Config::default()));
}
