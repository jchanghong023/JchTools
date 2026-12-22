#![allow(clippy::unwrap_used)]

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use jchtools_foundation::app_exit::Phase;
use rusqlite::Connection;
use std::cell::{Cell, RefCell};
use std::io;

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
fn parse_interval_accepts_positive_integers_and_trims() {
    assert_eq!(parse_interval("60").unwrap(), 60);
    assert_eq!(parse_interval(" 45 ").unwrap(), 45);
    assert_eq!(parse_interval("001").unwrap(), 1);
    assert_eq!(parse_interval(&u64::MAX.to_string()).unwrap(), u64::MAX);
}

#[test]
fn parse_interval_rejects_invalid_values() {
    for value in [
        "",
        "   ",
        "0",
        "00",
        "-1",
        "+1",
        "1.5",
        "abc",
        "1a",
        "1 2",
        "99999999999999999999999999",
    ] {
        assert!(parse_interval(value).is_err(), "{value:?}");
    }
}

#[test]
fn stored_interval_and_auto_sync_reads() {
    let connection = memory_db();
    assert_eq!(read_interval(&connection).unwrap(), DEFAULT_INTERVAL);
    assert!(read_auto_sync(&connection).unwrap());
    save_interval_to(&connection, 45).unwrap();
    save_auto_sync_to(&connection, false).unwrap();
    assert_eq!(read_interval(&connection).unwrap(), 45);
    assert!(!read_auto_sync(&connection).unwrap());
    assert_eq!(read_schedule(&connection).unwrap(), (45, false));
    save_auto_sync_to(&connection, true).unwrap();
    save_interval_to(&connection, 90).unwrap();
    assert_eq!(read_schedule(&connection).unwrap(), (90, true));
    assert!(read_auto_sync(&connection).unwrap());
    set(&connection, "codeagent_auto_sync", "yes");
    assert!(read_auto_sync(&connection).unwrap_err().contains("无效"));
    set(&connection, "codeagent_interval_seconds", "0");
    assert!(read_interval(&connection).is_err());
    set(&connection, "codeagent_interval_seconds", "later");
    assert!(read_interval(&connection).is_err());
    assert!(read_schedule(&connection).is_err());

    let broken = Connection::open_in_memory().unwrap();
    assert_eq!(read_auto_sync(&broken).unwrap_err(), "读取 CodeAgent 自动同步开关失败");
    assert_eq!(read_interval(&broken).unwrap_err(), "读取 CodeAgent 检查间隔失败");
    assert_eq!(save_auto_sync_to(&broken, true).unwrap_err(), "保存 CodeAgent 自动同步开关失败");
    assert_eq!(save_interval_to(&broken, 10).unwrap_err(), "保存 CodeAgent 检查间隔失败");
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
        interval_seconds: 30,
        last_check: Some("2026-12-19T00:00:00+08:00".into()),
        result: CheckResult::Updated,
    };
    publish_to(&connection, &published).unwrap();
    assert_eq!(read_status(&connection, || Ok(true)).unwrap().pid, Some(42));
    let stale = read_status(&connection, || Ok(false)).unwrap();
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
fn status_keeps_effective_interval_distinct_from_saved_settings() {
    let connection = memory_db();
    save_interval_to(&connection, 90).unwrap();
    save_auto_sync_to(&connection, false).unwrap();
    let (waiting, saved, enabled) = status_with_settings_from(&connection, || Ok(false)).unwrap();
    assert_eq!((waiting.interval_seconds, saved, enabled), (90, 90, false));
    assert_eq!(status_from(&connection, || Ok(false)).unwrap().interval_seconds, 90);

    publish_to(&connection, &Status {
        interval_seconds: 30,
        ..Status::default()
    }).unwrap();
    let (active, saved, enabled) = status_with_settings_from(&connection, || Ok(true)).unwrap();
    assert_eq!((active.interval_seconds, saved, enabled), (30, 90, false));
    set(&connection, "codeagent_interval_seconds", "invalid");
    assert_eq!(status_from(&connection, || Ok(true)).unwrap().interval_seconds, 30);
    assert!(status_with_settings_from(&connection, || Ok(true)).is_err());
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
        fake_decrypt_token,
        locations_for(None),
        |_, _| panic!("failed check must not update the token"),
    );
    assert_eq!(result, CheckResult::ReadFailed);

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
            fake_decrypt_token,
            locations_for(Some("synthetic-profile".into())),
            |_, _| panic!("failed check must not update the token"),
        );
        assert_eq!(result, expected);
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
    let token = wide(TOKEN);
    let other = wide("旧😀");
    let short = wide("旧");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".cac").join(".credentials.json");
    std::fs::create_dir(root.path().join(".cac")).unwrap();
    std::fs::write(&path, credential_json(&STANDARD.encode(fake_protect(TOKEN.as_bytes())))).unwrap();
    let written = RefCell::new(Vec::new());
    let base = RegistryProbe {
        query_code: ERROR_SUCCESS,
        kind: REG_SZ,
        current: &token,
        read_code: ERROR_SUCCESS,
        read_kind: REG_SZ,
        write_code: ERROR_SUCCESS,
        written: &written,
    };
    use CheckResult::{RegistryFailed, Unchanged, Updated};
    let cases = [
        (Ok(RegistryProbe { ..base }), Unchanged),
        (Ok(RegistryProbe { current: &other, ..base }), Updated),
        (Ok(RegistryProbe { current: &short, ..base }), Updated),
        (Ok(RegistryProbe { query_code: ERROR_FILE_NOT_FOUND, ..base }), Updated),
        (Ok(RegistryProbe { kind: 0, ..base }), Updated),
        (Ok(RegistryProbe { read_kind: 0, ..base }), Updated),
        (Ok(RegistryProbe { query_code: ERROR_ACCESS_DENIED, ..base }), RegistryFailed),
        (Ok(RegistryProbe { read_code: ERROR_MORE_DATA, ..base }), RegistryFailed),
        (Ok(RegistryProbe { current: &other, write_code: ERROR_ACCESS_DENIED, ..base }), RegistryFailed),
        (Err(ERROR_ACCESS_DENIED), RegistryFailed),
    ];
    for (entry, expected) in cases {
        let outcome = synchronize(
            |source| std::fs::read(source),
            fake_decrypt_token,
            locations_for(Some(root.path().as_os_str().to_owned())),
            |subkey, token| update_registry_with(subkey, token, |key| {
                assert_eq!(key, "Environment");
                entry
            }),
        );
        assert_eq!(outcome, expected);
        let expected_write = if expected == Updated { token.as_slice() } else { &[] };
        assert_eq!(written.take(), expected_write);
    }
}

#[test]
fn recovery_requires_a_readable_token_after_synchronizing() {
    let credential = [u16::from(b'A'), 0];
    for (query_code, recovered) in [(ERROR_SUCCESS, true), (ERROR_FILE_NOT_FOUND, false)] {
        assert_eq!(
            sync_and_confirm(
                || CheckResult::Unchanged,
                || read_registry_token("Environment", |buffer, size| {
                    *size = 4;
                    if let Some(buffer) = buffer {
                        buffer.copy_from_slice(&credential);
                    }
                    query_code
                })
            ),
            recovered
        );
    }
    assert!(!sync_and_confirm(
        || CheckResult::DecryptFailed,
        || panic!("failure must not use the old registry token as a successful refresh"),
    ));
}

#[test]
fn invalid_plaintext_never_opens_the_registry() {
    for token in ["", "before\0after"] {
        assert_eq!(
            update_registry_with::<RegistryProbe<'_>>("Environment", token, |_| {
                panic!("invalid plaintext must not open the registry")
            }),
            Err(CheckResult::RegistryFailed)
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
    save_auto_sync_to(&db, false).unwrap();
    let publish = |state: &Status| publish_to(&db, state);
    let mut service = ServicePoll::new(Some(&db), 42, publish);
    let intake = Intake::default();
    let client = create_sync_request(&request).unwrap();
    service.tick(
        &intake, &request, Ok((60, false)),
        || (CheckResult::ReadFailed, "first attempt".into(), Instant::now()),
        |_| Err("SQLite write failed".into()),
    );
    assert_eq!(
        wait_for_sync(client, || Ok(true), || false, || panic!("deadline")).unwrap_err(),
        "等待 CodeAgent 凭据同步结果超时，结果未确认"
    );

    let client = create_sync_request(&request).unwrap();
    service.tick(
        &intake, &request, Ok((60, false)),
        || (CheckResult::Updated, "second attempt".into(), Instant::now()),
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
        &intake, &request, Ok((1, true)),
        || (CheckResult::DecryptFailed, "manual check".into(), Instant::now() - Duration::from_secs(1)),
        |_| Err("SQLite write failed".into()),
    );
    service.tick(
        &intake, &request, Ok((1, true)),
        || (CheckResult::Updated, "periodic check".into(), Instant::now()),
        publish,
    );
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("periodic check"));
    assert_eq!(
        wait_for_sync(client, || Ok(true), || true, || panic!("expected this request's receipt")).unwrap_err(),
        CheckResult::DecryptFailed.text()
    );
}

#[test]
fn manual_client_waits_until_the_started_service_publishes_its_check() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let request = sync_request_path(root, 42);
    let service_lock = Cell::new(None);
    let db = open_db(root).unwrap();
    let publish_state = |state: &Status| publish(root, state);
    let mut service = None;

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
            if let Some(service) = &mut service {
                let service: &mut ServicePoll = service;
                assert!(request.exists());
                service.tick(&Intake::default(), &request, Ok((60, false)), || {
                    (CheckResult::Updated, "updated manually".into(), Instant::now())
                }, publish_state);
            } else {
                assert!(!request.exists(), "no sync request before the service is ready");
                service = Some(ServicePoll::new(Some(&db), 42, publish_state));
            }
        },
    ).unwrap();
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
fn manual_client_can_retry_after_background_stops_before_publishing() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let request = sync_request_path(root, 42);
    let (control, lock) = prepare_service(root, 42).unwrap().unwrap();
    drop(control);
    let lock = Cell::new(Some(lock));
    let db = service_db(root).unwrap();
    save_auto_sync_to(&db, false).unwrap();
    let mut service = ServicePoll::new(Some(&db), 42, |state| publish(root, state));

    let result = sync_local_now_with(
        false,
        || Ok(root.to_owned()),
        || panic!("background already running"),
        || {
            service.tick(
                &Intake::default(), &request, Ok((60, false)),
                || (CheckResult::Unchanged, "old result".into(), Instant::now()),
                |_| Err("SQLite write failed".into()),
            );
            drop(lock.take().unwrap());
        },
    );
    assert_eq!(result.unwrap_err(), "CodeAgent 后台已停止，未确认凭据同步结果");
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
            &Intake::default(), &request, Ok((60, false)),
            || (CheckResult::Updated, "new result".into(), Instant::now()),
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
    save_auto_sync_to(&db, false).unwrap();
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
                &Intake::default(), &request, read_schedule(&db),
                || (CheckResult::Updated, "replacement backend".into(), Instant::now()),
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
    save_auto_sync_to(&db, false).unwrap();
    let publish = |state: &Status| publish_to(&db, state);
    let mut service = ServicePoll::new(Some(&db), 42, publish);
    let intake = Intake::default();
    let client = create_sync_request(&request).unwrap();
    let next_client = Cell::new(None);

    service.tick(&intake, &request, read_schedule(&db), || {
        assert_eq!(
            wait_for_sync(client, || Ok(true), || false, || panic!("deadline")).unwrap_err(),
            "等待 CodeAgent 凭据同步结果超时，结果未确认"
        );
        next_client.set(Some(create_sync_request(&request).unwrap()));
        (CheckResult::ReadFailed, "expired request".into(), Instant::now())
    }, publish);
    service.tick(&intake, &request, read_schedule(&db), || {
        (CheckResult::Updated, "new request".into(), Instant::now())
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
    save_auto_sync_to(&connection, false).unwrap();
    let publish = |state: &Status| publish_to(&connection, state);
    let intake = Intake::default();
    let mut poll = ServicePoll::new(Some(&connection), 42, publish);
    let client = create_sync_request(&request).unwrap();
    intake.phase(Phase::Prepare);
    poll.tick(
        &intake, &request, Ok((DEFAULT_INTERVAL, false)),
        || panic!("credential admission paused"),
        |_| panic!("no state change while paused"),
    );
    assert!(request.is_file());
    intake.phase(Phase::Cancel);
    let broken_db = Connection::open_in_memory().unwrap();
    poll.tick(
        &intake, &request, Err("settings database unavailable".into()),
        || {
            assert_eq!(intake.phase(Phase::Prepare), ["CodeAgent 凭据维护"]);
            intake.phase(Phase::Cancel);
            (CheckResult::DecryptFailed, "check timestamp".into(), Instant::now())
        },
        |state| publish_to(&broken_db, state),
    );
    assert!(request.is_file());
    assert_eq!(read_record(&connection).unwrap().result, CheckResult::Waiting);

    poll.tick(
        &intake, &request, Ok((90, false)),
        || panic!("pending publication must not re-check a manual request"),
        |state| {
            assert!(request.is_file(), "request remains until status is published");
            publish(state)
        },
    );
    assert_eq!(
        wait_for_sync(client, || Ok(true), || true, || panic!("result already published")).unwrap_err(),
        CheckResult::DecryptFailed.text()
    );
    assert!(!request.exists());
    let recorded = read_record(&connection).unwrap();
    assert_eq!(recorded.result, CheckResult::DecryptFailed);
    assert_eq!(recorded.last_check.as_deref(), Some("check timestamp"));
    assert_eq!(recorded.interval_seconds, 90);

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
        save_auto_sync_to(&db, false).unwrap();
        publish_to(&db, &Status { result: CheckResult::Updated, ..Status::default() }).unwrap();
        let lock = std::sync::OnceLock::new();
        let command_intake = RefCell::new(None);
        let request = sync_request_path(root, 42);
        let timestamp = Instant::now();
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
            || {
                checks.set(checks.get() + 1);
                (CheckResult::Unchanged, "manual check".into(), timestamp)
            },
            || {
                polls += 1;
                let status = read_record(&db).unwrap();
                assert_eq!(status.pid, Some(42));
                assert!(running_at(root).unwrap());
                match polls {
                    1 => {
                        assert_eq!(checks.get(), 0);
                        assert_eq!(status.result, CheckResult::Updated);
                        db.execute_batch("BEGIN IMMEDIATE").unwrap();
                        client = Some(create_sync_request(&request).unwrap());
                    }
                    2 => {
                        assert_eq!(checks.get(), 1);
                        assert_eq!(status.result, CheckResult::Updated);
                        assert!(request.is_file());
                        db.execute_batch("COMMIT").unwrap();
                    }
                    3 => {
                        assert_eq!(checks.get(), 1);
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
fn service_recovers_from_initial_storage_failure_without_overriding_saved_pause() {
    let root = tempfile::tempdir().unwrap();
    let request = sync_request_path(root.path(), 42);
    let broken = Connection::open_in_memory().unwrap();
    let mut poll = ServicePoll::new(Some(&broken), 42, |state| publish_to(&broken, state));
    let intake = Intake::default();
    let db = memory_db();
    save_auto_sync_to(&db, false).unwrap();
    let publish = |state: &Status| publish_to(&db, state);
    poll.tick(
        &intake, &request, Err("storage unavailable".into()),
        || panic!("unreadable storage must not override a possible saved pause"),
        |_| Err("storage unavailable".into()),
    );
    poll.tick(
        &intake, &request, read_schedule(&db),
        || panic!("recovered settings have automatic sync paused"),
        publish,
    );
    let record = read_record(&db).unwrap();
    assert_eq!(record.interval_seconds, DEFAULT_INTERVAL);
    assert_eq!(record.result, CheckResult::Waiting);
    assert_eq!(record.pid, Some(42));

    poll.tick(
        &intake, &request, Ok((60, true)),
        || (CheckResult::Updated, "first check".into(), Instant::now()),
        publish,
    );
    poll.tick(
        &intake, &request, Ok((u64::MAX, true)),
        || panic!("next periodic check is not due"),
        publish,
    );
    assert_eq!(read_record(&db).unwrap().last_check.as_deref(), Some("first check"));

    poll.finish(publish);
}
