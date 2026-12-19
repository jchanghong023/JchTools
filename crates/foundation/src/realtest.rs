//! P-19：仅供真实依赖单元测试使用。授权与测试过滤器须同时指向同一项。

#[cfg(feature = "download-http")]
pub mod network;

use std::path::Path;
use std::time::Instant;

pub fn log(stage: &'static str) {
    println!("[阶段] {stage}");
}

pub(super) fn permission(
    action: &str,
    grant: Option<&str>,
    model_grant: Option<&str>,
    filters: impl Iterator<Item = impl AsRef<std::ffi::OsStr>>,
) -> Result<(), &'static str> {
    if grant != Some(action) {
        return Err("未验证：本次未单独授权该项");
    }
    if matches!(action, "model" | "sharing") && model_grant != Some(action) {
        return Err("未验证：真实模型需单独授权");
    }
    let mut args = filters;
    let name = args.next().ok_or("未验证：缺少真实用例名称")?;
    let mut parts = name.as_ref().to_str().unwrap_or_default().rsplit("::");
    if parts.next() != Some(action)
        || parts.next() != Some("realtest")
        || !["--exact", "--nocapture", "--test-threads=1"]
            .into_iter()
            .all(|expected| args.next().is_some_and(|arg| arg.as_ref() == expected))
        || args.next().is_some()
    {
        return Err("未验证：只允许本轮精确选择的单项测试");
    }
    Ok(())
}

fn check(action: &str) -> Result<(), &'static str> {
    if std::env::var_os("CI").is_some() {
        return Err("未验证：不允许在 CI 中运行");
    }
    permission(
        action,
        std::env::var("JCHTOOLS_REALTEST_CASE").ok().as_deref(),
        std::env::var("JCHTOOLS_REALTEST_MODEL").ok().as_deref(),
        std::env::args_os().skip(1),
    )?;
    if [
        "JCHTOOLS_TEST_STATE_DIR",
        "JCHTOOLS_TEST_BUNDLED_XBERG_DIR",
        "JCHTOOLS_TEST_BUNDLED_WORKER",
        "JCHTOOLS_TEST_AUDIO_DOWNLOAD_BARRIER",
        "JCHTOOLS_TEST_CODEAGENT_CREDENTIALS",
        "JCHTOOLS_TEST_CODEAGENT_REGISTRY",
        "JCHTOOLS_TEST_SHARING_CENTER",
        "JCHTOOLS_TEST_SHARING_PORT",
        "JCHTOOLS_TEST_GATEWAY_LOOPBACK_PORT",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some())
    {
        return Err("未验证：发现隔离测试配置，不能替代真实依赖");
    }
    Ok(())
}

pub fn run(action: &'static str, test: impl FnOnce(&Path) -> Result<(), &'static str>) {
    println!(
        "--- realtest 可转发日志开始 ---\n[项目] {action} 版本 {}",
        crate::APP_VERSION
    );
    let start = Instant::now();
    let result = check(action).and_then(|()| {
        let dir = tempfile::Builder::new()
            .prefix("jch-realtest-")
            .tempdir()
            .map_err(|_| "未验证：无法建立独占测试目录")?;
        let result = test(dir.path());
        if dir.close().is_err() {
            log("测试临时目录清理失败，请在本机检查");
            result.and(Err("清理失败，外部操作可能已生效，禁止自动重试"))
        } else {
            result
        }
    });
    println!(
        "[结果] {}\n[耗时] {} ms\n--- realtest 可转发日志结束 ---",
        result.err().unwrap_or("通过"),
        start.elapsed().as_millis()
    );
    assert!(result.is_ok(), "真实依赖未通过，请查看上述脱敏日志");
}
