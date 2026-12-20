use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use super::runtime::{TEST_BUNDLED_DIR_ENV, TEST_MIGRATION_WARNING_ENV, TEST_RUNTIME_DIR_ENV};

/// 测试共享进程环境变量，组件根相关用例必须串行访问；锁实例只在本测试
/// 二进制内共享，避免各模块的覆盖变量在并行线程中相互覆盖。
pub(crate) fn env_lock() -> &'static Mutex<()> {
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    &ENV_LOCK
}

/// 把资产根、已保存运行目录、随包目录与迁移警告都重定向到隔离覆盖：
/// 资产根指向临时目录，其余覆盖默认「无目录/无警告」；Drop 恢复环境。
pub(crate) struct ComponentGuard {
    pub(crate) root: tempfile::TempDir,
    _lock: MutexGuard<'static, ()>,
    previous_env: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

const ASSET_ROOT_ENV: &str = "JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT";

pub(crate) fn redirect_component_env() -> ComponentGuard {
    let lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temporary_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
    fs::create_dir_all(&temporary_root).expect("创建仓库临时目录");
    let root = tempfile::tempdir_in(temporary_root).expect("创建资产根目录");
    let previous_env = [
        ASSET_ROOT_ENV,
        TEST_RUNTIME_DIR_ENV,
        TEST_BUNDLED_DIR_ENV,
        TEST_MIGRATION_WARNING_ENV,
    ]
    .into_iter()
    .map(|name| (name, std::env::var_os(name)))
    .collect();
    std::env::set_var(ASSET_ROOT_ENV, root.path());
    std::env::set_var(TEST_RUNTIME_DIR_ENV, "");
    std::env::set_var(TEST_BUNDLED_DIR_ENV, "");
    std::env::set_var(TEST_MIGRATION_WARNING_ENV, "");
    ComponentGuard {
        root,
        _lock: lock,
        previous_env,
    }
}

impl ComponentGuard {
    /// 把已保存运行目录覆盖指向给定（绝对）目录。
    pub(crate) fn set_runtime_dir(&self, path: &Path) {
        std::env::set_var(TEST_RUNTIME_DIR_ENV, path);
    }

    /// 把随包目录覆盖指向给定（绝对）目录。
    pub(crate) fn set_bundled_dir(&self, path: &Path) {
        std::env::set_var(TEST_BUNDLED_DIR_ENV, path);
    }

    /// 把迁移警告覆盖设置为给定文案。
    pub(crate) fn set_migration_warning(&self, warning: &str) {
        std::env::set_var(TEST_MIGRATION_WARNING_ENV, warning);
    }
}

impl Drop for ComponentGuard {
    fn drop(&mut self) {
        for (name, value) in &self.previous_env {
            if let Some(value) = value {
                std::env::set_var(name, value);
            } else {
                std::env::remove_var(name);
            }
        }
    }
}

pub(super) fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}
