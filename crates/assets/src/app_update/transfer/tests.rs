#![allow(clippy::unwrap_used)]

use std::cell::Cell;

use super::*;
use serde_json::{json, Value};
use ureq::{http::Response, Body};

const PAYLOAD: &[u8] = b"synthetic installer";
const NEXT: &str = "200.0.0";

fn offline_cnb(
    dir: &Path,
    cancel: &AtomicBool,
    progress: impl Fn(u64, u64),
    installed: &str,
    mut response: impl FnMut(&str) -> Result<Body, String>,
) -> Result<Option<String>, String> {
    check_repository(
        dir,
        cancel,
        progress,
        installed,
        system_proxy::SystemProxy::default,
        || Some("CNB".into()),
        &mut |download, _, _, ensure| {
            ensure()?;
            let coordinate = download
                .url()
                .strip_prefix(REPOSITORY)
                .unwrap()
                .strip_prefix('/')
                .unwrap();
            response(coordinate).map(Response::new)
        },
    )
}

struct Broken;
impl Read for Broken {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::ConnectionReset.into())
    }
}

fn index(version: &str, payload: &[u8]) -> Value {
    json!({
        "schema": 1,
        "channel": "release",
        "platform": "windows-x64",
        "version": version,
        "artifact": format!("installer/{version}/installer-{version}.exe"),
        "size": payload.len(),
        "sha256": hex::encode(Sha256::digest(payload)),
    })
}

#[test]
fn release_selection_compares_all_numeric_segments_and_rejects_other_channels() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    for (remote, installed, update) in [
        ("1.10.0", "1.9.9", Some("1.10.0")),
        ("1.10.0", "1.10.0", None),
        ("1.9.9", "1.10.0", None),
        ("1.10.1", "1.10.0", Some("1.10.1")),
    ] {
        let selected = offline_cnb(
            dir.path(),
            &cancel,
            |_, _| {},
            installed,
            |coordinate| {
                if coordinate == INDEX {
                    return Ok(Body::builder().data(index(remote, PAYLOAD).to_string()));
                }
                assert_eq!(Some(remote), update, "同版或旧版不得请求安装包");
                assert_eq!(
                    coordinate,
                    format!("installer/{remote}/installer-{remote}.exe")
                );
                Ok(Body::builder().data(PAYLOAD))
            },
        )
        .unwrap();
        assert_eq!(selected.as_deref(), update);
    }

    let unsupported = "不是受支持的 Windows x64 正式版清单";
    let invalid_version = "正式版版本号无效";
    let invalid_artifact = "正式版安装包坐标无效";
    let invalid_integrity = "安装包大小或 SHA-256 无效";
    for (field, invalid, reason) in [
        ("schema", json!(2), unsupported),
        ("channel", json!("debug"), unsupported),
        ("platform", json!("windows-arm64"), unsupported),
        ("version", json!("1.10.0-SNAPSHOT"), invalid_version),
        ("version", json!("1.10.0-rc.1"), invalid_version),
        ("version", json!("1.10"), invalid_version),
        ("version", json!("01.10.0"), invalid_version),
        (
            "artifact",
            json!("../installer/1.10.0/installer-1.10.0.exe"),
            invalid_artifact,
        ),
        (
            "artifact",
            json!("installer%2f1.10.0/installer-1.10.0.exe"),
            invalid_artifact,
        ),
        (
            "artifact",
            json!("https://github.com/installer.exe"),
            invalid_artifact,
        ),
        (
            "artifact",
            json!("installer/1.9.9/installer-1.9.9.exe"),
            invalid_artifact,
        ),
        ("size", json!(0), invalid_integrity),
        ("sha256", json!("A".repeat(64)), invalid_integrity),
    ] {
        let mut candidate = if field == "version" {
            // 安装包坐标与版本字段一致，确保只因版本格式被拒绝。
            index(invalid.as_str().unwrap(), PAYLOAD)
        } else {
            index("1.10.0", PAYLOAD)
        };
        candidate[field] = invalid;
        let result = offline_cnb(
            dir.path(),
            &cancel,
            |_, _| {},
            "1.9.0",
            |coordinate| {
                assert_eq!(coordinate, INDEX, "无效清单不得请求安装包：{candidate}");
                Ok(Body::builder().data(candidate.to_string()))
            },
        );
        let error = result.expect_err("无效清单必须拒绝，而不是判定已是最新版");
        assert!(error.contains(reason), "{candidate}: {error}");
    }
}

#[test]
fn only_a_valid_release_rollback_revokes_the_cached_installation() {
    for release in [APP_VERSION, "0.0.0", "199.0.0"] {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        cache_fixture(dir, NEXT, PAYLOAD);
        let check = |body: Result<String, String>| {
            offline_cnb(
                dir,
                &AtomicBool::new(false),
                |_, _| {},
                APP_VERSION,
                |coordinate| {
                    if coordinate != INDEX {
                        return Err("回退版本尚未同步".into());
                    }
                    body.clone().map(|data| Body::builder().data(data))
                },
            )
        };
        for failed in [Err("离线".into()), Ok("{}".into())] {
            assert!(check(failed).is_err());
            assert!(verified(dir, NEXT).is_ok());
        }
        let result = check(Ok(index(release, PAYLOAD).to_string()));
        if release == "199.0.0" {
            assert_eq!(result.unwrap_err(), "CNB 更新请求未完成：回退版本尚未同步");
        } else {
            assert_eq!(result.unwrap(), None);
        }
        assert_eq!(ready(dir).unwrap(), None);
        assert!(verified(dir, NEXT).is_err(), "旧通知不能启动已撤回版本");
    }
}

#[test]
fn failed_ready_index_publish_keeps_previous_update_and_retry_reuses_verified_download() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let previous_package = cache_fixture(dir, NEXT, PAYLOAD);
    let previous_index = fs::read(dir.join(READY_INDEX)).unwrap();
    let blocked = dir.join("stable-index.part");
    fs::create_dir(&blocked).unwrap();
    let unrelated = blocked.join("unrelated.txt");
    fs::write(&unrelated, b"keep this").unwrap();

    const RELEASE: &str = "201.0.0";
    let new_payload = b"next verified installer";
    let new_index = index(RELEASE, new_payload).to_string();
    let downloaded = Cell::new(false);
    let check = || {
        offline_cnb(
            dir,
            &AtomicBool::new(false),
            |_, _| {},
            APP_VERSION,
            |coordinate| {
                if coordinate == INDEX {
                    return Ok(Body::builder().data(new_index.clone()));
                }
                assert_eq!(coordinate, "installer/201.0.0/installer-201.0.0.exe");
                assert!(!downloaded.replace(true), "重试应复用已通过验证的安装包");
                Ok(Body::builder().data(new_payload.as_slice()))
            },
        )
    };

    let failure = check().unwrap_err();
    assert!(
        failure.contains("无法安全打开更新缓存") || failure.contains("更新缓存不是普通文件"),
        "{failure}"
    );
    assert!(downloaded.get(), "须先下载新包，再因缓存索引无法发布而失败");
    assert_eq!(fs::read(dir.join(READY_INDEX)).unwrap(), previous_index);
    assert_eq!(fs::read(previous_package).unwrap(), PAYLOAD);
    assert_eq!(ready(dir).unwrap().as_deref(), Some(NEXT));
    assert_eq!(fs::read(&unrelated).unwrap(), b"keep this");

    fs::remove_file(unrelated).unwrap();
    fs::remove_dir(blocked).unwrap();
    assert_eq!(check().unwrap().as_deref(), Some(RELEASE));
    assert_eq!(ready(dir).unwrap().as_deref(), Some(RELEASE));
    let (path, _) = verified(dir, RELEASE).unwrap();
    assert_eq!(fs::read(path).unwrap(), new_payload);
}

#[test]
fn oversize_index_and_initial_cancellation_are_rejected_without_fetching_package() {
    // 清单上限 8 KiB：尾随空白使总长越限时必须在解析前拒绝。
    let mut raw = index(NEXT, PAYLOAD).to_string().into_bytes();
    raw.resize(8192 + 1, b' ');
    let error = Manifest::read(raw.as_slice()).expect_err("越限清单必须拒绝");
    assert!(error.contains("过大"), "{error}");

    // 初始即取消：任何坐标都不请求。
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(true);
    let fetches = Cell::new(0);
    let error = offline_cnb(
        dir.path(),
        &cancel,
        |_, _| {},
        APP_VERSION,
        |_| {
            fetches.set(fetches.get() + 1);
            Err("不应发起请求".into())
        },
    )
    .expect_err("预置取消必须停止");
    assert!(error.contains("已停止"), "{error}");
    assert_eq!(fetches.get(), 0, "取消时不得请求任何坐标");
}

#[test]
fn valid_package_is_recovered_and_reused_but_equal_length_tampering_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let package_requests = Cell::new(0);
    let fetch = |coordinate: &str| {
        if coordinate == INDEX {
            Ok(Body::builder().data(index(NEXT, PAYLOAD).to_string()))
        } else {
            package_requests.set(package_requests.get() + 1);
            Ok(Body::builder().data(PAYLOAD))
        }
    };
    let check = || offline_cnb(dir.path(), &cancel, |_, _| {}, APP_VERSION, fetch);
    assert_eq!(check().unwrap().as_deref(), Some(NEXT));
    assert_eq!(ready(dir.path()).unwrap().as_deref(), Some(NEXT));
    assert_eq!(check().unwrap().as_deref(), Some(NEXT));
    assert_eq!(package_requests.get(), 1);
    assert!(verified(dir.path(), "199.0.0").is_err());
    let (path, file) = verified(dir.path(), NEXT).unwrap();
    drop(file);

    fs::write(path, vec![0; PAYLOAD.len()]).unwrap();
    assert!(ready(dir.path()).unwrap_err().contains("SHA-256"));
    assert!(verified(dir.path(), NEXT).unwrap_err().message.contains("SHA-256"));
    assert_eq!(check().unwrap().as_deref(), Some(NEXT));
    assert_eq!(package_requests.get(), 2);
}

#[test]
fn invalid_or_cancelled_download_leaves_previous_update_ready_and_no_partial() {
    let dir = tempfile::tempdir().unwrap();
    cache_fixture(dir.path(), NEXT, PAYLOAD);
    let cancel = AtomicBool::new(false);
    let expected = b"new package";
    for (body, reason, stop) in [
        (&b"short"[..], "未完整", false),
        (&b"new package plus"[..], "超过", false),
        (&b"not package"[..], "SHA-256", false),
        (&expected[..], "停止", true),
    ] {
        cancel.store(false, Ordering::Relaxed);
        let result = offline_cnb(
            dir.path(),
            &cancel,
            |written, _| {
                if stop && written > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            APP_VERSION,
            |coordinate| {
                Ok(if coordinate == INDEX {
                    Body::builder().data(index("201.0.0", expected).to_string())
                } else {
                    Body::builder().data(body)
                })
            },
        );
        assert!(result.unwrap_err().contains(reason));
        assert!(!dir.path().join("installer.part").exists());
        assert_eq!(ready(dir.path()).unwrap().as_deref(), Some(NEXT));
    }
}

#[test]
fn disk_full_during_stream_never_publishes_partial_installer() {
    struct FullDisk<'a>(&'a mut File, bool);
    impl Write for FullDisk<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.1 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.1 = true;
            self.0.write(&bytes[..1])
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let bytes = index(NEXT, PAYLOAD).to_string();
    let (manifest, _) = Manifest::read(bytes.as_bytes()).unwrap();
    let temporary = dir.path().join("installer.part");
    let package = manifest.package(dir.path());
    assert!(publish(temporary.clone(), &package, |file| {
        copy_verified(PAYLOAD, FullDisk(file, false), &manifest, |_| Ok(()))
    })
    .unwrap_err()
    .contains("无法保存更新缓存"));
    assert!(!package.exists());
    assert!(!temporary.exists());
    assert_eq!(ready(dir.path()).unwrap(), None);
}

#[cfg(windows)]
#[test]
fn locked_installer_cannot_be_changed_or_replaced_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let path = cache_fixture(dir.path(), NEXT, PAYLOAD);
    let (_, guard) = verified(dir.path(), NEXT).unwrap();
    assert!(File::open(&path).is_ok(), "启动器必须仍可读取安装包");
    assert!(OpenOptions::new().write(true).open(&path).is_err());
    assert!(fs::rename(&path, dir.path().join("moved.exe")).is_err());
    assert!(fs::remove_file(&path).is_err());
    drop(guard);
    fs::hard_link(&path, dir.path().join("alias.exe")).unwrap();
    assert!(verified(dir.path(), NEXT).unwrap_err().message.contains("硬链接"));
}

#[test]
fn recovery_rejects_missing_truncated_and_no_longer_new_installers() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    assert!(verified(dir, NEXT).unwrap_err().message.contains("没有已验证"));
    let path = cache_fixture(dir, NEXT, PAYLOAD);
    fs::remove_file(&path).unwrap();
    assert!(ready(dir).unwrap_err().contains("找不到已下载"));
    fs::write(path, b"short").unwrap();
    assert!(ready(dir).unwrap_err().contains("大小与正式版清单不符"));

    cache_fixture(dir, APP_VERSION, PAYLOAD);
    assert_eq!(ready(dir).unwrap(), None);
    assert!(verified(dir, APP_VERSION).unwrap_err().message.contains("已失效"));
}

#[test]
fn reclaim_removes_stale_index_without_removing_unknown_directory() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let package = cache_fixture(dir, APP_VERSION, PAYLOAD);
    fs::create_dir(dir.join("installer.part")).unwrap();
    let kept = dir.join("installer.part/user-data");
    fs::write(&kept, b"keep").unwrap();
    reclaim(dir);
    assert_eq!(ready(dir).unwrap(), None);
    assert!(!package.exists());
    assert!(!dir.join(READY_INDEX).exists());
    assert_eq!(fs::read(kept).unwrap(), b"keep");
}

#[test]
fn broken_installer_stream_does_not_replace_previous_ready_package() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    cache_fixture(dir, NEXT, PAYLOAD);
    fs::write(dir.join("installer.part"), b"stale").unwrap();
    let body = index("201.0.0", b"package").to_string();
    let result = offline_cnb(
        dir,
        &AtomicBool::new(false),
        |_, _| {},
        APP_VERSION,
        |coordinate| {
            if coordinate == INDEX {
                Ok(Body::builder().data(body.clone()))
            } else {
                Ok(Body::builder().reader(Broken))
            }
        },
    );
    assert!(result.unwrap_err().contains("读取安装包失败"));
    assert!(!dir.join("installer.part").exists());
    assert_eq!(ready(dir).unwrap().as_deref(), Some(NEXT));
}

#[test]
fn repository_redirect_never_replaces_verified_installer() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let old = cache_fixture(dir, NEXT, PAYLOAD);
    let newer = "201.0.0";
    let mut got_index = false;
    let error = check_repository(
        dir,
        &AtomicBool::new(false),
        |_, _| panic!("重定向正文不能作为安装包消费"),
        APP_VERSION,
        || system_proxy::SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), None),
        || None,
        &mut |download, settings, _, ensure_running| {
            ensure_running()?;
            let config = download.config(settings()).map_err(|error| error.to_string())?;
            assert_eq!(config.max_redirects(), 0);
            assert_eq!(config.https_only(), !got_index);
            if !got_index {
                assert_eq!(download.url(), format!("{REPOSITORY}/{INDEX}"));
                assert_eq!(download.route(), "proxy");
                got_index = true;
                Ok(Response::new(Body::builder().data(index(newer, b"package").to_string())))
            } else {
                assert_eq!(download.url(), "http://10.242.201.214:47863/JchTools-Setup.exe");
                assert_eq!(download.route(), "direct");
                Ok(Response::builder()
                    .status(302)
                    .header("Location", "https://other.invalid/installer.exe")
                    .body(Body::builder().data("package"))
                    .unwrap())
            }
        },
    )
    .expect_err("内网安装包不能重定向至其他来源");
    assert!(error.contains("发生跳转"), "{error}");
    assert_eq!(fs::read(old).unwrap(), PAYLOAD);
    assert_eq!(ready(dir).unwrap().as_deref(), Some(NEXT));
    assert!(!dir.join("installer.part").exists());
}



#[test]
fn cnb_override_downloads_verified_package_only_on_cache_miss() {
    let dir = tempfile::tempdir().unwrap();
    let reads = Cell::new(0);
    let mut downloads = 0;
    for _ in 0..2 {
        let result = check_repository(
            dir.path(),
            &AtomicBool::new(false),
            |_, _| {},
            APP_VERSION,
            || system_proxy::SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), None),
            || {
                reads.set(reads.get() + 1);
                Some("CNB".into())
            },
            &mut |download, settings, _, _| {
                assert_eq!(download.route(), "proxy");
                assert!(download.config(settings()).unwrap().https_only());
                let body = if download.url() == format!("{REPOSITORY}/{INDEX}") {
                    index(NEXT, PAYLOAD).to_string().into_bytes()
                } else {
                    assert_eq!(download.url(), format!("{REPOSITORY}/installer/{NEXT}/installer-{NEXT}.exe"));
                    downloads += 1;
                    PAYLOAD.to_vec()
                };
                Ok(ureq::http::Response::new(ureq::Body::builder().data(body)))
            },
        );
        assert_eq!(result.unwrap().as_deref(), Some(NEXT));
    }
    assert_eq!((reads.get(), downloads), (1, 1));
    assert_eq!(ready(dir.path()).unwrap().as_deref(), Some(NEXT));
}

#[test]
fn new_install_request_refreshes_a_stale_wait_marker() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let cancel = AtomicBool::new(false);
    for marker in [super::super::INSTALL_WAIT, super::super::NOTIFICATION_WAIT] {
        File::create(dir.join(marker))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(ensure_checking(dir, &cancel), Ok(()));
        let _waiting = super::super::installation::InstallWait::begin(dir, marker).unwrap();
        assert_eq!(
            ensure_checking(dir, &cancel),
            Err(super::super::INSTALL_YIELD.into())
        );
    }
}

#[test]
fn install_wait_marker_yields_and_body_budget_scales_with_size() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(super::super::INSTALL_WAIT), b"").unwrap();
    let fetches = Cell::new(0);
    let error = offline_cnb(
        dir.path(),
        &AtomicBool::new(false),
        |_, _| {},
        APP_VERSION,
        |_| {
            fetches.set(fetches.get() + 1);
            Err("不应发起请求".into())
        },
    )
    .expect_err("安装请求应让更新检查退出");
    assert_eq!(error, super::super::INSTALL_YIELD);
    assert_eq!(fetches.get(), 0);
    assert!(body_budget(1024) >= Duration::from_mins(30));
    assert!(body_budget(1024 * 1024 * 1024) > Duration::from_mins(30));
}

#[test]
fn installer_wait_interrupts_an_in_flight_check_before_releasing_update_lock() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let cancel = AtomicBool::new(false);
    let guard = crate::app_update::lock(dir).unwrap().unwrap();
    let (interrupted, wake) = std::sync::mpsc::channel();
    let ensure = || ensure_checking(dir, &cancel);
    let result = with_check_cancellation(&ensure, || interrupted.send(()).unwrap(), || {
        // The fake HTTP transport cannot return until the cancellation callback closes it.
        fs::write(dir.join(super::super::INSTALL_WAIT), b"install").unwrap();
        wake.recv_timeout(Duration::from_secs(2)).unwrap();
        ensure()
    });
    assert_eq!(result.unwrap_err(), super::super::INSTALL_YIELD);
    drop(guard);
    assert!(crate::app_update::lock(dir).unwrap().is_some());
}

#[test]
fn package_retry_reuses_index_coordinate_and_request_id_without_second_direct_attempt() {
    const PARTIAL: &[u8] = b"stale";
    for (already_direct, cancel_retry) in [(false, false), (true, false), (false, true)] {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let old = cache_fixture(dir, "199.0.0", b"previous");
        let old_index = fs::read(dir.join(READY_INDEX)).unwrap();
        let cancel = AtomicBool::new(false);
        let partial_written = Cell::new(0);
        let retrying = Cell::new(false);
        let mut requests = Vec::new();
        let result = check_repository(
            dir,
            &cancel,
            |written, _| {
                if !retrying.get() {
                    partial_written.set(written);
                } else if cancel_retry && written > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            APP_VERSION,
            || system_proxy::SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), None),
            || Some("CNB".into()),
            &mut |download, _, id, _| {
                let path = download.url().to_owned();
                let is_index = path.ends_with(".json");
                if !is_index && already_direct {
                    assert!(download.fallback_once(), "模拟公共客户端已用掉直连机会");
                }
                requests.push((path, id.to_owned(), download.route()));
                Ok(Response::new(if is_index {
                    Body::builder().data(index(NEXT, PAYLOAD).to_string())
                } else if already_direct || download.endpoint().is_some() {
                    Body::builder().reader(PARTIAL.chain(Broken))
                } else {
                    retrying.set(true);
                    Body::builder().data(PAYLOAD)
                }))
            },
        );
        assert_eq!(partial_written.get(), PARTIAL.len() as u64, "中断前应已写入部分安装包");
        assert!(!dir.join("installer.part").exists());
        assert_eq!(fs::read(old).unwrap(), b"previous");
        if already_direct || cancel_retry {
            assert_eq!(fs::read(dir.join(READY_INDEX)).unwrap(), old_index);
            assert_eq!(ready(dir).unwrap().as_deref(), Some("199.0.0"));
            assert!(verified(dir, "199.0.0").is_ok());
        }
        assert_eq!(requests[0].2, "proxy");
        assert!(requests[0].0.ends_with(".json"));
        assert!(requests[1].0.ends_with(".exe"));
        if already_direct {
            assert!(result.unwrap_err().contains("读取安装包失败"));
            assert_eq!(requests.len(), 2, "已经回退后的流中断不得产生第三个请求");
        } else {
            if cancel_retry {
                assert!(result.unwrap_err().contains("已停止"));
            } else {
                assert_eq!(result.unwrap().as_deref(), Some(NEXT));
                assert_eq!(ready(dir).unwrap().as_deref(), Some(NEXT));
                let (package, _) = verified(dir, NEXT).unwrap();
                assert_eq!(fs::read(package).unwrap(), PAYLOAD);
            }
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[1].2, "proxy");
            assert_eq!(requests[2].2, "direct_fallback");
            assert_eq!((&requests[1].0, &requests[1].1), (&requests[2].0, &requests[2].1));
            assert_ne!(requests[0].1, requests[1].1);
        }
    }
}

#[test]
fn wrong_center_content_length_is_rejected_before_body_is_read() {
    struct MustNotRead;
    impl Read for MustNotRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("已知长度不匹配时不能读取正文");
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let error = check_repository(
        temp.path(),
        &AtomicBool::new(false),
        |_, _| panic!("不能开始写入不匹配的安装包"),
        APP_VERSION,
        system_proxy::SystemProxy::default,
        || None,
        &mut |download, _, _, _| {
            if download.url().ends_with(".json") {
                Ok(Response::new(Body::builder().data(index(NEXT, PAYLOAD).to_string())))
            } else {
                Ok(Response::builder()
                    .header("Content-Length", (PAYLOAD.len() + 1).to_string())
                    .body(Body::builder().reader(MustNotRead)).unwrap())
            }
        },
    ).unwrap_err();
    assert!(error.contains("长度与正式版清单不符"), "{error}");
    assert!(!temp.path().join("installer.part").exists());
}

#[cfg(windows)]
#[test]
fn proxy_body_failure_retries_direct_once_and_reports_both_failures() {
    type ProxyFn = dyn FnMut() -> system_proxy::SystemProxy;
    type Download<'a> = jchtools_foundation::download_http::Download<'a>;
    type Settings = jchtools_foundation::download_http::Settings;
    fn run(
        dir: &Path,
        payload: &'static [u8],
        newer: &'static str,
        direct_ok: Option<bool>,
    ) -> (Result<Option<String>, String>, Vec<bool>) {
        let mut routes = Vec::new();
        let proxy: &mut ProxyFn = &mut || {
            system_proxy::SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), None)
        };
        let mut send = |download: &mut Download<'_>,
                        _settings: &dyn Fn() -> Settings,
                        _request_id: &str,
                        ensure_running: &dyn Fn() -> Result<(), String>|
         -> Result<ureq::http::Response<Body>, String> {
            ensure_running()?;
            let via_proxy = download.endpoint().is_some();
            routes.push(via_proxy);
            let body = if download.url().ends_with(".json") {
                if !via_proxy && direct_ok.is_none() {
                    fs::write(dir.join(super::super::INSTALL_WAIT), b"").unwrap();
                    return Err("直连被中断".into());
                }
                if via_proxy || direct_ok == Some(false) {
                    Body::builder().reader(Broken)
                } else {
                    Body::builder().data(index(newer, payload).to_string())
                }
            } else {
                assert_eq!(download.url(), "http://10.242.201.214:47863/JchTools-Setup.exe");
                assert!(!via_proxy);
                Body::builder().data(payload.to_vec())
            };
            Ok(ureq::http::Response::builder().status(200).body(body).unwrap())
        };
        let result = check_repository(
            dir,
            &AtomicBool::new(false),
            |_, _| {},
            APP_VERSION,
            proxy,
            || Some("unknown".into()),
            &mut send,
        );
        (result, routes)
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let newer = "201.0.0";
    let (result, routes) = run(dir, PAYLOAD, newer, Some(true));
    assert_eq!(result.unwrap().as_deref(), Some(newer));
    assert_eq!(routes, [true, false, false], "清单直连重试后从局域网下载");
    assert_eq!(ready(dir).unwrap().as_deref(), Some(newer));

    let clean = tempfile::tempdir().unwrap();
    let (result, routes) = run(clean.path(), PAYLOAD, newer, Some(false));
    let error = result.unwrap_err();
    assert!(error.contains("读取正式版清单失败"), "{error}");
    assert!(error.contains("直连重试失败"), "{error}");
    assert_eq!(routes, [true, false]);

    let (result, routes) = run(clean.path(), PAYLOAD, newer, None);
    assert_eq!(routes, [true, false]);
    assert_eq!(result.unwrap_err(), super::super::INSTALL_YIELD);
}
