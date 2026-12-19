use jchtools_foundation::logging::{elapsed_ms, operation_span};
use std::{
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    ptr::{self, null, null_mut},
    slice, str,
    time::Instant,
};

use windows_sys::Win32::{
    Foundation::{GetLastError, LocalFree},
    Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    },
};

const KEY_FILE: &str = "welink-forwarding-db-key.dpapi";
const NOT_CONFIGURED: &str = "尚未配置 WeLink DB Key，请前往「设置」保存后再启动转发。";
const CHECK_FAILED: &str = "无法检查 WeLink DB Key 配置，请检查用户配置目录后重试。";
const READ_FAILED: &str = "无法读取已保存的 WeLink DB Key，请在「设置」中重新保存。";
const PROTECT_FAILED: &str = "Windows 无法保护 WeLink DB Key，请确认当前用户可用后重试。";
const SAVE_FAILED: &str = "无法保存 WeLink DB Key，请检查用户配置目录是否可写后重试。";
const CLEAR_FAILED: &str = "无法清除 WeLink DB Key，请检查用户配置目录权限后重试。";

pub(super) fn configured() -> Result<bool, String> {
    configured_at(&key_path()?)
}

pub(super) fn save(key: &str) -> Result<(), String> {
    save_at(&key_path()?, key)
}

pub(super) fn clear() -> Result<(), String> {
    clear_at(&key_path()?)
}

pub(super) fn load() -> Result<Secret, String> {
    load_at(&key_path()?)
}

#[cfg(all(test, feature = "realtest", target_arch = "x86_64"))]
pub(super) fn realtest_key_path() -> Result<PathBuf, String> {
    Ok(jchtools_foundation::xberg_settings::state_dir_unlogged()?.join(KEY_FILE))
}

fn key_path() -> Result<PathBuf, String> {
    Ok(jchtools_foundation::xberg_settings::state_dir()?.join(KEY_FILE))
}

fn configured_at(path: &Path) -> Result<bool, String> {
    match file_operation("metadata", path, || fs::metadata(path)) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        _ => Err(CHECK_FAILED.into()),
    }
}

fn save_at(path: &Path, key: &str) -> Result<(), String> {
    if key.trim().is_empty() {
        return Err("请输入 WeLink DB Key。".into());
    }
    let protected = protect(key.as_bytes())?;
    let directory = path.parent().ok_or(SAVE_FAILED)?;
    file_operation("replace", path, || {
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(protected.bytes())?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    })
    .map_err(|_| SAVE_FAILED.into())
}

fn clear_at(path: &Path) -> Result<(), String> {
    match file_operation("remove", path, || fs::remove_file(path)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(CLEAR_FAILED.into()),
    }
}

fn load_at(path: &Path) -> Result<Secret, String> {
    let protected = file_operation("read", path, || fs::read(path)).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            NOT_CONFIGURED
        } else {
            READ_FAILED
        }
    })?;
    unprotect(&protected)
}

fn file_operation<T>(
    operation: &'static str,
    path: &Path,
    perform: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let span = operation_span("welink_forwarding", operation);
    let _entered = span.enter();
    let started = Instant::now();
    tracing::debug!(
        event = "welink_key_file_started",
        operation,
        file = %path.display(),
        "操作 WeLink 密钥文件"
    );
    let result = perform();
    let outcome = match &result {
        Ok(_) => "completed",
        Err(error) if error.kind() == ErrorKind::NotFound => "missing",
        Err(_) => "failed",
    };
    let error_code = result.as_ref().err().and_then(io::Error::raw_os_error);
    tracing::debug!(
        event = "welink_key_file_finished",
        operation,
        file = %path.display(),
        outcome,
        error_code,
        elapsed_ms = elapsed_ms(started),
        "WeLink 密钥文件操作结束"
    );
    result
}

fn input_blob(bytes: &[u8]) -> Option<CRYPT_INTEGER_BLOB> {
    Some(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).ok()?,
        pbData: bytes.as_ptr().cast_mut(),
    })
}

fn protect(bytes: &[u8]) -> Result<LocalBlob, String> {
    let input = input_blob(bytes).ok_or("WeLink DB Key 过长。")?;
    let mut output = LocalBlob::default();
    tracing::debug!(
        event = "welink_key_dpapi_started",
        operation = "protect",
        "调用 Windows 当前用户密钥保护"
    );
    // SAFETY: DPAPI 在调用期间读取输入，并以可由 LocalFree 释放的内存初始化输出。
    let ok = unsafe {
        CryptProtectData(
            &raw const input,
            null(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut output.native,
        )
    };
    if !dpapi_outcome("protect", ok, &output) {
        return Err(PROTECT_FAILED.into());
    }
    Ok(output)
}

pub(super) fn unprotect(bytes: &[u8]) -> Result<Secret, String> {
    let input = input_blob(bytes).ok_or(READ_FAILED)?;
    let mut secret = Secret(LocalBlob::default());
    tracing::debug!(
        event = "welink_key_dpapi_started",
        operation = "unprotect",
        "调用 Windows 当前用户密钥保护"
    );
    // SAFETY: 输入在调用期间有效；不请求描述，输出由 secret 持有。
    let ok = unsafe {
        CryptUnprotectData(
            &raw const input,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut secret.0.native,
        )
    };
    if !dpapi_outcome("unprotect", ok, &secret.0) {
        return Err(READ_FAILED.into());
    }
    match str::from_utf8(secret.0.bytes()) {
        Ok(key) if !key.trim().is_empty() => Ok(secret),
        _ => Err(READ_FAILED.into()),
    }
}

fn dpapi_outcome(operation: &'static str, ok: i32, output: &LocalBlob) -> bool {
    // SAFETY: GetLastError is called immediately on the failing thread, before tracing or other Win32 calls.
    let error_code = (ok == 0).then(|| unsafe { GetLastError() });
    let succeeded = ok != 0 && !output.native.pbData.is_null();
    let outcome = if succeeded { "completed" } else { "failed" };
    tracing::debug!(
        event = "welink_key_dpapi_finished",
        operation,
        outcome,
        error_code,
        "Windows 密钥保护调用结束"
    );
    succeeded
}

#[derive(Default)]
struct LocalBlob {
    native: CRYPT_INTEGER_BLOB,
}

impl LocalBlob {
    fn bytes(&self) -> &[u8] {
        // SAFETY: Called only after successful DPAPI allocation, which provides cbData bytes.
        unsafe { slice::from_raw_parts(self.native.pbData, self.native.cbData as usize) }
    }
}

impl Drop for LocalBlob {
    fn drop(&mut self) {
        if !self.native.pbData.is_null() {
            // SAFETY: This is the sole owner of the allocation returned by DPAPI.
            unsafe { LocalFree(self.native.pbData.cast()) };
        }
    }
}

pub(super) struct Secret(LocalBlob);

impl Secret {
    pub(super) fn as_str(&self) -> &str {
        // SAFETY: unprotect validates the UTF-8 once before exposing Secret; the bytes stay immutable.
        unsafe { str::from_utf8_unchecked(self.0.bytes()) }
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        let blob = &mut self.0.native;
        if !blob.pbData.is_null() {
            // SAFETY: Secret owns these writable DPAPI bytes until LocalBlob releases them.
            for byte in unsafe { slice::from_raw_parts_mut(blob.pbData, blob.cbData as usize) } {
                // SAFETY: Each byte is uniquely borrowed; volatile writes must not disappear before LocalFree.
                unsafe { ptr::write_volatile(byte, 0) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::{env, os::windows::fs::OpenOptionsExt, process::Command};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    const KEY: &str = "  合成 DB Key – no actual credentials  ";
    const LEGACY_KEY_FIXTURE: &str = "synthetic OMP environment key";

    #[test]
    fn wf_07_protected_key_lifecycle_never_uses_legacy_environment() {
        const CHILD: &str = "JCHTOOLS_TEST_WELINK_CREDENTIAL_CHILD";
        if env::var_os(CHILD).as_deref() != Some(std::ffi::OsStr::new("1")) {
            // A separate test process avoids changing the environment of parallel tests.
            let module = module_path!().split_once("::").unwrap().1;
            let output = Command::new(env::current_exe().unwrap())
                .arg("--exact")
                .arg(format!(
                    "{module}::wf_07_protected_key_lifecycle_never_uses_legacy_environment"
                ))
                .env(CHILD, "1")
                .env("WELINK_DB_KEY", LEGACY_KEY_FIXTURE)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        assert_eq!(env::var("WELINK_DB_KEY").unwrap(), LEGACY_KEY_FIXTURE);
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("state");
        let path = directory.join(KEY_FILE);
        assert!(!configured_at(&path).unwrap());
        assert_eq!(load_at(&path).err().as_deref(), Some(NOT_CONFIGURED));
        clear_at(&path).unwrap();
        assert!(!directory.exists());

        save_at(&path, KEY).unwrap();
        let stored = fs::read(&path).unwrap();
        assert!(!stored
            .windows(KEY.len())
            .any(|window| window == KEY.as_bytes()));
        assert!(configured_at(&path).unwrap());
        assert_eq!(load_at(&path).unwrap().as_str(), KEY);
        let pending = directory.join("welink-forwarding");
        fs::create_dir(&pending).unwrap();
        let batch = pending.join("pending.zip");
        fs::write(&batch, b"synthetic pending bytes").unwrap();

        save_at(&path, "replacement fixture").unwrap();
        assert_eq!(load_at(&path).unwrap().as_str(), "replacement fixture");
        fs::write(&path, b"damaged key file").unwrap();
        // Presence queries do not attempt decryption, even for an unreadable key.
        assert!(configured_at(&path).unwrap());
        assert_eq!(load_at(&path).err().as_deref(), Some(READ_FAILED));
        fs::write(&path, protect(&[0xff]).unwrap().bytes()).unwrap();
        assert_eq!(load_at(&path).err().as_deref(), Some(READ_FAILED));

        clear_at(&path).unwrap();
        assert!(!configured_at(&path).unwrap());
        assert_eq!(load_at(&path).err().as_deref(), Some(NOT_CONFIGURED));
        assert_eq!(fs::read(&batch).unwrap(), b"synthetic pending bytes");
        assert_eq!(
            configured_at(&directory).err().as_deref(),
            Some(CHECK_FAILED)
        );
    }

    #[test]
    fn wf_07_failed_atomic_replace_preserves_the_key() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(KEY_FILE);
        save_at(&path, KEY).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        // Deny rename/removal but allow writes, so a non-atomic replacement would succeed.
        assert_eq!(
            save_at(&path, "replacement fixture").err().as_deref(),
            Some(SAVE_FAILED)
        );
        drop(held);
        assert_eq!(load_at(&path).unwrap().as_str(), KEY);
    }
}
