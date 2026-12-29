//! PM 分区：持久环境变量（系统级打底、用户级覆盖）与代理配置判定纯函数。
//! 只保留和记录四个代理变量；写入仅限用户级（PM-04）。

use std::{collections::BTreeSet, net::IpAddr};

use crate::system_proxy::SystemProxy;

#[cfg(windows)]
use std::ptr::null_mut;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA,
        ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HWND, WIN32_ERROR,
    },
    Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
    System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        Registry::{
            RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
            HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_BINARY, REG_DWORD,
            REG_EXPAND_SZ, REG_NONE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
        },
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
    UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    },
};

/// 页面与判定关心的代理环境变量（小写口径，PM-03）。
pub const PROXY_ENV_NAMES: [&str; 4] = ["http_proxy", "https_proxy", "all_proxy", "no_proxy"];

#[cfg(windows)]
const USER_ENV_KEY: &str = "Environment";
#[cfg(windows)]
const MACHINE_ENV_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
/// 注册表视图：`RegOpenKeyExW` 未指定 KEY_WOW64_* 时按进程默认视图访问。
#[cfg(windows)]
const DEFAULT_VIEW: &str = "default";

/// 单个持久代理变量的原文及展开结果。读取或展开失败不等于没有设置。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnvEntry<T> {
    pub raw: Option<T>,
    pub expanded: Option<T>,
    pub unavailable: bool,
}

impl<T> EnvEntry<T> {
    pub const fn plain(raw: Option<T>) -> Self {
        Self {
            raw,
            expanded: None,
            unavailable: false,
        }
    }
}

impl EnvEntry<String> {
    pub fn borrowed(&self) -> EnvEntry<&str> {
        EnvEntry {
            raw: self.raw.as_deref(),
            expanded: self.expanded.as_deref(),
            unavailable: self.unavailable,
        }
    }
}

impl<'a> EnvEntry<&'a str> {
    pub fn owned(self) -> EnvEntry<String> {
        EnvEntry {
            raw: self.raw.map(str::to_owned),
            expanded: self.expanded.map(str::to_owned),
            unavailable: self.unavailable,
        }
    }

    pub fn current(self) -> Option<&'a str> {
        if self.unavailable {
            None
        } else {
            self.expanded.or(self.raw)
        }
    }
}

/// 四个代理变量在系统级与用户级的持久快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistedEnv {
    machine: [EnvEntry<String>; 4],
    user: [EnvEntry<String>; 4],
}

/// 合并后的生效值（PM-03）：同名项用户级覆盖系统级。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveVar<'a> {
    pub value: &'a str,
    pub from_user: bool,
}

fn name_index(name: &str) -> Option<usize> {
    PROXY_ENV_NAMES
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))
}

impl PersistedEnv {
    pub fn read() -> Self {
        #[cfg(windows)]
        {
            Self::read_with(&WINDOWS_REGISTRY)
        }
        #[cfg(not(windows))]
        {
            Self::default()
        }
    }

    #[cfg(windows)]
    fn read_with(registry: &RegistryApi) -> Self {
        let started = std::time::Instant::now();
        let operation_id = crate::logging::new_operation_id();
        let snapshot = Self {
            machine: read_scope(registry, true, &operation_id),
            user: read_scope(registry, false, &operation_id),
        };
        let value =
            |name: &str| snapshot.effective(name).map(|item| sanitized_value(name, item.value));
        let source = |name: &str| {
            snapshot
                .effective(name)
                .map(|item| if item.from_user { "user" } else { "machine" })
        };
        tracing::info!(
            event = "persisted_env_loaded",
            operation_id = %operation_id,
            machine_present = present_names(&snapshot.machine),
            user_present = present_names(&snapshot.user),
            http_proxy = value("http_proxy"),
            http_proxy_source = source("http_proxy"),
            https_proxy = value("https_proxy"),
            https_proxy_source = source("https_proxy"),
            all_proxy = value("all_proxy"),
            all_proxy_source = source("all_proxy"),
            no_proxy = value("no_proxy"),
            no_proxy_source = source("no_proxy"),
            elapsed_ms = crate::logging::elapsed_ms(started),
            "已读取持久环境变量"
        );
        snapshot
    }

    pub fn machine(&self, name: &str) -> EnvEntry<&str> {
        name_index(name).map_or_else(EnvEntry::default, |index| self.machine[index].borrowed())
    }

    pub fn user(&self, name: &str) -> EnvEntry<&str> {
        name_index(name).map_or_else(EnvEntry::default, |index| self.user[index].borrowed())
    }

    pub fn machine_value(&self, name: &str) -> Option<&str> {
        self.machine(name).raw
    }

    pub fn user_value(&self, name: &str) -> Option<&str> {
        self.user(name).raw
    }

    pub fn effective(&self, name: &str) -> Option<EffectiveVar<'_>> {
        let index = name_index(name)?;
        let user = self.user[index].borrowed();
        if user.unavailable || user.raw.is_some() {
            user.current().map(|value| EffectiveVar {
                value,
                from_user: true,
            })
        } else {
            self.machine[index].borrowed().current().map(|value| EffectiveVar {
                value,
                from_user: false,
            })
        }
    }
}

#[cfg(windows)]
fn present_names(values: &[EnvEntry<String>; 4]) -> String {
    PROXY_ENV_NAMES
        .iter()
        .zip(values.iter())
        .filter_map(|(name, value)| value.raw.as_ref().map(|_| *name))
        .collect::<Vec<_>>()
        .join(",")
}

/// 只写用户级环境变量（PM-04）：`Some` 写入新值，`None` 删除该项。
/// 系统级永不写入，非代理变量名直接拒绝。非 Windows 平台返回错误。
pub fn write_user_proxy_var(name: &str, value: Option<&str>) -> Result<(), String> {
    #[cfg(windows)]
    {
        write_user_with(&WINDOWS_REGISTRY, name, value)
    }
    #[cfg(not(windows))]
    {
        canonical_name(name)?;
        let _ = value;
        Err("持久环境变量写入仅支持 Windows".to_owned())
    }
}

fn canonical_name(name: &str) -> Result<&'static str, String> {
    name_index(name)
        .map(|index| PROXY_ENV_NAMES[index])
        .ok_or_else(|| format!("不是受支持的代理环境变量：{name}"))
}

#[cfg(windows)]
struct RegistryApi {
    open: unsafe extern "system" fn(HKEY, *const u16, u32, REG_SAM_FLAGS, *mut HKEY) -> WIN32_ERROR,
    close: unsafe extern "system" fn(HKEY) -> WIN32_ERROR,
    query: unsafe extern "system" fn(
        HKEY,
        *const u16,
        *const u32,
        *mut REG_VALUE_TYPE,
        *mut u8,
        *mut u32,
    ) -> WIN32_ERROR,
    set: unsafe extern "system" fn(
        HKEY,
        *const u16,
        u32,
        REG_VALUE_TYPE,
        *const u8,
        u32,
    ) -> WIN32_ERROR,
    remove: unsafe extern "system" fn(HKEY, *const u16) -> WIN32_ERROR,
    broadcast: unsafe extern "system" fn(HWND, u32, usize, isize, u32, u32, *mut usize) -> isize,
    fresh_environment: fn(bool) -> [Option<String>; 4],
}

#[cfg(windows)]
const WINDOWS_REGISTRY: RegistryApi = RegistryApi {
    open: RegOpenKeyExW,
    close: RegCloseKey,
    query: RegQueryValueExW,
    set: RegSetValueExW,
    remove: RegDeleteValueW,
    broadcast: SendMessageTimeoutW,
    fresh_environment,
};

#[cfg(windows)]
struct RegistryKey<'a> {
    handle: HKEY,
    api: &'a RegistryApi,
}

#[cfg(windows)]
impl Drop for RegistryKey<'_> {
    fn drop(&mut self) {
        // SAFETY: 本对象独占成功打开的句柄。
        unsafe { (self.api.close)(self.handle) };
    }
}

#[cfg(windows)]
fn open_scope(
    api: &RegistryApi,
    machine: bool,
    access: REG_SAM_FLAGS,
) -> Result<RegistryKey<'_>, WIN32_ERROR> {
    let (root, path) = if machine {
        (HKEY_LOCAL_MACHINE, MACHINE_ENV_KEY)
    } else {
        (HKEY_CURRENT_USER, USER_ENV_KEY)
    };
    let subkey = wide_null(path);
    let mut handle = null_mut();
    // SAFETY: subkey 以 NUL 结尾，handle 是有效的输出地址。
    let status = unsafe { (api.open)(root, subkey.as_ptr(), 0, access, &raw mut handle) };
    if status == ERROR_SUCCESS {
        Ok(RegistryKey { handle, api })
    } else {
        Err(status)
    }
}

#[cfg(windows)]
fn env_key_location(machine: bool) -> (&'static str, &'static str) {
    if machine {
        ("HKLM", MACHINE_ENV_KEY)
    } else {
        ("HKCU", USER_ENV_KEY)
    }
}

/// 逐值诊断的关联范围：一次读/写操作内的所有事件共享 `operation_id`。
#[cfg(windows)]
fn env_registry_scope(
    machine: bool,
    name: &str,
    value_type: &'static str,
    operation_id: &str,
) -> tracing::span::EnteredSpan {
    let (root, subkey) = env_key_location(machine);
    tracing::info_span!(
        "proxy_env_registry",
        operation_id = %operation_id,
        root,
        subkey,
        view = DEFAULT_VIEW,
        value_name = name,
        value_type
    )
    .entered()
}

/// 注册表系统返回码对应的可读状态；用于区分不存在、无权限与其他读取失败。
#[cfg(windows)]
fn registry_error_state(status: u32) -> &'static str {
    match status {
        ERROR_FILE_NOT_FOUND => "missing",
        ERROR_ACCESS_DENIED => "access_denied",
        _ => "read_failed",
    }
}

#[cfg(windows)]
fn registry_type_name(kind: REG_VALUE_TYPE) -> &'static str {
    match kind {
        REG_NONE => "REG_NONE",
        REG_SZ => "REG_SZ",
        REG_EXPAND_SZ => "REG_EXPAND_SZ",
        REG_BINARY => "REG_BINARY",
        REG_DWORD => "REG_DWORD",
        _ => "other",
    }
}

#[cfg(windows)]
fn read_value_completed(
    machine: bool,
    name: &str,
    value_type: &'static str,
    status: u32,
    state: &'static str,
    started: std::time::Instant,
) {
    let (root, subkey) = env_key_location(machine);
    tracing::debug!(
        event = "persisted_env_read_completed",
        root,
        subkey,
        view = DEFAULT_VIEW,
        value_name = name,
        value_type,
        status,
        state,
        elapsed_ms = crate::logging::elapsed_ms(started),
        "读取持久环境变量值完成"
    );
}

#[cfg(windows)]
fn read_value_failed(
    machine: bool,
    name: &str,
    value_type: &'static str,
    stage: &'static str,
    status: u32,
    state: &'static str,
    started: std::time::Instant,
) {
    let (root, subkey) = env_key_location(machine);
    tracing::warn!(
        event = "persisted_env_read_failed",
        root,
        subkey,
        view = DEFAULT_VIEW,
        value_name = name,
        value_type,
        stage,
        status,
        state,
        decision = "report_unavailable",
        elapsed_ms = crate::logging::elapsed_ms(started),
        "无法读取持久环境变量值"
    );
}

#[cfg(windows)]
fn write_user_with(registry: &RegistryApi, name: &str, value: Option<&str>) -> Result<(), String> {
    let name = canonical_name(name)?;
    let started = std::time::Instant::now();
    let operation_id = crate::logging::new_operation_id();
    let (root, subkey) = env_key_location(false);
    let action = if value.is_some() { "set" } else { "remove" };
    let safe_value = value.map(|value| sanitized_value(name, value));
    let _scope = env_registry_scope(false, name, "REG_SZ", &operation_id);
    let value_name = wide_null(name);
    let key = open_scope(registry, false, KEY_SET_VALUE).map_err(|status| {
        tracing::error!(
            event = "persisted_env_write_failed",
            root,
            subkey,
            view = DEFAULT_VIEW,
            value_name = name,
            value_type = "REG_SZ",
            action,
            stage = "open_user_key",
            status,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "写入用户环境变量失败"
        );
        format!("打开用户环境变量注册表键失败（错误码 {status}）")
    })?;
    let status = match value {
        Some(raw_value) => {
            let wide = wide_null(raw_value);
            let size = u32::try_from(wide.len())
                .ok()
                .and_then(|units| units.checked_mul(2))
                .ok_or_else(|| "代理地址过长".to_owned())?;
            // SAFETY: 句柄有效，名称以 NUL 结尾，size 含值的 UTF-16 终止符。
            unsafe {
                (registry.set)(
                    key.handle,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide.as_ptr().cast(),
                    size,
                )
            }
        }
        // SAFETY: 句柄有效，名称以 NUL 结尾。
        None => unsafe { (registry.remove)(key.handle, value_name.as_ptr()) },
    };
    let missing_ok = value.is_none() && status == ERROR_FILE_NOT_FOUND;
    drop(key);
    if status != ERROR_SUCCESS && !missing_ok {
        tracing::error!(
            event = "persisted_env_write_failed",
            root,
            subkey,
            view = DEFAULT_VIEW,
            value_name = name,
            value_type = "REG_SZ",
            action,
            stage = "value",
            status,
            safe_value,
            elapsed_ms = crate::logging::elapsed_ms(started),
            "写入用户环境变量失败"
        );
        return Err(format!("写入用户环境变量 {name} 失败（错误码 {status}）"));
    }
    tracing::info!(
        event = "persisted_env_write_completed",
        root,
        subkey,
        view = DEFAULT_VIEW,
        value_name = name,
        value_type = "REG_SZ",
        action,
        safe_value,
        status,
        state = if missing_ok { "already_missing" } else { "written" },
        elapsed_ms = crate::logging::elapsed_ms(started),
        "用户环境变量写入完成"
    );
    broadcast_environment_change(registry);
    Ok(())
}

/// 把代理环境变量值整理为可写诊断日志的非秘密文本；密码、令牌、查询参数不入日志。
#[must_use]
pub fn sanitized_value(name: &str, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if name.eq_ignore_ascii_case("no_proxy") {
        let joined = value
            .split(',')
            .map(|item| {
                let token = item.trim();
                if token.is_empty() {
                    return String::new();
                }
                let host_side = token.rsplit_once('@').map_or(token, |(_, host)| host);
                if host_side.contains("://") {
                    crate::logging::safe_endpoint(host_side)
                } else {
                    crate::logging::safe_error(host_side)
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        return crate::logging::safe_error(&joined);
    }
    let candidate = if value.contains("://") {
        value.to_owned()
    } else {
        format!("http://{}", value.trim())
    };
    safe_proxy_log_value(&candidate)
}

fn safe_proxy_log_value(value: &str) -> String {
    // 畸形 userinfo 中未转义的分隔符可能让密码前缀被误判为主机。
    if value
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once(['/', '?', '#']))
        .is_some_and(|(_, tail)| tail.contains('@'))
    {
        return "[invalid_endpoint]".into();
    }
    crate::logging::safe_endpoint(value)
}

#[cfg(windows)]
fn broadcast_environment_change(registry: &RegistryApi) {
    let wide = wide_null(USER_ENV_KEY);
    let mut result = usize::MAX;
    // SAFETY: HWND_BROADCAST 为系统广播句柄；lparam 指向调用期间有效的 NUL 结尾字符串。
    unsafe {
        (registry.broadcast)(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            wide.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5_000,
            &raw mut result,
        );
    }
}

/// Windows 在创建用户环境块时按系统级到用户级的顺序展开，不借用当前进程旧值。
#[cfg(windows)]
fn fresh_environment(machine: bool) -> [Option<String>; 4] {
    let started = std::time::Instant::now();
    let mut token = null_mut();
    let mut block = null_mut();
    if !machine {
        // SAFETY: 当前进程伪句柄只传给 OpenProcessToken，不释放。
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: token 是有效的输出地址；成功取得的句柄由本函数释放。
        if unsafe { OpenProcessToken(process, TOKEN_QUERY | TOKEN_DUPLICATE, &raw mut token) } == 0
        {
            fresh_environment_error(machine, "open_token", started);
            return Default::default();
        }
    }
    // SAFETY: block 是有效的输出地址；空 token 只生成系统级值。FALSE 不继承旧环境。
    let created = unsafe { CreateEnvironmentBlock(&raw mut block, token, 0) } != 0;
    if !created {
        fresh_environment_error(machine, "create_block", started);
    }
    if !token.is_null() {
        // SAFETY: token 是本函数独占的成功打开的句柄。
        unsafe { CloseHandle(token) };
    }
    if !created {
        return Default::default();
    }

    let mut values = std::array::from_fn(|_| None);
    let mut entry = block.cast::<u16>();
    // 系统返回以双 NUL 结束的 UTF-16 字符串表。遍历名称，只保留代理值。
    // SAFETY: 在整表终止符前，每个 entry 都指向一条有效的 NUL 结尾字符串。
    while unsafe { *entry } != 0 {
        let mut len = 0;
        // SAFETY: 当前条目有效且以 NUL 结束，遇到终止符即停止。
        while unsafe { *entry.wrapping_add(len) } != 0 {
            len += 1;
        }
        // SAFETY: 前一循环刚确认长度，且 `block` 尚未释放。
        let units = unsafe { std::slice::from_raw_parts(entry, len) };
        if let Some(separator) = units.iter().position(|unit| *unit == u16::from(b'=')) {
            if let Some(index) = PROXY_ENV_NAMES.iter().position(|name| {
                name.len() == separator
                    && name.bytes().zip(&units[..separator]).all(|(lower, &unit)| {
                        unit == u16::from(lower) || unit == u16::from(lower.to_ascii_uppercase())
                    })
            }) {
                values[index] = String::from_utf16(&units[separator + 1..]).ok();
            }
        }
        entry = entry.wrapping_add(len + 1);
    }
    // SAFETY: 成功取得的环境块由本函数独占，已复制要保留的值，不再借用内存。
    unsafe { DestroyEnvironmentBlock(block) };
    tracing::info!(
        event = "persisted_env_block_loaded",
        scope = if machine { "machine" } else { "user" },
        elapsed_ms = crate::logging::elapsed_ms(started),
        "已读取新终端的环境块"
    );
    values
}

#[cfg(windows)]
fn fresh_environment_error(machine: bool, stage: &'static str, started: std::time::Instant) {
    tracing::warn!(
        event = "persisted_env_block_failed",
        scope = if machine { "machine" } else { "user" },
        stage,
        status = std::io::Error::last_os_error().raw_os_error(),
        elapsed_ms = crate::logging::elapsed_ms(started),
        "无法读取新终端的环境块"
    );
}

#[cfg(windows)]
fn read_scope(registry: &RegistryApi, machine: bool, operation_id: &str) -> [EnvEntry<String>; 4] {
    let (root, subkey) = env_key_location(machine);
    let key = match open_scope(registry, machine, KEY_READ) {
        Ok(key) => key,
        Err(status) => {
            tracing::warn!(
                event = "persisted_env_read_failed",
                scope = if machine { "machine" } else { "user" },
                operation_id = %operation_id,
                root,
                subkey,
                view = DEFAULT_VIEW,
                stage = "open_key",
                status,
                state = registry_error_state(status),
                "打开持久环境变量注册表键失败"
            );
            return std::array::from_fn(|_| EnvEntry {
                unavailable: !matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND),
                ..EnvEntry::default()
            });
        }
    };
    let mut values = PROXY_ENV_NAMES.map(|name| read_value(&key, machine, name, operation_id));
    drop(key);
    let needs_expansion = values.iter().any(|result| {
        matches!(result, Ok(Some((_, REG_EXPAND_SZ))))
    });
    let mut expanded = if needs_expansion {
        (registry.fresh_environment)(machine)
    } else {
        Default::default()
    };
    std::array::from_fn(|index| match std::mem::replace(&mut values[index], Ok(None)) {
        Ok(Some((raw, REG_EXPAND_SZ))) => {
            let expanded = expanded[index].take().or_else(|| raw.is_empty().then(String::new));
            let name = PROXY_ENV_NAMES[index];
            tracing::info!(
                event = "persisted_env_expanded",
                operation_id,
                scope = if machine { "machine" } else { "user" },
                value_name = name,
                success = expanded.is_some(),
                endpoint = expanded.as_deref().map(|value| sanitized_value(name, value)),
                "读取新进程环境中的可展开代理值"
            );
            EnvEntry {
                raw: Some(raw),
                unavailable: expanded.is_none(),
                expanded,
            }
        }
        Ok(value) => EnvEntry::plain(value.map(|(raw, _)| raw)),
        Err(()) => EnvEntry {
            unavailable: true,
            ..EnvEntry::default()
        },
    })
}

#[cfg(windows)]
fn read_value(
    key: &RegistryKey<'_>,
    machine: bool,
    name: &str,
    operation_id: &str,
) -> Result<Option<(String, REG_VALUE_TYPE)>, ()> {
    // 解析前先进入逐值范围，失败事件也能带齐根键、子键、视图、值名与类型。
    let _scope = env_registry_scope(machine, name, "REG_SZ", operation_id);
    let started = std::time::Instant::now();
    let value_name = wide_null(name);
    let mut kind = 0;
    let mut size = 0;
    // SAFETY: 句柄及输出地址有效，空数据指针仅查询类型和长度。
    let status = unsafe {
        (key.api.query)(
            key.handle,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut kind,
            null_mut(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        read_value_completed(machine, name, "REG_SZ", status, "missing", started);
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        let state = registry_error_state(status);
        read_value_failed(machine, name, "REG_SZ", "size", status, state, started);
        return Err(());
    }
    let value_type = registry_type_name(kind);
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        read_value_failed(
            machine,
            name,
            value_type,
            "size",
            status,
            "type_mismatch",
            started,
        );
        return Ok(None);
    }
    if size % 2 != 0 {
        read_value_failed(
            machine,
            name,
            value_type,
            "size",
            ERROR_INVALID_DATA,
            "invalid_data",
            started,
        );
        return Err(());
    }
    let capacity = (size as usize / 2).max(1);
    let mut buffer = vec![0_u16; capacity];
    // SAFETY: 句柄及输出地址有效，缓冲区容量至少为首轮查询报告的字节数。
    let status = unsafe {
        (key.api.query)(
            key.handle,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        read_value_completed(machine, name, value_type, status, "missing", started);
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        let state = registry_error_state(status);
        read_value_failed(machine, name, value_type, "value", status, state, started);
        return Err(());
    }
    let value_type = registry_type_name(kind);
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        read_value_failed(
            machine,
            name,
            value_type,
            "value",
            status,
            "type_mismatch",
            started,
        );
        return Ok(None);
    }
    let Some(units) = (size % 2 == 0)
        .then_some(size as usize / 2)
        .and_then(|len| buffer.get(..len))
    else {
        read_value_failed(
            machine,
            name,
            value_type,
            "value",
            ERROR_INVALID_DATA,
            "invalid_data",
            started,
        );
        return Err(());
    };
    let Some(value) = decode_registry_value(status, kind, units) else {
        read_value_failed(
            machine,
            name,
            value_type,
            "value",
            ERROR_INVALID_DATA,
            "invalid_data",
            started,
        );
        return Err(());
    };
    let state = if value.is_empty() { "empty" } else { "present" };
    read_value_completed(machine, name, value_type, status, state, started);
    Ok(Some((value, kind)))
}

/// 注册表字符串值解码：只接受 REG_SZ/REG_EXPAND_SZ，截至首个 NUL。
#[cfg(windows)]
fn decode_registry_value(status: u32, kind: u32, buffer: &[u16]) -> Option<String> {
    if status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16(&buffer[..end]).ok()
}

#[cfg(windows)]
fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------- 规范化比较与期望值生成（PM-02/PM-04 纯函数） ----------

/// 逐项检查结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyCheck {
    Ok,
    Missing,
    Mismatch,
    Empty,
    Malformed,
    Adapted,
}

impl ProxyCheck {
    /// 页面状态文案。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "正常",
            Self::Missing => "未配置",
            Self::Mismatch => "不一致",
            Self::Empty => "空值",
            Self::Malformed => "格式错误",
            Self::Adapted => "已适配",
        }
    }
}

/// 把代理地址规范化为可比对键：scheme/主机小写、去尾点与括号、保留端口与 userinfo。
/// 解析不出主机端口或路径不是根路径时返回 `None`（格式错误）。
#[must_use]
pub fn normalize_proxy(value: &str) -> Option<String> {
    let raw = value.trim();
    let (scheme, rest) = raw.split_once("://").unwrap_or(("http", raw));
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(
        scheme.as_str(),
        "http" | "https" | "socks4" | "socks5" | "socks5h"
    ) {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let tail = &rest[authority_end..];
    if !tail.is_empty() && tail != "/" {
        return None;
    }
    let authority = &rest[..authority_end];
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    let (host, port) = crate::system_proxy::split_host_port(host_port)?;
    if port == Some(0) {
        return None;
    }
    // 方括号只包围 IPv6；裸多冒号地址必须整体有效，不能把末段猜成端口。
    if host_port.starts_with('[') || host.contains(':') {
        host.parse::<std::net::Ipv6Addr>().ok()?;
    } else if host.contains(['[', ']', '\\'])
        || host.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let userinfo = userinfo.map_or_else(String::new, |user| format!("{user}@"));
    Some(format!(
        "{scheme}://{userinfo}{host}:{}",
        port.map_or_else(String::new, |value| value.to_string())
    ))
}

/// 以期望值（系统代理端点）判定实际值。期望为 `None` 时实际有值即残留不一致。
#[must_use]
pub fn check_endpoint(desired: Option<&str>, actual: Option<&str>) -> ProxyCheck {
    match (desired, actual) {
        (None, None) => ProxyCheck::Ok,
        (None, Some(value)) => {
            if value.trim().is_empty() {
                ProxyCheck::Empty
            } else {
                ProxyCheck::Mismatch
            }
        }
        (Some(_), None) => ProxyCheck::Missing,
        (Some(expected), Some(value)) => {
            if value.trim().is_empty() {
                return ProxyCheck::Empty;
            }
            match normalize_proxy(value) {
                Some(actual_key)
                    if Some(actual_key.as_str()) == normalize_proxy(expected).as_deref() =>
                {
                    ProxyCheck::Ok
                }
                Some(_) => ProxyCheck::Mismatch,
                None => ProxyCheck::Malformed,
            }
        }
    }
}

#[derive(Default)]
struct NoProxyRules {
    all: bool,
    suffixes: BTreeSet<String>,
    networks: BTreeSet<(IpAddr, u8)>,
}

impl NoProxyRules {
    fn is_empty(&self) -> bool {
        !self.all && self.suffixes.is_empty() && self.networks.is_empty()
    }

    fn covers_suffix(&self, host: &str) -> bool {
        self.suffixes.contains(host) || self.covers_subdomain(host)
    }

    fn covers_subdomain(&self, host: &str) -> bool {
        host.match_indices('.')
            .any(|(index, _)| self.suffixes.contains(&host[index + 1..]))
    }

    fn covers_network(&self, (ip, bits): (IpAddr, u8)) -> bool {
        if bits == 0 {
            return self.networks.contains(&(ip, bits));
        }
        let (mut uncovered, end) = network_bounds(ip, bits);
        for &(base, prefix) in self.networks.range(..=(network_address(ip, end), u8::MAX)) {
            if prefix == 0 || base.is_ipv4() != ip.is_ipv4() {
                continue;
            }
            let (start, last) = network_bounds(base, prefix);
            if start > uncovered {
                return false;
            }
            if last >= end {
                return true;
            }
            if last >= uncovered {
                uncovered = last + 1;
            }
        }
        false
    }

    fn covers(&self, other: &Self) -> bool {
        self.all
            || (!other.all
                && other.networks.iter().all(|&net| self.covers_network(net))
                && other.suffixes.iter().all(|host| self.covers_suffix(host)))
    }

    fn curl_value(&self) -> String {
        if self.all {
            return "*".into();
        }
        let mut tokens = Vec::new();
        for host in &self.suffixes {
            if !self.covers_subdomain(host) {
                tokens.push(match host.as_str() {
                    "localhost" | "loopback" => host.clone(),
                    _ => format!(".{host}"),
                });
            }
        }
        for &(ip, bits) in &self.networks {
            if bits == address_bits(ip) {
                tokens.push(ip.to_string());
            } else {
                tokens.push(format!("{ip}/{bits}"));
            }
        }
        tokens.join(",")
    }
}

fn valid_dns_name(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn address_bits(address: IpAddr) -> u8 {
    if address.is_ipv4() {
        32
    } else {
        128
    }
}

fn network_bounds(address: IpAddr, prefix: u8) -> (u128, u128) {
    let bits = match address {
        IpAddr::V4(address) => u128::from(address.to_bits()),
        IpAddr::V6(address) => address.to_bits(),
    };
    let mask = (1_u128 << (address_bits(address) - prefix)) - 1;
    (bits & !mask, bits | mask)
}

fn network_address(family: IpAddr, bits: u128) -> IpAddr {
    if family.is_ipv4() {
        let bytes = bits.to_be_bytes();
        IpAddr::from([bytes[12], bytes[13], bytes[14], bytes[15]])
    } else {
        IpAddr::from(bits.to_be_bytes())
    }
}

fn insert_curl_token(rules: &mut NoProxyRules, token: &str) -> Option<()> {
    if let Some((address, bits)) = token.split_once('/') {
        if bits.is_empty() || !bits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let address: IpAddr = address.parse().ok()?;
        let bits: u8 = bits.parse().ok()?;
        if bits > address_bits(address) {
            return None;
        }
        // /0 仍保留原掩码；其余网络规范到首地址，才能按地址顺序合并相邻范围。
        let base = if bits == 0 {
            address
        } else {
            network_address(address, network_bounds(address, bits).0)
        };
        rules.networks.insert((base, bits));
    } else if let Ok(address) = token.parse::<IpAddr>() {
        rules.networks.insert((address, address_bits(address)));
    } else {
        let host = token.strip_prefix('.').unwrap_or(token);
        let host = host.strip_suffix('.').unwrap_or(host);
        if !valid_dns_name(host) {
            return None;
        }
        rules.suffixes.insert(host.to_ascii_lowercase());
    }
    Some(())
}

fn curl_no_proxy_rules(value: &str) -> Option<NoProxyRules> {
    let mut rules = NoProxyRules::default();
    if value == "*" {
        rules.all = true;
    } else {
        for item in value.split(',') {
            let token = item.trim_matches([' ', '\t']);
            if !token.is_empty() {
                insert_curl_token(&mut rules, token)?;
            }
        }
    }
    Some(rules)
}

fn decimal_octet(part: &str) -> Option<u8> {
    if (part.len() > 1 && part.starts_with('0')) || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

// 先按十进制文本前缀分出区间，再把每段拆成对齐的 CIDR。
// 例如 100.10* 命中第二段 10 和 100～109，不含 11 或 110。
fn insert_ipv4_pattern(rules: &mut NoProxyRules, entry: &str) -> Option<()> {
    let (prefix, tail) = entry.split_once('*')?;
    let (fixed, digits) = prefix.rsplit_once('.')?;
    if !matches!(tail, "" | ".*" | ".*.*") || entry.split('.').count() > 4 {
        return None;
    }
    let mut bytes = [0_u8; 4];
    let mut index = 0;
    for part in fixed.split('.') {
        bytes[index] = decimal_octet(part)?;
        index += 1;
    }
    let bits = u8::try_from(index * 8).ok()?;
    if digits.is_empty() {
        rules.networks.insert((IpAddr::from(bytes), bits));
        return Some(());
    }
    if !tail.is_empty() {
        return None;
    }
    let mut first = u16::from(decimal_octet(digits)?);
    let mut last = first;
    while first <= 255 {
        let mut start = first;
        let end = last.min(255);
        while start <= end {
            let shift = start.trailing_zeros().min((end - start + 1).ilog2());
            bytes[index] = u8::try_from(start).ok()?;
            rules
                .networks
                .insert((IpAddr::from(bytes), bits + 8 - u8::try_from(shift).ok()?));
            start += 1 << shift;
        }
        if first == 0 {
            break;
        }
        first *= 10;
        last = last * 10 + 9;
    }
    Some(())
}

fn windows_no_proxy_rules(proxy: &SystemProxy) -> (NoProxyRules, Vec<String>) {
    let mut rules = NoProxyRules::default();
    let mut notes = Vec::new();
    let mut approximated = Vec::new();
    let mut windows_only = Vec::new();
    let mut local = false;
    let mut no_loopback = false;
    for entry in proxy.bypass_entries() {
        if entry == "*" {
            rules.all = true;
            return (rules, Vec::new());
        }
        if entry == "<local>" {
            local = true;
            continue;
        }
        if entry == "<-loopback>" {
            no_loopback = true;
            continue;
        }
        let host = entry
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(entry);
        if let Ok(address) = host.parse::<IpAddr>() {
            rules.networks.insert((address, address_bits(address)));
            continue;
        }
        if insert_ipv4_pattern(&mut rules, entry).is_some() {
            continue;
        }
        // 仅保留完整域名边界。不能把 *-dev.example.com 放宽为整个 example.com。
        let standard = entry.strip_prefix("*.");
        let host = standard
            .or_else(|| entry.strip_prefix('*'))
            .unwrap_or(entry)
            .trim_end_matches('.');
        if valid_dns_name(host)
            && (standard.is_some()
                || host.contains('.')
                || matches!(host, "localhost" | "loopback"))
            && host
                .rsplit('.')
                .next()
                .is_some_and(|s| s.bytes().any(|b| b.is_ascii_alphabetic()))
        {
            rules.suffixes.insert(host.to_owned());
            if standard.is_none() {
                approximated.push(entry);
            }
        } else {
            windows_only.push(entry);
        }
    }
    if local {
        rules
            .suffixes
            .extend(["localhost".into(), "loopback".into()]);
        if no_loopback {
            notes.push(
                "Windows 指定了 <-loopback>，NO_PROXY 不为 <local> 补入回环地址，保留简单主机名 localhost、loopback。".into(),
            );
        } else {
            rules.networks.insert((IpAddr::from([127, 0, 0, 1]), 32));
            rules
                .networks
                .insert((IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 128));
            notes.push("NO_PROXY 将 <local> 适配为 localhost、loopback、127.0.0.1 和 ::1，不能涵盖所有内网短主机名。".into());
        }
    } else if no_loopback {
        notes.push("Windows 指定了 <-loopback>，NO_PROXY 不自动补入回环地址。".into());
    }
    if !approximated.is_empty() {
        notes.push(format!(
            "命令行按完整域名及其子域匹配，不匹配同名片段：{}",
            approximated.join(";")
        ));
    }
    if !windows_only.is_empty() {
        notes.push(format!(
            "以下规则仅在 Windows 中生效，未写入 NO_PROXY：{}",
            windows_only.join(";")
        ));
    }
    (rules, notes)
}

pub struct NoProxyPlan {
    pub check: ProxyCheck,
    /// None 表示无需写入；空串表示清除旧例外。
    pub replacement: Option<String>,
    pub notes: Vec<String>,
}

/// PM-02/04：旧值只参与比较，不参与构造覆盖值。
#[must_use]
pub fn plan_no_proxy(
    proxy: &SystemProxy,
    actual: Option<&str>,
    center: Option<IpAddr>,
) -> NoProxyPlan {
    let (mut wanted, mut notes) = windows_no_proxy_rules(proxy);
    let fallback = center.filter(|_| wanted.is_empty() && notes.is_empty());
    if let Some(ip) = fallback {
        wanted.networks.insert((ip, address_bits(ip)));
    }
    let raw = actual.unwrap_or_default();
    let current = curl_no_proxy_rules(raw);
    let equivalent = current
        .as_ref()
        .is_some_and(|rules| rules.covers(&wanted) && wanted.covers(rules));
    let check = if current.is_none() {
        ProxyCheck::Malformed
    } else if equivalent && !notes.is_empty() {
        ProxyCheck::Adapted
    } else if equivalent {
        ProxyCheck::Ok
    } else if actual.is_none() {
        ProxyCheck::Missing
    } else if raw.trim().is_empty() {
        ProxyCheck::Empty
    } else {
        ProxyCheck::Mismatch
    };
    if let Some(ip) = fallback.filter(|_| !equivalent) {
        notes.push(format!(
            "Windows 例外列表为空，默认直连 CodeAgent 中心 {ip}（所有端口）。"
        ));
    }
    NoProxyPlan {
        check,
        replacement: (!equivalent).then(|| wanted.curl_value()),
        notes,
    }
}

#[cfg(all(test, windows))]
mod tests_registry;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_proxy::SystemProxy;

    fn system(server: &str, bypass: Option<&str>) -> SystemProxy {
        SystemProxy::from_registry_values(1, Some(server), bypass)
    }

    fn check_no_proxy(proxy: &SystemProxy, value: Option<&str>) -> ProxyCheck {
        plan_no_proxy(proxy, value, None).check
    }

    #[test]
    fn explicit_loopback_opt_out_only_removes_loopback_addresses() {
        for list in ["<local>;<-loopback>;10.*", "<-loopback>;10.*;<local>"] {
            let proxy = system("proxy:80", Some(list));
            let plan = plan_no_proxy(&proxy, Some("localhost,::1"), None);
            assert_eq!(
                plan.replacement.as_deref(),
                Some("localhost,loopback,10.0.0.0/8")
            );
            assert!(plan.notes.iter().any(|note| note.contains("<-loopback>")));
            assert_eq!(
                proxy.endpoint_for_url("https://127.0.0.1/").as_deref(),
                Some("http://proxy:80")
            );
            assert_eq!(proxy.endpoint_for_url("http://localhost/"), None);
            assert_eq!(proxy.endpoint_for_url("http://loopback/"), None);
        }
        let loopback_only = system("proxy:80", Some("<-loopback>;10.*"));
        let plan = plan_no_proxy(&loopback_only, None, None);
        assert_eq!(plan.replacement.as_deref(), Some("10.0.0.0/8"));
        assert!(plan.notes.iter().any(|note| note.contains("不自动补入")));
        assert_eq!(
            loopback_only.endpoint_for_url("https://127.0.0.1/").as_deref(),
            Some("http://proxy:80")
        );
    }

    #[test]
    fn local_only_conversion_matches_system_proxy_loopback_routes() {
        let proxy = system("proxy:80", Some("<local>"));
        let value = plan_no_proxy(&proxy, None, None).replacement.unwrap();
        assert_eq!(value, "localhost,loopback,127.0.0.1,::1");
        for url in [
            "http://localhost/",
            "http://loopback/",
            "http://127.0.0.1/",
            "https://[::1]/",
        ] {
            assert_eq!(proxy.endpoint_for_url(url), None, "{url}");
        }
    }

    #[test]
    fn diagnostic_values_preserve_non_secret_proxy_and_no_proxy_configuration() {
        assert_eq!(
            sanitized_value("no_proxy", ".corp.example, 127.0.0.1, 10.0.0.0/8"),
            ".corp.example,127.0.0.1,10.0.0.0/8"
        );
        assert_eq!(
            sanitized_value(
                "http_proxy",
                "http://user:password@proxy.example:8080/?token=secret"
            ),
            "http://proxy.example:8080"
        );
        assert_eq!(
            sanitized_value("http_proxy", "proxy.example:8080"),
            "http://proxy.example:8080"
        );
        assert_eq!(sanitized_value("https_proxy", ""), "");
        let no_proxy = sanitized_value(
            "no_proxy",
            "user:password@proxy.example,*.corp.example,password=value",
        );
        for secret in ["user", "password", "value"] {
            assert!(!no_proxy.contains(secret), "{no_proxy}");
        }
        assert!(no_proxy.contains("proxy.example"));
        assert!(no_proxy.contains("*.corp.example"));
        assert_eq!(
            sanitized_value(
                "http_proxy",
                "http://bad-user:bad-password/continued@proxy.invalid:8080"
            ),
            "[invalid_endpoint]"
        );
    }

    #[test]
    fn decimal_prefix_ranges_match_windows_routes_including_neighboring_addresses() {
        for (pattern, prefix, tail) in [
            ("100.10*", "100.", ".1.2"),
            ("100.11*", "100.", ".1.2"),
            ("100.7*", "100.", ".1.2"),
            ("100.8*", "100.", ".1.2"),
            ("100.9*", "100.", ".1.2"),
            ("127.0.0.1*", "127.0.0.", ""),
            ("172.16.25*", "172.16.", ".1"),
            ("10.0*", "10.", ".1.2"),
        ] {
            let proxy = system("proxy:80", Some(pattern));
            let value = plan_no_proxy(&proxy, None, None).replacement.unwrap();
            let cli = curl_no_proxy_rules(&value).unwrap();
            for octet in 0..=255 {
                let host = format!("{prefix}{octet}{tail}");
                let address = host.parse().unwrap();
                assert_eq!(
                    cli.covers_network((address, 32)),
                    proxy
                        .endpoint_for_url(&format!("https://{host}/"))
                        .is_none(),
                    "{pattern} -> {value}：{host}"
                );
            }
            assert!(!cli.covers_network((IpAddr::from([101, 100, 1, 2]), 32)));
            assert!(plan_no_proxy(&proxy, Some(&value), None)
                .replacement
                .is_none());
        }
    }

    #[test]
    fn windows_list_replaces_invalid_values_and_out_of_scope_bypasses() {
        let proxy = system("proxy:80", Some("*.corp.example;100.10*;127.0.0.1;<local>"));
        let center = Some(IpAddr::from([10, 242, 201, 214]));
        for value in [
            "*.corp.example,100.10*,localhost,::1,10.242.201.214",
            "*.corp.example;127.0.0.1",
            "*,.example",
            "10.0.0.0/45",
            "*",
            "10.242.201.0/24",
            ".corp.example,127.0.0.1,.extra.example",
        ] {
            let plan = plan_no_proxy(&proxy, Some(value), center);
            assert_eq!(
                plan.replacement.as_deref(),
                Some(".corp.example,localhost,loopback,100.10.0.0/16,100.100.0.0/14,100.104.0.0/14,100.108.0.0/15,127.0.0.1,::1"),
                "{value}"
            );
            assert!(plan.notes.iter().any(|s| s.contains("<local>")));
            let refreshed = plan_no_proxy(&proxy, plan.replacement.as_deref(), center);
            assert_eq!(refreshed.check, ProxyCheck::Adapted);
            assert!(refreshed.replacement.is_none());
        }
    }

    #[test]
    fn only_empty_windows_list_uses_the_center_fallback() {
        let center = Some(IpAddr::from([10, 242, 201, 214]));
        let proxy = system("proxy:80", None);
        for value in [None, Some("10.242.201.0/24"), Some("*"), Some("localhost")] {
            let plan = plan_no_proxy(&proxy, value, center);
            assert_eq!(plan.replacement.as_deref(), Some("10.242.201.214"));
            assert!(plan.notes.iter().any(|s| s.contains("所有端口")));
        }
        for value in ["10.242.201.214", "10.242.201.214/32"] {
            let plan = plan_no_proxy(&proxy, Some(value), center);
            assert_eq!(plan.check, ProxyCheck::Ok);
            assert!(plan.replacement.is_none());
        }
        let windows = system("proxy:80", Some("*.corp.example;127.0.0.1"));
        let cli = "127.0.0.1,.CORP.example,.corp.example";
        assert_eq!(
            plan_no_proxy(&windows, Some(cli), center).check,
            ProxyCheck::Ok
        );
        let extra = plan_no_proxy(
            &windows,
            Some("127.0.0.1,.corp.example,10.242.201.214"),
            center,
        );
        assert_eq!(extra.check, ProxyCheck::Mismatch);
        assert_eq!(
            extra.replacement.as_deref(),
            Some(".corp.example,127.0.0.1")
        );
        let ranges = system(
            "proxy:80",
            Some("10.*;172.16.*.*;192.168.2.*;100.10*;10.*.3.*"),
        );
        let partial = plan_no_proxy(&ranges, Some("::1"), center);
        assert_eq!(partial.check, ProxyCheck::Mismatch);
        assert_eq!(
            partial.replacement.as_deref(),
            Some("10.0.0.0/8,100.10.0.0/16,100.100.0.0/14,100.104.0.0/14,100.108.0.0/15,172.16.0.0/16,192.168.2.0/24")
        );
        assert!(
            plan_no_proxy(&ranges, partial.replacement.as_deref(), center)
                .replacement
                .is_none()
        );
    }

    // 覆盖 PM-03：合并顺序（用户覆盖系统）与大小写不敏感名称。
    #[test]
    fn persisted_merge_user_overrides_machine_case_insensitive() {
        let env = PersistedEnv {
            machine: [
                Some("http://old:8080".into()),
                None,
                Some("socks5://old:1080".into()),
                None,
            ].map(EnvEntry::plain),
            user: [
                Some("http://new:8080".into()),
                None,
                None,
                Some(".corp.example".into()),
            ].map(EnvEntry::plain),
        };
        let http = env.effective("HTTP_PROXY").expect("应有 http 生效值");
        assert_eq!(http.value, "http://new:8080");
        assert!(http.from_user);
        let all = env.effective("all_proxy").expect("应有 all 生效值");
        assert_eq!(all.value, "socks5://old:1080");
        assert!(!all.from_user);
        assert_eq!(env.effective("https_proxy"), None);
        assert_eq!(env.machine_value("http_proxy"), Some("http://old:8080"));
    }

    // 覆盖 PM-02：地址规范化、缺失/不一致/空值/格式错误四态。
    #[test]
    fn endpoint_check_states() {
        let desired = Some("http://127.0.0.1:7890");
        assert_eq!(check_endpoint(desired, None), ProxyCheck::Missing);
        assert_eq!(check_endpoint(desired, Some("")), ProxyCheck::Empty);
        assert_eq!(
            check_endpoint(desired, Some("127.0.0.1:7890")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_endpoint(desired, Some("http://127.0.0.1:7890/path")),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_endpoint(desired, Some("http://127.0.0.1:9999")),
            ProxyCheck::Mismatch
        );
        assert_eq!(
            check_endpoint(desired, Some("HTTP://LOCALHOST:7890/")),
            ProxyCheck::Mismatch
        );
        assert_eq!(
            check_endpoint(desired, Some("http://127.0.0.1:7890")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_endpoint(None, Some("http://127.0.0.1:7890")),
            ProxyCheck::Mismatch
        );
        assert_eq!(check_endpoint(None, None), ProxyCheck::Ok);
    }

    // PM-02：域后缀大小写不敏感，拒绝端口及非 curl 分隔符。
    #[test]
    fn no_proxy_semantic_equivalence() {
        let proxy = system("127.0.0.1:7890", Some("*.corp.example"));
        assert_eq!(
            check_no_proxy(&proxy, Some(".corp.example")),
            ProxyCheck::Ok
        );
        assert_eq!(check_no_proxy(&proxy, Some("corp.example")), ProxyCheck::Ok);
        assert_eq!(
            check_no_proxy(&proxy, Some(".CORP.example., git.corp.example")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("git.corp.example")),
            ProxyCheck::Mismatch
        );
        for malformed in [
            "corp.example:8080",
            "corp.example;.other",
            "corp.example .other",
        ] {
            assert_eq!(
                check_no_proxy(&proxy, Some(malformed)),
                ProxyCheck::Malformed
            );
        }
        assert_eq!(check_no_proxy(&proxy, None), ProxyCheck::Missing);
        assert_eq!(check_no_proxy(&proxy, Some("")), ProxyCheck::Empty);
        let bare = system("127.0.0.1:7890", None);
        assert_eq!(check_no_proxy(&bare, None), ProxyCheck::Ok);
        assert_eq!(check_no_proxy(&bare, Some("")), ProxyCheck::Ok);
        assert!(plan_no_proxy(&bare, None, None).replacement.is_none());
    }

    #[test]
    fn approximations_keep_dns_boundaries_and_do_not_bypass_a_parent_domain() {
        let proxy = system(
            "proxy:80",
            Some(concat!(
                "his.example;*paper.corp.example;*.exact.example;*-dev.cloud.example;",
                "*.chip.*;wo-dr*.dbank.example;test.*.console.example;host.example:443;<local>"
            )),
        );
        let plan = plan_no_proxy(&proxy, None, None);
        let value = plan.replacement.unwrap();
        let cli = curl_no_proxy_rules(&value).unwrap();
        for host in [
            "his.example",
            "paper.corp.example",
            "sub.paper.corp.example",
            "site.exact.example",
            "localhost",
            "loopback",
        ] {
            assert!(cli.covers_suffix(host), "{host}");
            assert!(proxy
                .endpoint_for_url(&format!("https://{host}/"))
                .is_none());
        }
        for host in [
            "other.cloud.example",
            "dbank.example",
            "test.console.example",
            "notpaper.corp.example",
            "host.example",
            "corp.example",
        ] {
            assert!(!cli.covers_suffix(host), "{host}");
        }
        assert!(cli.covers_network((IpAddr::from([127, 0, 0, 1]), 32)));
        assert!(cli.covers_network(("::1".parse().unwrap(), 128)));
        let synced = plan_no_proxy(&proxy, Some(&value), None);
        assert_eq!(synced.check, ProxyCheck::Adapted);
        assert!(synced.replacement.is_none());
        assert!(synced.notes.iter().any(|note| note.contains("*.chip.*")));
        assert_eq!(
            check_no_proxy(&proxy, Some("*.old.example")),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("localhost")),
            ProxyCheck::Mismatch
        );
    }

    // PM-04：Windows 全通配覆盖其他规则，curl 只把独立的 `*` 识别为全通配。
    #[test]
    fn proxy_bypass_preserves_all_hosts() {
        let proxy = system("127.0.0.1:7890", Some("<local>;*;a*b.example"));
        assert_eq!(
            plan_no_proxy(&proxy, None, None).replacement.as_deref(),
            Some("*")
        );
        assert_eq!(check_no_proxy(&proxy, Some("*")), ProxyCheck::Ok);
        assert_eq!(
            check_no_proxy(&proxy, Some("*,.example")),
            ProxyCheck::Malformed
        );
        assert_eq!(check_no_proxy(&proxy, Some(" * ")), ProxyCheck::Malformed);
    }

    // PM-04：精确 IP 写裸地址，兼容旧的 /32。
    #[test]
    fn desired_env_generation() {
        let proxy = system("127.0.0.1:7890", Some("10.0.0.5;[2001:db8::1]"));
        assert_eq!(
            plan_no_proxy(&proxy, None, None).replacement.as_deref(),
            Some("10.0.0.5,2001:db8::1")
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("2001:0DB8:0:0::1,10.0.0.5/32")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("2001:db8::1,10.0.0.5")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("[2001:db8::1]:8080,10.0.0.5/32")),
            ProxyCheck::Malformed
        );
    }

    #[test]
    fn proxy_check_labels_cover_every_state() {
        assert_eq!(ProxyCheck::Ok.label(), "正常");
        assert_eq!(ProxyCheck::Missing.label(), "未配置");
        assert_eq!(ProxyCheck::Mismatch.label(), "不一致");
        assert_eq!(ProxyCheck::Empty.label(), "空值");
        assert_eq!(ProxyCheck::Malformed.label(), "格式错误");
        assert_eq!(ProxyCheck::Adapted.label(), "已适配");
    }

    #[test]
    fn normalize_proxy_covers_authority_forms_and_rejections() {
        assert_eq!(
            normalize_proxy("HTTP://User@EXAMPLE.com.:8080/"),
            Some("http://User@example.com:8080".to_string())
        );
        assert_eq!(
            normalize_proxy("socks5://[2001:DB8::1]:1080"),
            Some("socks5://2001:db8::1:1080".to_string())
        );
        assert_eq!(normalize_proxy("http://h"), Some("http://h:".to_string()));
        assert_eq!(
            normalize_proxy("http://2001:db8::1"),
            Some("http://2001:db8::1:".to_string())
        );
        assert_eq!(normalize_proxy("h:8080").as_deref(), Some("http://h:8080"));
        for invalid in [
            "ftp://h:21",
            "http://h:8080/path",
            "http://h:8080?query",
            "http://h:port",
            "http://h:",
            "http://[::1",
            "http://[::1]x",
            "http://[::1]:port",
            "[proxy]:8080",
            "[127.0.0.1]:8080",
            "proxy]:8080",
            "host:8080:9090",
            "http://2001:db8:::1",
            "http://[::1]:65536",
            "http://[::1]:+80",
            "proxy:+80",
            "proxy:0",
            "http://:8080",
            "http://h ost:8080",
            "http://",
        ] {
            assert_eq!(normalize_proxy(invalid), None, "应拒绝：{invalid}");
        }
    }

    #[test]
    fn endpoint_check_empty_and_unparseable_desired_states() {
        assert_eq!(check_endpoint(None, Some(" ")), ProxyCheck::Empty);
        assert_eq!(
            check_endpoint(Some("garbage"), Some("http://h:1")),
            ProxyCheck::Mismatch,
            "期望值不可解析、实际可解析时不是格式错误而是不一致"
        );
        assert_eq!(
            check_endpoint(Some("http://h:1"), Some("ftp://h:21")),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_endpoint(Some("socks5://H:1080"), Some("SOCKS5://h:1080/")),
            ProxyCheck::Ok
        );
    }

    #[test]
    fn endpoint_for_scheme_fallback_orders() {
        let disabled = SystemProxy::default();
        assert_eq!(disabled.proxy_for_scheme("https"), None);
        let all = system("http=h1:80;https=h2:443;socks=h3:1080", None);
        assert_eq!(
            all.proxy_for_scheme("HTTPS"),
            Some("http://h2:443")
        );
        assert_eq!(
            all.proxy_for_scheme("http"),
            Some("http://h1:80")
        );
        let socks_https = system("https=h2:443;socks=h3:1080", None);
        assert_eq!(
            socks_https.proxy_for_scheme("http"),
            Some("socks5://h3:1080"),
            "http 目标其次选 socks，最后才选 https"
        );
        let socks_http = system("http=h1:80;socks=h3:1080", None);
        assert_eq!(
            socks_http.proxy_for_scheme("https"),
            Some("socks5://h3:1080")
        );
        let https_only = system("https=h2:443", None);
        assert_eq!(
            https_only.proxy_for_scheme("gopher"),
            None,
            "非 HTTP(S) 不适用此代理"
        );
    }

    #[test]
    fn persisted_accessors_handle_unknown_and_user_scopes() {
        let env = PersistedEnv {
            machine: [Some("m-http".into()), None, None, None].map(EnvEntry::plain),
            user: [None, Some("u-https".into()), None, None].map(EnvEntry::plain),
        };
        assert_eq!(env.user_value("https_proxy"), Some("u-https"));
        assert_eq!(env.user_value("HTTPS_PROXY"), Some("u-https"));
        assert_eq!(env.user_value("http_proxy"), None);
        assert_eq!(env.machine_value("https_proxy"), None);
        assert_eq!(env.machine_value("unknown"), None);
        assert_eq!(env.user_value("unknown"), None);
        assert_eq!(env.effective("unknown"), None);
        assert_eq!(
            env.effective("http_proxy")
                .map(|value| (value.value, value.from_user)),
            Some(("m-http", false))
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn write_user_proxy_var_rejects_unknown_names_without_touching_registry() {
        assert!(write_user_proxy_var("PATH", Some("x")).is_err());
        assert!(write_user_proxy_var("http_proxy ", None).is_err());
        assert!(write_user_proxy_var("", Some("x")).is_err());
    }

    #[test]
    fn curl_cidr_comparison_covers_adjacent_prefixes_without_accepting_gaps() {
        let proxy = system("proxy:8080", Some("192.168.*"));
        assert_eq!(
            check_no_proxy(&proxy, Some("192.168.128.0/17,192.168.0.0/17")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("192.168.0.0/17,192.168.192.0/18")),
            ProxyCheck::Mismatch
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("192.168.0.0/17,192.168.128.0/17,192.169.0.0/16")),
            ProxyCheck::Mismatch
        );
    }

    #[test]
    fn curl_cidr_tokens_validate_masks_and_addresses() {
        let proxy = system("127.0.0.1:7890", Some("*.corp.example"));
        for malformed in [
            "10.0.0.0/x",
            "10.0.0.0/",
            "999.0.0.0/24",
            "10.0.0.0/33",
            "2001:db8::1/129",
            "10.0.0.0/999999999999999999999",
        ] {
            assert_eq!(
                check_no_proxy(&proxy, Some(malformed)),
                ProxyCheck::Malformed,
                "应拒绝掩码：{malformed}"
            );
        }
        let ip_proxy = system("127.0.0.1:7890", Some("10.0.0.0"));
        assert_eq!(
            check_no_proxy(&ip_proxy, Some("10.0.0.0/32")),
            ProxyCheck::Ok
        );
        assert_eq!(
            check_no_proxy(&ip_proxy, Some("10.0.0.0/0")),
            ProxyCheck::Mismatch
        );
    }

    #[test]
    fn curl_domain_tokens_validate_dns_names() {
        let proxy = system("127.0.0.1:7890", Some("*.corp.example"));
        let long_label = "a".repeat(64);
        let long_total = [
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(63),
        ]
        .join(".");
        for malformed in [
            "-bad.example",
            "bad-.example",
            "a..b",
            "bad_name.example",
            "bad!.example",
        ] {
            assert_eq!(
                check_no_proxy(&proxy, Some(malformed)),
                ProxyCheck::Malformed,
                "应拒绝域名：{malformed}"
            );
        }
        assert_eq!(
            check_no_proxy(&proxy, Some(&long_label)),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_no_proxy(&proxy, Some(&long_total)),
            ProxyCheck::Malformed
        );
        assert_eq!(
            check_no_proxy(&proxy, Some("\t.corp.example\t,,")),
            ProxyCheck::Ok,
            "制表符与空条目按 curl 规则忽略"
        );
    }

    #[test]
    fn windows_suffix_rules_reject_numeric_tails_and_deduplicate_nested() {
        let numeric_tail = system("127.0.0.1:7890", Some("*.example.123"));
        assert_eq!(
            check_no_proxy(&numeric_tail, Some(".example.123")),
            ProxyCheck::Mismatch
        );
        let nested = system("127.0.0.1:7890", Some("*.example;*.corp.example"));
        assert_eq!(
            plan_no_proxy(&nested, None, None).replacement.as_deref(),
            Some(".example")
        );
        let trailing_dot = system("127.0.0.1:7890", Some("*.corp.example."));
        assert_eq!(
            check_no_proxy(&trailing_dot, Some(".corp.example")),
            ProxyCheck::Ok
        );
        let ipv6_bare = system("127.0.0.1:7890", Some("::1"));
        assert_eq!(
            plan_no_proxy(&ipv6_bare, None, None).replacement.as_deref(),
            Some("::1")
        );
        assert_eq!(check_no_proxy(&ipv6_bare, Some("::1")), ProxyCheck::Ok);
    }

    #[cfg(windows)]
    #[test]
    fn registry_value_decoding_checks_kind_status_and_terminator() {
        use windows_sys::Win32::System::Registry::{REG_BINARY, REG_EXPAND_SZ, REG_SZ};
        let units = |text: &str| {
            text.encode_utf16()
                .chain(Some(0))
                .chain(Some(b'x' as u16))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            decode_registry_value(0, REG_SZ, &units("value")),
            Some("value".to_string())
        );
        assert_eq!(
            decode_registry_value(0, REG_EXPAND_SZ, &units("expanded")),
            Some("expanded".to_string())
        );
        assert_eq!(decode_registry_value(0, REG_BINARY, &units("value")), None);
        assert_eq!(decode_registry_value(2, REG_SZ, &units("value")), None);
        assert_eq!(decode_registry_value(0, REG_SZ, &[]), Some(String::new()));
        let unterminated: Vec<u16> = "tail".encode_utf16().collect();
        assert_eq!(
            decode_registry_value(0, REG_SZ, &unterminated),
            Some("tail".to_string())
        );
        assert_eq!(wide_null("v"), vec![b'v' as u16, 0]);
    }

    #[test]
    fn no_proxy_all_wildcard_must_match_exactly() {
        let all = system("127.0.0.1:7890", Some("*"));
        assert_eq!(check_no_proxy(&all, Some(".example")), ProxyCheck::Mismatch);
        let scoped = system("127.0.0.1:7890", Some("*.example"));
        assert_eq!(check_no_proxy(&scoped, Some("*")), ProxyCheck::Mismatch);
    }
}
