#![allow(clippy::unwrap_used)]

use super::*;

fn remote(cancel: &AtomicBool) -> Session<'_> {
    let git = Session {
        exe: find_git().unwrap(),
        root: tempfile::tempdir().unwrap(),
        url: "",
        cancel,
        interactive: false,
    };
    git.init(None).unwrap();
    git
}

fn address<'a>(remote: &'a Session<'_>) -> &'a str {
    remote.root.path().to_str().unwrap()
}

fn fixture(git: &Session<'_>, args: &[&str]) -> String {
    String::from_utf8(git.run("准备本地 Git 测试", args).unwrap())
        .unwrap()
        .trim_end()
        .into()
}

#[test]
fn replaces_only_the_dedicated_branch_with_parentless_snapshots() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    let main = remote.make_commit("独立分支").unwrap();
    fixture(&remote, &["update-ref", "refs/heads/main", &main]);
    check(url, &cancel).unwrap();
    assert_eq!(receive(url, "", &cancel).unwrap(), None);

    let first_text = "第一行\r\n📝\n最后一行没有空格";
    send(url, first_text, &cancel).unwrap();
    let (first, text) = receive(url, "", &cancel).unwrap().unwrap();
    assert_eq!(text, first_text);
    assert_eq!(receive(url, &first, &cancel).unwrap(), None);

    send(url, "第二份正文\n", &cancel).unwrap();
    let (second, text) = receive(url, &first, &cancel).unwrap().unwrap();
    assert_ne!(second, first);
    assert_eq!(text, "第二份正文\n");
    assert_eq!(fixture(&remote, &["rev-list", BRANCH]), second);
    assert_eq!(fixture(&remote, &["rev-parse", "refs/heads/main"]), main);

    // 上一次已收到同样的文本，也应收到用户主动重新发送的版本。
    send(url, "第二份正文\n", &cancel).unwrap();
    let (resent, text) = receive(url, &second, &cancel).unwrap().unwrap();
    assert_ne!(resent, second);
    assert_eq!(text, "第二份正文\n");
    assert_eq!(fixture(&remote, &["rev-list", BRANCH]), resent);
}

#[test]
fn protects_an_existing_ordinary_branch_even_if_shallow_fetch_hides_its_parent() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    let sample = remote.make_commit("ordinary text").unwrap();
    let tree = fixture(&remote, &["rev-parse", &format!("{sample}^{{tree}}")]);
    let ordinary = fixture(
        &remote,
        &[
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            &tree,
            "-m",
            "ordinary root",
        ],
    );
    fixture(&remote, &["update-ref", BRANCH, &ordinary]);
    assert_eq!(receive(url, "", &cancel).unwrap_err(), BAD_BRANCH);
    assert_eq!(send(url, "拒绝覆盖", &cancel).unwrap_err(), BAD_BRANCH);
    assert_eq!(fixture(&remote, &["rev-parse", BRANCH]), ordinary);

    let with_parent = fixture(
        &remote,
        &[
            "-c",
            "commit.gpgSign=false",
            "commit-tree",
            &tree,
            "-p",
            &ordinary,
            "-m",
            MARKER,
        ],
    );
    fixture(&remote, &["update-ref", BRANCH, &with_parent]);
    // 已经见过的编号无需重新判型，不应报错或写入剪贴板。
    assert_eq!(receive(url, &with_parent, &cancel).unwrap(), None);
    assert_eq!(receive(url, "", &cancel).unwrap_err(), BAD_BRANCH);
    assert_eq!(send(url, "拒绝覆盖", &cancel).unwrap_err(), BAD_BRANCH);
    assert_eq!(fixture(&remote, &["rev-parse", BRANCH]), with_parent);
}

#[test]
fn rejects_local_and_remote_payloads_at_the_utf8_size_limit() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    let mut text = "字".repeat(LIMIT / 3);
    text.push('a');
    assert_eq!(send(url, &text, &cancel).unwrap_err(), TOO_LARGE);
    assert_eq!(receive(url, "", &cancel).unwrap(), None);

    let oversized = remote.make_commit(&text).unwrap();
    fixture(&remote, &["update-ref", BRANCH, &oversized]);
    assert!(receive(url, "", &cancel)
        .unwrap_err()
        .contains("远端正文达到或超过"));

    assert_eq!(text.pop(), Some('a'));
    send(url, &text, &cancel).unwrap();
    assert_eq!(receive(url, "", &cancel).unwrap().unwrap().1, text);
}

#[test]
fn reports_remote_pack_size_refusal_without_returning_raw_git_diagnostics() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    fixture(
        &remote,
        &["config", "--local", "receive.maxInputSize", "64"],
    );
    let error = send(url, "正文", &cancel).unwrap_err();
    assert_eq!(
        error,
        "发送正文失败：远端拒绝过大的请求，请缩减正文后再发送。"
    );
    assert_eq!(receive(url, "", &cancel).unwrap(), None);
}
