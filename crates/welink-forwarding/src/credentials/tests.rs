#![allow(clippy::unwrap_used)]

use super::*;
use std::os::windows::fs::OpenOptionsExt;
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

const KEY: &str = "  合成 DB Key – no actual credentials  ";

/// 确定性 DPAPI 边界替身：仅用于本模块测试，不调用任何真实系统保护接口。
struct FakeProtection;

const FAKE_PREFIX: &[u8] = b"fake-dpapi-v1:";

impl Protection for FakeProtection {
    fn protect(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let mut protected = FAKE_PREFIX.to_vec();
        protected.extend(bytes.iter().map(|byte| byte ^ 0xa5));
        Ok(protected)
    }

    fn unprotect(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        bytes
            .strip_prefix(FAKE_PREFIX)
            .map(|body| body.iter().map(|byte| byte ^ 0xa5).collect())
            .ok_or_else(|| READ_FAILED.into())
    }
}

struct RejectingProtection;

impl Protection for RejectingProtection {
    fn protect(&self, _bytes: &[u8]) -> Result<Vec<u8>, String> {
        Err(PROTECT_FAILED.into())
    }

    fn unprotect(&self, _bytes: &[u8]) -> Result<Vec<u8>, String> {
        Err(READ_FAILED.into())
    }
}

fn load(path: &Path) -> Result<Secret, String> {
    load_at(path, &FakeProtection)
}

#[test]
fn protected_key_lifecycle_round_trips_and_rejects_damage() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("state");
    let path = directory.join(KEY_FILE);
    assert!(!configured_at(&path).unwrap());
    assert_eq!(load(&path).err().as_deref(), Some(NOT_CONFIGURED));
    clear_at(&path).unwrap();
    assert!(!directory.exists());

    save_at(&path, KEY, &FakeProtection).unwrap();
    let stored = fs::read(&path).unwrap();
    assert!(!stored
        .windows(KEY.len())
        .any(|window| window == KEY.as_bytes()));
    assert!(configured_at(&path).unwrap());
    assert_eq!(load(&path).unwrap().as_str(), KEY);
    let pending = directory.join("welink-forwarding");
    fs::create_dir(&pending).unwrap();
    let batch = pending.join("pending.zip");
    fs::write(&batch, b"synthetic pending bytes").unwrap();

    save_at(&path, "replacement fixture", &FakeProtection).unwrap();
    assert_eq!(load(&path).unwrap().as_str(), "replacement fixture");
    fs::write(&path, b"damaged key file").unwrap();
    // Presence queries do not attempt decryption, even for an unreadable key.
    assert!(configured_at(&path).unwrap());
    assert_eq!(load(&path).err().as_deref(), Some(READ_FAILED));
    fs::write(&path, FakeProtection.protect(&[0xff]).unwrap()).unwrap();
    assert_eq!(load(&path).err().as_deref(), Some(READ_FAILED));

    clear_at(&path).unwrap();
    assert!(!configured_at(&path).unwrap());
    assert_eq!(load(&path).err().as_deref(), Some(NOT_CONFIGURED));
    assert_eq!(fs::read(&batch).unwrap(), b"synthetic pending bytes");
    assert_eq!(
        configured_at(&directory).err().as_deref(),
        Some(CHECK_FAILED)
    );
}

#[test]
fn key_update_migrates_legacy_key_and_queue_under_its_existing_lease() {
    let root = tempfile::tempdir().unwrap();
    let legacy_key = root.path().join(KEY_FILE);
    save_at(&legacy_key, KEY, &FakeProtection).unwrap();
    let queue = root.path().join("welink-forwarding");
    fs::create_dir(&queue).unwrap();
    let batch_name = "omp_welink_1797753600000_101_102.zip";
    fs::write(queue.join(batch_name), b"synthetic pending bytes").unwrap();

    let name = format!(
        r"Local\JchTools-key-migration-{}",
        jchtools_foundation::logging::new_operation_id()
    );
    let acquire = || super::super::service::Lease::named(&name);
    super::super::with_key_lease(acquire, "转发忙", |lease| {
        let selected = writable_key_path_at(root.path(), lease).unwrap();
        assert_ne!(selected, legacy_key);
        assert_eq!(load(&selected).unwrap().as_str(), KEY);
        save_at(&selected, "replacement fixture", &FakeProtection).unwrap();
        assert_eq!(load(&selected).unwrap().as_str(), "replacement fixture");
        assert_eq!(
            fs::read(selected.with_file_name("welink-forwarding").join(batch_name)).unwrap(),
            b"synthetic pending bytes"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn failed_atomic_replace_preserves_the_key() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(KEY_FILE);
    save_at(&path, KEY, &FakeProtection).unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&path)
        .unwrap();
    // Deny rename/removal but allow writes, so a non-atomic replacement would succeed.
    assert_eq!(
        save_at(&path, "replacement fixture", &FakeProtection)
            .err()
            .as_deref(),
        Some(SAVE_FAILED)
    );
    drop(held);
    assert_eq!(load(&path).unwrap().as_str(), KEY);
}

#[test]
fn empty_keys_and_directory_paths_are_rejected_without_writes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(KEY_FILE);
    for key in ["", "   ", "\t\n"] {
        assert_eq!(
            save_at(&path, key, &FakeProtection).err().as_deref(),
            Some("请输入 WeLink DB Key。")
        );
    }
    assert!(!path.exists());
    assert_eq!(
        save_at(&path, KEY, &RejectingProtection).err().as_deref(),
        Some(PROTECT_FAILED)
    );
    assert!(!path.exists());
    assert_eq!(clear_at(root.path()).err().as_deref(), Some(CLEAR_FAILED));
    assert_eq!(load(root.path()).err().as_deref(), Some(READ_FAILED));
    for damaged in [&b""[..], b"not a dpapi blob"] {
        fs::write(&path, damaged).unwrap();
        assert_eq!(load(&path).err().as_deref(), Some(READ_FAILED));
    }
    // A protected but whitespace-only secret is not a usable key.
    let blank = FakeProtection.protect(b"  ").unwrap();
    fs::write(&path, &blank).unwrap();
    assert_eq!(load(&path).err().as_deref(), Some(READ_FAILED));
}

fn native_output(bytes: &[u8], output: &mut CRYPT_INTEGER_BLOB) -> i32 {
    use windows_sys::Win32::System::Memory::{LocalAlloc, LMEM_FIXED};

    // SAFETY: Request a local allocation that has the same ownership contract as DPAPI.
    let allocation = unsafe { LocalAlloc(LMEM_FIXED, bytes.len()) }.cast::<u8>();
    if allocation.is_null() {
        return 0;
    }
    // SAFETY: The allocation is valid for bytes.len() writes and does not overlap bytes.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), allocation, bytes.len()) };
    output.pbData = allocation;
    output.cbData = u32::try_from(bytes.len()).unwrap();
    1
}

unsafe fn protect_fixture(input: &CRYPT_INTEGER_BLOB, output: &mut CRYPT_INTEGER_BLOB) -> i32 {
    // SAFETY: The adapter supplies a pointer to cbData initialized bytes for this call.
    let bytes = unsafe { slice::from_raw_parts(input.pbData, input.cbData as usize) };
    if bytes == KEY.as_bytes() {
        native_output(b"fixture-protected", output)
    } else {
        0
    }
}

unsafe fn unprotect_fixture(input: &CRYPT_INTEGER_BLOB, output: &mut CRYPT_INTEGER_BLOB) -> i32 {
    // SAFETY: The adapter supplies a pointer to cbData initialized bytes for this call.
    let bytes = unsafe { slice::from_raw_parts(input.pbData, input.cbData as usize) };
    if bytes == b"fixture-protected" {
        native_output(KEY.as_bytes(), output)
    } else {
        1 // misleading API success with absent output must not produce a secret
    }
}

#[test]
fn native_adapter_requires_output_and_does_not_log_secret_or_ciphertext() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(KEY_FILE);
    let protection = DpapiProtection {
        protect: protect_fixture,
        unprotect: unprotect_fixture,
    };
    let logs = crate::test_support::diagnostics(|| {
        save_at(&path, KEY, &protection).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"fixture-protected");
        assert_eq!(load_at(&path, &protection).unwrap().as_str(), KEY);

        assert_eq!(
            save_at(&path, "unexpected", &protection).unwrap_err(),
            PROTECT_FAILED
        );
        assert_eq!(fs::read(&path).unwrap(), b"fixture-protected");

        fs::write(&path, b"damaged").unwrap();
        assert_eq!(
            load_at(&path, &protection).err().as_deref(),
            Some(READ_FAILED)
        );
    });
    assert!(logs.contains("welink_key_dpapi_finished"));
    assert!(logs.contains("failed"));
    assert!(!logs.contains(KEY.trim()));
    assert!(!logs.contains("fixture-protected"));
}
