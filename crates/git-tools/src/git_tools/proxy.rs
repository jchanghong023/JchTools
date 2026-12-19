//! G-17：只为 Git HTTP(S) 子进程提供系统代理缺省值，不写持久配置。
use anyhow::Result;
use jchtools_foundation::{logging::safe_endpoint, system_proxy::SystemProxy};
use std::path::Path;

use super::command::GitRunner;

#[cfg(test)]
mod tests;

/// 交给 Git/libcurl 自身处理 http.proxy、URL/remote 配置、空值及 NO_PROXY 的优先级；
/// 这里只补充缺失的协议代理环境变量，避免用 -c 覆盖用户已配置的策略。
pub(super) fn environment(
    git: &dyn GitRunner,
    root: &Path,
    remote: &str,
    push: bool,
) -> Result<Option<(&'static str, String)>> {
    environment_with(
        git,
        root,
        remote,
        push,
        jchtools_foundation::system_proxy::read,
        |name| jchtools_foundation::logging::environment_var(name).is_some(),
    )
}

/// [`environment`] 的可测内核：系统代理快照与环境变量存在性由调用方注入。
pub(super) fn environment_with(
    git: &dyn GitRunner,
    root: &Path,
    remote: &str,
    push: bool,
    read_proxy: impl FnOnce() -> SystemProxy,
    has_env: impl Fn(&str) -> bool,
) -> Result<Option<(&'static str, String)>> {
    if remote == "." {
        tracing::debug!(event = "git_proxy_local", remote, "本地远端无需代理");
        return Ok(None);
    }
    let proxy = read_proxy();
    if !proxy.is_enabled() {
        tracing::debug!(event = "git_proxy_disabled", "系统代理未启用");
        return Ok(None);
    }
    // remote get-url 由 Git 展开 insteadOf / pushInsteadOf，不能按配置原文选择例外表。
    // P-03 预检已保证全部 push URL 与 upstream fetch URL 相同。
    let args: &[&str] = if push {
        &["remote", "get-url", "--push", remote]
    } else {
        &["remote", "get-url", remote]
    };
    let url = git.run_ok(root, args)?;
    Ok(system_proxy_default_with(url.trim(), &proxy, has_env))
}

/// 仅补充 Git HTTP(S) 子进程缺省值。传入 Git 展开地址重写后的 URL。
#[must_use]
pub fn system_proxy_default(url: &str, proxy: &SystemProxy) -> Option<(&'static str, String)> {
    system_proxy_default_with(url, proxy, |name| {
        jchtools_foundation::logging::environment_var(name).is_some()
    })
}

/// [`system_proxy_default`] 的可测内核：环境变量存在性由调用方注入。
#[must_use]
pub(super) fn system_proxy_default_with(
    url: &str,
    proxy: &SystemProxy,
    has_env: impl Fn(&str) -> bool,
) -> Option<(&'static str, String)> {
    let target = safe_endpoint(url);
    let (scheme, _) = url.split_once("://")?;
    let (variable, uppercase) = if scheme.eq_ignore_ascii_case("https") {
        ("https_proxy", "HTTPS_PROXY")
    } else if scheme.eq_ignore_ascii_case("http") {
        ("http_proxy", "HTTP_PROXY")
    } else {
        return None;
    };
    if [variable, uppercase, "all_proxy", "ALL_PROXY"]
        .iter()
        .any(|name| has_env(name))
    {
        tracing::debug!(
            event = "git_proxy_inherited",
            target,
            variable,
            "Git 保留继承环境中的代理策略"
        );
        return None;
    }
    let endpoint = proxy.endpoint_for_url(url);
    if endpoint.is_some() {
        tracing::debug!(
            event = "git_system_proxy_default", target, variable, endpoint = %safe_endpoint(endpoint.as_deref().unwrap_or_default()),
            "已为 Git 提供 Windows 系统代理缺省值，Git 显式配置和环境绕过规则优先"
        );
    } else {
        tracing::debug!(
            event = "git_system_proxy_bypassed",
            target,
            variable,
            "Git 目标命中系统代理例外表或没有可用端点，不补充代理"
        );
    }
    endpoint.map(|endpoint| (variable, endpoint))
}
