#![allow(clippy::unwrap_used)]

use super::*;

fn remote(cancel: &AtomicBool) -> Session<'_> {
    let git = Session {
        exe: find_git().unwrap(),
        root: tempfile::tempdir().unwrap(),
        url: "",
        cancel,
        interactive: false,
        #[cfg(feature = "realtest")]
        boundary: None,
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

fn text(value: &str) -> [Arc<Item>; 1] {
    [Arc::new(Item::Text(value.into()))]
}

fn install_snapshot(git: &Session<'_>, body: &str, marker: &str, data: impl AsRef<[u8]>) -> String {
    fs::write(git.root.path().join(body), data).unwrap();
    let oid = git.make_commit(body, marker).unwrap();
    fixture(git, &["update-ref", BRANCH, &oid]);
    oid
}

// CC-03：真实本地 Git 上收发、重发及分支隔离。
#[test]
fn replaces_only_the_dedicated_branch_with_parentless_snapshots() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    fs::write(remote.root.path().join(V1_BODY), "独立分支").unwrap();
    let main = remote.make_commit(V1_BODY, V1_MARKER).unwrap();
    fixture(&remote, &["update-ref", "refs/heads/main", &main]);
    check(url, &cancel).unwrap();
    assert_eq!(latest(url, &cancel).unwrap(), None);
    assert_eq!(receive(url, "", &cancel).unwrap(), None);

    let first_text = "第一行\r\n📝\n最后一行没有空格";
    send(url, &text(first_text), &cancel).unwrap();
    let (first, items) = receive(url, "", &cancel).unwrap().unwrap();
    assert_eq!(items, [Item::Text(first_text.into())]);
    assert_eq!(receive(url, &first, &cancel).unwrap(), None);

    let second_text = "第二份正文\n";
    send(url, &text(second_text), &cancel).unwrap();
    let (second, items) = receive(url, &first, &cancel).unwrap().unwrap();
    assert_ne!(second, first);
    assert_eq!(items, [Item::Text(second_text.into())]);
    assert_eq!(fixture(&remote, &["rev-list", BRANCH]), second);
    assert_eq!(fixture(&remote, &["rev-parse", "refs/heads/main"]), main);

    // 上一次已收到同样的文本，也应收到用户主动重新发送的版本。
    send(url, &text(second_text), &cancel).unwrap();
    let (resent, items) = receive(url, &second, &cancel).unwrap().unwrap();
    assert_ne!(resent, second);
    assert_eq!(items, [Item::Text(second_text.into())]);
    assert_eq!(fixture(&remote, &["rev-list", BRANCH]), resent);
    assert_eq!(latest(url, &cancel).unwrap(), Some(resent));
}

#[test]
fn protects_an_existing_ordinary_branch_even_if_shallow_fetch_hides_its_parent() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    fs::write(remote.root.path().join(V2_BODY), "普通文件").unwrap();
    let sample = remote.make_commit(V2_BODY, V2_MARKER).unwrap();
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
    assert_eq!(
        send(url, &text("拒绝覆盖"), &cancel).unwrap_err(),
        BAD_BRANCH
    );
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
            V2_MARKER,
        ],
    );
    fixture(&remote, &["update-ref", BRANCH, &with_parent]);
    // 已经见过的编号无需重新判型，不应报错或写入剪贴板。
    assert_eq!(receive(url, &with_parent, &cancel).unwrap(), None);
    assert_eq!(receive(url, "", &cancel).unwrap_err(), BAD_BRANCH);
    assert_eq!(
        send(url, &text("拒绝覆盖"), &cancel).unwrap_err(),
        BAD_BRANCH
    );
    assert_eq!(fixture(&remote, &["rev-parse", BRANCH]), with_parent);
}

// CC-02、CC-03：发送与接收均按原始字节总和严格限制。
#[test]
fn rejects_local_and_remote_payloads_at_the_utf8_size_limit() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    let words = "字".repeat((LIMIT - 1) / 3);
    let mut items = vec![Arc::new(Item::Text(words))];
    for size in [LIMIT + 1, 2 * LIMIT] {
        items.truncate(1);
        items.push(Arc::new(Item::File(
            "大小差额.bin".into(),
            vec![0; size - items[0].len()],
        )));
        let before = latest(url, &cancel).unwrap();
        assert_eq!(send(url, &items, &cancel).unwrap_err(), TOO_LARGE);
        assert_eq!(latest(url, &cancel).unwrap(), before);

        // 模拟非本机写入的格式正确、但原始字节总和超限的 Git 快照。
        let mut blob = Vec::new();
        wire::write(&mut blob, &items).unwrap();
        install_snapshot(&remote, V2_BODY, V2_MARKER, blob);
        assert_eq!(receive(url, "", &cancel).unwrap_err(), REMOTE_TOO_LARGE);
    }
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
    let error = send(url, &text("正文"), &cancel).unwrap_err();
    assert_eq!(
        error,
        "发送内容失败：远端拒绝过大的请求，请缩减内容后再发送。"
    );
    assert_eq!(receive(url, "", &cancel).unwrap(), None);
}

// CC-02、CC-03：元数据不占用原始内容配额，混合内容按顺序完整回传。
#[test]
fn round_trips_mixed_raw_bytes_at_one_mib() {
    use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};

    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    let bytes = |size| (0..size).map(|index| (index % 251) as u8).collect();
    let below = Arc::new(Item::File("临界.bin".into(), bytes(1_048_575)));
    send(url, std::slice::from_ref(&below), &cancel).unwrap();
    let (first, actual) = receive(url, "", &cancel).unwrap().unwrap();
    assert_eq!(actual.as_slice(), std::slice::from_ref(below.as_ref()));

    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&[0, 100, 255, 200], 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    let mut items = vec![
        Arc::new(Item::Text("前言\r\n𠮷\0".into())),
        Arc::new(Item::Image(png)),
        Arc::new(Item::File("数据.bin".into(), bytes(512 * 1024))),
        Arc::new(Item::File("空文件.txt".into(), Vec::new())),
        Arc::new(Item::Text("尾声\n".into())),
    ];
    let used = items.iter().map(|item| item.len()).sum::<usize>();
    items.insert(
        3,
        Arc::new(Item::File("二进制文件.dat".into(), bytes(1_048_576 - used))),
    );
    send(url, &items, &cancel).unwrap();
    let (_, actual) = receive(url, &first, &cancel).unwrap().unwrap();
    assert!(items.iter().map(Arc::as_ref).eq(&actual));
}

// CC-03：旧版专用根提交可读，新版发送覆盖的是同一条专用分支。
#[test]
fn receives_legacy_text_and_migrates_the_dedicated_branch() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    let legacy_text = "旧版发送内容\r\n📝\n结束";
    let legacy = install_snapshot(&remote, V1_BODY, V1_MARKER, legacy_text);
    let (actual_id, items) = receive(url, "", &cancel).unwrap().unwrap();
    assert_eq!(actual_id, legacy);
    assert_eq!(items, [Item::Text(legacy_text.into())]);

    send(url, &text("新格式"), &cancel).unwrap();
    let (new, items) = receive(url, &legacy, &cancel).unwrap().unwrap();
    assert_eq!(items, [Item::Text("新格式".into())]);
    assert_eq!(fixture(&remote, &["rev-list", BRANCH]), new);
    assert_eq!(
        fixture(&remote, &["ls-tree", "--name-only", BRANCH]),
        V2_BODY
    );
}

// CC-03：坏帧和路径型名称不得被当成成功接收。
#[test]
fn rejects_malformed_remote_snapshots_and_unsafe_file_names() {
    let cancel = AtomicBool::new(false);
    let remote = remote(&cancel);
    let url = address(&remote);
    let unsafe_name = Arc::new(Item::File("../本地.txt".into(), vec![1]));
    assert!(send(url, std::slice::from_ref(&unsafe_name), &cancel).is_err());

    let mut blob = Vec::new();
    wire::write(&mut blob, std::slice::from_ref(&unsafe_name)).unwrap();
    install_snapshot(&remote, V2_BODY, V2_MARKER, &blob);
    assert_eq!(receive(url, "", &cancel).unwrap_err(), wire::BAD_WIRE);

    blob.clear();
    wire::write(&mut blob, &text("文字")).unwrap();
    let end = blob.len();
    install_snapshot(&remote, V2_BODY, V2_MARKER, &blob[..end - 1]);
    assert_eq!(receive(url, "", &cancel).unwrap_err(), wire::BAD_WIRE);

    blob.push(0);
    install_snapshot(&remote, V2_BODY, V2_MARKER, &blob);
    assert_eq!(receive(url, "", &cancel).unwrap_err(), wire::BAD_WIRE);
}

// CC-01 / G-17：只在隔离的本地裸仓库中核对重写，不能访问远端或写入持久远端。
#[test]
fn proxy_selection_uses_git_fetch_and_push_rewrites_without_persisting_remote() {
    let cancel = AtomicBool::new(false);
    let mut git = remote(&cancel);
    git.url = "https://clipboard.invalid/repo.git";
    fixture(
        &git,
        &[
            "config",
            "url.https://read.invalid/.insteadOf",
            "https://clipboard.invalid/",
        ],
    );
    fixture(
        &git,
        &[
            "config",
            "url.ssh://write.invalid/.pushInsteadOf",
            "https://clipboard.invalid/",
        ],
    );
    let before = fixture(&git, &["remote"]);
    assert_eq!(
        git.network_url(false).unwrap(),
        "https://read.invalid/repo.git"
    );
    assert_eq!(
        git.network_url(true).unwrap(),
        "ssh://write.invalid/repo.git"
    );
    assert_eq!(fixture(&git, &["remote"]), before);
}
