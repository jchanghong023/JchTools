//! P-09 / G-17 系统代理：读取 Windows 当前用户的手动代理设置（Internet 设置的
//! `ProxyEnable` / `ProxyServer` / `ProxyOverride`），供应用自身下载及 Git HTTP(S)
//! 缺省代理共用。代理失败后的直连回退由下载调用方执行；Git 不强制直连。
//!
//! 只支持手动代理：PAC / WPAD 自动配置不在范围内（下载并执行代理脚本会扩大
//! P-03 联网边界）。注册表读取失败一律视为「未启用」，回落直连，不阻塞功能。
//! 本模块不联网，也不引用 `ureq`（P-03 的联网文件白名单不受影响）。

/// `ProxyOverride` 例外表的单条规则。
#[derive(Clone, PartialEq, Eq, Debug)]
enum BypassRule {
    /// `<local>`：不含点的主机名（内网裸名）不走代理，IPv6 字面量不算主机名。
    Local,
    /// 含 `*` 通配的模式，按大小写不敏感的通配匹配。
    Pattern(String),
    /// 精确主机名（可能带 `:端口`）。
    Exact(String),
}

/// Windows 当前用户手动系统代理的快照（P-09）。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct SystemProxy {
    enabled: bool,
    /// 各协议代理端点，统一为 `http://host:port`（HTTP 代理，含 CONNECT）
    /// 或 `socks5://host:port`（SOCKS 条目）。
    http: Option<String>,
    https: Option<String>,
    socks: Option<String>,
    bypass: Vec<BypassRule>,
}

impl SystemProxy {
    /// 由注册表值构造（纯函数，便于测试）：`ProxyEnable` 为 0、`ProxyServer`
    /// 缺失或整体不可解析时视为未启用（直连）。
    pub fn from_registry_values(
        enable: u32,
        server: Option<&str>,
        override_list: Option<&str>,
    ) -> SystemProxy {
        let Some(server) = server.map(str::trim).filter(|value| !value.is_empty()) else {
            return SystemProxy::default();
        };
        if enable == 0 {
            return SystemProxy::default();
        }
        let mut proxy = SystemProxy {
            enabled: true,
            bypass: parse_override(override_list),
            ..SystemProxy::default()
        };
        if server.contains('=') {
            // 按协议形式：`http=h:p;https=h:p;socks=h:p`（分隔符为分号或空白）。
            for entry in server.split([';', ' ', '\t']) {
                let Some((protocol, target)) = entry.trim().split_once('=') else {
                    continue;
                };
                let Some(endpoint) =
                    normalize_host_port(target, protocol.eq_ignore_ascii_case("socks"))
                else {
                    continue;
                };
                match protocol.trim().to_ascii_lowercase().as_str() {
                    // registry 的 http=/https= 条目本身都是 HTTP 代理；
                    // ftp 条目本应用没有出口（P-03），忽略。
                    "http" => proxy.http = Some(format!("http://{endpoint}")),
                    "https" => proxy.https = Some(format!("http://{endpoint}")),
                    "socks" => proxy.socks = Some(format!("socks5://{endpoint}")),
                    _ => {}
                }
            }
        } else {
            let Some(endpoint) = normalize_host_port(server, false) else {
                return SystemProxy::default();
            };
            proxy.http = Some(format!("http://{endpoint}"));
            proxy.https = Some(format!("http://{endpoint}"));
        }
        proxy
    }

    /// 系统代理是否开启且解析到至少一个可用端点。
    pub fn is_enabled(&self) -> bool {
        self.enabled && (self.http.is_some() || self.https.is_some() || self.socks.is_some())
    }

    // 覆盖 PM-01：仅供代理管理页只读展示与期望值生成，不改变选路。
    pub fn http_endpoint(&self) -> Option<&str> {
        self.http.as_deref()
    }

    pub fn https_endpoint(&self) -> Option<&str> {
        self.https.as_deref()
    }

    pub fn socks_endpoint(&self) -> Option<&str> {
        self.socks.as_deref()
    }

    /// 例外表原始条目（保持注册表顺序）：`<local>`、通配模式或精确主机名。
    pub fn bypass_entries(&self) -> Vec<String> {
        self.bypass
            .iter()
            .map(|rule| match rule {
                BypassRule::Local => "<local>".to_owned(),
                BypassRule::Pattern(value) | BypassRule::Exact(value) => value.clone(),
            })
            .collect()
    }

    /// 为目标 URL 选择代理端点：未启用、URL 不可解析或命中例外表时返回
    /// `None`（直连）。https 目标优先 `https=`，其次 `socks=`，再次 `http=`；
    /// http 目标优先 `http=`，其次 `socks=`，再次 `https=`。
    pub fn endpoint_for_url(&self, url: &str) -> Option<String> {
        let request_id = crate::logging::new_operation_id();
        let started = std::time::Instant::now();
        let _scope = tracing::info_span!("proxy", operation_id = %request_id, %request_id, attempt = 1,
            target = %crate::logging::proxy_authority(url), source = "HKCU", auto_discovery = "not_used").entered();
        tracing::debug!(
            event = "proxy_selection_started",
            enabled = self.is_enabled(),
            "选择手动代理"
        );
        let target = split_scheme_host(url);
        let matched = target
            .as_ref()
            .and_then(|(_, host)| self.bypass.iter().find(|rule| rule_matches(rule, host)));
        let (reason, endpoint) = match target {
            _ if !self.is_enabled() => ("disabled", None),
            None => ("invalid_target", None),
            Some(_) if matched.is_some() => ("bypass", None),
            Some((scheme, _)) if scheme == "https" => (
                "https_socks_http",
                self.https
                    .as_ref()
                    .or(self.socks.as_ref())
                    .or(self.http.as_ref()),
            ),
            Some(_) => (
                "http_socks_https",
                self.http
                    .as_ref()
                    .or(self.socks.as_ref())
                    .or(self.https.as_ref()),
            ),
        };
        let rule = matched.map(|entry| match entry {
            BypassRule::Local => "<local>".to_owned(),
            BypassRule::Pattern(value) | BypassRule::Exact(value) => {
                crate::logging::proxy_authority(value)
            }
        });
        tracing::info!(
            event = "proxy_selection_completed",
            reason,
            rule,
            route = if endpoint.is_some() {
                "proxy"
            } else {
                "direct"
            },
            endpoint = endpoint.map(|value| crate::logging::proxy_authority(value)),
            elapsed_ms = crate::logging::elapsed_ms(started),
            "系统代理候选选择完成"
        );
        endpoint.cloned()
    }
}

/// 读取当前用户的 Internet 设置并构造快照；非 Windows 平台恒为未启用
/// （P-07：仅支持 Windows，此分支只服务本地编译）。
#[cfg(windows)]
pub fn read() -> SystemProxy {
    let _scope = crate::logging::operation_span("system_proxy", "read").entered();
    let enable = read_registry_dword("ProxyEnable").unwrap_or(0);
    let server = read_registry_string("ProxyServer");
    let override_list = read_registry_string("ProxyOverride");
    let result =
        SystemProxy::from_registry_values(enable, server.as_deref(), override_list.as_deref());
    tracing::info!(
        event = "proxy_settings_loaded",
        enable,
        effective = result.is_enabled(),
        http = result.http.as_deref().map(crate::logging::proxy_authority),
        https = result.https.as_deref().map(crate::logging::proxy_authority),
        socks = result.socks.as_deref().map(crate::logging::proxy_authority),
        bypass_count = result.bypass.len(),
        "已解析手动代理配置"
    );
    result
}

#[cfg(not(windows))]
pub fn read() -> SystemProxy {
    SystemProxy::default()
}

/// 从 URL 拆出 (scheme, host)：host 小写并去掉结尾 FQDN 点；带端口、IPv6
/// 字面量与 userinfo 的常见形态都可解析，解析不出 host 返回 `None`。
fn split_scheme_host(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(literal) = host_port.strip_prefix('[') {
        literal.split(']').next().unwrap_or(literal)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let host = host.trim_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some((scheme.to_ascii_lowercase(), host))
    }
}

/// 兼容带协议前缀的手动代理。禁止把凭据、路径或不同传输协议拼入代理 URL。
fn normalize_host_port(target: &str, socks: bool) -> Option<String> {
    let raw = target.trim();
    let authority = if let Some((scheme, rest)) = raw.split_once("://") {
        if !scheme.eq_ignore_ascii_case(if socks { "socks5" } else { "http" }) {
            return None;
        }
        rest.strip_suffix('/').unwrap_or(rest)
    } else {
        raw
    };
    if authority.is_empty()
        || authority.contains(['/', '\\', '@', '?', '#', '%', ';'])
        || authority
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(authority.to_owned())
}

/// 解析 `ProxyOverride` 例外表；`<-loopback>` 是「不例外回环」的否定标记，
/// 与默认行为一致，直接忽略。精确条目经 [`override_host`] 做方括号与端口
/// 规范化后存储，与 URL 侧 [`split_scheme_host`] 输出的裸主机口径统一。
fn parse_override(override_list: Option<&str>) -> Vec<BypassRule> {
    let Some(list) = override_list else {
        return Vec::new();
    };
    list.split([';', ' ', '\t'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter(|entry| *entry != "<-loopback>")
        .map(|entry| {
            let lowered = entry.to_ascii_lowercase();
            if lowered == "<local>" {
                BypassRule::Local
            } else if lowered.contains('*') {
                BypassRule::Pattern(lowered)
            } else {
                BypassRule::Exact(override_host(&lowered).to_string())
            }
        })
        .collect()
}

/// 例外条目到 URL 侧主机比对口径的规范化：`[::1]` / `[::1]:8080` 去方括号得
/// 裸 IPv6 主机 `::1`（方括号内按 IPv6 字面量处理，不再剥端口段）；无方括号
/// 时仅当形如 `主机:数字端口` 才剥端口，含多个冒号的裸 IPv6 与其他形态原样
/// 返回（保守不命中）。括号不成对的畸形条目原样返回。
fn override_host(entry: &str) -> &str {
    if let Some(rest) = entry.strip_prefix('[') {
        if let Some((host, _tail)) = rest.split_once(']') {
            return host;
        }
        return entry;
    }
    match entry.split_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains(':')
                && !port.is_empty()
                && port.chars().all(|char| char.is_ascii_digit()) =>
        {
            host
        }
        _ => entry,
    }
}

/// 单条例外规则对目标主机是否命中（host 已小写、不含端口）。`*.suffix` 是
/// 最常见形态，按 WinInet 语义要求点边界（`xcorp.example` 不命中
/// `*.corp.example`）；`*` 在其他位置的条目退化为通用通配匹配。
fn rule_matches(rule: &BypassRule, host: &str) -> bool {
    match rule {
        BypassRule::Local => !host.contains(['.', ':']),
        BypassRule::Pattern(pattern) => {
            if let Some(suffix) = pattern
                .strip_prefix("*.")
                .filter(|suffix| !suffix.contains('*'))
            {
                let suffix = suffix.trim_end_matches('.');
                host == suffix || host.ends_with(&format!(".{suffix}"))
            } else {
                wildcard_match(pattern, host)
            }
        }
        BypassRule::Exact(entry) => {
            // 条目在 parse_override 已规范化；此处再过一遍 [`override_host`]
            // 保证任何来源构造的规则都与 URL 侧裸主机口径一致（含方括号 IPv6）。
            let host_part = override_host(entry);
            host_part == host
        }
    }
}

/// 通配匹配（`*` 匹配任意序列，含空序列；其余字符精确相等；大小写不敏感）。
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let text: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut p, mut t) = (0_usize, 0_usize);
    let (mut star, mut mark) = (usize::MAX, 0_usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '*' || pattern[p] == text[t]) {
            if pattern[p] == '*' {
                star = p;
                mark = t;
                p += 1;
            } else {
                p += 1;
                t += 1;
            }
        } else if star != usize::MAX {
            mark += 1;
            t = mark;
            p = star + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(windows)]
const INTERNET_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[cfg(windows)]
fn registry_scope(name: &str, kind: &str) -> tracing::span::EnteredSpan {
    let scope = tracing::info_span!("proxy_registry", request_id = %crate::logging::new_operation_id(),
        attempt = 1, root = "HKCU", subkey = INTERNET_KEY, view = "default", value_name = name, value_type = kind).entered();
    tracing::debug!(event = "registry_read_started", "读取系统代理设置");
    scope
}

#[cfg(windows)]
fn read_registry_dword(name: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let _scope = registry_scope(name, "REG_DWORD");
    let started = std::time::Instant::now();
    let path = wide_null(INTERNET_KEY);
    let name = wide_null(name);
    let mut value: u32 = 0;
    let mut size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(u32::MAX);
    // SAFETY: path/name 都是以 NUL 结尾的 UTF-16 缓冲区；value/size 是配套的
    // DWORD 输出缓冲区（RRF_RT_REG_DWORD 要求大小恰为 4），调用期间指针有效。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut value).cast::<core::ffi::c_void>(),
            &raw mut size,
        )
    };
    let result = (status == 0).then_some(value);
    registry_result(
        "value",
        status,
        started,
        result.map(|v| v.to_string()).as_deref(),
    );
    result
}

#[cfg(windows)]
fn read_registry_string(name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let is_server = name == "ProxyServer";
    let _scope = registry_scope(name, "REG_SZ");
    let started = std::time::Instant::now();
    let path = wide_null(INTERNET_KEY);
    let name = wide_null(name);
    let mut size: u32 = 0;
    // SAFETY: path/name 是以 NUL 结尾的 UTF-16 缓冲区；size 为字节尺寸输出，
    // 只探测所需长度，不写数据缓冲区。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    if status != 0 {
        registry_result("size", status, started, None);
        return None;
    }
    tracing::debug!(
        event = "registry_size_received",
        size,
        status,
        "注册表值长度已返回"
    );
    let mut buffer = vec![0_u16; (size as usize).div_ceil(2).max(1)];
    // SAFETY: buffer 按探测到的尺寸分配，足以容纳 REG_SZ 输出；size 与缓冲区
    // 配套（字节数），调用期间指针均有效。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast::<core::ffi::c_void>(),
            &raw mut size,
        )
    };
    if status != 0 {
        registry_result("value", status, started, None);
        return None;
    }
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let value = String::from_utf16_lossy(&buffer[..len]);
    let summary = value
        .split(';')
        .map(|entry| {
            if is_server {
                if let Some((scheme, address)) = entry.split_once('=') {
                    if matches!(scheme.trim(), "http" | "https" | "socks") {
                        return format!("{scheme}={}", crate::logging::proxy_authority(address));
                    }
                }
            }
            crate::logging::proxy_authority(entry)
        })
        .collect::<Vec<_>>()
        .join(";");
    registry_result(
        "value",
        status,
        started,
        Some(if value.is_empty() { "" } else { &summary }),
    );
    Some(value)
}

#[cfg(windows)]
fn registry_result(stage: &str, status: u32, started: std::time::Instant, value: Option<&str>) {
    let elapsed_ms = crate::logging::elapsed_ms(started);
    if matches!(status, 0 | 2 | 3) {
        tracing::debug!(
            event = "registry_read_completed",
            stage,
            status,
            value,
            elapsed_ms,
            state = if status == 0 { "present" } else { "missing" },
            "代理注册表读取结束"
        );
    } else {
        tracing::warn!(
            event = "registry_read_failed",
            stage,
            error_code = status,
            elapsed_ms,
            decision = "use_default",
            "无法读取代理配置，使用缺省值"
        );
    }
}

#[cfg(windows)]
fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests {
    use super::SystemProxy;

    // P-09：带协议前缀和分区域配置仍须按系统例外选路。
    #[test]
    fn explicit_http_prefix_and_regional_endpoints_share_bypass_rules() {
        for entry in [
            "http://east.corp.example:8080",
            "https=http://east.corp.example:8080/;http=west:3128",
        ] {
            let settings = SystemProxy::from_registry_values(
                1,
                Some(entry),
                Some("*.corp.example;100.10*;<local>"),
            );
            assert_eq!(
                settings
                    .endpoint_for_url("https://maven.cnb.cool")
                    .as_deref(),
                Some("http://east.corp.example:8080")
            );
            assert_eq!(settings.endpoint_for_url("https://git.corp.example"), None);
            assert_eq!(settings.endpoint_for_url("https://100.102.1.1"), None);
        }
        for invalid in [
            "https://proxy:8080",
            "http://proxy/path",
            "user:password@proxy:8080",
        ] {
            assert!(!SystemProxy::from_registry_values(1, Some(invalid), None).is_enabled());
        }
    }

    // 覆盖 P-09：整体 ProxyServer 同时作为 http 与 https 出口；例外表命中则直连。
    #[test]
    fn single_server_applies_to_all_protocols_and_respects_bypass() {
        let proxy =
            SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("localhost;<local>"));
        assert_eq!(
            proxy.endpoint_for_url("https://github.com/owner/repo/releases/tag/v1"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            proxy.endpoint_for_url("http://example.com/a"),
            Some("http://127.0.0.1:7890".to_string())
        );
        // <local>：无点主机直连；localhost 精确例外直连。
        assert_eq!(proxy.endpoint_for_url("http://intranet/wiki"), None);
        assert_eq!(proxy.endpoint_for_url("https://LOCALHOST:8443/x"), None);
    }

    // 覆盖 P-09：按协议条目各自成端点，socks 条目映射为 socks5://；
    // https 目标缺 https= 条目时按 https → socks → http 顺序回退。
    #[test]
    fn per_protocol_entries_select_endpoint_by_target_scheme() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("http=10.0.0.1:80;https=10.0.0.2:443;socks=[::1]:1080"),
            None,
        );
        assert_eq!(
            proxy.endpoint_for_url("https://github.com/a"),
            Some("http://10.0.0.2:443".to_string())
        );
        assert_eq!(
            proxy.endpoint_for_url("http://example.com/a"),
            Some("http://10.0.0.1:80".to_string())
        );

        let socks_only =
            SystemProxy::from_registry_values(1, Some("http=h:1;socks=127.0.0.1:1080"), None);
        assert_eq!(
            socks_only.endpoint_for_url("https://github.com/a"),
            Some("socks5://127.0.0.1:1080".to_string())
        );
    }

    // 覆盖 P-09：ProxyEnable=0、ProxyServer 缺失或不可解析时一律直连，
    // 不因注册表异常阻塞功能。
    #[test]
    fn disabled_or_unparseable_registry_falls_back_to_direct() {
        for (enable, server) in [
            (0, Some("127.0.0.1:7890")),
            (1, None),
            (1, Some("  ")),
            (1, Some("bad value/with path")),
        ] {
            let proxy = SystemProxy::from_registry_values(enable, server, None);
            assert!(
                !proxy.is_enabled(),
                "应视为未启用：enable={enable} server={server:?}"
            );
            assert_eq!(proxy.endpoint_for_url("https://github.com/a"), None);
        }
    }

    // 覆盖 PM-01：只读 getter 断言三种注册表形态（单端点、按协议、未启用）。
    #[test]
    fn endpoint_getters_reflect_registry_forms() {
        let single = SystemProxy::from_registry_values(
            1,
            Some("127.0.0.1:7890"),
            Some("<local>;*.Corp.Example;[::1]:8080"),
        );
        assert_eq!(single.http_endpoint(), Some("http://127.0.0.1:7890"));
        assert_eq!(single.https_endpoint(), Some("http://127.0.0.1:7890"));
        assert_eq!(single.socks_endpoint(), None);
        assert_eq!(
            single.bypass_entries(),
            ["<local>", "*.corp.example", "::1"]
        );
        let per_protocol = SystemProxy::from_registry_values(
            1,
            Some("http=10.0.0.1:8080;https=10.0.0.2:8443;socks=10.0.0.3:1080"),
            None,
        );
        assert_eq!(per_protocol.http_endpoint(), Some("http://10.0.0.1:8080"));
        assert_eq!(per_protocol.https_endpoint(), Some("http://10.0.0.2:8443"));
        assert_eq!(per_protocol.socks_endpoint(), Some("socks5://10.0.0.3:1080"));
        assert!(per_protocol.bypass_entries().is_empty());
        let disabled = SystemProxy::from_registry_values(0, Some("127.0.0.1:7890"), None);
        assert_eq!(disabled.http_endpoint(), None);
        assert_eq!(disabled.https_endpoint(), None);
        assert_eq!(disabled.socks_endpoint(), None);
    }

    // 覆盖 P-09：例外表通配（*.suffix、前缀段）与带端口精确条目的匹配口径。
    #[test]
    fn bypass_wildcards_match_windows_style_patterns() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("127.0.0.1:7890"),
            Some("*.corp.example;192.168.*;proxyhost:443"),
        );
        assert_eq!(
            proxy.endpoint_for_url("https://git.CORP.example/repo.git"),
            None
        );
        assert_eq!(
            proxy.endpoint_for_url("https://a.b.corp.example/repo.git"),
            None
        );
        assert_eq!(proxy.endpoint_for_url("http://192.168.1.23/git"), None);
        // *.corp.example 需按点边界匹配：xcorp.example 不命中，仍走代理。
        assert_eq!(
            proxy.endpoint_for_url("https://xcorp.example/repo.git"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            proxy.endpoint_for_url("https://proxyhost/repo.git"),
            None,
            "精确条目带端口时按主机名命中"
        );
        assert_eq!(
            proxy.endpoint_for_url("https://github.com/a"),
            Some("http://127.0.0.1:7890".to_string())
        );

        // P-09：多星号例外不能误走字面后缀快径。
        let multiple_wildcards =
            SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("*.corp.*"));
        assert_eq!(
            multiple_wildcards.endpoint_for_url("https://git.corp.example/repo.git"),
            None,
            "多星号例外应按通配匹配，目标直连"
        );
        assert_eq!(
            multiple_wildcards.endpoint_for_url("https://xcorp.example/repo.git"),
            Some("http://127.0.0.1:7890".to_string()),
            "多星号例外仍须保留字面点边界"
        );

    }

    // 覆盖 P-09（回归：例外表带方括号的 IPv6 条目与 URL 侧解析出的裸 IPv6
    // 主机统一口径——修复前 `[::1]` / `[::1]:8080` 条目经 `split(':')` 被切成
    // `[`，永不命中，`::1` 目标仍被推入代理）。
    #[test]
    fn ipv6_bracket_bypass_entries_match_bare_url_host() {
        // 例外表只写方括号形态（WinInet 的 IPv6 常见写法）；裸写 `::1` 本就
        // 按整串比较命中，不在此重复覆盖。
        let proxy =
            SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("[::1];[::1]:8080"));
        // URL 侧 `split_scheme_host` 把 `[::1]:8080` 剥成裸主机 `::1`：例外条目
        // 无论带端口、带方括号还是裸写都必须按主机命中。
        assert_eq!(proxy.endpoint_for_url("http://[::1]:9999/x"), None);
        assert_eq!(proxy.endpoint_for_url("https://[::1]/a"), None);
        assert_eq!(proxy.endpoint_for_url("https://[::1]:8080/git"), None);
        // 同主机 IPv6 目标之外的地址仍走代理，不因方括号条目扩大例外范围。
        assert_eq!(
            proxy.endpoint_for_url("https://[::2]/a"),
            Some("http://127.0.0.1:7890".to_string())
        );
    }

    // 覆盖 P-09：精确 IPv6 或畸形端口条目不能按首个冒号截成另一主机，
    // 否则未命中 ProxyOverride 的下载请求会意外绕过系统代理。
    #[test]
    fn exact_bypass_does_not_expand_colon_entries_to_other_hosts() {
        for (rule, unrelated, matched) in [
            (
                "2001:db8::1",
                "https://2001/repo",
                Some("https://[2001:db8::1]/repo"),
            ),
            ("example.com:bad", "https://example.com/repo", None),
        ] {
            let proxy = SystemProxy::from_registry_values(1, Some("p:1"), Some(rule));
            assert_eq!(
                proxy.endpoint_for_url(unrelated),
                Some("http://p:1".to_string()),
                "精确规则不能扩大到其他主机：{rule}"
            );
            if let Some(url) = matched {
                assert_eq!(proxy.endpoint_for_url(url), None);
            }
        }
    }

    // 覆盖 P-09：<local> 仅匹配无点主机名，不把所有 IPv6 字面量当作本地主机。
    #[test]
    fn local_bypass_does_not_match_ipv6_addresses() {
        let proxy = SystemProxy::from_registry_values(1, Some("p:1"), Some("<local>"));
        assert_eq!(proxy.endpoint_for_url("http://intranet/wiki"), None);
        for url in ["https://[2001:db8::1]/repo", "https://[::1]/repo"] {
            assert_eq!(
                proxy.endpoint_for_url(url),
                Some("http://p:1".to_string()),
                "<local> 不能替代显式 IP 例外：{url}"
            );
        }
    }

    // 覆盖 P-09：URL 主机解析覆盖 userinfo、端口、IPv6 与尾点 FQDN 形态。
    #[test]
    fn url_host_extraction_handles_common_authority_forms() {
        let proxy = SystemProxy::from_registry_values(1, Some("p:1"), Some("github.com"));
        for url in [
            "https://user:pass@GitHub.com.:443/owner/repo",
            "https://github.com/owner/repo?x=1#frag",
            "HTTP://github.com/a",
        ] {
            assert_eq!(
                proxy.endpoint_for_url(url),
                None,
                "应命中 github.com 例外：{url}"
            );
        }
        assert_eq!(proxy.endpoint_for_url("not-a-url"), None);
    }
}
