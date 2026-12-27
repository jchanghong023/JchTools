#![allow(clippy::unwrap_used)]

use super::*;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA,
    },
    System::Registry::REG_BINARY,
};

type Values = BTreeMap<(bool, String), (REG_VALUE_TYPE, Vec<u8>)>;

#[derive(Default)]
struct Fixture {
    values: Values,
    fail_open: Option<bool>,
    fail_write: WIN32_ERROR,
    fail_data_read: Option<(bool, &'static str)>,
    deny_read: Option<(bool, &'static str)>,
    handles: BTreeMap<usize, (bool, REG_SAM_FLAGS)>,
    open_attempts: usize,
    invalid_close: bool,
    notifications: Vec<(bool, bool)>,
    fresh_environment: [BTreeMap<&'static str, String>; 2],
}

impl Fixture {
    fn insert(&mut self, machine: bool, name: &str, kind: REG_VALUE_TYPE, value: &str) {
        let bytes = value
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        self.values.insert((machine, name.into()), (kind, bytes));
    }
}

thread_local! {
    static FIXTURE: RefCell<Fixture> = RefCell::new(Fixture::default());
}

const FAKE: RegistryApi = RegistryApi {
    open,
    close,
    query,
    set,
    remove,
    broadcast,
    fresh_environment: |machine| FIXTURE.with_borrow(|fixture| {
        let env = &fixture.fresh_environment[usize::from(machine)];
        PROXY_ENV_NAMES.map(|name| env.get(name).cloned())
    }),
};

fn with_fixture(fixture: Fixture, run: impl FnOnce()) -> Fixture {
    FIXTURE.replace(fixture);
    run();
    let fixture = FIXTURE.take();
    assert!(fixture.handles.is_empty(), "registry keys were left open");
    assert!(
        !fixture.invalid_close,
        "closed a registry key that was not open"
    );
    fixture
}

/// 以默认级别捕获同一进程的 tracing 输出，核对本地诊断实际写到什么。
fn capture_logs(run: impl FnOnce()) -> String {
    struct LogWriter(Arc<Mutex<Vec<u8>>>);
    impl io::Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || LogWriter(Arc::clone(&sink)))
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let bytes = output.lock().unwrap();
    String::from_utf8(bytes.clone()).unwrap()
}

/// # Safety
/// `ptr` must point to a live NUL-terminated UTF-16 string.
unsafe fn wide_text(ptr: *const u16) -> String {
    let mut len = 0;
    // SAFETY: The caller guarantees a live NUL-terminated UTF-16 string.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

unsafe extern "system" fn open(
    root: HKEY,
    path: *const u16,
    options: u32,
    access: REG_SAM_FLAGS,
    output: *mut HKEY,
) -> WIN32_ERROR {
    FIXTURE.with_borrow_mut(|fixture| fixture.open_attempts += 1);
    if path.is_null() || output.is_null() || options != 0 {
        return ERROR_INVALID_PARAMETER;
    }
    // SAFETY: open_scope passes a NUL-terminated subkey path.
    let path = unsafe { wide_text(path) };
    let machine = match path.as_str() {
        "Environment" if root == HKEY_CURRENT_USER => false,
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"
            if root == HKEY_LOCAL_MACHINE =>
        {
            true
        }
        _ => return ERROR_FILE_NOT_FOUND,
    };
    if !(access == KEY_READ || (!machine && access == KEY_SET_VALUE)) {
        return ERROR_ACCESS_DENIED;
    }
    FIXTURE.with_borrow_mut(|fixture| {
        if fixture.fail_open == Some(machine) {
            return ERROR_ACCESS_DENIED;
        }
        let id = 1 + usize::from(machine) + 2 * usize::from(access == KEY_SET_VALUE);
        fixture.handles.insert(id, (machine, access));
        // SAFETY: open_scope owns the out-parameter until the call returns.
        unsafe { *output = std::ptr::without_provenance_mut(id) };
        ERROR_SUCCESS
    })
}

unsafe extern "system" fn close(key: HKEY) -> WIN32_ERROR {
    FIXTURE.with_borrow_mut(|fixture| {
        if fixture.handles.remove(&key.addr()).is_some() {
            ERROR_SUCCESS
        } else {
            fixture.invalid_close = true;
            ERROR_INVALID_HANDLE
        }
    })
}

unsafe extern "system" fn query(
    key: HKEY,
    name: *const u16,
    reserved: *const u32,
    kind: *mut REG_VALUE_TYPE,
    buffer: *mut u8,
    size: *mut u32,
) -> WIN32_ERROR {
    if !reserved.is_null() || name.is_null() || kind.is_null() || size.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    FIXTURE.with_borrow(|fixture| {
        let Some(&(machine, KEY_READ)) = fixture.handles.get(&key.addr()) else {
            return ERROR_ACCESS_DENIED;
        };
        // SAFETY: read_value passes a NUL-terminated value name.
        let name = unsafe { wide_text(name) };
        if fixture.deny_read == Some((machine, name.as_str())) {
            return ERROR_ACCESS_DENIED;
        }
        let fail_read = fixture.fail_data_read == Some((machine, name.as_str()));
        let Some((value_kind, bytes)) = fixture.values.get(&(machine, name)) else {
            return ERROR_FILE_NOT_FOUND;
        };
        // SAFETY: Both outputs are live, and read_value supplies `*size` writable bytes when
        // the buffer is non-null. Only copy when those bytes fit.
        unsafe {
            let capacity = *size as usize;
            *kind = *value_kind;
            *size = bytes.len() as u32;
            if !buffer.is_null() {
                if fail_read || capacity < bytes.len() {
                    return ERROR_MORE_DATA;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
            }
        }
        ERROR_SUCCESS
    })
}

unsafe extern "system" fn set(
    key: HKEY,
    name: *const u16,
    reserved: u32,
    kind: REG_VALUE_TYPE,
    value: *const u8,
    size: u32,
) -> WIN32_ERROR {
    if name.is_null() || value.is_null() || reserved != 0 || kind != REG_SZ {
        return ERROR_INVALID_PARAMETER;
    }
    FIXTURE.with_borrow_mut(|fixture| {
        if fixture.handles.get(&key.addr()) != Some(&(false, KEY_SET_VALUE)) {
            return ERROR_ACCESS_DENIED;
        }
        if fixture.fail_write != ERROR_SUCCESS {
            return fixture.fail_write;
        }
        // SAFETY: write_user_with passes live NUL-terminated UTF-16 strings independent of size.
        let (name, text) = unsafe { (wide_text(name), wide_text(value.cast())) };
        if size as usize != (text.encode_utf16().count() + 1) * 2 {
            return ERROR_INVALID_PARAMETER;
        }
        fixture.insert(false, &name, kind, &text);
        ERROR_SUCCESS
    })
}

unsafe extern "system" fn remove(key: HKEY, name: *const u16) -> WIN32_ERROR {
    if name.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    FIXTURE.with_borrow_mut(|fixture| {
        if fixture.handles.get(&key.addr()) != Some(&(false, KEY_SET_VALUE)) {
            return ERROR_ACCESS_DENIED;
        }
        if fixture.fail_write != ERROR_SUCCESS {
            return fixture.fail_write;
        }
        // SAFETY: write_user_with passes a NUL-terminated name.
        let name = unsafe { wide_text(name) };
        if fixture.values.remove(&(false, name)).is_some() {
            ERROR_SUCCESS
        } else {
            ERROR_FILE_NOT_FOUND
        }
    })
}

unsafe extern "system" fn broadcast(
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    flags: u32,
    timeout: u32,
    result: *mut usize,
) -> isize {
    let valid = hwnd == HWND_BROADCAST && message == WM_SETTINGCHANGE && wparam == 0
        && flags == SMTO_ABORTIFHUNG && timeout == 5_000 && lparam != 0 && !result.is_null()
        // SAFETY: the environment notification supplies a live NUL-terminated UTF-16 string.
        && unsafe { wide_text(lparam as *const u16) } == "Environment";
    FIXTURE.with_borrow_mut(|fixture| {
        fixture
            .notifications
            .push((valid, fixture.handles.is_empty()));
    });
    isize::from(valid)
}

#[test]
fn user_empty_overrides_machine_and_invalid_entries_do_not_shadow_machine() {
    let mut fixture = Fixture::default();
    fixture.insert(true, "http_proxy", REG_EXPAND_SZ, "%CORP_PROXY%");
    fixture.insert(true, "https_proxy", REG_SZ, "http://machine.invalid:8080");
    fixture.insert(false, "http_proxy", REG_SZ, "");
    fixture.insert(false, "https_proxy", REG_BINARY, "not text");
    fixture.insert(false, "no_proxy", REG_EXPAND_SZ, "%CORP_BYPASS%");
    fixture.fresh_environment[0].insert("no_proxy", ".expanded.example".into());
    with_fixture(fixture, || {
        let snapshot = PersistedEnv::read_with(&FAKE);
        assert_eq!(snapshot.machine_value("http_proxy"), Some("%CORP_PROXY%"));
        assert_eq!(
            snapshot.effective("http_proxy"),
            Some(EffectiveVar {
                value: "",
                from_user: true
            })
        );
        assert_eq!(
            snapshot.effective("https_proxy"),
            Some(EffectiveVar {
                value: "http://machine.invalid:8080",
                from_user: false
            })
        );
        assert_eq!(snapshot.user_value("no_proxy"), Some("%CORP_BYPASS%"));
        assert_eq!(
            snapshot.effective("no_proxy"),
            Some(EffectiveVar {
                value: ".expanded.example",
                from_user: true
            })
        );
    });
}

#[test]
fn unavailable_scope_does_not_discard_the_other_scope() {
    for denied in [true, false] {
        let mut fixture = Fixture {
            fail_open: Some(denied),
            ..Fixture::default()
        };
        fixture.insert(true, "http_proxy", REG_SZ, "machine");
        fixture.insert(false, "http_proxy", REG_SZ, "user");
        with_fixture(fixture, || {
            let snapshot = PersistedEnv::read_with(&FAKE);
            if denied {
                assert!(snapshot.machine("http_proxy").unavailable);
                assert_eq!(
                    snapshot.effective("http_proxy"),
                    Some(EffectiveVar {
                        value: "user",
                        from_user: true,
                    })
                );
            } else {
                assert!(snapshot.user("http_proxy").unavailable);
                assert_eq!(snapshot.machine_value("http_proxy"), Some("machine"));
                assert_eq!(snapshot.effective("http_proxy"), None);
            }
        });
    }
}

#[test]
fn failed_second_read_and_incomplete_utf16_do_not_confirm_machine_value() {
    let mut fixture = Fixture {
        fail_data_read: Some((false, "https_proxy")),
        ..Fixture::default()
    };
    for name in ["http_proxy", "https_proxy"] {
        fixture.insert(true, name, REG_SZ, "http://machine.invalid:8080");
    }
    fixture
        .values
        .insert((false, "http_proxy".into()), (REG_SZ, vec![b'x']));
    fixture.insert(false, "https_proxy", REG_SZ, "http://user.invalid:8080");
    with_fixture(fixture, || {
        let snapshot = PersistedEnv::read_with(&FAKE);
        for name in ["http_proxy", "https_proxy"] {
            assert_eq!(snapshot.user_value(name), None);
            assert_eq!(snapshot.machine_value(name), Some("http://machine.invalid:8080"));
            assert!(snapshot.user(name).unavailable);
            assert_eq!(snapshot.effective(name), None);
        }
    });
}

#[test]
fn setting_and_removing_user_value_notifies_only_after_success() {
    let mut fixture = Fixture::default();
    fixture.insert(true, "http_proxy", REG_SZ, "machine");
    let fixture = with_fixture(fixture, || {
        let value = "http://代理𠀀.invalid:8080";
        write_user_with(&FAKE, "HTTP_PROXY", Some(value)).unwrap();
        assert_eq!(
            PersistedEnv::read_with(&FAKE).user_value("http_proxy"),
            Some(value)
        );
        write_user_with(&FAKE, "Http_Proxy", None).unwrap();
        assert_eq!(
            PersistedEnv::read_with(&FAKE)
                .effective("http_proxy")
                .map(|v| v.value),
            Some("machine")
        );
        write_user_with(&FAKE, "http_proxy", None).unwrap();
    });
    assert_eq!(fixture.notifications, [(true, true); 3]);

    let denied = with_fixture(
        Fixture {
            fail_open: Some(false),
            ..Fixture::default()
        },
        || {
            let error = write_user_with(&FAKE, "http_proxy", Some("value")).unwrap_err();
            assert!(error.contains("打开") && error.contains("5"), "{error}");
        },
    );
    assert!(denied.notifications.is_empty());

    let denied = with_fixture(
        Fixture {
            fail_write: ERROR_ACCESS_DENIED,
            ..Fixture::default()
        },
        || {
            for value in [Some("value"), None] {
                let error = write_user_with(&FAKE, "http_proxy", value).unwrap_err();
                assert!(
                    error.contains("写入") && error.contains("http_proxy") && error.contains("5"),
                    "{error}"
                );
            }
        },
    );
    assert!(denied.values.is_empty());
    assert!(denied.notifications.is_empty());
}

#[test]
fn write_user_proxy_var_rejects_unknown_names_without_touching_registry() {
    let fixture = with_fixture(Fixture::default(), || {
        assert!(write_user_with(&FAKE, "PATH", Some("x")).is_err());
        assert!(write_user_with(&FAKE, "http_proxy ", None).is_err());
        assert!(write_user_with(&FAKE, "", Some("x")).is_err());
    });
    assert_eq!(fixture.open_attempts, 0);
    assert!(fixture.notifications.is_empty());
}

#[test]
fn persistence_diagnostics_do_not_print_proxy_credentials() {
    let logs = capture_logs(|| {
        with_fixture(Fixture::default(), || {
            write_user_with(
                &FAKE,
                "http_proxy",
                Some("http://log-user:log-password@proxy.invalid:8080/?token=log-token"),
            )
            .unwrap();
            write_user_with(
                &FAKE,
                "https_proxy",
                Some("http://bad-user:bad-password/continued@proxy.invalid:8080"),
            )
            .unwrap();
            PersistedEnv::read_with(&FAKE);
        });
    });
    let logs = logs.as_str();
    for event in [
        "persisted_env_write_completed",
        "persisted_env_loaded",
        "proxy.invalid:8080",
        "[invalid_endpoint]",
    ] {
        assert!(logs.contains(event));
    }
    for secret in [
        "log-user",
        "log-password",
        "log-token",
        "bad-user",
        "bad-password",
    ] {
        assert!(!logs.contains(secret), "proxy credential was logged");
    }
}

#[test]
fn read_diagnostics_distinguish_missing_empty_denied_and_bad_type() {
    let mut fixture = Fixture {
        deny_read: Some((false, "http_proxy")),
        fail_data_read: Some((false, "no_proxy")),
        ..Fixture::default()
    };
    fixture.insert(false, "https_proxy", REG_BINARY, "not text");
    fixture.insert(false, "all_proxy", REG_SZ, "");
    fixture.insert(false, "no_proxy", REG_SZ, "intranet.invalid");
    let logs = capture_logs(|| {
        with_fixture(fixture, || {
            let snapshot = PersistedEnv::read_with(&FAKE);
            assert_eq!(snapshot.user_value("http_proxy"), None);
            assert_eq!(snapshot.user_value("https_proxy"), None);
            assert_eq!(snapshot.user_value("all_proxy"), Some(""));
        });
    });
    assert!(logs.contains("WARN"), "read failures must not stay silent:\n{logs}");
    for needle in [
        "event=\"persisted_env_read_failed\"",
        "root=\"HKCU\"",
        "subkey=\"Environment\"",
        "view=\"default\"",
        "value_name=\"http_proxy\"",
        "status=5",
        "state=\"access_denied\"",
        "value_name=\"https_proxy\"",
        "value_type=\"REG_BINARY\"",
        "state=\"type_mismatch\"",
        "state=\"empty\"",
        "root=\"HKLM\"",
        "state=\"missing\"",
    ] {
        assert!(logs.contains(needle), "missing {needle} in:\n{logs}");
    }
    let more_data = format!("status={ERROR_MORE_DATA}");
    assert!(logs.contains(&more_data), "missing {more_data} in:\n{logs}");
    assert!(logs.contains("state=\"read_failed\""), "missing read_failed in:\n{logs}");
}

#[test]
fn write_diagnostics_use_error_for_failure_and_info_with_key_context() {
    let success = capture_logs(|| {
        with_fixture(Fixture::default(), || {
            write_user_with(&FAKE, "http_proxy", Some("http://proxy.invalid:8080")).unwrap();
        });
    });
    for needle in [
        "INFO",
        "event=\"persisted_env_write_completed\"",
        "root=\"HKCU\"",
        "subkey=\"Environment\"",
        "view=\"default\"",
        "value_name=\"http_proxy\"",
        "value_type=\"REG_SZ\"",
        "action=\"set\"",
        "status=0",
    ] {
        assert!(success.contains(needle), "missing {needle} in:\n{success}");
    }

    let failure = capture_logs(|| {
        with_fixture(
            Fixture {
                fail_write: ERROR_ACCESS_DENIED,
                ..Fixture::default()
            },
            || {
                let error =
                    write_user_with(&FAKE, "http_proxy", Some("http://proxy.invalid:8080"))
                        .unwrap_err();
                assert!(error.contains('5'), "{error}");
            },
        );
    });
    for needle in [
        "ERROR",
        "event=\"persisted_env_write_failed\"",
        "root=\"HKCU\"",
        "subkey=\"Environment\"",
        "view=\"default\"",
        "value_name=\"http_proxy\"",
        "value_type=\"REG_SZ\"",
        "action=\"set\"",
        "status=5",
        "stage=\"value\"",
    ] {
        assert!(failure.contains(needle), "missing {needle} in:\n{failure}");
    }
    assert!(
        !failure.contains("persisted_env_write_completed"),
        "failed write must not be logged as completed:\n{failure}"
    );
}
