// 测试环境守卫：snap 侧覆盖变量进程级串行（cargo test 并行线程共享进程环境）。

use std::sync::{LazyLock, Mutex};

fn env_lock() -> &'static Mutex<()> {
    static LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
    &LOCK
}

pub(super) struct ComponentGuard {
    pub(super) root: tempfile::TempDir,
    /// 进入用例前的覆盖变量旧值：drop 时恢复而不是无条件删除——隔离根必须
    /// 在本用例结束后仍然生效（监督线程常驻，任意时刻可能读资产根）。
    previous: Option<std::ffi::OsString>,
    /// bundled worker 覆盖旧值（S7-02 用例设置）：drop 时同样恢复，避免
    /// 泄漏到同进程其他用例的 bundled_worker() 读取。
    previous_worker: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

pub(super) fn redirect_component_env() -> ComponentGuard {
    let lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = std::env::var_os("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT");
    let previous_worker = std::env::var_os("JCHTOOLS_TEST_BUNDLED_WORKER");
    let root = tempfile::tempdir().expect("创建资产根目录");
    std::env::set_var("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT", root.path());
    ComponentGuard {
        root,
        previous,
        previous_worker,
        _lock: lock,
    }
}

impl Drop for ComponentGuard {
    fn drop(&mut self) {
        match self.previous.clone() {
            Some(value) => {
                std::env::set_var("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT", value);
            }
            None => std::env::remove_var("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT"),
        }
        match self.previous_worker.clone() {
            Some(value) => {
                std::env::set_var("JCHTOOLS_TEST_BUNDLED_WORKER", value);
            }
            None => std::env::remove_var("JCHTOOLS_TEST_BUNDLED_WORKER"),
        }
    }
}

pub(super) fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 预置共享 Xberg 组件目录的 snapshot 成员（存在性口径，桩字节），
/// 与 validate_assets 的完整成员集合一致。
pub(super) fn write_snapshot_component(component: &std::path::Path) {
    let shared: serde_json::Value =
        serde_json::from_str(include_str!("../../../../resources/markdown-assets.json"))
            .expect("共享清单必须可解析");
    for member in shared["xberg"]["members"].as_array().expect("共享成员清单") {
        let relative = member["path"].as_str().expect("成员相对路径");
        if jchtools_xberg::xberg_runtime::asset_for_scenario(relative, "snapshot") {
            let target = component.join(relative);
            std::fs::create_dir_all(target.parent().expect("组件成员有父目录"))
                .expect("创建组件目录");
            std::fs::write(target, b"local-component").expect("预置本地组件成员");
        }
    }
}
