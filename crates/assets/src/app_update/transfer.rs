use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jchtools_foundation::{download_http::DownloadCancellation, system_proxy, APP_VERSION};
use serde::Deserialize;
use sha2::{Digest, Sha256};

mod network;
#[cfg(test)]

mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) fn cache_fixture(dir: &Path, version: &str, package: &[u8]) -> PathBuf {
    let index = serde_json::json!({
        "schema": 1,
        "channel": "release",
        "platform": "windows-x64",
        "version": version,
        "artifact": format!("installer/{version}/installer-{version}.exe"),
        "size": package.len(),
        "sha256": hex::encode(Sha256::digest(package)),
    })
    .to_string();
    let (manifest, _) = Manifest::read(index.as_bytes()).unwrap();
    let path = manifest.package(dir);
    fs::write(&path, package).unwrap();
    fs::write(dir.join(READY_INDEX), index).unwrap();
    path
}

const REPOSITORY: &str = env!("JCHTOOLS_CNB_ROOT");
const INDEX: &str = "stable-index/1.0.0-SNAPSHOT/stable-index-1.0.0-20260101.000000-1.json";
const MAX_INDEX_BYTES: u64 = 8 * 1024;
pub(super) const READY_INDEX: &str = "stable-index.json";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    channel: String,
    platform: String,
    version: String,
    artifact: String,
    size: u64,
    sha256: String,
}

fn version(value: &str) -> Option<[u64; 3]> {
    let mut version = [0; 3];
    let mut parts = value.split('.');
    for slot in &mut version {
        let part = parts.next()?;
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

impl Manifest {
    fn read(reader: impl Read) -> Result<(Self, Vec<u8>), String> {
        let mut bytes = Vec::new();
        reader
            .take(MAX_INDEX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("读取正式版清单失败：{error}"))?;
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            return Err("正式版清单过大".into());
        }
        let manifest: Self =
            serde_json::from_slice(&bytes).map_err(|_| "正式版清单格式无效".to_string())?;
        if manifest.schema != 1
            || manifest.channel != "release"
            || manifest.platform != "windows-x64"
        {
            return Err("清单不是受支持的 Windows x64 正式版清单".into());
        }
        if version(&manifest.version).is_none() {
            return Err("清单的正式版版本号无效".into());
        }
        let version = &manifest.version;
        if manifest.artifact != format!("installer/{version}/installer-{version}.exe") {
            return Err("清单的正式版安装包坐标无效".into());
        }
        if manifest.size == 0
            || manifest.sha256.len() != 64
            || !manifest
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("清单的安装包大小或 SHA-256 无效".into());
        }
        Ok((manifest, bytes))
    }

    fn is_newer(&self, installed: &str) -> Result<bool, String> {
        let installed = version(installed).ok_or("当前程序的正式版版本号无效")?;
        Ok(version(&self.version).is_some_and(|available| available > installed))
    }

    fn package(&self, dir: &Path) -> PathBuf {
        dir.join(format!("installer-{}-{}.exe", self.version, self.sha256))
    }
}

pub(super) fn check(
    dir: &Path,
    cancel: &AtomicBool,
    progress: impl Fn(u64, u64),
) -> Result<Option<String>, String> {
    check_repository(
        dir,
        cancel,
        progress,
        system_proxy::read,
        || std::env::var_os("JCHTOOLS_UPDATE_SOURCE"),
        &mut network::send_http,
    )
}

fn check_repository(
    dir: &Path,
    cancel: &AtomicBool,
    progress: impl Fn(u64, u64),
    mut proxy: impl FnMut() -> system_proxy::SystemProxy,
    source: impl Fn() -> Option<std::ffi::OsString>,
    send: &mut network::Sender<'_>,
) -> Result<Option<String>, String> {
    let ensure = || ensure_checking(dir, cancel);
    ensure()?;
    let cancellation = DownloadCancellation::default();
    with_check_cancellation(&ensure, || cancellation.cancel(), || {
        let index_proxy = proxy();
        let index = network::receive(
            network::Request {
                coordinate: INDEX,
                cnb_proxy: Some(&index_proxy),
                body_budget: Duration::from_secs(30),
                center_size: None,
            },
            &cancellation,
            &ensure,
            send,
            |body| read_index(body, APP_VERSION),
        )?;
        use_index(dir, index, &ensure, |manifest, file| {
            let cnb = source().as_deref() == Some(std::ffi::OsStr::new("CNB"));
            let package_proxy = cnb.then(&mut proxy);
            let mut retry = false;
            network::receive(
                network::Request {
                    coordinate: &manifest.artifact,
                    cnb_proxy: package_proxy.as_ref(),
                    body_budget: body_budget(manifest.size),
                    center_size: (!cnb).then_some(manifest.size),
                },
                &cancellation,
                &ensure,
                send,
                |body| {
                    if std::mem::replace(&mut retry, true) {
                        file.set_len(0).map_err(cache_write_error)?;
                        file.seek(SeekFrom::Start(0)).map_err(cache_write_error)?;
                    }
                    copy_verified(body, &mut *file, manifest, |written| {
                        progress(written, manifest.size);
                        ensure()
                    })
                },
            )
        })
    })
}

fn with_check_cancellation<T>(
    ensure: &(impl Fn() -> Result<(), String> + Sync),
    interrupt: impl FnOnce() + Send,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    std::thread::scope(|scope| {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let span = tracing::Span::current();
        std::thread::Builder::new().name("jchtools-update-interrupt".into()).spawn_scoped(scope, move || {
            let _entered = span.enter();
            while finished.recv_timeout(Duration::from_millis(100))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                if let Err(reason) = ensure() {
                    tracing::info!(event = "update_request_interrupted", %reason);
                    interrupt();
                    break;
                }
            }
        }).map_err(|error| format!("无法启动更新取消监视：{error}"))?;
        let result = run();
        drop(done);
        result
    })
}

fn read_index(body: impl Read, installed: &str) -> Result<(Manifest, Vec<u8>, bool), String> {
    let (manifest, bytes) = Manifest::read(body)?;
    let newer = manifest.is_newer(installed)?;
    tracing::info!(event = "update_index_compared", installed, available = manifest.version.as_str(),
        newer, coordinate = manifest.artifact.as_str());
    Ok((manifest, bytes, newer))
}


#[cfg(test)]
fn check_with<R: Read>(
    dir: &Path,
    cancel: &AtomicBool,
    progress: impl Fn(u64, u64),
    installed: &str,
    mut fetch: impl FnMut(&str, Duration) -> Result<R, String>,
) -> Result<Option<String>, String> {
    let ensure = || ensure_checking(dir, cancel);
    ensure()?;
    let index = read_index(fetch(INDEX, Duration::from_secs(30))?, installed)?;
    use_index(dir, index, &ensure, |manifest, file| {
        let body = fetch(&manifest.artifact, body_budget(manifest.size))?;
        copy_verified(body, file, manifest, |written| {
            progress(written, manifest.size);
            ensure()
        })
    })
}

fn use_index(
    dir: &Path,
    index: (Manifest, Vec<u8>, bool),
    ensure: &dyn Fn() -> Result<(), String>,
    download: impl FnOnce(&Manifest, &mut File) -> Result<(), String>,
) -> Result<Option<String>, String> {
    let (manifest, bytes, newer) = index;
    ensure()?;
    let index_path = dir.join(READY_INDEX);
    let previous = open_cache(&index_path)?.and_then(|file| Manifest::read(file).ok());
    // 正式索引已回退时先撤销高版本资格；即使替代包暂不可用，旧通知也不能再启动它。
    if let Some((cached, _)) = &previous {
        if cached.is_newer(&manifest.version)? {
            remove_owned_file(&index_path)?;
            tracing::info!(event = "update_ready_revoked", withdrawn = %cached.version,
                available = %manifest.version, "正式版回退，已撤销缓存安装资格");
        }
    }
    if !newer {
        return Ok(None);
    }
    let index_matched = previous.is_some_and(|(_, previous)| previous == bytes);
    let package = manifest.package(dir);
    let matched = match open_cache(&package)? {
        Some(mut file) => verify_package(&mut file, &manifest, |_| ensure()).is_ok(),
        None => false,
    };
    ensure()?;
    if !matched {
        publish(dir.join("installer.part"), &package, |file| download(&manifest, file))?;
    }
    ensure()?;
    if !index_matched {
        publish(dir.join("stable-index.part"), &index_path, |file| {
            file.write_all(&bytes).map_err(cache_write_error)
        })?;
    }
    tracing::info!(event = "update_verified_package_ready", version = manifest.version.as_str(),
        expected_bytes = manifest.size, package_reused = matched);
    Ok(Some(manifest.version))
}

/// 调用方持有更新锁，并确认安装器已退出。
pub(super) fn reclaim(dir: &Path) {
    let result = (|| {
        #[cfg(windows)]
        let _pins = dir
            .ancestors()
            .take(3)
            .map(super::pin)
            .collect::<Result<Vec<_>, _>>()?;
        let installed = version(APP_VERSION).ok_or("当前程序的正式版版本号无效")?;
        for entry in fs::read_dir(dir).map_err(cache_open_error)? {
            let entry = entry.map_err(cache_open_error)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            let result = match name {
                "installer.part" | "stable-index.part" => remove_owned_file(&path),
                READY_INDEX => cached_index(dir).and_then(|index| {
                    if let Some((manifest, _)) = index {
                        if !manifest.is_newer(APP_VERSION)? {
                            remove_owned_file(&path)?;
                        }
                    }
                    Ok(())
                }),
                _ if installer_version(name).is_some_and(|version| version <= installed) => {
                    remove_owned_file(&path)
                }
                _ => continue,
            };
            if let Err(error) = result {
                tracing::warn!(event = "update_cleanup_failed", %name, %error, "更新清理未完成");
            }
        }
        Ok::<_, String>(())
    })();
    if let Err(error) = result {
        tracing::warn!(event = "update_cleanup_failed", %error, "无法枚举本安装更新目录");
    }
}

fn installer_version(name: &str) -> Option<[u64; 3]> {
    let (release, digest) = name
        .strip_prefix("installer-")?
        .strip_suffix(".exe")?
        .split_once('-')?;
    if digest.len() != 64
        || !digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    version(release)
}

fn remove_owned_file(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(cache_open_error)?;
    if !meta.is_file() || super::is_link(&meta) {
        return Err("不是应用拥有的普通更新文件".into());
    }
    fs::remove_file(path).map_err(cache_write_error)
}

#[cfg(test)]
pub(super) fn ready(dir: &Path) -> Result<Option<String>, String> {
    ready_for_display(dir, |_, _| {})
}

pub(super) fn ready_for_display(
    dir: &Path,
    corrupt: impl FnOnce(PathBuf, &fs::Metadata),
) -> Result<Option<String>, String> {
    let Some((manifest, _)) = cached_index(dir)? else {
        return Ok(None);
    };
    if !manifest.is_newer(APP_VERSION)? {
        return Ok(None);
    }
    let (path, mut file) = open_package(dir, &manifest)?;
    if let Err(error) = verify_package(&mut file, &manifest, |_| Ok(())) {
        if error.corrupt {
            if let Ok(meta) = file.metadata() {
                corrupt(path, &meta);
            }
        }
        return Err(error.message);
    }
    Ok(Some(manifest.version))
}

/// 保留失败是否来自短暂共享冲突，供启动路径有限等待后重新核实。
pub(super) fn verified(dir: &Path, version: &str) -> Result<(PathBuf, File), CacheError> {
    let (manifest, _) = cached_index_typed(dir)?
        .ok_or_else(|| CacheError::permanent("没有已验证的安装包，请重新检查更新"))?;
    if manifest.version != version
        || !manifest
            .is_newer(APP_VERSION)
            .map_err(|error| CacheError::permanent(error))?
    {
        return Err(CacheError::permanent("所选更新已失效，请重新检查更新"));
    }
    let (path, mut file) = open_package(dir, &manifest)?;
    verify_package(&mut file, &manifest, |_| Ok(()))?;
    Ok((path, file))
}

fn cached_index(dir: &Path) -> Result<Option<(Manifest, Vec<u8>)>, String> {
    cached_index_typed(dir).map_err(String::from)
}

fn cached_index_typed(dir: &Path) -> Result<Option<(Manifest, Vec<u8>)>, CacheError> {
    Ok(open_cache(&dir.join(READY_INDEX))?
        .map(Manifest::read)
        .transpose()
        .map_err(|error| CacheError::permanent(error))?)
}

fn open_package(dir: &Path, manifest: &Manifest) -> Result<(PathBuf, File), CacheError> {
    let path = manifest.package(dir);
    let file = open_cache(&path)?
        .ok_or_else(|| CacheError::permanent("找不到已下载的安装包，请重新检查更新"))?;
    Ok((path, file))
}

fn verify_package(
    file: &mut File,
    manifest: &Manifest,
    report: impl FnMut(u64) -> Result<(), String>,
) -> Result<(), CacheError> {
    if file.metadata().map_err(CacheError::io)?.len() != manifest.size {
        return Err(CacheError::corrupt("缓存安装包大小与正式版清单不符"));
    }
    copy_checked(file, io::sink(), manifest, report)
}

fn copy_verified(
    source: impl Read,
    dest: impl Write,
    manifest: &Manifest,
    report: impl FnMut(u64) -> Result<(), String>,
) -> Result<(), String> {
    copy_checked(source, dest, manifest, report).map_err(String::from)
}

fn copy_checked(
    mut source: impl Read,
    mut dest: impl Write,
    manifest: &Manifest,
    mut report: impl FnMut(u64) -> Result<(), String>,
) -> Result<(), CacheError> {
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut written = 0;
    report(written)?;
    while written < manifest.size {
        let remaining = usize::try_from(manifest.size - written).unwrap_or(usize::MAX);
        let limit = remaining.min(buffer.len());
        let n = source
            .read(&mut buffer[..limit])
            .map_err(package_read_error)?;
        if n == 0 {
            return Err(CacheError::corrupt("安装包未完整下载，大小与正式版清单不符"));
        }
        dest.write_all(&buffer[..n]).map_err(cache_write_error)?;
        hash.update(&buffer[..n]);
        written += n as u64;
        report(written)?;
    }
    if source.read(&mut buffer[..1]).map_err(package_read_error)? != 0 {
        return Err(CacheError::corrupt("安装包超过正式版清单声明的大小"));
    }
    if hex::encode(hash.finalize()) != manifest.sha256 {
        return Err(CacheError::corrupt("安装包 SHA-256 与正式版清单不符"));
    }
    Ok(())
}

fn ensure_checking(dir: &Path, cancel: &AtomicBool) -> Result<(), String> {
    if [super::INSTALL_WAIT, super::NOTIFICATION_WAIT].into_iter().any(|marker| {
        fs::metadata(dir.join(marker))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age < Duration::from_mins(5))
    }) {
        return Err(super::INSTALL_YIELD.into());
    }
    ensure_running(cancel)
}

/// 总时长至少 30 分钟，并按不低于 32 KiB/s 的平均速率放宽，避免慢链路误判失败。
fn body_budget(size: u64) -> Duration {
    Duration::from_secs(size / (32 * 1024) + 60).max(Duration::from_mins(30))
}

fn ensure_running(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已停止更新检查".into());
    }
    Ok(())
}

fn package_read_error(error: impl std::fmt::Display) -> String {
    format!("读取安装包失败：{error}")
}

fn cache_write_error(error: impl std::fmt::Display) -> String {
    format!("无法保存更新缓存：{error}")
}

fn cache_open_error(error: impl std::fmt::Display) -> String {
    format!("无法安全打开更新缓存：{error}")
}

/// 打开缓存文件的失败；短暂共享冲突可在持锁的启动路径有限重试。
#[derive(Debug)]
pub(super) struct CacheError {
    pub(super) message: String,
    pub(super) transient: bool,
    corrupt: bool,
}

impl From<String> for CacheError {
    fn from(message: String) -> Self {
        Self::permanent(message)
    }
}

impl CacheError {
    fn corrupt(message: &str) -> Self {
        Self {
            corrupt: true,
            ..Self::permanent(message)
        }
    }
    fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
            corrupt: false,
        }
    }

    fn io(error: io::Error) -> Self {
        Self {
            message: cache_open_error(&error),
            transient: sharing_conflict(&error),
            corrupt: false,
        }
    }
}

impl From<CacheError> for String {
    fn from(error: CacheError) -> Self {
        error.message
    }
}

/// 其他进程扫描或收尾时的短暂共享/锁冲突，可有限等待后重试。
pub(super) fn sharing_conflict(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
        let code = error.raw_os_error();
        code == Some(ERROR_SHARING_VIOLATION.cast_signed())
            || code == Some(ERROR_LOCK_VIOLATION.cast_signed())
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

// 两个名称都是持锁的本安装缓存目录中的固定文件。
fn publish(
    temp: PathBuf,
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(stale) = open_cache(&temp)? {
        drop(stale);
        fs::remove_file(&temp).map_err(cache_write_error)?;
    }
    struct PartialFile {
        path: PathBuf,
        committed: bool,
    }
    impl Drop for PartialFile {
        fn drop(&mut self) {
            if !self.committed {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = options.open(&temp).map_err(cache_write_error)?;
    let mut partial = PartialFile {
        path: temp,
        committed: false,
    };
    {
        let mut file = file;
        write(&mut file)?;
        file.sync_all().map_err(cache_write_error)?;
    }
    fs::rename(&partial.path, path).map_err(cache_write_error)?;
    partial.committed = true;
    Ok(())
}

pub(super) fn open_cache(path: &Path) -> Result<Option<File>, CacheError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        // 直到创建安装进程返回前，禁止写入、重命名和删除。只读共享仍允许
        // CreateProcess 打开已校验映像，安装器读取自身也不会被自身启动阻止。
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    #[cfg(not(windows))]
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(CacheError::permanent("更新缓存不是普通文件")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(CacheError::io(error)),
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(CacheError::io(error)),
    };
    let metadata = file.metadata().map_err(CacheError::io)?;
    if !metadata.is_file() {
        return Err(CacheError::permanent("更新缓存不是普通文件"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(CacheError::permanent("更新缓存不能使用重解析点"));
        }
        // SAFETY: Windows 文件信息结构可安全清零。
        let mut identity: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: 文件句柄仍有效，输出缓冲区可写。
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut identity) } == 0 {
            return Err(CacheError::io(io::Error::last_os_error()));
        }
        if identity.nNumberOfLinks != 1 {
            return Err(CacheError::permanent("更新缓存不能使用硬链接"));
        }
    }
    Ok(Some(file))
}
