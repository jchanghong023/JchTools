//! 安装器已校验暂存载荷；这里只决定落点，不发布注册表或快捷方式。
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf, Prefix},
};

mod native;
#[cfg(test)]
mod tests;

const STAGE_PREFIX: &str = "JchTools-update-";
const LEGACY_PREFIX: &str = "秒启工具箱-update-";
const BACKUP_PREFIX: &str = "JchTools-deployment-";
const PENDING: &str = "unfinished";
const CLEANUP: &str = "cleanup";

const DISK_FULL: u8 = 112;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Fresh,
    Replace,
    Isolate,
}

pub(super) fn deploy(mut args: impl Iterator<Item = OsString>) -> u8 {
    let (Some(stage), Some(root), Some(active), Some(mode), Some(result), None) =
        (args.next(), args.next(), args.next(), args.next(), args.next(), args.next())
    else {
        return 0;
    };
    let mode = match mode.to_str() {
        Some("fresh") => Mode::Fresh,
        Some("replace") => Mode::Replace,
        Some("isolate") => Mode::Isolate,
        _ => return 0,
    };
    let mut locks = Vec::new();
    let (root, result) = match resolve_output(Path::new(&root), Path::new(&result), &mut locks) {
        Ok(paths) => paths,
        Err(error) => {
            tracing::warn!(path = %Path::new(&result).display(), %error, "未能核实部署结果位置");
            return 0;
        }
    };
    cleanup_committed(&root);
    match prepare(Path::new(&stage), &root, &result) {
        Ok(plan) => match plan.install(Path::new(&active), mode, &result) {
            Ok(()) => 0,
            Err(error) => {
                tracing::warn!(path = %result.display(), %error, "未能写入部署结果");
                // 读不到回报文件时仍能报告确认的临时卷空间不足；目标卷事实通过回报文件传递。
                if disk_full(&error) { DISK_FULL } else { 0 }
            }
        },
        Err(error) => {
            tracing::warn!(stage = %Path::new(&stage).display(), %error, "未能核实暂存目录");
            report(&result, b"invalid_manifest");
            0
        }
    }
}

fn cleanup_committed(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        if numbered(&entry.file_name(), BACKUP_PREFIX).is_none() {
            continue;
        }
        let path = entry.path();
        let Ok(lock) = lock_directory(&path) else { continue };
        match existing(&path.join(PENDING)) {
            Ok(None) => {}
            Ok(Some(_)) => continue,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "无法确认部署是否完成，保留备份");
                continue;
            }
        }
        let marker = path.join(CLEANUP);
        let marked = existing(&marker)
            .ok()
            .flatten()
            .is_some_and(|meta| plain(&meta) && meta.is_file());
        if !marked {
            continue;
        }
        let mut retained = false;
        let Ok(items) = fs::read_dir(&path) else { continue };
        {
            for item in items.flatten() {
                let name = item.file_name();
                if name == OsStr::new(CLEANUP) {
                    continue;
                }
                let indexed = name
                    .to_str()
                    .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()));
                let file = item.path();
                let ok = indexed
                    && existing(&file).ok().flatten().is_some_and(|meta| plain(&meta) && meta.is_file())
                    && native::remove_file(&file).is_ok();
                if !ok {
                    tracing::warn!(path = %file.display(), "未能清理已提交部署的旧文件备份");
                    retained = true;
                }
            }
        }
        if !retained && fs::remove_file(&marker).is_ok() {
            drop(lock);
            let _ = fs::remove_dir(&path);
        }
    }
}

struct Plan {
    root: PathBuf,
    stage: PathBuf,
    suffix: String,
    files: BTreeSet<PathBuf>,
    dirs: BTreeSet<PathBuf>,
    stage_directories: Vec<(PathBuf, File)>,
}

fn resolve_output(root: &Path, result: &Path, locks: &mut Vec<File>) -> io::Result<(PathBuf, PathBuf)> {
    let root = lock_absolute(root, locks)?;
    let result_parent = lock_absolute(result.parent().ok_or_else(unsafe_path)?, locks)?;
    let name = result.file_name().and_then(OsStr::to_str).ok_or_else(unsafe_path)?;
    manifest_path(name)?;
    if let Ok(relative) = result_parent.strip_prefix(&root) {
        let first = relative.iter().next().ok_or_else(unsafe_path)?;
        if [STAGE_PREFIX, LEGACY_PREFIX, BACKUP_PREFIX].iter().any(|prefix| numbered(first, prefix).is_some()) {
            return Err(unsafe_path());
        }
    }
    Ok((root, result_parent.join(name)))
}

fn prepare(stage: &Path, root: &Path, result: &Path) -> io::Result<Plan> {
    let mut locks = Vec::new();
    let stage = lock_absolute(stage, &mut locks)?;
    let suffix = stage
        .file_name()
        .and_then(|name| numbered(name, STAGE_PREFIX))
        .filter(|_| stage.parent() == Some(root))
        .ok_or_else(unsafe_path)?
        .to_owned();
    let mut stage_directories = vec![(stage.clone(), locks.pop().ok_or_else(unsafe_path)?)];
    let mut manifest = result.as_os_str().to_owned();
    manifest.push(".files");
    let mut manifest_file = OpenOptions::new()
        .read(true)
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(Path::new(&manifest))?;
    let metadata = manifest_file.metadata()?;
    if !plain(&metadata) || !metadata.is_file() {
        return Err(unsafe_path());
    }
    let mut manifest = String::new();
    manifest_file.read_to_string(&mut manifest)?;
    let mut files = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    for line in manifest.strip_prefix('\u{feff}').unwrap_or(&manifest).lines() {
        let relative = manifest_path(line)?;
        for dir in relative.ancestors().skip(1).take_while(|dir| !dir.as_os_str().is_empty()) {
            dirs.insert(dir.to_owned());
        }
        if !files.insert(relative) {
            return Err(unsafe_path());
        }
    }
    if ["JchTools.exe", "JchTools.Background.exe", "jchocr.exe"]
        .iter()
        .any(|entry| !files.contains(Path::new(entry)))
    {
        return Err(unsafe_path());
    }
    // 不把校验后混入的文件或目录带入原位目录，也不允许作为完整的换位结果。
    let mut count = 0;
    for parent in std::iter::once(Path::new("")).chain(dirs.iter().map(PathBuf::as_path)) {
        let directory = stage.join(parent);
        if !parent.as_os_str().is_empty() {
            let lock = lock_directory(&directory)?;
            stage_directories.push((directory.clone(), lock));
        }
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let relative = parent.join(entry.file_name());
            let meta = entry.metadata()?;
            if !plain(&meta) || !(meta.is_dir() && dirs.contains(&relative) || meta.is_file() && files.contains(&relative)) {
                return Err(unsafe_path());
            }
            count += usize::from(meta.is_file());
        }
    }
    if count != files.len() {
        return Err(unsafe_path());
    }
    Ok(Plan { root: root.to_owned(), stage, suffix, files, dirs, stage_directories })
}

fn manifest_path(line: &str) -> io::Result<PathBuf> {
    let mut relative = PathBuf::new();
    for name in line.split(['\\', '/']) {
        if name.is_empty()
            || name.ends_with(['.', ' '])
            || name.chars().any(|c| c.is_control() || "<>:\"|?*".contains(c))
            || relative.as_os_str().is_empty()
                && [STAGE_PREFIX, LEGACY_PREFIX, BACKUP_PREFIX]
                    .iter()
                    .any(|prefix| numbered(OsStr::new(name), prefix).is_some())
        {
            return Err(unsafe_path());
        }
        relative.push(name);
    }
    Ok(relative)
}

fn numbered<'a>(name: &'a OsStr, prefix: &str) -> Option<&'a str> {
    let name = name.to_str()?;
    let head = name.get(..prefix.len())?;
    let suffix = &name[prefix.len()..];
    (head.eq_ignore_ascii_case(prefix) && !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(suffix)
}

fn unsafe_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "路径或载荷清单未通过核实")
}

fn plain(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & 0x400 == 0 // FILE_ATTRIBUTE_REPARSE_POINT
}

fn existing(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn lock_directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(0)
        .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE：本轮目录不得被换名或删除。
        .custom_flags(0x0220_0000) // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
        .open(path)?;
    let meta = file.metadata()?;
    if plain(&meta) && meta.is_dir() {
        Ok(file)
    } else {
        Err(unsafe_path())
    }
}

fn lock_absolute(path: &Path, locks: &mut Vec<File>) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(unsafe_path());
    }
    let mut prefix = PathBuf::new();
    for element in path.components() {
        match element {
            Component::Prefix(kind) if matches!(
                kind.kind(),
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
            ) => {
                prefix.push(element.as_os_str());
                continue;
            }
            Component::RootDir | Component::Normal(_) => prefix.push(element.as_os_str()),
            _ => return Err(unsafe_path()),
        }
        locks.push(lock_directory(&prefix)?);
    }
    fs::canonicalize(path)
}

fn resolved_path(path: &Path) -> io::Result<String> {
    let path = path.to_str().ok_or_else(unsafe_path)?;
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return Ok(format!(r"\\{unc}"));
    }
    Ok(path.strip_prefix(r"\\?\").unwrap_or(path).to_owned())
}

fn disk_full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::StorageFull || matches!(error.raw_os_error(), Some(39 | 112))
}

fn isolation_result<'a>(result: io::Result<()>, stage: &'a str) -> &'a [u8] {
    match result {
        Ok(()) => {
            tracing::info!(path = %stage, "激活完整暂存目录");
            stage.as_bytes()
        }
        Err(error) => {
            tracing::warn!(path = %stage, %error, "未能记录目标卷的整套换位");
            if disk_full(&error) { b"destination_disk_full" } else { b"destination_unavailable" }
        }
    }
}

fn new_result(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).share_mode(1).create_new(true).open(path)
}

fn report(path: &Path, bytes: &[u8]) {
    if let Ok(file) = new_result(path) {
        let _ = write_result(file, path, bytes);
    }
}

fn write_result(mut file: File, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let output = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if output.is_err() {
        let _ = fs::remove_file(path);
    }
    output
}

impl Plan {
    fn install(self, active: &Path, mode: Mode, result: &Path) -> io::Result<()> {
        let stage_output = resolved_path(&self.stage)?;
        let mut result_file = new_result(result)?;
        if self.try_in_place(active, mode, &mut result_file) {
            self.clean_stage();
            return Ok(());
        }
        let contents = isolation_result(self.record_isolation(), &stage_output);
        // 原位发布结果可能只写入了一部分。
        if let Err(error) = result_file.rewind().and_then(|()| result_file.set_len(0)) {
            drop(result_file);
            let _ = fs::remove_file(result);
            return Err(error);
        }
        write_result(result_file, result, contents)
    }

    fn try_in_place(&self, active: &Path, mode: Mode, result: &mut File) -> bool {
        if mode == Mode::Isolate {
            return false;
        }
        let mut locks = Vec::new();
        let attempt = (|| {
            let active = if mode == Mode::Fresh {
                self.root.clone()
            } else {
                lock_absolute(active, &mut locks)?
            };
            if active == self.stage
                || active != self.root && !(active.parent() == Some(&self.root)
                    && active.file_name().is_some_and(|name| [STAGE_PREFIX, LEGACY_PREFIX]
                        .iter().any(|prefix| numbered(name, prefix).is_some())))
                || self.interrupted()?
            {
                return Err(unsafe_path());
            }
            if mode == Mode::Replace && self.retain_audio_runtime(&active)? {
                return Err(io::Error::other("原随包引擎仍有可复用音频，保留原目录与发布收据"));
            }
            let output = resolved_path(&active)?;
            let target = if active == self.root {
                "."
            } else {
                active.file_name().and_then(OsStr::to_str).ok_or_else(unsafe_path)?
            };
            let mut swap = Swap::begin(self.root.join(format!("{BACKUP_PREFIX}{}", self.suffix)), target)?;
            let update = swap.apply(self, &active, mode)
                .and_then(|()| result.write_all(output.as_bytes()))
                .and_then(|()| result.sync_all());
            let finish = swap.finish(update.is_ok());
            update?;
            finish?;
            Ok(active)
        })();
        match attempt {
            Ok(installed) => {
                tracing::info!(path = %installed.display(), "完成原位部署");
                true
            }
            Err(error) => {
                tracing::warn!(path = %active.display(), %error, "原位部署未完成，改用整套换位");
                false
            }
        }
    }

    fn clean_stage(self) {
        // 精确解除暂存目录中的载荷链接；不清除只读位，不递归删除未知内容。
        for relative in self.files {
            let path = self.stage.join(relative);
            let outcome = existing(&path).and_then(|meta| match meta {
                Some(meta) if plain(&meta) && meta.is_file() => native::remove_file(&path),
                _ => Ok(()),
            });
            if let Err(error) = outcome {
                tracing::warn!(path = %path.display(), %error, "未能移除暂存文件");
            }
        }
        for (path, lock) in self.stage_directories.into_iter().rev() {
            drop(lock);
            if let Err(error) = fs::remove_dir(&path) {
                tracing::warn!(path = %path.display(), %error, "保留未清理的暂存目录");
            }
        }
    }

    fn retain_audio_runtime(&self, active: &Path) -> io::Result<bool> {
        const RECEIPT: &str = "xberg/jchtools-xberg-release.json";
        if !self.files.contains(Path::new(RECEIPT)) {
            return Ok(false);
        }
        // 可选音频不在安装包清单内。切换到不同发布时不能只更新它依赖的基础引擎。
        let xberg = active.join("xberg");
        let Some(meta) = existing(&xberg)? else { return Ok(false) };
        if !meta.is_dir() || !plain(&meta) {
            return Err(unsafe_path());
        }
        let models = xberg.join("models");
        if existing(&xberg.join("ffmpeg"))?.is_none() && existing(&models.join("vad"))?.is_none() {
            let Some(meta) = existing(&models)? else { return Ok(false) };
            if !meta.is_dir() || !plain(&meta) {
                return Err(unsafe_path());
            }
            let mut has_audio = false;
            for item in fs::read_dir(models)? {
                if item?.file_name().to_str().is_some_and(|name| name.starts_with("sense_voice_")) {
                    has_audio = true;
                    break;
                }
            }
            if !has_audio {
                return Ok(false);
            }
        }
        let old = active.join(RECEIPT);
        let new = self.stage.join(RECEIPT);
        let expected = fs::metadata(&new)?.len();
        let identical = existing(&old)?.is_some_and(|meta| {
            plain(&meta) && meta.is_file() && meta.len() == expected
        }) && fs::read(old)? == fs::read(new)?;
        Ok(!identical)
    }

    fn record_isolation(&self) -> io::Result<()> {
        let mut unknown = String::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            if numbered(&name, BACKUP_PREFIX).is_none() { continue; }
            let _directory = lock_directory(&entry.path())?;
            if existing(&entry.path().join(PENDING))?.is_some_and(|meta| plain(&meta) && meta.is_file() && meta.len() == 0) {
                unknown.push_str(name.to_str().ok_or_else(unsafe_path)?);
                unknown.push('\n');
            }
        }
        if !unknown.is_empty() {
            let path = self.stage.join(".jchtools-deployment-isolated");
            write_result(new_result(&path)?, &path, unknown.as_bytes())?;
        }
        Ok(())
    }

    fn interrupted(&self) -> io::Result<bool> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if numbered(&entry.file_name(), BACKUP_PREFIX).is_some() {
                let _directory = lock_directory(&entry.path())?;
                if existing(&entry.path().join(PENDING))?.is_some() {
                    tracing::warn!(path = %entry.path().display(), "发现未完成的部署记录，保留原目录");
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

struct Swap {
    journal: PathBuf,
    journal_lock: File,
    files: Vec<Change>,
    directories: Vec<(PathBuf, File, bool)>,
}

struct Change {
    target: PathBuf,
    saved: Option<PathBuf>,
    installed: bool,
}

impl Swap {
    fn begin(journal: PathBuf, target: &str) -> io::Result<Self> {
        fs::create_dir(&journal)?;
        let journal_lock = lock_directory(&journal)?;
        let pending = journal.join(PENDING);
        write_result(new_result(&pending)?, &pending, target.as_bytes())?;
        Ok(Self { journal, journal_lock, files: Vec::new(), directories: Vec::new() })
    }

    fn apply(&mut self, plan: &Plan, active: &Path, mode: Mode) -> io::Result<()> {
        for relative in &plan.dirs {
            let target = active.join(relative);
            let created = match fs::create_dir(&target) {
                Ok(()) => true,
                Err(error) if mode == Mode::Replace && error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error),
            };
            let lock = lock_directory(&target)?;
            self.directories.push((target, lock, created));
        }
        for (index, relative) in plan.files.iter().enumerate() {
            let target = active.join(relative);
            let saved = match existing(&target)? {
                None => None,
                Some(meta) if mode == Mode::Replace && plain(&meta) && meta.is_file() => {
                    let saved = self.journal.join(index.to_string());
                    native::move_file(&target, &saved)?;
                    Some(saved)
                }
                Some(_) => return Err(unsafe_path()),
            };
            // 同卷发布同一个已核实文件，不复制数据，且始终保留完整暂存树供换位。
            // hard_link 不覆盖目标：新装途中若出现其他文件，不接管它。
            let install = fs::hard_link(plan.stage.join(relative), &target);
            self.files.push(Change { target, saved, installed: install.is_ok() });
            install?;
        }
        Ok(())
    }

    fn finish(self, commit: bool) -> io::Result<()> {
        let mut restored = true;
        let mut cleanup_pending = false;
        for change in self.files.into_iter().rev() {
            if !commit && change.installed {
                if let Err(error) = native::remove_file(&change.target) {
                    tracing::warn!(path = %change.target.display(), %error, "未能撤回新版文件");
                    restored = false;
                    continue;
                }
            }
            if let Some(saved) = change.saved {
                let outcome = if commit { native::remove_file(&saved) } else { native::move_file(&saved, &change.target) };
                if let Err(error) = outcome {
                    tracing::warn!(path = %saved.display(), %error, "未能处理原文件备份，保留备份");
                    if commit {
                        cleanup_pending = true;
                    } else {
                        restored = false;
                    }
                }
            }
        }
        for (path, lock, created) in self.directories.into_iter().rev() {
            drop(lock);
            if !commit && created {
                let _ = fs::remove_dir(path);
            }
        }
        if !restored {
            return Err(io::Error::other("部署回退未完成，保留原文件备份和记录"));
        }
        if cleanup_pending {
            // 清理记录落盘后才能解除启动保护，否则保留未完成记录并整套换位。
            let marker = self.journal.join(CLEANUP);
            new_result(&marker).and_then(|file| file.sync_all()).inspect_err(|error| {
                tracing::warn!(path = %marker.display(), %error, "未能持久化备份清理记录，保留未完成记录");
            })?;
        }
        let pending = self.journal.join(PENDING);
        fs::remove_file(&pending).inspect_err(|error| {
            tracing::warn!(path = %pending.display(), %error, "未能解除部署启动保护，保留部署记录");
        })?;
        drop(self.journal_lock);
        if !cleanup_pending {
            if let Err(error) = fs::remove_dir(&self.journal) {
                tracing::warn!(path = %self.journal.display(), %error, "未能移除已完成的部署记录目录");
            }
        }
        Ok(())
    }
}
