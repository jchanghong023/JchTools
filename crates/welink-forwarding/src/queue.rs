//! 单写者待发状态：先记录采集，再确认上传；失败不改变游标或在途批次身份。

use crate::{Cause, Failure};
use chrono::Local;
use jchtools_foundation::logging;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const QUIET: Duration = Duration::from_secs(5);

#[derive(Deserialize, Serialize)]
struct Pending {
    account: PathBuf,
    group: String,
    current: Option<Batch>,
    next: Vec<u64>,
}

#[derive(Deserialize, Serialize)]
struct Batch {
    ids: Vec<u64>,
    file: String,
    ready: bool,
}

pub(super) struct Queue {
    state: PathBuf,
    pending: Pending,
    recovered: usize,
    quiet_until: Duration,
}

fn storage<T>(path: &Path, verb: &str, action: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let request_id = logging::new_operation_id();
    let start = Instant::now();
    tracing::debug!(event = "welink_queue_io_start", path = %path.display(), %request_id, attempt = 1, verb, "操作 WeLink 待发状态");
    let result = action();
    match &result {
        Ok(_) => {
            tracing::debug!(event = "welink_queue_io_end", path = %path.display(), %request_id, attempt = 1, verb, result = "ok", elapsed_ms = logging::elapsed_ms(start), "WeLink 待发状态操作完成");
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::debug!(event = "welink_queue_io_end", path = %path.display(), %request_id, attempt = 1, verb, result = "missing", error_code = error.raw_os_error(), elapsed_ms = logging::elapsed_ms(start), "WeLink 待发文件不存在");
        }
        Err(error) => {
            tracing::warn!(event = "welink_queue_io_end", path = %path.display(), %request_id, attempt = 1, verb, error_type = ?error.kind(), error_code = error.raw_os_error(), elapsed_ms = logging::elapsed_ms(start), "WeLink 待发状态操作失败");
        }
    }
    result
}

fn load(path: &Path) -> Result<Option<Pending>, Failure> {
    match storage(path, "read", || fs::read(path)) {
        Ok(bytes) => {
            let value: Pending = serde_json::from_slice(&bytes).map_err(|error| {
                tracing::warn!(event = "welink_queue_invalid", path = %path.display(), kind = ?error.classify(), line = error.line(), "无法解析 WeLink 待发状态");
                Cause::Incomplete.failure("待发状态无效，未修改原文件")
            })?;
            if !ordered(&value.next)
                || value.current.as_ref().is_some_and(|batch| !batch.valid())
                || value
                    .current
                    .as_ref()
                    .and_then(|batch| batch.ids.last())
                    .zip(value.next.first())
                    .is_some_and(|(last, first)| last >= first)
            {
                return Err(Cause::Incomplete.failure("待发记录顺序或文件名无效，未修改原文件"));
            }
            Ok(Some(value))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Failure::storage("无法读取 WeLink 待发状态，请检查状态目录权限")),
    }
}

fn ordered(ids: &[u64]) -> bool {
    ids.first() != Some(&0) && ids.windows(2).all(|pair| pair[0] < pair[1])
}

fn file_name(timestamp: i64, ids: &[u64]) -> String {
    format!(
        "omp_welink_{timestamp}_{}_{}.zip",
        ids[0],
        ids[ids.len() - 1]
    )
}

impl Batch {
    fn valid(&self) -> bool {
        !self.ids.is_empty()
            && ordered(&self.ids)
            && self
                .file
                .strip_prefix("omp_welink_")
                .and_then(|name| name.split_once('_'))
                .and_then(|(timestamp, _)| timestamp.parse::<i64>().ok())
                .is_some_and(|timestamp| {
                    (1_000_000_000_000..=9_999_999_999_999).contains(&timestamp)
                        && file_name(timestamp, &self.ids) == self.file
                })
    }
}

/// 只拥有当前批次的 ZIP 路径，不持有或修改待发队列。
pub(super) struct Archive(PathBuf);

impl Archive {
    pub(super) fn publish(self, make_zip: impl FnOnce(&Path) -> Result<(), Failure>) -> Result<PathBuf, Failure> {
        let zip = self.0;
        let root = zip.parent().ok_or_else(|| Failure::storage("WeLink 待发目录不存在"))?;
        let tmp = storage(root, "create_zip_temp", || tempfile::NamedTempFile::new_in(root))
            .map_err(|_| Failure::storage("无法创建 WeLink 临时包"))?
            .into_temp_path();
        make_zip(tmp.as_ref())?;
        storage(&zip, "publish_zip", || {
            fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
            tmp.persist_noclobber(&zip).map_err(|error| error.error)
        })
        .map_err(|_| Failure::storage("无法保存 WeLink 待发 ZIP"))?;
        Ok(zip)
    }
}

impl Queue {
    pub(super) fn open(root: &Path, account: &Path, group: &str) -> Result<Self, Failure> {
        let state = root.join("pending.json");
        let pending = load(&state)?.unwrap_or_else(|| Pending {
            account: account.to_owned(),
            group: group.to_owned(),
            current: None,
            next: Vec::new(),
        });
        if !pending
            .account
            .as_os_str()
            .eq_ignore_ascii_case(account.as_os_str())
            || pending.group != group
        {
            return Err(Cause::AccountChanged.failure("待发消息属于其他账号或群，请恢复原账号和群"));
        }
        Ok(Self {
            state,
            recovered: pending.next.len(),
            pending,
            quiet_until: Duration::ZERO,
        })
    }

    pub(super) fn stored_count(root: &Path) -> Result<usize, String> {
        Ok(load(&root.join("pending.json")).map_err(|error| error.reason)?
            .as_ref()
            .map_or(0, Pending::count))
    }

    pub(super) fn count(&self) -> usize {
        self.pending.count()
    }

    pub(super) fn append(
        &mut self,
        ids: &[u64],
        now: impl FnOnce() -> Duration,
    ) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let last = self.pending.next.last().or_else(|| {
            self.pending
                .current
                .as_ref()
                .and_then(|batch| batch.ids.last())
        });
        if !ordered(ids) || last.is_some_and(|last| *last >= ids[0]) {
            return Err("发现重复或乱序的 WeLink 记录，已保留待发消息".into());
        }
        let len = self.pending.next.len();
        self.pending.next.extend_from_slice(ids);
        if let Err(error) = self.save() {
            self.pending.next.truncate(len);
            return Err(error);
        }
        self.quiet_until = now() + QUIET;
        tracing::debug!(
            event = "welink_messages_queued",
            first_item = ids[0],
            last_item = ids[ids.len() - 1],
            count = ids.len(),
            pending = self.count(),
            "采集项已写入待发队列"
        );
        Ok(())
    }

    pub(super) fn ready(&self) -> bool {
        self.pending.current.as_ref().is_some_and(|batch| batch.ready)
    }

    pub(super) fn prepare(
        &mut self,
        now: Duration,
        launch: impl FnOnce(&[u64], Archive) -> Result<(), Failure>,
    ) -> Result<Option<PathBuf>, Failure> {
        self.prepare_at(now, Local::now().timestamp_millis(), |ids, archive| {
            launch(ids, archive)?;
            Ok(None)
        })
    }

    #[cfg(test)]
    pub(super) fn pack(
        &mut self,
        now: Duration,
        make_zip: impl FnOnce(&[u64], &Path) -> Result<(), Failure>,
    ) -> Result<Option<PathBuf>, Failure> {
        self.pack_at(now, Local::now().timestamp_millis(), make_zip)
    }

    #[cfg(test)]
    fn pack_at(
        &mut self,
        now: Duration,
        timestamp: i64,
        make_zip: impl FnOnce(&[u64], &Path) -> Result<(), Failure>,
    ) -> Result<Option<PathBuf>, Failure> {
        self.prepare_at(now, timestamp, |ids, archive| {
            archive.publish(|path| make_zip(ids, path)).map(Some)
        })
    }

    fn prepare_at(
        &mut self,
        now: Duration,
        timestamp: i64,
        build: impl FnOnce(&[u64], Archive) -> Result<Option<PathBuf>, Failure>,
    ) -> Result<Option<PathBuf>, Failure> {
        if self.pending.current.is_none()
            && !self.pending.next.is_empty()
            && (self.recovered != 0 || now >= self.quiet_until)
        {
            if !(1_000_000_000_000..=9_999_999_999_999).contains(&timestamp) {
                return Err(Cause::Other.failure("系统时间无法生成有效的 WeLink 批次名"));
            }
            let mut ids = std::mem::take(&mut self.pending.next);
            if self.recovered != 0 && self.recovered < ids.len() {
                self.pending.next = ids.split_off(self.recovered);
            }
            self.pending.current = Some(Batch {
                file: file_name(timestamp, &ids),
                ids,
                ready: false,
            });
            if let Err(error) = self.save() {
                if let Some(mut batch) = self.pending.current.take() {
                    batch.ids.append(&mut self.pending.next);
                    self.pending.next = batch.ids;
                }
                return Err(Failure::storage(error));
            }
            self.recovered = 0;
        }
        let Some(batch) = self.pending.current.as_ref() else {
            return Ok(None);
        };
        let root = self.state.parent().ok_or_else(|| Failure::storage("WeLink 待发目录不存在"))?;
        let zip = root.join(&batch.file);
        let exists =
            storage(&zip, "stat", || zip.try_exists()).map_err(|_| Failure::storage("无法检查 WeLink 待发 ZIP"))?;
        if batch.ready && !exists {
            tracing::error!(event = "welink_batch_unavailable", batch = %batch.file, stage = "locate_zip", decision = "preserve_queue", upload_started = false, "已备妥的待发包丢失，不能安全重试");
            return Err(Cause::Incomplete.failure("待发 ZIP 已丢失，无法安全重试；已保留待发状态"));
        }
        let zip = if exists {
            zip
        } else if let Some(published) = build(&batch.ids, Archive(zip))? {
            published
        } else {
            // 异步封包尚未完成，下一轮收回任务后再核实原包并持久化 ready。
            return Ok(None);
        };
        self.mark_ready(&zip)?;
        Ok(Some(zip))
    }

    pub(super) fn mark_ready(&mut self, zip: &Path) -> Result<(), Failure> {
        let batch = self.pending.current.as_ref()
            .filter(|batch| zip.file_name() == Some(std::ffi::OsStr::new(&batch.file)))
            .ok_or_else(|| Failure::storage("封包结果与 WeLink 待发批次不匹配"))?;
        if !batch.ready {
            tracing::info!(
                event = "welink_batch_prepared",
                batch = %batch.file,
                first_item = batch.ids[0],
                last_item = batch.ids[batch.ids.len() - 1],
                count = batch.ids.len(),
                "待发包已备妥，准备持久保存批次状态"
            );
            if let Some(batch) = self.pending.current.as_mut() {
                batch.ready = true;
            }
            if let Err(error) = self.save() {
                if let Some(batch) = self.pending.current.as_mut() {
                    batch.ready = false;
                }
                return Err(Failure::storage(error));
            }
        }
        Ok(())
    }

    /// 先持久确认，再清包；清理失败不重新发送。
    pub(super) fn confirm(&mut self, zip: &Path) -> Result<(), String> {
        let batch = self.pending.current.take().ok_or("没有可确认的在途批次")?;
        if zip.file_name() != Some(std::ffi::OsStr::new(&batch.file)) {
            self.pending.current = Some(batch);
            return Err("上传回执与在途批次不匹配".into());
        }
        if let Err(error) = self.save() {
            self.pending.current = Some(batch);
            return Err(error);
        }
        tracing::info!(event = "welink_batch_confirmed", batch = %batch.file, pending = self.count(), "本批上传确认已持久保存，不再重发");
        if let Err(error) = storage(zip, "delete_confirmed_zip", || fs::remove_file(zip)) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(event = "welink_zip_cleanup_failed", path = %zip.display(), error_type = ?error.kind(), error_code = error.raw_os_error(), "上传已确认，不重发；原包未能清理");
            }
        }
        Ok(())
    }

    fn save(&self) -> Result<(), String> {
        if self.count() == 0 {
            return match storage(&self.state, "delete_empty_state", || {
                fs::remove_file(&self.state)
            }) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err("无法确认 WeLink 待发状态".into()),
            };
        }
        storage(&self.state, "persist_state", || {
            replace_json(&self.state, &self.pending)
        })
        .map_err(|_| "无法持久保存 WeLink 待发状态，请检查磁盘空间和权限".into())
    }
}

pub(super) fn replace_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let root = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    {
        let mut writer = BufWriter::new(&mut tmp);
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

impl Pending {
    fn count(&self) -> usize {
        self.current.as_ref().map_or(0, |batch| batch.ids.len()) + self.next.len()
    }
}

#[cfg(test)]
mod tests;
