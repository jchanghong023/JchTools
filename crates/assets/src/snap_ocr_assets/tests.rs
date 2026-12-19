use super::tests_support::sha256_bytes;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

#[test]
fn checked_download_total_rejects_payload_over_manifest_size() {
    assert_eq!(
        super::checked_download_total(4, 6, 10).expect("边界大小应允许"),
        10
    );
    let error = super::checked_download_total(4, 7, 10).expect_err("超过清单大小必须在写盘前拒绝");
    assert!(error.contains("超过清单大小"));
}

// 覆盖 O-06/T-06/XB-10：目标自身以 .part 结尾时，取消也不得将其
// 当成下载临时文件删除；修复前 with_extension("part") 与目标重合。
#[test]
fn cancelled_download_preserves_destination_with_part_extension() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let destination = root.path().join("asset.part");
    fs::write(&destination, b"verified-existing").expect("预置已校验资产");

    let error = super::download_asset(
        "https://example.invalid/asset",
        &destination,
        b"verified-existing".len() as u64,
        &sha256_bytes(b"verified-existing"),
        &AtomicBool::new(true),
        &mut |_| {},
    )
    .expect_err("已取消的下载不得发起请求");

    assert!(error.contains("取消"), "{error}");
    assert_eq!(
        fs::read(&destination).expect("取消必须保留原有目标"),
        b"verified-existing"
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

// 覆盖 C-3：拉取中断（网络错误）必须与校验失败一样进入最多 3 次重试，
// 不得首次中断即整体失败（约 291MB 组件包弱网一次中断即作废、.part 报废）。
#[test]
fn download_asset_retries_after_stream_interruption() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let destination = root.path().join("asset.bin");
    let body = b"download-body".to_vec();
    let cancel = AtomicBool::new(false);
    let mut messages = Vec::new();
    let mut progress = |message: String| messages.push(message);
    let mut calls = 0_usize;
    let mut fetch = |partial: &Path, _progress: &mut dyn FnMut(String)| -> Result<(), String> {
        calls += 1;
        if calls < 3 {
            return Err("模拟网络中断".to_string());
        }
        fs::write(partial, &body).map_err(|error| error.to_string())
    };

    super::download_asset_with(
        &destination,
        &destination.with_extension("part"),
        body.len() as u64,
        &sha256_bytes(&body),
        &cancel,
        &mut progress,
        &mut fetch,
    )
    .expect("两次中断后第三次拉取应成功落位");

    assert_eq!(calls, 3, "中断后必须重试");
    assert_eq!(fs::read(&destination).expect("成功后必须原子落位"), body);
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.contains("下载中断，准备重试"))
            .count(),
        2,
        "应恰好发出两条中断重试提示：{messages:?}"
    );
}

// 覆盖 C-3：三次拉取全部中断时返回包含最后一次错误的失败，产物与 .part
// 均不残留。
#[test]
fn download_asset_fails_after_three_interruptions() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let destination = root.path().join("asset.bin");
    let cancel = AtomicBool::new(false);
    let mut progress = |_message: String| {};
    let mut calls = 0_usize;
    let mut fetch = |_partial: &Path, _progress: &mut dyn FnMut(String)| -> Result<(), String> {
        calls += 1;
        Err("模拟网络中断".to_string())
    };

    let error = super::download_asset_with(
        &destination,
        &destination.with_extension("part"),
        8,
        &"ab".repeat(32),
        &cancel,
        &mut progress,
        &mut fetch,
    )
    .expect_err("三次中断必须失败");

    assert_eq!(calls, 3, "重试次数上限为 3");
    assert!(
        error.contains("模拟网络中断"),
        "失败信息应包含最后一次错误：{error}"
    );
    assert!(!destination.exists(), "失败不得落位产物");
    assert!(
        !destination.with_extension("part").exists(),
        "失败后 .part 必须清理"
    );
}

// 覆盖 O-06/T-05：拉取已写入部分数据后同时遇到网络错误与用户取消，
// 不重试、不覆盖既有资产，并在返回取消前移除 .part。
#[test]
fn download_asset_cancellation_during_fetch_error_cleans_partial() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let destination = root.path().join("asset.bin");
    let partial = destination.with_extension("part");
    fs::write(&destination, b"existing").expect("预置既有资产");
    let cancel = AtomicBool::new(false);
    let mut calls = 0;
    let mut messages = Vec::new();
    let error = super::download_asset_with(
        &destination,
        &partial,
        8,
        &"ab".repeat(32),
        &cancel,
        &mut |message| messages.push(message),
        &mut |path, _| {
            calls += 1;
            fs::write(path, b"partial").expect("模拟部分下载");
            cancel.store(true, std::sync::atomic::Ordering::Release);
            Err("模拟网络中断".into())
        },
    )
    .expect_err("取消必须优先于网络重试");
    assert!(error.contains("取消"), "{error}");
    assert_eq!(calls, 1, "取消后不得重试");
    assert!(messages.is_empty(), "取消后不得发重试提示");
    assert!(!partial.exists(), "取消后不得残留部分下载");
    assert_eq!(fs::read(destination).unwrap(), b"existing");
}

// 覆盖 O-06/T-05：最终路径不能落位时保留占用项、清理已校验的 .part，
// 不把写入失败误报为下载成功或继续重试网络。
#[test]
fn download_asset_install_failure_cleans_partial_and_preserves_destination() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let destination = root.path().join("asset.bin");
    let partial = destination.with_extension("part");
    fs::create_dir(&destination).expect("用目录阻止文件落位");
    fs::write(destination.join("keep.txt"), b"keep").expect("预置占用项");
    let body = b"download";
    let mut calls = 0;
    let error = super::download_asset_with(
        &destination,
        &partial,
        body.len() as u64,
        &sha256_bytes(body),
        &AtomicBool::new(false),
        &mut |_| {},
        &mut |path, _| {
            calls += 1;
            fs::write(path, body).map_err(|error| error.to_string())
        },
    )
    .expect_err("目录占用必须阻止文件落位");
    assert!(error.contains("写入下载资产失败"), "{error}");
    assert_eq!(calls, 1, "落位失败不得重新下载");
    assert!(!partial.exists(), "落位失败必须清理 .part");
    assert_eq!(fs::read(destination.join("keep.txt")).unwrap(), b"keep");
}
