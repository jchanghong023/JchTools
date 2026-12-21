//! 命令入口占用时只推迟 WindowsApps 的副本，不阻塞整包发布。
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::windows::fs::MetadataExt,
    path::Path,
};
use windows_sys::Win32::{
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ},
};

const PENDING: &str = ".jchtools-cli-pending";
const COMMAND: &str = "jchocr.exe";

pub fn repair_cli() {
    let Ok(dir) = super::application_directory() else { return };
    if !dir.join(PENDING).is_file() { return; }
    let Some(windows_apps) = super::windows_apps_directory() else { return };
    repair_at(&dir, &windows_apps, super::installed_directory, RegSetKeyValueW);
}

type SetValue = unsafe extern "system" fn(
    windows_sys::Win32::System::Registry::HKEY, *const u16, *const u16, u32, *const std::ffi::c_void, u32,
) -> u32;

fn repair_at(
    dir: &Path, windows_apps: &Path,
    registered: impl Fn() -> Result<Option<std::path::PathBuf>, String>, set: SetValue,
) {
    let _span = tracing::info_span!("installer_cli", directory = %dir.display(), target = %windows_apps.display()).entered();
    tracing::info!(event = "installer_cli_requested", "核实待更新命令及安装身份");
    let current = || registered().ok().flatten()
        .and_then(|p| p.canonicalize().ok()).is_some_and(|path| path == dir);
    match apply(dir, windows_apps, current, |digest| register(digest, set)) {
        Ok(()) => tracing::info!(event = "installer_cli_published", "命令和登记已更新"),
        Err(error) => tracing::warn!(event = "installer_cli_pending", %error, "保留待处理记录"),
    }
}

fn register(digest: &str, set: SetValue) -> io::Result<()> {
    let key: Vec<_> = r"Software\JchTools".encode_utf16().chain([0]).collect();
    let name: Vec<_> = "CliSha256".encode_utf16().chain([0]).collect();
    let value: Vec<_> = digest.encode_utf16().chain([0]).collect();
    // SAFETY: 三个缓冲区均已补终止符，摘要为 64 位 ASCII，字节长度包含尾零。
    let status = unsafe {
        set(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ,
            value.as_ptr().cast(), u32::try_from(value.len() * 2).map_err(io::Error::other)?)
    };
    tracing::info!(event = "installer_cli_registry_result", key = "HKCU\\Software\\JchTools", value = "CliSha256",
        view = "64", digest, status, "命令登记写入结果");
    if status != 0 { return Err(io::Error::from_raw_os_error(status.cast_signed())); }
    Ok(())
}

fn invalid() -> io::Error { io::Error::other("命令、安装或待处理记录归属已变更") }

fn plain_file(path: &Path) -> io::Result<fs::Metadata> {
    let info = fs::symlink_metadata(path)?;
    if !info.is_file() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return Err(invalid()); }
    Ok(info)
}

fn digest(path: &Path) -> io::Result<String> {
    plain_file(path)?;
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut bytes = [0; 32 * 1024];
    loop {
        let n = file.read(&mut bytes)?;
        if n == 0 { return Ok(hex::encode(hash.finalize())); }
        hash.update(&bytes[..n]);
    }
}

fn actual(path: &Path) -> io::Result<String> {
    match digest(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok("missing".into()),
        result => result,
    }
}

fn apply(
    dir: &Path, windows_apps: &Path, current: impl Fn() -> bool,
    register: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<()> {
    let marker = dir.join(PENDING);
    if !current() || plain_file(&marker)?.len() > 129 { return Err(invalid()); }
    let request = fs::read_to_string(&marker)?;
    let (previous, expected) = request.split_once(':').ok_or_else(invalid)?;
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(invalid()); }
    let target = windows_apps.join(COMMAND);
    for ancestor in windows_apps.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(info) if info.is_dir() && info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            _ => return Err(invalid()),
        }
    }
    let observed = actual(&target)?;
    if observed != expected {
        if observed != previous { return Err(invalid()); }
        let source = dir.join(COMMAND);
        plain_file(&source)?;
        fs::create_dir_all(windows_apps)?;
        let mut candidate = tempfile::NamedTempFile::new_in(windows_apps)?;
        io::copy(&mut File::open(&source)?, &mut candidate)?;
        candidate.as_file().sync_all()?;
        if digest(candidate.path())? != expected || !current() || actual(&target)? != previous {
            return Err(invalid());
        }
        if previous == "missing" {
            candidate.persist_noclobber(&target).map_err(|err| err.error)?;
        } else {
            candidate.persist(&target).map_err(|err| err.error)?;
        }
    }
    if !current() || actual(&target)? != expected || fs::read_to_string(&marker)? != request { return Err(invalid()); }
    register(expected)?;
    fs::remove_file(marker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn registration_retry_preserves_the_installed_copy_and_refuses_foreign_commands() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = dir.path();
        let apps = bin.join("WindowsApps");
        let target = apps.join(COMMAND);
        let source = bin.join(COMMAND);
        let marker = bin.join(PENDING);
        fs::write(&source, b"old")?;
        let old = digest(&source)?;
        fs::write(&marker, format!("missing:{old}"))?;
        let retry = || apply(bin, &apps, || true, |_| Err(io::Error::other("登记占用")));
        assert!(retry().is_err());
        assert_eq!(fs::read(&target)?, b"old");
        assert!(marker.exists());
        apply(bin, &apps, || true, |sha| { assert_eq!(sha, old); Ok(()) })?;
        assert!(!marker.exists());
        fs::write(&source, b"new")?;
        let new = digest(&source)?;
        fs::write(&marker, format!("{old}:{new}"))?;
        fs::write(&target, b"foreign")?;
        assert!(apply(bin, &apps, || true, |_| panic!("不得登记其他程序")).is_err());
        assert_eq!(fs::read(&target)?, b"foreign");
        fs::write(&target, b"old")?;
        let current = Cell::new(true);
        assert!(apply(bin, &apps, || current.replace(false), |_| panic!("安装已切换")).is_err());
        assert_eq!(fs::read(&target)?, b"old");
        apply(bin, &apps, || true, |sha| { assert_eq!(sha, new); Ok(()) })?;
        assert_eq!(fs::read(&target)?, b"new");
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn installation_switch_or_denied_registration_preserves_a_repairable_command() -> io::Result<()> {
        use windows_sys::Win32::System::Registry::HKEY;
        unsafe extern "system" fn registry(
            root: HKEY, key: *const u16, name: *const u16, ty: u32, data: *const std::ffi::c_void, bytes: u32,
        ) -> u32 {
            let digest = hex::encode(Sha256::digest(b"new"));
            // SAFETY: register 提供完整的宽字符串缓冲，字节数包含结尾零。
            let matches = |ptr, text| unsafe { crate::test_support::registry::matches(ptr, text) };
            if root == HKEY_CURRENT_USER && matches(key, r"Software\JchTools") && matches(name, "CliSha256")
                && ty == REG_SZ && bytes == 130 && matches(data.cast(), &digest) { 0 } else { 5 }
        }
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let source = dir.join(COMMAND);
        let marker = dir.join(PENDING);
        let apps = dir.join("WindowsApps");
        fs::write(&source, b"previous")?;
        let old = digest(&source)?;
        fs::write(&marker, format!("missing:{old}"))?;
        repair_at(&dir, &apps, || Ok(Some(apps.clone())), registry);
        assert!(!apps.exists(), "旧安装不能抢占命令");
        let current = || Ok(Some(dir.clone()));
        repair_at(&dir, &apps, current, registry);
        assert!(marker.is_file(), "登记未写入时不报告完成");
        assert_eq!(fs::read(apps.join(COMMAND))?, b"previous");
        fs::write(&source, b"new")?;
        fs::write(&marker, format!("{old}:{}", digest(&source)?))?;
        repair_at(&dir, &apps, current, registry);
        assert_eq!(fs::read(apps.join(COMMAND))?, b"new");
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn damaged_payload_cannot_replace_a_registered_command() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let apps = dir.path().join("apps");
        fs::create_dir(&apps)?;
        let target = apps.join(COMMAND);
        fs::write(&target, b"owned")?;
        let marker = dir.path().join(PENDING);
        fs::write(&marker, format!("{}:{}", digest(&target)?, "a".repeat(64)))?;
        fs::write(dir.path().join(COMMAND), b"partial")?;
        assert!(apply(dir.path(), &apps, || true, |_| panic!("不得登记残缺文件")).is_err());
        assert_eq!(fs::read(&target)?, b"owned");
        assert!(marker.exists());
        Ok(())
    }
}
