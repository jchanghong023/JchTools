use super::*;
use std::borrow::Cow;
use std::collections::BinaryHeap;
use std::fmt::Write as _;
use std::fs::{File, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

// 队列排空时 flush。争锁时各级别最多暂存两批，供下一次刷盘重试。
pub(super) struct ObservedWriter {
    appender: BoundedAppender,
    pending: [Vec<u8>; 4],
    contended: bool,
    failure_reported: AtomicBool,
}

impl io::Write for ObservedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut accepted = 0;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            let index = usize::from(line[0].wrapping_sub(b'0'));
            let record = &line[1..];
            if index >= LOG_FILES.len() || record.len() > RECORD_LIMIT || !record.ends_with(b"\n") {
                return if accepted == 0 {
                    Err(io::Error::other("无效的诊断日志记录"))
                } else {
                    Ok(accepted)
                };
            }
            let size = self.pending[index].len() + record.len();
            if size > RECORD_LIMIT {
                // 争锁后不让排队的每一条记录再等 40 ms；只在刷盘时继续有界等待。
                if let Err(error) = self.drain(index, self.contended) {
                    if !self.contended || size > 2 * RECORD_LIMIT {
                        if accepted != 0 {
                            return Ok(accepted);
                        }
                        self.report(&error, "write");
                        return Err(error);
                    }
                }
            }
            self.pending[index].extend_from_slice(record);
            accepted += line.len();
        }
        Ok(accepted)
    }
    fn flush(&mut self) -> io::Result<()> {
        let mut result = Ok(());
        for index in 0..LOG_FILES.len() {
            if self.pending[index].is_empty() {
                continue;
            }
            let retry = !self.contended;
            let mut attempt = self.drain(index, false);
            if retry && self.contended {
                // 队列排空后可能长时间没有下一条消息，本轮再等一次。
                attempt = self.drain(index, false);
            }
            result = result.and(attempt);
            if self.contended {
                // 所有级别共用一把锁，不为每个级别重复等待。
                break;
            }
        }
        result
    }
}

impl ObservedWriter {
    pub(super) fn new(appender: BoundedAppender) -> Self {
        Self {
            appender,
            pending: Default::default(),
            contended: false,
            failure_reported: AtomicBool::new(false),
        }
    }

    fn drain(&mut self, index: usize, immediate: bool) -> io::Result<()> {
        let batch = &mut self.pending[index];
        let result = if immediate {
            self.appender
                .append_with_wait(index, batch, RetentionWait::Immediate)
        } else {
            self.appender.append(index, batch)
        };
        self.contended = matches!(result, Err(AppendError::Busy(_)));
        if !self.contended {
            // 追加或解锁失败时不能重放可能已落盘的字节。
            batch.clear();
        }
        match result {
            Ok(()) => Ok(()),
            Err(AppendError::Busy(error)) => Err(error),
            Err(AppendError::Failed(error)) => {
                self.report(&error, "append");
                Err(error)
            }
        }
    }

    fn report(&self, error: &io::Error, stage: &str) {
        if !self.failure_reported.swap(true, Ordering::Relaxed) {
            report_stderr(format_args!(
                "event=diagnostic_write_failed stage={stage} error_type={:?} error_code={:?}",
                error.kind(),
                error.raw_os_error()
            ));
        }
    }
}

impl Drop for ObservedWriter {
    fn drop(&mut self) {
        if matches!(self.appender.wait, RetentionWait::Bounded) {
            if let Err(error) = io::Write::flush(self) {
                self.report(&error, "final_flush");
            }
        }
    }
}

/// 持有原有非阻塞 worker；Drop 先写退出终态，再由 WorkerGuard 刷盘。
pub struct Guard {
    pub(super) workers: Vec<tracing_appender::non_blocking::WorkerGuard>,
    pub(super) dropped: tracing_appender::non_blocking::ErrorCounter,
    pub(super) started: Instant,
}

impl Drop for Guard {
    fn drop(&mut self) {
        tracing::info!(
            component = "logging",
            event = "application_stopping",
            "应用正在停止"
        );
        let dropped = self.dropped.dropped_lines();
        if dropped > 0 {
            report_stderr(format_args!(
                "event=diagnostic_queue_dropped error_type=QueueFull dropped_lines={dropped}"
            ));
        }
        tracing::info!(
            component = "logging",
            event = "application_stopped",
            elapsed_ms = elapsed_ms(self.started),
            dropped_lines = dropped,
            "应用已停止"
        );
        // Explicitly drop now rather than relying on field drop order.
        self.workers.clear();
    }
}

#[cfg(test)]
pub(super) fn fallback_directory(state_dir: Option<&Path>) -> Option<PathBuf> {
    state_dir.map(|path| path.join("logs-fallback"))
}

#[cfg(not(test))]
pub(super) fn fallback_directory(_state_dir: Option<&Path>) -> Option<PathBuf> {
    directories_next::BaseDirs::new()
        .map(|directories| directories.data_local_dir().join("JchTools").join("Logs"))
}

#[derive(Clone, Copy)]
pub(super) enum RetentionWait {
    Blocking,
    Bounded,
    Immediate,
}

impl RetentionWait {
    fn lock(self, file: &File) -> io::Result<()> {
        if matches!(self, Self::Blocking) {
            return file.lock();
        }
        // 主、备用目录各自只短暂等待，给 WorkerGuard 留出时间排空启动队列。
        const LIMIT: Duration = Duration::from_millis(40);
        const POLL: Duration = Duration::from_millis(5);
        let mut deadline = None;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(()),
                Err(TryLockError::Error(error)) => return Err(error),
                Err(TryLockError::WouldBlock) => {
                    if matches!(self, Self::Immediate) {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    let now = Instant::now();
                    let remaining = deadline
                        .get_or_insert(now + LIMIT)
                        .saturating_duration_since(now);
                    if remaining.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    std::thread::sleep(remaining.min(POLL));
                }
            }
        }
    }
}

pub(super) fn open_diagnostics(
    state_dir: Option<&Path>,
    wait: RetentionWait,
    fallback: impl FnOnce(Option<&Path>) -> Option<PathBuf>,
) -> Option<(BoundedAppender, u64, Option<io::Error>)> {
    let primary = state_dir
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        .and_then(|state| open_appender(&state.join(LOG_DIR), wait));
    match primary {
        Ok((writer, removed)) => Some((writer, removed, None)),
        Err(primary_error) => {
            let Some(fallback) = fallback(state_dir) else {
                report_stderr(format_args!(
                    "event=diagnostic_init_failed stage=primary error_type={:?} error_code={:?}",
                    primary_error.kind(),
                    primary_error.raw_os_error()
                ));
                report_stderr(format_args!(
                    "event=diagnostic_init_failed stage=fallback_directory error_type=Unavailable"
                ));
                return None;
            };
            match open_appender(&fallback, wait) {
                Ok((writer, removed)) => Some((writer, removed, Some(primary_error))),
                Err(error) => {
                    report_stderr(format_args!("event=diagnostic_init_failed stage=primary error_type={:?} error_code={:?}", primary_error.kind(), primary_error.raw_os_error()));
                    report_stderr(format_args!("event=diagnostic_init_failed stage=fallback error_type={:?} error_code={:?}", error.kind(), error.raw_os_error()));
                    None
                }
            }
        }
    }
}

pub(super) fn open_appender(
    directory: &Path,
    wait: RetentionWait,
) -> io::Result<(BoundedAppender, u64)> {
    std::fs::create_dir_all(directory)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.with_extension("retention.lock"))?;
    let mut appender = BoundedAppender {
        directory: directory.to_owned(),
        lock,
        wait,
        last_cleanup: Instant::now(),
    };
    wait.lock(&appender.lock)?;
    let result = appender.maintain();
    let unlock = appender.lock.unlock();
    let removed = result?;
    unlock?;
    Ok((appender, removed))
}

/// 只在后台 writer 首次接收数据时等待交接，不阻塞产生事件的线程。
pub(super) struct DeferredWriter<W, F> {
    ready: Arc<OnceLock<()>>,
    open: Option<F>,
    writer: Option<W>,
}

impl<W, F> DeferredWriter<W, F> {
    pub(super) fn new(ready: &Arc<OnceLock<()>>, open: F) -> Self {
        Self {
            ready: ready.clone(),
            open: Some(open),
            writer: None,
        }
    }
}

impl<W, F: FnOnce() -> Option<W>> DeferredWriter<W, F> {
    fn writer(&mut self) -> Option<&mut W> {
        if let Some(open) = self.open.take() {
            self.ready.wait();
            self.writer = open();
        }
        self.writer.as_mut()
    }
}

impl<W: io::Write, F: FnOnce() -> Option<W>> io::Write for DeferredWriter<W, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer()
            .map_or(Ok(bytes.len()), |writer| writer.write(bytes))
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer()
            .map_or(Ok(()), |writer| writer.write_all(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.as_mut().map_or(Ok(()), io::Write::flush)
    }
}

pub(super) struct BoundedAppender {
    pub(super) directory: PathBuf,
    lock: File,
    wait: RetentionWait,
    last_cleanup: Instant,
}

#[derive(Debug)]
pub(super) enum AppendError {
    Busy(io::Error),
    Failed(io::Error),
}

impl BoundedAppender {
    // 锁覆盖重新打开、容量检查、替换和追加；跨批次不持有可能失效的文件句柄。
    pub(super) fn append(&mut self, index: usize, bytes: &[u8]) -> Result<(), AppendError> {
        self.append_with_wait(index, bytes, self.wait)
    }

    fn append_with_wait(
        &mut self,
        index: usize,
        bytes: &[u8],
        wait: RetentionWait,
    ) -> Result<(), AppendError> {
        if let Err(error) = wait.lock(&self.lock) {
            return Err(if !matches!(wait, RetentionWait::Blocking)
                && error.kind() == io::ErrorKind::TimedOut
            {
                AppendError::Busy(error)
            } else {
                AppendError::Failed(error)
            });
        }
        let result = (|| {
            if self.last_cleanup.elapsed() >= Duration::from_secs(3600) {
                self.maintain()?;
            }
            let cutoff = cutoff()?;
            // 队列可能跨过保留期限；普通批次直接借用，不扫描已有文件。
            let bytes = retained_batch(bytes, &cutoff);
            if bytes.is_empty() {
                return Ok(());
            }
            let path = self.directory.join(LOG_FILES[index]);
            let (mut file, size) = open_level(&path, index)?;
            if size + bytes.len() as u64 > FILE_LIMIT {
                compact(&path, file, size - FILE_LIMIT * 3 / 4, &cutoff, &bytes)
            } else {
                file.write_all(&bytes)
            }
        })();
        let unlock = self.lock.unlock();
        result.and(unlock).map_err(AppendError::Failed)
    }

    fn maintain(&mut self) -> io::Result<u64> {
        let removed = retain_owned(&self.directory)?;
        let cutoff = cutoff()?;
        for (index, name) in LOG_FILES.iter().enumerate() {
            let path = self.directory.join(name);
            let (file, size) = open_level(&path, index)?;
            if size > 0 {
                compact(&path, file, 0, &cutoff, &[])?;
            }
        }
        self.last_cleanup = Instant::now();
        Ok(removed)
    }
}

// 与事件头相同的固定宽度 UTC 微秒时间，字节序即时间序。
type Stamp = [u8; 27];

fn cutoff() -> io::Result<Stamp> {
    let utc = time::OffsetDateTime::now_utc() - Duration::from_secs(RETENTION_DAYS * 86400);
    let mut stamp = [0; 27];
    write!(
        &mut stamp[..],
        "{}T{:02}:{:02}:{:02}.{:06}Z",
        utc.date(),
        utc.hour(),
        utc.minute(),
        utc.second(),
        utc.microsecond()
    )?;
    Ok(stamp)
}

fn retained_batch<'a>(bytes: &'a [u8], cutoff: &Stamp) -> Cow<'a, [u8]> {
    let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
    let mut offset = 0;
    while let Some(line) = lines.next() {
        if line < cutoff.as_slice() {
            let mut kept = bytes[..offset].to_vec();
            for rest in lines {
                if rest >= cutoff.as_slice() {
                    kept.extend_from_slice(rest);
                }
            }
            return Cow::Owned(kept);
        }
        offset += line.len();
    }
    Cow::Borrowed(bytes)
}

fn open_level(path: &Path, index: usize) -> io::Result<(File, u64)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(io::Error::other("日志路径不是普通文件"));
    }
    let mut file = options.open(path)?;
    let meta = file.metadata()?;
    let size = meta.len();
    if !meta.is_file() || size > FILE_LIMIT || has_other_links(&file)? {
        return Err(io::Error::other("已有日志类型或容量异常"));
    }
    if size > 0 {
        // 同名文件未必属于程序。只接受带诊断前缀和实例标识的完整记录。
        let mut prefix = [0; 1024];
        let n = prefix
            .len()
            .min(usize::try_from(size).map_err(io::Error::other)?);
        file.read_exact(&mut prefix[..n])?;
        let head = &prefix[..n];
        let marker = [
            " [DEBUG] thread_id=",
            " [INFO] thread_id=",
            " [WARN] thread_id=",
            " [ERROR] thread_id=",
        ][index];
        if head.get(26..29) != Some(b"Z [")
            || !head.windows(marker.len()).any(|s| s == marker.as_bytes())
        {
            return Err(io::Error::other("同名文件不是本程序的分级日志"));
        }
        let mut tail = [0; 25];
        file.seek(SeekFrom::End(-25))?;
        file.read_exact(&mut tail)?;
        if !tail.starts_with(b" run_id=")
            || !tail[8..24].iter().all(u8::is_ascii_hexdigit)
            || tail[24] != b'\n'
        {
            return Err(io::Error::other("日志缺少完整实例标识"));
        }
        file.rewind()?;
    }
    Ok((file, size))
}

#[cfg(windows)]
fn has_other_links(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file 在调用期间持有有效句柄，info 为独占可写结构。
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks > 1)
}

#[cfg(unix)]
fn has_other_links(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink() > 1)
}

// 只在启动、定期维护和容量溢出时扫描。容量淘汰用最大堆保留够腾出空间的
// 最旧一批行的索引，不缓存正文；时间相同时先淘汰先落盘的行。
fn compact(
    path: &Path,
    file: File,
    reclaim: u64,
    cutoff: &Stamp,
    incoming: &[u8],
) -> io::Result<()> {
    let mut input = BufReader::with_capacity(RECORD_LIMIT, file);
    let mut line = Vec::new();
    let mut oldest = BinaryHeap::new();
    let mut selected = 0;
    let mut offset = 0;
    loop {
        line.clear();
        let len = input.read_until(b'\n', &mut line)? as u64;
        if len == 0 {
            if reclaim == 0 {
                return Ok(());
            }
            break;
        }
        if reclaim == 0 {
            if line.as_slice() < cutoff.as_slice() {
                break;
            }
            continue;
        }
        let stamp = *line
            .first_chunk::<27>()
            .ok_or_else(|| io::Error::other("日志缺少完整时间戳"))?;
        let entry = (stamp, offset, len);
        offset += len;
        if selected >= reclaim && oldest.peek().is_some_and(|newest| entry > *newest) {
            continue;
        }
        oldest.push(entry);
        selected += len;
        while let Some(&(_, _, newest_len)) = oldest.peek() {
            if selected - newest_len < reclaim {
                break;
            }
            oldest.pop();
            selected -= newest_len;
        }
    }
    let boundary = oldest.peek().copied();
    drop(oldest);
    input.rewind()?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    let mut output = io::BufWriter::with_capacity(RECORD_LIMIT, temp.as_file_mut());
    offset = 0;
    loop {
        line.clear();
        let len = input.read_until(b'\n', &mut line)? as u64;
        if len == 0 {
            break;
        }
        let stamp = line
            .first_chunk::<27>()
            .ok_or_else(|| io::Error::other("日志缺少完整时间戳"))?;
        let evicted = boundary.is_some_and(|(time, pos, _)| (stamp, offset) <= (&time, pos));
        if stamp >= cutoff && !evicted {
            output.write_all(&line)?;
        }
        offset += len;
    }
    output.write_all(incoming)?;
    output.flush()?;
    drop(output);
    drop(input);
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

// 只在整条记录超限时分配摘要；不截断 UTF-8 或带引号的字段。
// 保留事件身份、错误元数据及首个可用关联 ID，不复制 span/正文大块内容。
pub(super) fn summarize_record(bytes: &[u8]) -> io::Result<String> {
    const KEYS: [&str; 9] = [
        "thread_id",
        "component",
        "event",
        "stage",
        "error_type",
        "error_code",
        "elapsed_ms",
        "operation_id",
        "request_id",
    ];
    let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    let offset = text
        .find(" thread_id=")
        .ok_or_else(|| io::Error::other("日志缺少线程标识"))?;
    let (prefix, text) = text.split_at(offset + 1);
    let mut fields = [None; KEYS.len()];
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
    {
        if escaped {
            escaped = false;
        } else if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if !quoted && character.is_whitespace() {
            let field = &text[start..index];
            let key = field.split_once('=').map_or("", |(key, _)| key);
            if let Some(slot) = KEYS.iter().position(|candidate| *candidate == key) {
                // 头部身份和首个关联 ID 保持；事件字段位于 span 链之后，
                // 因而阶段/错误/耗时必须取最后一个，不能被外层 span 同名字段遮蔽。
                if fields[slot].is_none() || (3..7).contains(&slot) {
                    fields[slot] = Some(field);
                }
            }
            start = index + character.len_utf8();
        }
    }
    let capacity = fields
        .iter()
        .flatten()
        .map(|field| field.len() + 1)
        .sum::<usize>()
        + 80;
    let mut summary = String::with_capacity((capacity + prefix.len()).min(RECORD_LIMIT));
    summary.push_str(prefix);
    for field in fields.into_iter().flatten() {
        if summary.len() + field.len() + 80 < RECORD_LIMIT {
            summary.push_str(field);
            summary.push(' ');
        }
    }
    let _ = writeln!(
        summary,
        "truncated=true original_bytes={} run_id={:016x}",
        bytes.len() - 1,
        diagnostic_run_id()
    );
    Ok(summary)
}

fn log_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
        && value[5..7]
            .parse::<u8>()
            .is_ok_and(|month| (1..=12).contains(&month))
        && value[8..10]
            .parse::<u8>()
            .is_ok_and(|day| (1..=31).contains(&day))
}

pub(super) fn product_log_name(name: &str) -> bool {
    if let Some(date) = name.strip_prefix("jchtools.log.") {
        return log_date(date);
    }
    let Some(rest) = name
        .strip_prefix("jchtools.")
        .and_then(|rest| rest.strip_suffix(".log"))
    else {
        return false;
    };
    let mut parts = rest.split('.');
    let Some(date) = parts.next() else {
        return false;
    };
    let Some(identity) = parts.next() else {
        return false;
    };
    let numeric =
        |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    let mut run = identity.split('-');
    let owned_identity = numeric(identity)
        || (run.next().is_some_and(numeric)
            && run.next().is_some_and(numeric)
            && run.next().is_some_and(numeric)
            && run.next().is_none());
    log_date(date) && owned_identity && parts.next().is_none_or(numeric) && parts.next().is_none()
}

/// 旧版分段按原保留期自然淘汰，不占用新文件配额。
fn retain_owned(directory: &Path) -> io::Result<u64> {
    let mut owned = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !product_log_name(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if !metadata.is_file() {
            continue;
        }
        if metadata.len() > 1024 * 1024 {
            return Err(io::Error::other("已有诊断日志超出容量，需要另行批准迁移"));
        }
        owned.push((metadata.modified()?, entry.path()));
    }
    let cutoff = SystemTime::now() - Duration::from_secs(RETENTION_DAYS * 24 * 3600);
    let mut removed = 0;
    for (modified, path) in owned {
        if modified < cutoff {
            std::fs::remove_file(path)?;
            removed += 1;
        }
    }
    Ok(removed)
}
