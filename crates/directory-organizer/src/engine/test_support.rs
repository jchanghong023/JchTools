//! engine 测试共用夹具（仅 `#[cfg(test)]`）：隔离临时根 + 状态目录、定时写文件、计划与执行入口。
//! 数据全部落在 `tempfile` 临时目录内，不触真实环境、进程或网络。
#![allow(clippy::many_single_char_names)]

use super::{apply, prepare_at};
use jchtools_file_core::{
    config::{Config, DeleteMode},
    control::Context,
    db::Database,
    model::Summary,
    task::{Job, TaskResult},
};
use std::{
    collections::BTreeSet,
    fs::{self, FileTimes},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::TempDir;

pub(super) struct Fixture {
    pub(super) temp: TempDir,
    pub(super) root: PathBuf,
    pub(super) state: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("data");
        let state = temp.path().join("state");
        fs::create_dir(&root).unwrap();
        Self { temp, root, state }
    }

    /// 写入文件并设定修改时间（秒），父目录自动创建。
    pub(super) fn write(&self, name: &str, bytes: &[u8], time: i64) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        set_mtime(&path, unix_time(time));
        path
    }

    /// 写入文件但不设修改时间（归类形态类用例不依赖时刻）。
    pub(super) fn write_now(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    /// 建立 `.git` 目录标记 Git 项目根（`name` 为项目相对路径）。
    pub(super) fn git(&self, name: &str) -> PathBuf {
        let path = self.root.join(name).join(".git");
        fs::create_dir_all(&path).unwrap();
        path
    }

    pub(super) fn plan(&self, config: Config) -> TaskResult {
        prepare_at(&self.root, config, Context::default(), &self.state).unwrap()
    }

    pub(super) fn plan_default(&self) -> TaskResult {
        self.plan(Config::default())
    }

    pub(super) fn apply(task: &TaskResult) -> TaskResult {
        apply(&task.directory, Context::default()).unwrap()
    }

    pub(super) fn job(&self, config: Config) -> Job {
        Job {
            root: fs::canonicalize(&self.root).unwrap(),
            config,
            context: Context::default(),
            db: Database::create(&self.state).unwrap(),
            summary: Summary::default(),
        }
    }

    pub(super) fn exists(&self, name: &str) -> bool {
        self.root.join(name).is_file()
    }

    pub(super) fn subdirs(&self, dir: &str) -> BTreeSet<String> {
        fs::read_dir(self.root.join(dir))
            .unwrap()
            .map(|entry| entry.expect("读取目录项失败不能当作目录不存在"))
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }
}

/// Unix 秒转系统时刻（测试夹具设定修改时间用）。
pub(super) fn unix_time(secs: i64) -> SystemTime {
    if secs >= 0 {
        SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(secs).unwrap())
    } else {
        SystemTime::UNIX_EPOCH - Duration::from_secs(u64::try_from(secs.checked_neg().unwrap()).unwrap())
    }
}

/// 设定文件修改时间（替代已弃用的 filetime::set_file_mtime）。
pub(super) fn set_mtime(path: &Path, time: SystemTime) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::default().set_modified(time))
        .unwrap();
}

/// 多数计划类用例的基底配置：永久删除、开启不同名去重、关副本名清理。
pub(super) fn base() -> Config {
    Config {
        global_delete: DeleteMode::Permanent,
        dedup_other_names: true,
        clean_copy_name: false,
        ..Config::default()
    }
}

/// 按文件名在根下递归查找（文件归类移动后位置不确定时的存在性断言）。
pub(super) fn exists_somewhere(root: &Path, name: &str) -> bool {
    fn walk(dir: &Path, name: &str) -> bool {
        let entries = fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("无法检查夹具目录 {}：{error}", dir.display()));
        for entry in entries {
            let entry = entry.expect("无法读取夹具目录项");
            let path = entry.path();
            let file_type = entry.file_type().expect("无法检查夹具目录项类型");
            if file_type.is_dir() {
                if walk(&path, name) {
                    return true;
                }
            } else if file_type.is_file() && entry.file_name().to_string_lossy() == name {
                return true;
            }
        }
        false
    }
    walk(root, name)
}
