//! G-17 系统代理缺省值选择 UT：以注入快照与环境谓词替代注册表/环境读取。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::git_tools::testing::{any_ok, FakeGit};
use std::path::Path;

fn proxy(server: &str, bypass: &str) -> SystemProxy {
    SystemProxy::from_registry_values(1, Some(server), Some(bypass))
}

#[test]
fn defaults_follow_scheme_and_uppercase_variable() {
    let snapshot = proxy("gateway.corp.example:8080", "*.corp.example;<local>");
    assert_eq!(
        system_proxy_default_with("https://git.example/path", &snapshot, |_| false),
        Some(("https_proxy", "http://gateway.corp.example:8080".into()))
    );
    assert_eq!(
        system_proxy_default_with("http://git.example/path", &snapshot, |_| false),
        Some(("http_proxy", "http://gateway.corp.example:8080".into()))
    );
    assert_eq!(
        system_proxy_default_with("HTTPS://git.example/path", &snapshot, |_| false),
        Some(("https_proxy", "http://gateway.corp.example:8080".into()))
    );
}

#[test]
fn inherited_env_or_bypass_or_other_scheme_yield_no_default() {
    let snapshot = proxy("gateway.corp.example:8080", "*.corp.example;<local>");
    for present in ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        assert_eq!(
            system_proxy_default_with("https://git.example/path", &snapshot, |name| name
                == present),
            None,
            "已存在 {present} 时保留继承策略"
        );
    }
    // 命中例外表、无对应端点或非 HTTP(S) 目标都不补充缺省值。
    assert_eq!(
        system_proxy_default_with("https://git.corp.example/x", &snapshot, |_| false),
        None
    );
    let disabled = SystemProxy::from_registry_values(0, Some("gateway.corp.example:8080"), None);
    assert_eq!(
        system_proxy_default_with("https://git.example/x", &disabled, |_| false),
        None
    );
    for url in [
        "ssh://other.example/x",
        "file:///local",
        "git@other.example:x",
        "noscheme",
    ] {
        assert_eq!(
            system_proxy_default_with(url, &snapshot, |_| false),
            None,
            "{url}"
        );
    }
}

#[test]
fn public_entrypoint_skips_non_http_without_env_access() {
    let snapshot = proxy("gateway.corp.example:8080", "");
    for url in [
        "ssh://other.example/x",
        "file:///local",
        "git@other.example:x",
    ] {
        assert_eq!(system_proxy_default(url, &snapshot), None, "{url}");
    }
}

#[test]
fn environment_with_local_disabled_and_expanded_url() {
    let root = Path::new("C:\\repo");
    let snapshot = proxy("gateway.corp.example:8080", "*.corp.example;<local>");
    let read_proxy = || snapshot.clone();

    let git = FakeGit::new(vec![]);
    assert_eq!(
        environment_with(
            &git,
            root,
            ".",
            false,
            || panic!("本地远端不应读取代理"),
            |_| false
        )
        .unwrap(),
        None
    );
    assert_eq!(
        environment_with(&git, root, "origin", false, SystemProxy::default, |_| false).unwrap(),
        None
    );
    assert!(
        git.calls().is_empty(),
        "本地远端/未启用代理不应查询远端 URL"
    );

    let git = FakeGit::new(vec![any_ok("https://git.example/repo.git\n")]);
    assert_eq!(
        environment_with(&git, root, "origin", false, read_proxy, |_| false).unwrap(),
        Some(("https_proxy", "http://gateway.corp.example:8080".into()))
    );
    assert_eq!(git.calls(), vec![vec!["remote", "get-url", "origin"]]);

    let git = FakeGit::new(vec![any_ok("http://git.example/repo.git\n")]);
    assert_eq!(
        environment_with(&git, root, "origin", true, read_proxy, |_| false).unwrap(),
        Some(("http_proxy", "http://gateway.corp.example:8080".into()))
    );
    assert_eq!(
        git.calls(),
        vec![vec!["remote", "get-url", "--push", "origin"]]
    );

    let git = FakeGit::new(vec![crate::git_tools::testing::any_fail(
        2,
        "",
        "no remote",
    )]);
    assert!(environment_with(&git, root, "origin", false, read_proxy, |_| false).is_err());
}
