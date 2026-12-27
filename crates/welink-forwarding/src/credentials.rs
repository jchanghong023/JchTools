use jchtools_foundation::{
    app_paths::{self, Group},
    logging::{elapsed_ms, operation_span},
};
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

pub(super) fn save(key: &str, lease: &super::service::Lease) -> Result<(), String> {
    save_at(&writable_key_path_at(&app_paths::state_dir()?, lease)?, key, &DPAPI)
}

pub(super) fn clear(lease: &super::service::Lease) -> Result<(), String> {
    clear_at(&writable_key_path_at(&app_paths::state_dir()?, lease)?)
}

pub(super) fn load() -> Result<Secret, String> {
    load_at(&key_path()?, &DPAPI)
}

fn key_path() -> Result<PathBuf, String> {
    let root = app_paths::read_group_dir(&app_paths::state_dir()?, Group::WeLink)?;
    Ok(root.join(KEY_FILE))
}

fn writable_key_path_at(state: &Path, _lease: &super::service::Lease) -> Result<PathBuf, String> {
    // 设置页在选目录前已持有与旧版转发相同的整机租约。
    let root = app_paths::group_dir(state, Group::WeLink)?;
    Ok(root.join(KEY_FILE))
}

fn configured_at(path: &Path) -> Result<bool, String> {
    match file_operation("metadata", path, || fs::metadata(path)) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        _ => Err(CHECK_FAILED.into()),
    }
}

fn save_at(path: &Path, key: &str, protection: &dyn Protection) -> Result<(), String> {
    if key.trim().is_empty() {
        return Err("请输入 WeLink DB Key。".into());
    }
    let protected = protection.protect(key.as_bytes())?;
    let directory = path.parent().ok_or(SAVE_FAILED)?;
    file_operation("replace", path, || {
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&protected)?;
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

fn load_at(path: &Path, protection: &dyn Protection) -> Result<Secret, String> {
    let protected = file_operation("read", path, || fs::read(path)).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            NOT_CONFIGURED
        } else {
            READ_FAILED
        }
    })?;
    secret_from_plain(protection.unprotect(&protected)?)
}

/// 外部密钥保护边界：产品使用 DPAPI，测试使用确定性替身，不触达真实用户凭据。
trait Protection {
    fn protect(&self, bytes: &[u8]) -> Result<Vec<u8>, String>;
    fn unprotect(&self, bytes: &[u8]) -> Result<Vec<u8>, String>;
}

// Reads the borrowed input and returns an output allocated for LocalFree.
type Transform = unsafe fn(&CRYPT_INTEGER_BLOB, &mut CRYPT_INTEGER_BLOB) -> i32;

struct DpapiProtection {
    protect: Transform,
    unprotect: Transform,
}

const DPAPI: DpapiProtection = DpapiProtection {
    protect: encrypt,
    unprotect: decrypt,
};

impl Protection for DpapiProtection {
    fn protect(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let input = input_blob(bytes).ok_or("WeLink DB Key 过长。")?;
        Ok(transform("protect", &input, self.protect, PROTECT_FAILED)?
            .bytes()
            .to_vec())
    }

    fn unprotect(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let input = input_blob(bytes).ok_or(READ_FAILED)?;
        let mut output = transform("unprotect", &input, self.unprotect, READ_FAILED)?;
        let plain = output.bytes().to_vec();
        output.zero();
        Ok(plain)
    }
}

pub(super) fn secret_from_plain(bytes: Vec<u8>) -> Result<Secret, String> {
    match str::from_utf8(&bytes) {
        Ok(key) if !key.trim().is_empty() => Ok(Secret(bytes)),
        _ => Err(READ_FAILED.into()),
    }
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

fn transform(
    operation: &'static str,
    input: &CRYPT_INTEGER_BLOB,
    call: Transform,
    failure: &str,
) -> Result<LocalBlob, String> {
    let mut output = LocalBlob::default();
    tracing::debug!(
        event = "welink_key_dpapi_started",
        operation,
        "调用 Windows 当前用户密钥保护"
    );
    // SAFETY: Input bytes remain borrowed here and output is a writable, empty blob.
    let ok = unsafe { call(input, &mut output.native) };
    if !dpapi_outcome(operation, ok, &output) {
        return Err(failure.into());
    }
    Ok(output)
}

unsafe fn encrypt(input: &CRYPT_INTEGER_BLOB, output: &mut CRYPT_INTEGER_BLOB) -> i32 {
    // SAFETY: DPAPI 在调用期间读取输入，并以可由 LocalFree 释放的内存初始化输出。
    unsafe {
        CryptProtectData(
            input,
            null(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            output,
        )
    }
}

unsafe fn decrypt(input: &CRYPT_INTEGER_BLOB, output: &mut CRYPT_INTEGER_BLOB) -> i32 {
    // SAFETY: 输入在调用期间有效；不请求描述，输出由调用者持有。
    unsafe {
        CryptUnprotectData(
            input,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            output,
        )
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

    fn zero(&mut self) {
        // SAFETY: Only called after a successful transform returning owned writable bytes.
        let bytes =
            unsafe { slice::from_raw_parts_mut(self.native.pbData, self.native.cbData as usize) };
        zero_bytes(bytes);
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

pub(super) struct Secret(Vec<u8>);

impl Secret {
    pub(super) fn as_str(&self) -> &str {
        // SAFETY: secret_from_plain validates the UTF-8 once before constructing Secret.
        unsafe { str::from_utf8_unchecked(&self.0) }
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        zero_bytes(&mut self.0);
    }
}

fn zero_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: Each byte is uniquely borrowed; volatile writes must not be optimized away.
        unsafe { ptr::write_volatile(byte, 0) };
    }
}

#[cfg(test)]
mod tests;
