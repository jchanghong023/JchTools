use super::*;

use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};

unsafe extern "system" fn query<const STATUS: u32, const BYTES: u32>(
    root: HKEY,
    path: *const u16,
    name: *const u16,
    flags: u32,
    _: *mut u32,
    data: *mut std::ffi::c_void,
    size: *mut u32,
) -> u32 {
    use crate::test_support::registry;
    // SAFETY: 调用方按 RegGetValueW 约定传入 NUL 结尾的键名和值名。
    let matches = |ptr, expected: &str| unsafe { registry::matches(ptr, expected) };
    if root != HKEY_CURRENT_USER
        || !matches(
            path,
            r"Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        )
        || size.is_null()
    {
        return 87;
    }
    // SAFETY: 查询接口要求调用方提供可写的容量指针。
    let size = unsafe { &mut *size };
    if matches(name, "ProxyEnable") {
        if flags != RRF_RT_REG_DWORD || *size != 4 || data.is_null() {
            return 87;
        }
        // SAFETY: 上述条件保证四字节可写。
        unsafe { data.cast::<u32>().write_unaligned(1) };
        *size = BYTES;
        return STATUS;
    }
    if flags != RRF_RT_REG_SZ {
        return 87;
    }
    let text = if matches(name, "ProxyServer") {
        "http=proxy.invalid:80;https=secure.invalid:443;socks=socks.invalid:1080"
    } else if matches(name, "ProxyOverride") {
        "*.internal.invalid"
    } else {
        return 2;
    };
    // SAFETY: 透传调用方提供的输出缓冲区及字节容量。
    unsafe { registry::return_text(text, data, size) }
}

#[test]
fn registry_snapshot_routes_by_scheme_and_treats_missing_enable_as_disabled() {
    for (read, enabled, status) in [
        (query::<0, 4> as RegistryQuery, true, ReadStatus::Present),
        (query::<2, 4>, false, ReadStatus::Missing),
        (query::<5, 4>, false, ReadStatus::Unavailable),
        (query::<0, 1>, false, ReadStatus::Unavailable),
    ] {
        let (proxy, logs) = super::tests::capture_logs(|| read_values(read));
        assert_eq!(proxy.is_enabled(), enabled);
        assert_eq!(proxy.enable_read_status(), status);
        assert_eq!(proxy.server_read_status(), ReadStatus::Present);
        assert_eq!(proxy.override_read_status(), ReadStatus::Present);
        assert!(
            logs.contains("proxy_settings_loaded")
                && logs.contains(&format!("effective={enabled}")),
            "{logs}"
        );
        assert_eq!(proxy.http_endpoint(), Some("http://proxy.invalid:80"));
        assert_eq!(proxy.https_endpoint(), Some("http://secure.invalid:443"));
        assert_eq!(proxy.socks_endpoint(), Some("socks5://socks.invalid:1080"));
        assert_eq!(
            proxy.endpoint_for_url("https://host.internal.invalid/"),
            None
        );
        assert_eq!(
            proxy.endpoint_for_url("http://host.invalid/").as_deref(),
            enabled.then_some("http://proxy.invalid:80"),
        );
    }
}

#[test]
fn registry_string_honors_the_actual_read_length_when_the_setting_changes() {
    for (reported, expected) in [(2, Ok("A")), (3, Err(13)), (8, Err(13))] {
        let value = read_string_with("ProxyServer", |buffer, size| {
            if let Some(buffer) = buffer {
                buffer.copy_from_slice(&[65, 66, 0]);
                *size = reported;
            } else {
                *size = 6;
            }
            0
        });
        assert_eq!(value.as_deref().map_err(|status| *status), expected);
    }
    assert_eq!(
        read_string_with("ProxyOverride", |buffer, size| {
            assert!(buffer.is_none(), "不能按不完整的 UTF-16 长度读数据");
            *size = 3;
            0
        }),
        Err(13)
    );
}

#[test]
fn size_query_errors_and_disappearing_values_preserve_status_but_empty_is_present() {
    assert_eq!(
        read_string_with("ProxyServer", |buffer, _| {
            assert!(buffer.is_none());
            2
        }),
        Err(2)
    );
    assert_eq!(
        read_string_with("ProxyServer", |buffer, size| {
            if buffer.is_none() {
                *size = 8;
                0
            } else {
                2
            }
        }),
        Err(2)
    );
    assert_eq!(
        read_string_with("ProxyOverride", |buffer, size| {
            if let Some(buffer) = buffer {
                assert_eq!(buffer, [0]);
            } else {
                *size = 2;
            }
            0
        }),
        Ok(String::new())
    );
}
