#![allow(clippy::unwrap_used)]

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use jchtools_foundation::app_exit::Phase;
use rusqlite::Connection;
use std::cell::{Cell, RefCell};
use std::io;

fn create_sync_request(path: &Path) -> Result<File> {
    submit_sync_request(path, &jchtools_foundation::logging::new_operation_id())
}

fn memory_db() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT);")
        .unwrap();
    connection
}

fn set(connection: &Connection, key: &str, value: &str) {
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [key, value],
        )
        .unwrap();
}


#[test]
fn check_result_texts_and_failure_classification() {
    let cases = [
        (CheckResult::Waiting, "等待首次检查", false),
        (CheckResult::Updated, "已更新注册表 Token", false),
        (CheckResult::Unchanged, "Token 未变化，无需写入", false),
        (
            CheckResult::ReadFailed,
            "读取凭据失败；保留已有 Token",
            true,
        ),
        (
            CheckResult::DecodeFailed,
            "凭据格式或 Base64 无效；保留已有 Token",
            true,
        ),
        (
            CheckResult::DecryptFailed,
            "CurrentUser DPAPI 解密失败；保留已有 Token",
            true,
        ),
        (
            CheckResult::InvalidUtf8,
            "解密结果不是有效 UTF-8；保留已有 Token",
            true,
        ),
        (
            CheckResult::RegistryFailed,
            "注册表访问失败；保留已有 Token",
            true,
        ),
    ];
    for (result, text, failed) in cases {
        assert_eq!(result.text(), text);
        assert_eq!(result.failed(), failed);
        let encoded = serde_json::to_string(&result).unwrap();
        assert_eq!(
            serde_json::from_str::<CheckResult>(&encoded).unwrap(),
            result
        );
    }
    assert_eq!(CheckResult::default(), CheckResult::Waiting);
}

#[test]
fn status_record_round_trip_and_publish() {
    let connection = memory_db();
    let state = read_record(&connection).unwrap();
    assert_eq!(state.result, CheckResult::Waiting);
    assert!(!state.running);
    let published = Status {
        running: true,
        pid: Some(42),
        detail: None,
        interval_seconds: 30,
        last_check: Some("2026-12-19T00:00:00+08:00".into()),
        result: CheckResult::Updated,
    };
    publish_to(&connection, &published).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (control, service) = prepare_service(dir.path(), 42).unwrap().unwrap();
    drop(control);
    assert_eq!(read_status(&connection, dir.path()).unwrap().pid, Some(42));
    drop(service);
    let stale = read_status(&connection, dir.path()).unwrap();
    assert!(!stale.running);
    assert_eq!(stale.pid, None);
    assert_eq!(stale.result, CheckResult::Updated);
    let mut next = published.clone();
    next.result = CheckResult::Unchanged;
    publish_to(&connection, &next).unwrap();
    assert_eq!(
        read_record(&connection).unwrap().result,
        CheckResult::Unchanged
    );
    set(&connection, "codeagent_status", "{broken");
    assert!(read_record(&connection).is_err());
    let broken = Connection::open_in_memory().unwrap();
    let error = publish_to(&broken, &published).unwrap_err();
    assert!(error.starts_with("保存 CodeAgent 状态失败："), "{error}");
    assert!(!error.contains("app_settings"), "{error}");
    assert_eq!(read_record(&broken).unwrap_err(), "读取 CodeAgent 状态失败");
}

#[test]
fn startup_refreshes_once_without_catching_up_or_honoring_obsolete_settings() {
    let now = chrono::Utc::now();
    let recent = (now - chrono::TimeDelta::minutes(10)).to_rfc3339();
    let old = (now - chrono::TimeDelta::days(3)).to_rfc3339();
    for (last_check, result) in [
        (None, "Waiting"),
        (Some(recent.as_str()), "Unchanged"),
        (Some(recent.as_str()), "DecryptFailed"),
        (Some(old.as_str()), "Updated"),
    ] {
        let db = memory_db();
        set(&db, "codeagent_auto_sync", "false");
        set(&db, "codeagent_interval_seconds", "1");
        set(&db, "codeagent_status", &serde_json::json!({
            "running": false, "pid": null, "interval_seconds": 1,
            "last_check": last_check, "result": result,
        }).to_string());
        let dir = tempfile::tempdir().unwrap();
        let state = read_status(&db, dir.path()).unwrap();
        assert_eq!(state.interval_seconds, 1800);
        assert_eq!(state.last_check.as_deref(), last_check);
        assert_eq!(state.detail, None);
        let path = sync_request_path(dir.path(), 42);
        let publish = |state: &Status| publish_to(&db, state);
        let mut poll = ServicePoll::new(Some(&db), 42, publish);
        let intake = Intake::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let checks = Cell::new(0);
        poll.tick(&intake, &path, start, |_| {
            checks.set(checks.get() + 1);
            (Ok(CheckResult::Updated), "startup".into())
        }, publish);
        assert_eq!(checks.get(), 1);
        assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("startup"));
        poll.tick(&intake, &path, start, |_| panic!("不得补跑停机期间的周期"), publish);
        let client = create_sync_request(&path).unwrap();
        poll.tick(&intake, &path, at(600), |_| (Ok(CheckResult::Unchanged), "manual".into()), publish);
        wait_for_sync(client, || Ok(true), || true, || panic!("未回执")).unwrap();
        poll.tick(&intake, &path, at(1799), |_| panic!("周期提前"), publish);
        poll.tick(&intake, &path, at(1800), |_| (Ok(CheckResult::Updated), "scheduled".into()), publish);
        assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("scheduled"));
    }
}

#[test]
fn wide_encoding_is_nul_terminated_utf16() {
    assert_eq!(wide(""), [0]);
    assert_eq!(wide("A"), [65, 0]);
    let encoded = wide("测😀");
    assert_eq!(encoded.len(), 4);
    assert_eq!(encoded[3], 0);
    assert_eq!(String::from_utf16(&encoded[..3]).unwrap(), "测😀");
}

#[test]
fn decode_base64_round_trip_and_rejects_garbage() {
    assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
    assert_eq!(
        decode_base64(&STANDARD.encode([0u8, 1, 2, 255])).unwrap(),
        [0, 1, 2, 255]
    );
    assert_eq!(decode_base64(""), Err(CheckResult::DecodeFailed));
    assert_eq!(decode_base64("!!!"), Err(CheckResult::DecodeFailed));
}

fn credential_json(encoded_token: &str) -> Vec<u8> {
    serde_json::json!({"idaasOAuth": {"xAuthToken": encoded_token}})
        .to_string()
        .into_bytes()
}

#[test]
fn synchronize_rejects_bad_sources_before_touching_registry() {
    let result = synchronize(
        |_| panic!("missing location must not be read"),
        fake_unprotect,
        locations_for(None),
        |_, _| panic!("failed check must not update the token"),
    );
    assert_eq!(result.unwrap_err().result, CheckResult::ReadFailed);

    let cases: Vec<(io::Result<Vec<u8>>, CheckResult)> = vec![
        (Err(io::ErrorKind::NotFound.into()), CheckResult::ReadFailed),
        (Ok(b"not json".to_vec()), CheckResult::DecodeFailed),
        (Ok(b"{}".to_vec()), CheckResult::DecodeFailed),
        (Ok(credential_json("!!!")), CheckResult::DecodeFailed),
        (
            Ok(credential_json(&STANDARD.encode([9, 9, 9]))),
            CheckResult::DecryptFailed,
        ),
        (
            Ok(credential_json(&STANDARD.encode(fake_protect(&[0xff, 0x80])))),
            CheckResult::InvalidUtf8,
        ),
    ];
    for (bytes, expected) in cases {
        let result = synchronize(
            |_| bytes,
            fake_unprotect,
            locations_for(Some("synthetic-profile".into())),
            |_, _| panic!("failed check must not update the token"),
        );
        assert_eq!(result.unwrap_err().result, expected);
    }
}

#[test]
fn lock_contention_is_classified_and_second_acquire_defers() {
    let expected_code = fs2::lock_contended_error().raw_os_error().unwrap();
    assert!(is_lock_contended(&io::Error::from_raw_os_error(
        expected_code
    )));
    assert!(!is_lock_contended(&io::Error::from_raw_os_error(
        expected_code + 1
    )));

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("unit.lock");
    let first = std::fs::File::create(&path).unwrap();
    let held = try_acquire_lock(first, "test_contended", "held", "failed")
        .unwrap()
        .expect("first acquire succeeds");
    let second = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let deferred = try_acquire_lock(second, "test_contended", "held", "failed").unwrap();
    assert!(deferred.is_none());
    drop(held);
    let third = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(try_acquire_lock(third, "test_contended", "held", "failed")
        .unwrap()
        .is_some());
}

struct RegistryProbe<'a> {
    query_code: u32,
    kind: u32,
    current: &'a [u16],
    read_code: u32,
    read_kind: u32,
    write_code: u32,
    written: &'a RefCell<Vec<u16>>,
}

impl RegistryValue for RegistryProbe<'_> {
    fn query(&self, kind: &mut u32, size: &mut u32, value: Option<&mut [u16]>) -> u32 {
        *size = (self.current.len() * 2) as u32;
        if let Some(value) = value {
            *kind = self.read_kind;
            if self.read_code == ERROR_SUCCESS {
                value.copy_from_slice(self.current);
            }
            self.read_code
        } else {
            *kind = self.kind;
            self.query_code
        }
    }

    fn set(&self, value: &[u16], size: u32) -> u32 {
        if self.write_code == ERROR_SUCCESS {
            self.written.borrow_mut().extend_from_slice(&value[..size as usize / 2]);
        }
        self.write_code
    }
}

#[test]
fn credential_sync_writes_only_when_registry_value_needs_replacement() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_MORE_DATA};
    const TOKEN: &str = "新😀";
    const PREVIOUS_TOKEN: &str = "旧😀";
    const TOKEN_UTF16: [u16; 4] = [0x65b0, 0xd83d, 0xde00, 0];
    let other = wide(PREVIOUS_TOKEN);
    let short = wide("旧");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".cac").join(".credentials.json");
    std::fs::create_dir(root.path().join(".cac")).unwrap();
    std::fs::write(&path, credential_json(&STANDARD.encode(fake_protect(TOKEN.as_bytes())))).unwrap();
    let written = RefCell::new(Vec::new());
    let base = RegistryProbe {
        query_code: ERROR_SUCCESS,
        kind: REG_SZ,
        current: &TOKEN_UTF16,
        read_code: ERROR_SUCCESS,
        read_kind: REG_SZ,
        write_code: ERROR_SUCCESS,
        written: &written,
    };
    use CheckResult::{RegistryFailed, Unchanged, Updated};
    let cases = [
        (Ok(RegistryProbe { ..base }), Ok(Unchanged)),
        (
            Ok(RegistryProbe {
                current: &other,
                ..base
            }),
            Ok(Updated),
        ),
        (
            Ok(RegistryProbe {
                current: &short,
                ..base
            }),
            Ok(Updated),
        ),
        (
            Ok(RegistryProbe {
                query_code: ERROR_FILE_NOT_FOUND,
                ..base
            }),
            Ok(Updated),
        ),
        (Ok(RegistryProbe { kind: 0, ..base }), Ok(Updated)),
        (Ok(RegistryProbe { read_kind: 0, ..base }), Ok(Updated)),
        (
            Ok(RegistryProbe {
                query_code: ERROR_ACCESS_DENIED,
                ..base
            }),
            Err(("查询长度", ERROR_ACCESS_DENIED)),
        ),
        (
            Ok(RegistryProbe {
                read_code: ERROR_MORE_DATA,
                ..base
            }),
            Err(("读取", ERROR_MORE_DATA)),
        ),
        (
            Ok(RegistryProbe {
                current: &other,
                write_code: ERROR_ACCESS_DENIED,
                ..base
            }),
            Err(("写入", ERROR_ACCESS_DENIED)),
        ),
        (Err(ERROR_ACCESS_DENIED), Err(("打开", ERROR_ACCESS_DENIED))),
    ];
    for (entry, expected) in cases {
        let outcome = synchronize(
            |source| std::fs::read(source),
            fake_unprotect,
            locations_for(Some(root.path().as_os_str().to_owned())),
            |subkey, token| update_registry_with(subkey, token, |key| {
                assert_eq!(key, "Environment");
                entry
            }),
        );
        match expected {
            Err((stage, code)) => {
                let error = outcome.unwrap_err();
                assert_eq!(error.result, RegistryFailed);
                assert!(
                    error.detail.contains(&format!("{stage} HKCU\\Environment")),
                    "{}",
                    error.detail
                );
                assert!(
                    error.detail.contains(&format!("Windows 错误码 {code}）")),
                    "{}",
                    error.detail
                );
                assert!(!error.detail.contains(TOKEN) && !error.detail.contains(PREVIOUS_TOKEN));
            }
            Ok(expected) => assert_eq!(outcome.unwrap(), expected),
        }
        let expected_write = if expected == Ok(Updated) {
            TOKEN_UTF16.as_slice()
        } else {
            &[]
        };
        assert_eq!(written.take(), expected_write);
    }
}

#[test]
fn business_failure_skips_sync_and_preserves_its_own_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let path = sync_request_path(dir.path(), 42);
    let db = memory_db();
    let publish = |state: &Status| publish_to(&db, state);
    let mut poll = ServicePoll::new(Some(&db), 42, publish);
    let intake = Intake::default();
    let client = create_sync_request(&path).unwrap();
    let recovery = intake.refresh();
    poll.tick(&intake, &path, Instant::now(), |cancel| {
        assert!(!cancel());
        let outcome = refresh_credentials(|| Err("退出码 17".into()), || panic!("测试失败不能触碰凭据"));
        (outcome, "failed".into())
    }, publish);
    assert_eq!(recovery.get(), Some(&false));
    let state = read_record(&db).unwrap();
    assert_eq!(state.result, CheckResult::TestFailed);
    let error = wait_for_sync(client, || Ok(true), || true, || panic!("未回执")).unwrap_err();
    assert_eq!(state.detail.as_deref(), Some(error.as_str()));
    assert!(error.contains("业务测试失败") && error.contains("退出码 17") && error.contains("未同步"));
}

#[test]
fn test_precedes_sync_and_failure_details_never_include_source_content() {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;

    const SOURCE: &str = "sentinel-invalid-json";
    const CIPHERTEXT: &str = "sentinel-ciphertext";
    const DECRYPT_ERROR: &str = "访问被拒绝";
    const TOKEN: &str = "sentinel-plaintext";
    let encoded = STANDARD.encode(CIPHERTEXT);
    for (expected, stage) in [
        (CheckResult::DecodeFailed, "JSON"),
        (CheckResult::DecryptFailed, "DPAPI"),
        (CheckResult::RegistryFailed, "HKCU\\Environment"),
    ] {
        let db = memory_db();
        let dir = tempfile::tempdir().unwrap();
        let path = sync_request_path(dir.path(), 42);
        let client = create_sync_request(&path).unwrap();
        let intake = Intake::default();
        let publish = |state: &Status| publish_to(&db, state);
        let mut poll = ServicePoll::new(Some(&db), 42, publish);
        let tested = Cell::new(false);
        poll.tick(&intake, &path, Instant::now(), |_| {
            let outcome = refresh_credentials(|| {
                tested.set(true);
                Ok(())
            }, || {
                assert!(tested.get());
                synchronize(
                    |_| Ok(if expected == CheckResult::DecodeFailed {
                        SOURCE.as_bytes().to_vec()
                    } else {
                        credential_json(&encoded)
                    }),
                    |ciphertext| {
                        assert_eq!(ciphertext, CIPHERTEXT.as_bytes());
                        match expected {
                            CheckResult::DecryptFailed => Err(io::Error::other(DECRYPT_ERROR)),
                            CheckResult::RegistryFailed => Ok(TOKEN.as_bytes().to_vec()),
                            _ => panic!("JSON 无效不能解密"),
                        }
                    },
                    locations_for(Some("fixture".into())),
                    |subkey, token| {
                        assert_eq!(expected, CheckResult::RegistryFailed, "源凭据失败不能访问注册表");
                        assert_eq!(token, TOKEN);
                        update_registry_with::<RegistryProbe<'_>>(subkey, token, |_| {
                            Err(ERROR_ACCESS_DENIED)
                        })
                    },
                )
            });
            (outcome, "failed".into())
        }, publish);
        let status = read_record(&db).unwrap();
        assert_eq!(status.result, expected);
        let error = wait_for_sync(client, || Ok(true), || true, || panic!("未回执")).unwrap_err();
        assert_eq!(status.detail.as_deref(), Some(error.as_str()));
        assert!(error.contains("凭证同步失败") && error.contains(stage));
        if expected == CheckResult::RegistryFailed {
            assert!(error.contains("Windows 错误码"));
        }
        for secret in [SOURCE, CIPHERTEXT, encoded.as_str(), TOKEN] {
            assert!(!error.contains(secret), "状态或回执泄露凭据相关内容：{secret}");
        }
    }
}

#[test]
fn on_demand_refresh_joins_periodic_work_and_cancels_only_without_waiters() {
    let dir = tempfile::tempdir().unwrap();
    let path = sync_request_path(dir.path(), 42);
    let mut poll = ServicePoll::new(None, 42, |_| Ok(()));
    let intake = Intake::default();
    let now = Instant::now();
    let mut joined = None;
    poll.tick(&intake, &path, now, |cancel| {
        joined = Some(intake.refresh());
        assert!(!cancel());
        (refresh_credentials(|| Ok(()), || Ok(CheckResult::Updated)), "periodic".into())
    }, |_| Ok(()));
    assert_eq!(joined.unwrap().get(), Some(&true));
    poll.tick(&intake, &path, now, |_| panic!("不能重复执行"), |_| Ok(()));
    let recovery = intake.refresh();
    poll.tick(&intake, &path, now, |cancel| {
        assert!(!cancel());
        drop(recovery);
        assert!(cancel());
        (refresh_credentials(|| Err("已取消".into()), || panic!("不得同步")), "cancelled".into())
    }, |_| Ok(()));
    assert_eq!(poll.state.result, CheckResult::Updated);
    assert_eq!(poll.state.last_check.as_deref(), Some("periodic"));
}

#[test]
fn periodic_due_time_takes_over_in_flight_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = sync_request_path(dir.path(), 42);
    let intake = Intake::default();
    let mut poll = ServicePoll::new(None, 42, |_| Ok(()));
    let start = Instant::now();
    let due = start + PERIOD;
    poll.tick(&intake, &path, start, |_| (Ok(CheckResult::Updated), "initial".into()), |_| Ok(()));
    let now = Cell::new(due - Duration::from_secs(1));
    let recovery = intake.refresh();
    poll.tick_with_clock(&intake, &path, now.get(), || now.get(), |cancel| {
        assert!(!cancel());
        now.set(due);
        drop(recovery);
        assert!(!cancel(), "scheduled round takes over after its due time");
        (Ok(CheckResult::Unchanged), "reused".into())
    }, |_| Ok(()));
    poll.tick(&intake, &path, due, |_| panic!("periodic refresh already completed"), |_| Ok(()));
    assert_eq!(poll.state.last_check.as_deref(), Some("reused"));
    poll.tick(&intake, &path, due + PERIOD, |_| (Ok(CheckResult::Updated), "next cycle".into()), |_| Ok(()));
    assert_eq!(poll.state.last_check.as_deref(), Some("next cycle"));
}

#[test]
fn invalid_plaintext_never_opens_the_registry() {
    for token in ["", "before\0after"] {
        assert_eq!(
            update_registry_with::<RegistryProbe<'_>>("Environment", token, |_| {
                panic!("invalid plaintext must not open the registry")
            }).unwrap_err().result,
            CheckResult::RegistryFailed
        );
    }
}

#[test]
fn registry_read_rejects_invalid_sizes_and_uses_size_from_value_query() {
    use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
    for (code, bytes) in [(ERROR_FILE_NOT_FOUND, 8), (ERROR_SUCCESS, 2), (ERROR_SUCCESS, 5), (ERROR_SUCCESS, 65_538)] {
        assert_eq!(
            read_registry_token("test", |buffer, size| {
                assert!(buffer.is_none(), "invalid size cannot trigger a read");
                *size = bytes;
                code
            }).unwrap_err(),
            "本机凭据不可用"
        );
    }
    for (code, bytes) in [(ERROR_MORE_DATA, 64), (ERROR_SUCCESS, 2), (ERROR_SUCCESS, 5)] {
        assert_eq!(
            read_registry_token("test", |buffer, size| {
                if buffer.is_some() {
                    *size = bytes;
                    code
                } else {
                    *size = 8;
                    ERROR_SUCCESS
                }
            }).unwrap_err(),
            "本机凭据不可用"
        );
    }
    for (data, expected) in [
        ([0x41, 0, 0x42, 0], Ok("A".into())),
        ([0xd800, 0, 0x42, 0], Err("本机凭据格式无效".into())),
    ] {
        assert_eq!(
            read_registry_token("test", |buffer, size| {
                if let Some(buffer) = buffer {
                    buffer.copy_from_slice(&data);
                    *size = 4;
                } else {
                    *size = 8;
                }
                ERROR_SUCCESS
            }),
            expected
        );
    }
}

#[test]
fn maintenance_waits_for_process_exit_and_lock_release_before_clearing_request() {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let request = root.join("codeagent-service.stop");
    let (control, service) = prepare_service(root, 42).unwrap().unwrap();
    drop(control);
    let service = Cell::new(Some(service));
    let waited = Cell::new(false);
    stop_at(
        root,
        |pid| {
            assert_eq!(pid, 42);
            assert!(!request.exists(), "open the process before notifying it");
            let observer = open_lock_file(root, CONTROL_LOCK).unwrap();
            assert!(is_lock_contended(&observer.try_lock_exclusive().unwrap_err()));
            process_exit_wait(Ok(()), || false, |()| {
                assert_eq!(std::fs::read(&request).unwrap(), b"stop");
                waited.set(true);
                WAIT_OBJECT_0
            })
        },
        |running| {
            assert!(waited.get());
            wait_for_lock_release(running, || false, || {
                assert!(request.exists());
                drop(service.take().expect("service must still hold the lock"));
            })
        },
    ).unwrap();
    assert!(!request.exists());
    assert!(prepare_service(root, 43).unwrap().is_some());
}

#[test]
fn maintenance_distinguishes_idle_invalid_pid_and_exit_failures() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_TIMEOUT};

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let request = root.join("codeagent-service.stop");
    let pid_file = root.join("codeagent-service.pid");
    let forbidden_wait = |_: &mut dyn FnMut() -> Result<bool>| -> Result<()> {
        panic!("must not wait for the lock before process exit");
    };
    let forbidden_process = |_| -> Result<fn() -> Result<()>> { panic!("cannot open the process") };
    std::fs::write(&request, "stale").unwrap();
    for _ in 0..2 {
        stop_at(root, forbidden_process, forbidden_wait).unwrap();
        assert!(!request.exists());
    }
    let (control, _service) = prepare_service(root, 42).unwrap().unwrap();
    drop(control);
    for pid in ["0", "invalid", "4294967296"] {
        std::fs::write(&pid_file, pid).unwrap();
        assert_eq!(
            stop_at(root, forbidden_process, forbidden_wait).unwrap_err(),
            "读取 CodeAgent 后台进程身份失败"
        );
        assert!(!request.exists());
    }
    std::fs::write(&pid_file, "42").unwrap();
    std::fs::create_dir(&request).unwrap();
    assert_eq!(
        stop_at(root, |_| Ok(|| -> Result<()> { panic!("request was not sent") }), forbidden_wait).unwrap_err(),
        "发送 CodeAgent 维护请求失败"
    );
    assert_eq!(remove_stop_request(root).unwrap_err(), "清理 CodeAgent 维护请求失败");
    std::fs::remove_dir(&request).unwrap();
    assert_eq!(
        stop_at(root, |_| process_exit_wait::<()>(
            Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.cast_signed())),
            || panic!("failed to open process"),
            |_| panic!("failed to open process"),
        ), forbidden_wait).unwrap_err(),
        "打开 CodeAgent 后台退出等待句柄失败"
    );
    assert!(!request.exists());
    assert_eq!(
        stop_at(root, |_| process_exit_wait(Ok(()), || false, |()| WAIT_TIMEOUT), forbidden_wait).unwrap_err(),
        "等待 CodeAgent 后台自然退出失败"
    );
    assert!(request.is_file());
    assert_eq!(
        stop_at(root, |_| process_exit_wait(Ok(()), || true, |()| panic!("cannot wait on the host itself")), |running| {
            wait_for_lock_release(running, || true, || panic!("expired"))
        }).unwrap_err(),
        "CodeAgent 后台单实例锁尚未释放"
    );
    assert!(request.is_file());
}

#[test]
fn stop_cleans_request_if_process_exits_while_opening_wait_handle() {
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let (control, service) = prepare_service(root, 42).unwrap().unwrap();
    drop(control);
    let request = root.join("codeagent-service.stop");
    stop_at(
        root,
        |_| {
            drop(service);
            process_exit_wait::<()>(
                Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER.cast_signed())),
                || panic!("process already exited"),
                |_| panic!("process already exited"),
            )
        },
        |running| {
            assert!(request.exists());
            wait_for_lock_release(running, || false, || panic!("lock already released"))
        },
    ).unwrap();
    assert!(!request.exists());
}

#[test]
fn control_lock_retries_contention_but_never_sleeps_after_deadline() {
    let root = tempfile::tempdir().unwrap();
    let open = || open_lock_file(root.path(), "control.lock").unwrap();
    let held = open();
    held.try_lock_exclusive().unwrap();
    assert_eq!(
        acquire_control_lock(open(), || true, || panic!("expired")).unwrap_err(),
        "取得 CodeAgent 维护锁失败"
    );
    let expired = Cell::new(false);
    assert_eq!(
        acquire_control_lock(open(), || expired.get(), || {
            assert!(!expired.replace(true), "截止时间到达后不得继续等待");
        }).unwrap_err(),
        "取得 CodeAgent 维护锁失败"
    );
    assert!(expired.get(), "截止时间必须在争锁等待期间到达");
    let held = Cell::new(Some(held));
    let acquired = acquire_control_lock(open(), || false, || {
        drop(held.take().expect("exactly one retry before release"));
    }).unwrap();
    drop(acquired);

    let blocked_directory = root.path().join("control.lock").join("nested");
    assert_eq!(
        open_lock_file(&blocked_directory, "service").unwrap_err(),
        "创建 CodeAgent 状态目录失败"
    );
    std::fs::create_dir(root.path().join("service")).unwrap();
    assert_eq!(
        open_lock_file(root.path(), "service").unwrap_err(),
        "打开 CodeAgent 单实例锁失败"
    );
}

#[test]
fn startup_does_not_clear_maintenance_request_or_pid_until_both_locks_are_held() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let request = root.join("codeagent-service.stop");
    let pid_file = root.join("codeagent-service.pid");
    std::fs::write(&request, "stop").unwrap();
    std::fs::write(&pid_file, "42").unwrap();

    for name in [CONTROL_LOCK, SERVICE_LOCK] {
        let held = open_lock_file(root, name).unwrap();
        held.try_lock_exclusive().unwrap();
        assert!(prepare_service(root, 43).unwrap().is_none());
        assert!(request.is_file());
        assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), "42");
    }
    let (control, service) = prepare_service(root, 43).unwrap().unwrap();
    assert!(!request.exists());
    assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), "43");
    drop(control);
    assert!(prepare_service(root, 44).unwrap().is_none());
    assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), "43");
    drop(service);
    std::fs::remove_file(&pid_file).unwrap();
    std::fs::create_dir(&pid_file).unwrap();
    assert_eq!(prepare_service(root, 44).unwrap_err(), "发布 CodeAgent 后台进程身份失败");
    std::fs::remove_dir(&pid_file).unwrap();
    assert!(prepare_service(root, 44).unwrap().is_some(), "failed startup releases both locks");
}

#[test]
fn running_probe_distinguishes_lock_contention_from_io_failure() {
    let root = tempfile::tempdir().unwrap();
    let open = || open_lock_file(root.path(), "service.lock").unwrap();
    let lock = open();
    let mut observer = open();
    assert!(!service_running(&mut observer).unwrap());
    lock.try_lock_exclusive().unwrap();
    assert!(service_running(&mut observer).unwrap());
    drop(lock);
    assert!(!service_running(&mut observer).unwrap());

    struct BrokenReader;
    impl Read for BrokenReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    assert_eq!(service_running(&mut BrokenReader).unwrap_err(), "读取 CodeAgent 后台运行状态失败");
}

#[test]
fn startup_waits_for_live_pid_and_reports_start_failure_or_timeout() {
    let mut states = [
        Status { pid: Some(41), ..Status::default() },
        Status { running: true, ..Status::default() },
        Status { running: true, pid: Some(42), ..Status::default() },
    ].into_iter();
    let activated = Cell::new(false);
    let state = ensure_started_with(
        || Ok(false),
        || { activated.set(true); Ok(()) },
        || {
            wait_until_service_ready(
                || {
                    assert!(activated.get());
                    Ok(states.next().unwrap())
                },
                || true,
                || {},
            )
        },
    ).unwrap();
    assert_eq!(state.pid, Some(42));
    assert_eq!(
        ensure_started_with(
            || Ok(false),
            || Err("cannot start".into()),
            || panic!("failed launch must not wait for readiness"),
        ).unwrap_err(),
        "cannot start"
    );
    let budget = Cell::new(1);
    assert_eq!(
        ensure_started_with(
            || Ok(true),
            || panic!("must not activate twice"),
            || wait_until_service_ready(
                || Ok(Status { running: true, ..Status::default() }),
                || budget.get() != 0,
                || budget.set(0),
            ),
        ).unwrap_err(),
        "CodeAgent 后台尚未就绪，请稍后重试"
    );
}

#[test]
fn manual_request_distinguishes_duplicates_stop_and_timeout() {
    let root = tempfile::tempdir().unwrap();
    let request = sync_request_path(root.path(), 42);
    let client = create_sync_request(&request).unwrap();
    assert_eq!(create_sync_request(&request).unwrap_err(), "CodeAgent 凭据同步正在进行");
    assert_eq!(
        create_sync_request(&sync_request_path(&root.path().join("missing"), 42)).unwrap_err(),
        "发送 CodeAgent 凭据同步请求失败"
    );
    assert_eq!(
        wait_for_sync(client, || Ok(false), || true, || panic!("service stopped")).unwrap_err(),
        "CodeAgent 后台已停止，未确认凭据同步结果"
    );
    let client = create_sync_request(&request).unwrap();
    let budget = Cell::new(1);
    assert_eq!(
        wait_for_sync(client, || Ok(true), || budget.get() != 0, || budget.set(0)).unwrap_err(),
        "等待 CodeAgent 凭据同步结果超时，结果未确认"
    );
}

#[test]
fn manual_client_can_retry_a_timed_out_check_while_background_recovers() {
    let root = tempfile::tempdir().unwrap();
    let request = sync_request_path(root.path(), 42);
    let db = memory_db();
    let publish = |state: &Status| publish_to(&db, state);
    let mut service = ServicePoll::new(Some(&db), 42, publish);
    let intake = Intake::default();
    let client = create_sync_request(&request).unwrap();
    service.tick(
        &intake, &request, Instant::now(),
        |_| (Err(Failure::sync(CheckResult::ReadFailed, "测试详情")), "first attempt".into()),
        |_| Err("SQLite write failed".into()),
    );
    assert_eq!(
        wait_for_sync(client, || Ok(true), || false, || panic!("deadline")).unwrap_err(),
        "等待 CodeAgent 凭据同步结果超时，结果未确认"
    );

    let client = create_sync_request(&request).unwrap();
    service.tick(
        &intake, &request, Instant::now(),
        |_| (Ok(CheckResult::Updated), "second attempt".into()),
        publish,
    );
    wait_for_sync(client, || Ok(true), || true, || panic!("second attempt already published")).unwrap();
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("second attempt"));
}

#[test]
fn manual_receipt_reports_its_own_failure_even_after_a_new_periodic_check() {
    let root = tempfile::tempdir().unwrap();
    let request = sync_request_path(root.path(), 42);
    let db = memory_db();
    let publish = |state: &Status| publish_to(&db, state);
    let mut service = ServicePoll::new(Some(&db), 42, publish);
    let intake = Intake::default();
    let client = create_sync_request(&request).unwrap();

    service.tick(
        &intake, &request, Instant::now(),
        |_| (Err(Failure::sync(CheckResult::DecryptFailed, "测试详情")), "manual check".into()),
        |_| Err("SQLite write failed".into()),
    );
    service.tick(
        &intake, &request, Instant::now() + PERIOD,
        |_| (Ok(CheckResult::Updated), "periodic check".into()),
        publish,
    );
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("periodic check"));
    assert_eq!(
        wait_for_sync(client, || Ok(true), || true, || panic!("expected this request's receipt")).unwrap_err(),
        "业务测试成功，凭证同步失败：测试详情"
    );
}

#[test]
fn manual_sync_waits_for_async_start_before_opening_control_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let request = sync_request_path(root, 43);
    let mut lock = None;
    let mut service = ServicePoll::new(None, 43, |_| Ok(()));
    sync_local_now_with(
        false,
        || Ok(root.to_owned()),
        || Ok(()),
        || {
            if lock.is_none() {
                assert!(
                    !root.join(CONTROL_LOCK).exists(),
                    "启动前客户端不应抢占维护锁"
                );
                let (control, worker) = prepare_service(root, 43).unwrap().unwrap();
                drop(control);
                lock = Some(worker);
            } else {
                assert!(request.exists());
                service.tick(
                    &Intake::default(),
                    &request,
                    Instant::now(),
                    |_| (Ok(CheckResult::Updated), "手动检查".into()),
                    |_| Ok(()),
                );
            }
        },
    )
    .unwrap();
    assert_eq!(service.state.last_check.as_deref(), Some("手动检查"));
}

#[test]
fn readiness_waits_for_worker_identity_even_when_sqlite_keeps_previous_pid() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = open_db(root).unwrap();
    publish_to(
        &db,
        &Status {
            running: true,
            pid: Some(42),
            ..Status::default()
        },
    )
    .unwrap();
    let (control, _service) = prepare_service(root, 43).unwrap().unwrap();
    let mut control = Some(control);
    let status = ensure_started_at(
        root,
        || panic!("已有后台实例"),
        || {
            drop(control.take().expect("完成身份登记后应立即就绪"));
        },
    )
    .unwrap();
    assert!(control.is_none());
    assert_eq!(status.pid, Some(43));
    assert_eq!(read_record(&db).unwrap().pid, Some(42));
}

#[test]
fn manual_client_submits_after_lock_and_pid_publication_without_waiting_for_sqlite() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let request = sync_request_path(root, 42);
    let service_lock = Cell::new(None);
    let db = open_db(root).unwrap();
    let publish_state = |state: &Status| publish(root, state);
    let mut service = ServicePoll::new(None, 42, |_| Err("SQLite unavailable".into()));

    sync_local_now_with(
        false,
        || Ok(root.to_owned()),
        || {
            let (control, lock) = prepare_service(root, 42)?.unwrap();
            drop(control);
            service_lock.set(Some(lock));
            Ok(())
        },
        || {
            assert!(running_at(root).unwrap());
            assert!(request.exists(), "the locked service can accept requests before status publication");
            service.tick(&Intake::default(), &request, Instant::now(), |_| {
                (Ok(CheckResult::Updated), "updated manually".into())
            }, |_| Err("SQLite unavailable".into()));
        },
    ).unwrap();
    assert_eq!(read_record(&db).unwrap().last_check, None);
    service.tick(&Intake::default(), &request, Instant::now(), |_| panic!("publication must not run the command again"), publish_state);
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("updated manually"));
    assert!(!request.exists());

    let _client = create_sync_request(&request).unwrap();
    assert_eq!(
        sync_local_now_with(false, || Ok(root.to_owned()), || panic!("service is already running"), || panic!("existing request cannot be replaced")).unwrap_err(),
        "CodeAgent 凭据同步正在进行"
    );
    assert!(request.is_file());
}

#[test]
fn confirmed_manual_result_survives_background_exit_before_state_publication() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let request = sync_request_path(root, 42);
    let (control, lock) = prepare_service(root, 42).unwrap().unwrap();
    drop(control);
    let lock = Cell::new(Some(lock));
    let db = service_db(root).unwrap();
    let mut service = ServicePoll::new(Some(&db), 42, |state| publish(root, state));

    let result = sync_local_now_with(
        false,
        || Ok(root.to_owned()),
        || panic!("background already running"),
        || {
            service.tick(
                &Intake::default(), &request, Instant::now(),
                |_| (Ok(CheckResult::Unchanged), "old result".into()),
                |_| Err("SQLite write failed".into()),
            );
            drop(lock.take().unwrap());
        },
    );
    result.expect("a received result survives background exit and failed status publication");
    assert!(!request.exists());

    let request = sync_request_path(root, 43);
    let (control, _lock) = prepare_service(root, 43).unwrap().unwrap();
    drop(control);
    let mut service = ServicePoll::new(Some(&db), 43, |state| publish(root, state));
    sync_local_now_with(
        false,
        || Ok(root.to_owned()),
        || panic!("background already running"),
        || service.tick(
            &Intake::default(), &request, Instant::now(),
            |_| (Ok(CheckResult::Updated), "new result".into()),
            |state| publish(root, state),
        ),
    ).unwrap();
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("new result"));
}

#[test]
fn manual_client_targets_the_live_backend_when_initial_status_is_stale() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let db = service_db(root).unwrap();
    publish_to(&db, &Status { running: true, pid: Some(42), ..Status::default() }).unwrap();
    let (control, _service) = prepare_service(root, 43).unwrap().unwrap();
    drop(control);
    let mut service = ServicePoll::new(Some(&db), 43, |_| Err("SQLite write failed".into()));
    let request = sync_request_path(root, 43);

    sync_local_now_with(
        false,
        || Ok(root.to_owned()),
        || panic!("the replacement backend already owns the service lock"),
        || {
            assert!(!sync_request_path(root, 42).exists(), "request sent to a dead backend");
            service.tick(
                &Intake::default(), &request, Instant::now(),
                |_| (Ok(CheckResult::Updated), "replacement backend".into()),
                |state| publish(root, state),
            );
        },
    ).unwrap();
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("replacement backend"));
}

#[test]
fn a_slow_admitted_check_does_not_hold_a_timed_out_request_slot() {
    let root = tempfile::tempdir().unwrap();
    let request = sync_request_path(root.path(), 42);
    let db = memory_db();
    let publish = |state: &Status| publish_to(&db, state);
    let mut service = ServicePoll::new(Some(&db), 42, publish);
    let intake = Intake::default();
    let client = create_sync_request(&request).unwrap();
    let next_client = Cell::new(None);

    service.tick(&intake, &request, Instant::now(), |_| {
        assert_eq!(
            wait_for_sync(client, || Ok(true), || false, || panic!("deadline")).unwrap_err(),
            "等待 CodeAgent 凭据同步结果超时，结果未确认"
        );
        next_client.set(Some(create_sync_request(&request).unwrap()));
        (Err(Failure::sync(CheckResult::ReadFailed, "测试详情")), "expired request".into())
    }, publish);
    service.tick(&intake, &request, Instant::now(), |_| {
        (Ok(CheckResult::Updated), "new request".into())
    }, publish);
    wait_for_sync(next_client.take().unwrap(), || Ok(true), || true, || panic!("new result already published")).unwrap();
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("new request"));
}

#[test]
fn manual_client_does_not_submit_during_exit_or_after_failed_start() {
    let reject_pause = || panic!("request was not created");
    assert_eq!(
        sync_local_now_with(
            true,
            || panic!("must not touch the state directory during exit"),
            || panic!("must not start during exit"),
            reject_pause,
        ).unwrap_err(),
        "应用正在退出，暂不受理 CodeAgent 凭据同步"
    );
    let root = tempfile::tempdir().unwrap();
    assert_eq!(
        sync_local_now_with(
            false,
            || Ok(root.path().to_owned()),
            || Err("后台无法启动".into()),
            reject_pause,
        ).unwrap_err(),
        "后台无法启动"
    );
    assert!(!sync_request_path(root.path(), 42).exists());
}

#[test]
fn manual_check_retries_publication_without_rechecking_and_honors_exit_pause() {
    let root = tempfile::tempdir().unwrap();
    let request = sync_request_path(root.path(), 42);
    let connection = memory_db();
    let publish = |state: &Status| publish_to(&connection, state);
    let intake = Intake::default();
    let mut poll = ServicePoll::new(Some(&connection), 42, publish);
    let client = create_sync_request(&request).unwrap();
    intake.phase(Phase::Prepare);
    poll.tick(
        &intake, &request, Instant::now(),
        |_| panic!("credential admission paused"),
        |_| panic!("no state change while paused"),
    );
    assert!(request.is_file());
    intake.phase(Phase::Cancel);
    let broken_db = Connection::open_in_memory().unwrap();
    poll.tick(
        &intake, &request, Instant::now(),
        |_| {
            assert_eq!(intake.phase(Phase::Prepare), ["CodeAgent 凭据维护"]);
            intake.phase(Phase::Cancel);
            (Err(Failure::sync(CheckResult::DecryptFailed, "测试详情")), "check timestamp".into())
        },
        |state| publish_to(&broken_db, state),
    );
    assert_eq!(read_record(&connection).unwrap().result, CheckResult::Waiting);
    assert_eq!(
        wait_for_sync(client, || Ok(true), || true, || panic!("receipt must not wait for SQLite")).unwrap_err(),
        "业务测试成功，凭证同步失败：测试详情"
    );
    assert!(!request.exists());
    poll.tick(
        &intake, &request, Instant::now(),
        |_| panic!("pending publication must not re-check a manual request"),
        publish,
    );
    let recorded = read_record(&connection).unwrap();
    assert_eq!(recorded.result, CheckResult::DecryptFailed);
    assert_eq!(recorded.last_check.as_deref(), Some("check timestamp"));
    assert_eq!(recorded.interval_seconds, 1800);

    poll.finish(publish);
    let stopped = read_record(&connection).unwrap();
    assert!(!stopped.running);
    assert_eq!(stopped.pid, None);
    assert_eq!(stopped.result, CheckResult::DecryptFailed);
}

#[test]
fn service_cycle_retries_locked_status_then_observes_both_shutdown_modes() {
    for hosted in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let db = service_db(root).unwrap();
        publish_to(&db, &Status { result: CheckResult::Updated, ..Status::default() }).unwrap();
        let lock = std::sync::OnceLock::new();
        let command_intake = RefCell::new(None);
        let request = sync_request_path(root, 42);
        let mut client = None;
        let mut polls = 0;
        let checks = Cell::new(0);

        serve_at(
            root,
            42,
            || (!hosted).then_some(&lock),
            |listener| {
                *command_intake.borrow_mut() = Some(listener);
                Ok(())
            },
            |_, _| (),
            |_| {
                checks.set(checks.get() + 1);
                let result = if checks.get() == 1 { CheckResult::Updated } else { CheckResult::Unchanged };
                (Ok(result), "manual check".into())
            },
            || {
                polls += 1;
                let status = read_record(&db).unwrap();
                assert_eq!(status.pid, Some(42));
                assert!(running_at(root).unwrap());
                match polls {
                    1 => {
                        assert_eq!(checks.get(), 1);
                        assert_eq!(status.result, CheckResult::Updated);
                        db.execute_batch("BEGIN IMMEDIATE").unwrap();
                        client = Some(create_sync_request(&request).unwrap());
                    }
                    2 => {
                        assert_eq!(checks.get(), 2);
                        assert_eq!(status.result, CheckResult::Updated);
                        assert!(request.is_file());
                        db.execute_batch("COMMIT").unwrap();
                    }
                    3 => {
                        assert_eq!(checks.get(), 2);
                        assert_eq!(status.result, CheckResult::Unchanged);
                        wait_for_sync(client.take().unwrap(), || Ok(true), || true, || panic!("result already published")).unwrap();
                        assert!(!request.exists());
                        client = Some(create_sync_request(&request).unwrap());
                        std::fs::write(root.join("codeagent-service.stop"), "stop").unwrap();
                        if hosted {
                            command_intake.borrow().as_ref().unwrap().phase(Phase::Stop);
                        }
                    }
                    _ => panic!("service did not honor shutdown"),
                }
            },
        ).unwrap();
        assert_eq!(polls, 3);
        assert_eq!(
            wait_for_sync(client.unwrap(), || Ok(false), || true, || panic!("background stopped")).unwrap_err(),
            "CodeAgent 后台已停止，未确认凭据同步结果"
        );
        assert!(!request.exists());
        let status = read_record(&db).unwrap();
        assert!(!status.running);
        assert_eq!(status.pid, None);
        assert_eq!(status.last_check.as_deref(), Some("manual check"));
        assert_eq!(running_at(root).unwrap(), !hosted);
        drop(lock);
        assert!(!running_at(root).unwrap());
    }
}

#[test]
fn service_recovers_from_initial_storage_failure_without_skipping_maintenance() {
    let root = tempfile::tempdir().unwrap();
    let request = sync_request_path(root.path(), 42);
    let broken = Connection::open_in_memory().unwrap();
    let mut poll = ServicePoll::new(Some(&broken), 42, |state| publish_to(&broken, state));
    let intake = Intake::default();
    let db = memory_db();
    let now = Instant::now();
    poll.tick(&intake, &request, now,
        |_| (Ok(CheckResult::Updated), "first check".into()),
        |_| Err("storage unavailable".into()),
    );
    poll.tick(&intake, &request, now,
        |_| panic!("不能为了补写状态重复执行命令"), |state| publish_to(&db, state));
    let record = read_record(&db).unwrap();
    assert_eq!(record.interval_seconds, 1800);
    assert_eq!(record.result, CheckResult::Updated);
    assert_eq!(record.pid, Some(42));
    assert_eq!(record.last_check.as_deref(), Some("first check"));
}

#[test]
fn cancelled_refresh_from_stop_keeps_previous_result_and_check_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = sync_request_path(dir.path(), 42);
    let mut poll = ServicePoll::new(None, 42, |_| Ok(()));
    let intake = Intake::default();
    let now = Instant::now();
    poll.tick(&intake, &path, now, |_| (Ok(CheckResult::Updated), "first".into()), |_| Ok(()));
    let mut checked = false;
    poll.tick(
        &intake, &path, now + PERIOD,
        |cancel| {
            checked = true;
            assert!(!cancel());
            intake.phase(Phase::Stop);
            assert!(cancel());
            (Err(Failure {
                result: CheckResult::TestFailed,
                detail: "业务测试失败：codeagent -p hello：CodeAgent 刷新已取消；未同步凭证".into(),
            }), "cancelled".into())
        },
        |_| Ok(()),
    );
    assert!(checked, "第二轮刷新必须实际执行");
    assert_eq!(poll.state.result, CheckResult::Updated);
    assert_eq!(poll.state.last_check.as_deref(), Some("first"));
}
