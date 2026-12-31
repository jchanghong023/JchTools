//! 命令入口占用时只推迟 WindowsApps 的副本，不阻塞整包发布。
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::Registry::{
        RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    },
};

const PENDING: &str = ".jchtools-cli-pending";
const COMMAND: &str = "jchocr.exe";

fn pending_paths() -> Option<(PathBuf, PathBuf)> {
    let dir = super::application_directory().ok()?;
    match plain_file(&dir.join(PENDING)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(event = "installer_cli_marker_unusable", directory = %dir.display(), %error);
            return None;
        }
        Ok(_) => {}
    }
    let Some(windows_apps) = super::windows_apps_directory() else {
        tracing::warn!(event = "installer_cli_windows_apps_unavailable", directory = %dir.display());
        return None;
    };
    Some((dir, windows_apps))
}

pub fn repair_cli() {
    if let Some((dir, apps)) = pending_paths() {
        repair_once(&dir, &apps, super::installed_directory, RegSetKeyValueW);
    }
}

/// 安装器只尝试一次；常驻后台在入口仍被占用时继续接手。
#[must_use = "常驻服务结束时释放，唤醒并收尾待处理的命令更新"]
pub fn repair_cli_while_resident() -> Option<impl Drop> {
    let (dir, apps) = pending_paths()?;
    repair_at(&dir, &apps, super::installed_directory, RegSetKeyValueW)
}

struct Retry {
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Retry {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if self.worker.take().is_some_and(|worker| worker.join().is_err()) {
            tracing::error!(event = "installer_cli_retry_panicked", "命令补齐线程异常退出");
        }
    }
}

type SetValue = unsafe extern "system" fn(
    windows_sys::Win32::System::Registry::HKEY, *const u16, *const u16, u32, *const std::ffi::c_void, u32,
) -> u32;

fn repair_at(
    dir: &Path, apps: &Path,
    registered: impl Fn() -> Result<Option<PathBuf>, String> + Send + 'static, set: SetValue,
) -> Option<Retry> {
    if !repair_once(dir, apps, &registered, set) { return None; }
    let dir = dir.to_owned();
    let apps = apps.to_owned();
    let (stop, shutdown) = mpsc::channel();
    let worker = thread::Builder::new().name("cli-repair".into()).spawn(move || {
        let mut delay = Duration::from_secs(1);
        let target = apps.join(COMMAND);
        let marker = dir.join(PENDING);
        loop {
            // 退出唤醒后只尝试最后一次，不等待命令自然结束。
            let exiting = !matches!(shutdown.recv_timeout(delay), Err(mpsc::RecvTimeoutError::Timeout));
            delay = (delay * 2).min(Duration::from_secs(30));
            // 映像仍在使用时避免反复哈希、复制和刷盘。探测不截断、不写入，
            // 也不代替发布前的归属核实；其他错误交给完整流程判断。
            if !exiting && plain_file(&marker).is_ok() && command_still_busy(&target) { continue; }
            if !repair_once(&dir, &apps, &registered, set) || exiting { break; }
        }
    }).map_err(|error| {
        tracing::warn!(event = "installer_cli_retry_unavailable", %error, "无法启动命令补齐线程，保留待处理记录");
    }).ok()?;
    Some(Retry { stop, worker: Some(worker) })
}

fn command_still_busy(target: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::{
        Foundation::ERROR_SHARING_VIOLATION,
        Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    };
    File::options().write(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(target)
        .is_err_and(|error| error.raw_os_error() == Some(ERROR_SHARING_VIOLATION.cast_signed()))
}

fn repair_once(
    dir: &Path, windows_apps: &Path,
    registered: impl Fn() -> Result<Option<PathBuf>, String>, set: SetValue,
) -> bool {
    let _span = tracing::info_span!("installer_cli", directory = %dir.display(), target = %windows_apps.display()).entered();
    tracing::info!(event = "installer_cli_requested", "核实待更新命令及安装身份");
    let current = || registered().ok().flatten()
        .and_then(|p| p.canonicalize().ok()).is_some_and(|path| path == dir);
    match apply(dir, windows_apps, current, read_registered_digest, |digest| register(digest, set)) {
        Ok(()) => {
            tracing::info!(event = "installer_cli_published", "命令和登记已更新");
            false
        }
        Err(error) => {
            use windows_sys::Win32::Foundation::{
                ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, ERROR_USER_MAPPED_FILE,
            };
            let busy = matches!(error.raw_os_error().map(i32::cast_unsigned),
                Some(ERROR_ACCESS_DENIED | ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION | ERROR_USER_MAPPED_FILE));
            tracing::warn!(event = "installer_cli_pending", %error, busy, "保留待处理记录");
            busy
        }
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

fn read_registered_digest() -> io::Result<Option<String>> {
    let mut value = [0u16; 65];
    let mut size = 130;
    // SAFETY: 键和值名以 NUL 终结，两个输出在调用期间有效，容量保存于 size。
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, windows_sys::w!("Software\\JchTools"), windows_sys::w!("CliSha256"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY, std::ptr::null_mut(), value.as_mut_ptr().cast(), &raw mut size)
    };
    tracing::info!(event = "installer_cli_registry_read", key = "HKCU\\Software\\JchTools", value = "CliSha256", status);
    match status {
        2 | 3 => Ok(None),
        0 if size == 130 && value[64] == 0 => {
            let value = String::from_utf16(&value[..64]).map_err(io::Error::other)?;
            if !valid_digest(&value) { return Err(invalid()); }
            Ok(Some(value.to_ascii_lowercase()))
        }
        0 => Err(invalid()),
        status => Err(io::Error::from_raw_os_error(status.cast_signed())),
    }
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

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

struct Request<'a> {
    prior: &'a str,
    expected: &'a str,
    verify_registration: bool,
}

impl<'a> Request<'a> {
    fn new(text: &'a str) -> io::Result<Self> {
        let (prior, expected) = text.split_once(':').ok_or_else(invalid)?;
        let registered = prior.strip_prefix("registered-");
        let prior = registered.unwrap_or(prior);
        if !valid_digest(expected) || !(valid_digest(prior) || registered.is_none() && prior == "missing") {
            return Err(invalid());
        }
        Ok(Self { prior, expected, verify_registration: registered.is_some() })
    }

    fn admits(&self, observed: &str, registered: &str) -> bool {
        (observed == self.prior || observed == self.expected)
            && (!self.verify_registration || registered == self.prior
                || observed == self.expected && registered == self.expected)
    }
}

fn pending_text(dir: &Path) -> io::Result<String> {
    let marker = dir.join(PENDING);
    if plain_file(&marker)?.len() > 140 { return Err(invalid()); }
    let mut text = String::new();
    File::open(marker)?.take(141).read_to_string(&mut text)?;
    Ok(text)
}

/// 核实安装器已取得的外部文件摘要是否属于这个目录中的同一条补齐记录。
pub fn pending_cli_owns(dir: &Path, observed: &str, registered: &str) -> bool {
    if !valid_digest(observed) { return false; }
    pending_text(dir).and_then(|text| {
        let request = Request::new(&text)?;
        Ok(request.admits(observed, registered) && digest(&dir.join(COMMAND))? == request.expected)
    }).is_ok_and(|owned| owned)
}

fn apply(
    dir: &Path, windows_apps: &Path, current: impl Fn() -> bool,
    read_registered: impl FnOnce() -> io::Result<Option<String>>,
    register: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<()> {
    let marker = dir.join(PENDING);
    if !current() { return Err(invalid()); }
    let text = pending_text(dir)?;
    let request = Request::new(&text)?;
    let Request { prior: previous, expected, .. } = request;
    let source = dir.join(COMMAND);
    let target = windows_apps.join(COMMAND);
    for ancestor in windows_apps.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(info) if info.is_dir() && info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            _ => return Err(invalid()),
        }
    }
    let observed = actual(&target)?;
    let registered = if request.verify_registration { read_registered()? } else { None };
    if !request.admits(&observed, registered.as_deref().unwrap_or_default()) { return Err(invalid()); }
    if observed != expected {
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
    } else if digest(&source)? != expected {
        return Err(invalid());
    }
    if !current() || actual(&target)? != expected || pending_text(dir)? != text { return Err(invalid()); }
    register(expected)?;
    fs::remove_file(marker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn resident_finishes_a_released_command_on_shutdown_but_never_takes_a_foreign_one() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{
            Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE}, System::Registry::HKEY,
        };

        unsafe extern "system" fn registry(
            _: HKEY, _: *const u16, _: *const u16, _: u32, data: *const std::ffi::c_void, bytes: u32,
        ) -> u32 {
            let expected = hex::encode(Sha256::digest(b"new"));
            // SAFETY: register 提供包含尾零的宽字符串。
            if bytes == 130 && unsafe { crate::test_support::registry::matches(data.cast(), &expected) } {
                0
            } else {
                5
            }
        }

        for foreign in [false, true] {
            let temp = tempfile::tempdir()?;
            let dir = temp.path().canonicalize()?;
            let apps = dir.join("WindowsApps");
            fs::create_dir(&apps)?;
            let target = apps.join(COMMAND);
            let source = dir.join(COMMAND);
            let marker = dir.join(PENDING);
            fs::write(&target, b"old")?;
            fs::write(&source, b"new")?;
            fs::write(&marker, format!("{}:{}", digest(&target)?, digest(&source)?))?;
            {
                let lock = File::options().read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&target)?;
                let installed = dir.clone();
                let _resident = repair_at(&dir, &apps, move || Ok(Some(installed.clone())), registry);
                assert_eq!(fs::read(&target)?, b"old");
                assert!(marker.exists());
                if foreign {
                    fs::write(&target, b"foreign")?;
                }
                drop(lock);
            }
            if foreign {
                assert_eq!(fs::read(&target)?, b"foreign");
                assert!(marker.exists());
            } else {
                assert_eq!(fs::read(&target)?, b"new");
                assert!(!marker.exists());
            }
        }
        Ok(())
    }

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
        let retry = || apply(bin, &apps, || true, || Ok(None), |_| Err(io::Error::other("登记占用")));
        assert!(retry().is_err());
        assert_eq!(fs::read(&target)?, b"old");
        assert!(marker.exists());
        apply(bin, &apps, || true, || Ok(None), |sha| { assert_eq!(sha, old); Ok(()) })?;
        assert!(!marker.exists());
        fs::write(&source, b"new")?;
        let new = digest(&source)?;
        fs::write(&marker, format!("{old}:{new}"))?;
        fs::write(&target, b"foreign")?;
        assert!(apply(bin, &apps, || true, || Ok(None), |_| panic!("不得登记其他程序")).is_err());
        assert_eq!(fs::read(&target)?, b"foreign");
        fs::write(&target, b"old")?;
        let current = Cell::new(true);
        assert!(apply(bin, &apps, || current.replace(false), || Ok(None), |_| panic!("安装已切换")).is_err());
        assert_eq!(fs::read(&target)?, b"old");
        apply(bin, &apps, || true, || Ok(None), |sha| { assert_eq!(sha, new); Ok(()) })?;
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
        repair_once(&dir, &apps, || Ok(Some(apps.clone())), registry);
        assert!(!apps.exists(), "旧安装不能抢占命令");
        let current = || Ok(Some(dir.clone()));
        repair_once(&dir, &apps, current, registry);
        assert!(marker.is_file(), "登记未写入时不报告完成");
        assert_eq!(fs::read(apps.join(COMMAND))?, b"previous");
        fs::write(&source, b"new")?;
        fs::write(&marker, format!("{old}:{}", digest(&source)?))?;
        repair_once(&dir, &apps, current, registry);
        assert_eq!(fs::read(apps.join(COMMAND))?, b"new");
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn recovery_recognizes_both_sides_of_a_pending_replacement() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let source = dir.join(COMMAND);
        let apps = dir.join("apps");
        let target = apps.join(COMMAND);
        fs::create_dir(&apps)?;
        fs::write(&source, b"new")?;
        let new = digest(&source)?;
        fs::write(&target, b"old verified by installer")?;
        let old = digest(&target)?;
        fs::write(dir.join(PENDING), format!("{old}:{new}"))?;
        assert!(pending_cli_owns(dir, &old, ""));
        assert!(apply(dir, &apps, || true, || Ok(None), |_| Err(io::Error::other("登记暂不可写"))).is_err());
        assert!(pending_cli_owns(dir, &digest(&target)?, ""));
        assert!(!pending_cli_owns(dir, &hex::encode(Sha256::digest(b"another copy")), &old));
        fs::write(&source, b"unexpected payload")?;
        assert!(!pending_cli_owns(dir, &new, &old));
        Ok(())
    }

    #[test]
    fn a_command_that_could_not_be_read_must_match_the_still_registered_digest() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let source = dir.join(COMMAND);
        let apps = dir.join("apps");
        let target = apps.join(COMMAND);
        fs::create_dir(&apps)?;
        fs::write(&source, b"new")?;
        let new = digest(&source)?;
        fs::write(&target, b"old")?;
        let old = digest(&target)?;
        fs::write(dir.join(PENDING), format!("registered-{old}:{new}"))?;
        assert!(!pending_cli_owns(dir, &old, ""));
        assert!(pending_cli_owns(dir, &old, &old));
        assert!(apply(dir, &apps, || true, || Ok(None), |_| panic!("不得改写命令")).is_err());
        assert_eq!(fs::read(&target)?, b"old");
        apply(dir, &apps, || true, || Ok(Some(old.clone())), |value| {
            assert_eq!(value, new);
            Ok(())
        })?;
        assert_eq!(fs::read(&target)?, b"new");
        assert!(!dir.join(PENDING).exists());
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
        assert!(apply(dir.path(), &apps, || true, || Ok(None), |_| panic!("不得登记残缺文件")).is_err());
        assert_eq!(fs::read(&target)?, b"owned");
        assert!(marker.exists());
        Ok(())
    }
}
