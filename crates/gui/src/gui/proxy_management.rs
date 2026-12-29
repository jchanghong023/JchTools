//! 代理管理（PM-01～PM-08）：三处配置查看、系统代理开启时的一致性判定、
//! 用户级环境变量与全局 Git 代理的直接配置、双路径延迟测试。仅 Windows 注册。
use super::{AppWindow, ComponentHandle, PageKey};
use jchtools_foundation::{
    logging,
    proxy_config::{self, EnvEntry, PersistedEnv, ProxyCheck, PROXY_ENV_NAMES},
    system_proxy::{self, ReadStatus, SystemProxy},
};
use std::{
    ffi::OsString,
    io,
    path::Path,
    process::{Command, Output},
    sync::{Arc, Mutex},
};

mod git;
mod latency;

const TEST_RUNNING: &str = "测试中…";
const SYSTEM_PROXY_NO_ENDPOINT: &str = "系统代理已开启，但没有有效的代理地址";

#[derive(Default)]
struct EnvRow {
    value: String,
    source: String,
    status: EnvStatus,
}

#[derive(Clone, Copy, Default)]
enum EnvStatus {
    #[default]
    DisplayOnly,
    InvalidSystemEndpoint,
    Unavailable,
    Checked(ProxyCheck),
}

impl EnvStatus {
    fn label(self) -> &'static str {
        match self {
            Self::DisplayOnly => "只显示",
            Self::InvalidSystemEndpoint => "系统端点无效",
            Self::Unavailable => "无法确认",
            Self::Checked(check) => check.label(),
        }
    }

    fn bad(self) -> bool {
        !matches!(
            self,
            Self::DisplayOnly | Self::Checked(ProxyCheck::Ok | ProxyCheck::Adapted)
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
struct SyncChange {
    name: &'static str,
    old_user: Option<String>,
    machine_value: Option<String>,
    expanded: Option<String>,
    new_value: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct EnvPlan {
    sync_available: bool,
    changes: Vec<SyncChange>,
    notes: Vec<String>,
    basis: Option<SyncBasis>,
}

#[derive(Clone, PartialEq, Eq)]
struct SyncBasis {
    proxy: SystemProxy,
    user: [EnvEntry<String>; 4],
    machine: [EnvEntry<String>; 4],
}

impl SyncBasis {
    fn matches(&self, proxy: &SystemProxy, persisted: EnvValues<'_>) -> bool {
        &self.proxy == proxy
            && self.user.each_ref().map(EnvEntry::borrowed) == persisted.user
            && self.machine.each_ref().map(EnvEntry::borrowed) == persisted.machine
    }
}

struct Snapshot {
    conclusion: String,
    system_state: &'static str,
    sync_available: bool,
    has_issues: bool,
    system_http: String,
    system_https: String,
    system_socks: String,
    system_bypass: String,
    env_rows: [EnvRow; 4],
    process_note: String,
    env_plan: EnvPlan,
    git_found: bool,
    git_editable: bool,
    git_effective: String,
    git_input: String,
    git_system_available: bool,
    git_note: String,
    repo_result: String,
}

struct RunningTest {
    batch: Arc<latency::ProbeBatch>,
    completed: u8,
    cancelled: bool,
}

#[derive(Default)]
struct Shared {
    last_plan: Mutex<EnvPlan>,
    last_git_input: Mutex<SharedString>,
    testing: Mutex<Option<RunningTest>>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(test) = self.testing.get_mut().unwrap().take() {
            test.batch.cancel();
        }
    }
}

fn display_value(value: Option<&str>) -> String {
    match value {
        None => "（未设置）".to_owned(),
        Some("") => "（已设置为空）".to_owned(),
        Some(text) => text.to_owned(),
    }
}

#[derive(Clone, Copy)]
struct EnvValues<'a> {
    user: [EnvEntry<&'a str>; 4],
    machine: [EnvEntry<&'a str>; 4],
}

impl<'a> From<&'a PersistedEnv> for EnvValues<'a> {
    fn from(persisted: &'a PersistedEnv) -> Self {
        Self {
            user: PROXY_ENV_NAMES.map(|name| persisted.user(name)),
            machine: PROXY_ENV_NAMES.map(|name| persisted.machine(name)),
        }
    }
}

impl<'a> EnvValues<'a> {
    fn effective(self, index: usize) -> EnvEntry<&'a str> {
        let user = self.user[index];
        if user.unavailable || user.raw.is_some() {
            user
        } else {
            self.machine[index]
        }
    }
}

trait EnvSnapshot {
    fn values(&self) -> EnvValues<'_>;
}

impl EnvSnapshot for PersistedEnv {
    fn values(&self) -> EnvValues<'_> {
        self.into()
    }
}

impl EnvSnapshot for EnvValues<'_> {
    fn values(&self) -> EnvValues<'_> {
        *self
    }
}

trait ProxySource {
    fn system(&self) -> SystemProxy;
    fn persisted(&self) -> impl EnvSnapshot;
    fn git(&self) -> Result<git::Git<impl Fn(&mut Command) -> io::Result<Output> + '_>, String>;
    fn process_value(&self, name: &str) -> Option<OsString>;
    fn write_user(&self, name: &str, value: Option<&str>) -> Result<(), String>;
}

struct WindowsProxySource;

impl ProxySource for WindowsProxySource {
    fn system(&self) -> SystemProxy {
        system_proxy::read()
    }

    fn persisted(&self) -> impl EnvSnapshot {
        PersistedEnv::read()
    }

    fn git(&self) -> Result<git::Git<impl Fn(&mut Command) -> io::Result<Output> + '_>, String> {
        git::Git::find()
    }

    fn process_value(&self, name: &str) -> Option<OsString> {
        logging::environment_var(name)
    }

    fn write_user(&self, name: &str, value: Option<&str>) -> Result<(), String> {
        proxy_config::write_user_proxy_var(name, value)
    }
}

// 系统选路保留的地址不一定能转换成命令行代理，例如端口不是数字。
fn has_sync_endpoint(proxy: &SystemProxy) -> bool {
    system_readable(proxy)
        && [proxy.proxy_for_scheme("http"), proxy.proxy_for_scheme("https")]
            .into_iter()
            .flatten()
            .any(|value| proxy_config::normalize_proxy(value).is_some())
}

fn system_readable(proxy: &SystemProxy) -> bool {
    proxy.enable_read_status() != ReadStatus::Unavailable
        && (!proxy.manual_proxy_enabled() || proxy.server_read_status() != ReadStatus::Unavailable)
}

fn display_env(entry: EnvEntry<&str>) -> String {
    let raw = display_value(entry.raw);
    if entry.unavailable {
        entry.raw.map_or_else(
            || "（无法读取）".to_owned(),
            |_| format!("{raw}（展开失败）"),
        )
    } else if let Some(expanded) = entry.expanded {
        format!("{raw}（展开为 {}）", display_value(Some(expanded)))
    } else {
        raw
    }
}

/// PM-02 / PM-04：诊断针对生效值；预览只使用用户级可写且不会改变不相关配置的变更。
fn plan_env(proxy: &SystemProxy, persisted: EnvValues<'_>) -> ([EnvRow; 4], EnvPlan) {
    let enabled = has_sync_endpoint(proxy);
    let mut expected = [
        proxy.proxy_for_scheme("http"),
        proxy.proxy_for_scheme("https"),
        proxy.configured_socks_endpoint(),
        None,
    ]
    .map(|value| value.map(str::to_owned));
    let mut rows: [EnvRow; 4] = Default::default();
    let mut plan = EnvPlan {
        sync_available: enabled,
        basis: enabled.then(|| SyncBasis {
            proxy: proxy.clone(),
            user: persisted.user.map(EnvEntry::owned),
            machine: persisted.machine.map(EnvEntry::owned),
        }),
        ..Default::default()
    };
    for (i, name) in PROXY_ENV_NAMES.into_iter().enumerate() {
        let user = persisted.user[i];
        let machine = persisted.machine[i];
        let definition = persisted.effective(i);
        let actual = definition.current();
        let row = &mut rows[i];
        row.value = display_env(definition);
        row.source = if user.unavailable || user.raw.is_some() {
            "用户级"
        } else if machine.unavailable || machine.raw.is_some() {
            "系统级"
        } else {
            "未设置"
        }
        .to_owned();
        if definition.unavailable {
            row.status = EnvStatus::Unavailable;
            if enabled {
                tracing::warn!(event = "proxy_env_check_incomplete", name, scope = %row.source,
                    "代理环境变量生效值无法读取，跳过该项同步");
                plan.notes.push(format!(
                    "检查不完整：{name} 的{}生效值无法确认，跳过该项同步。",
                    row.source
                ));
            }
            if user.unavailable && machine.raw.is_some() {
                row.value = format!("{}；系统级：{}（未确认生效）", row.value, display_env(machine));
            }
            continue;
        }
        if !enabled {
            continue;
        }
        let check = if name == "no_proxy" {
            if proxy.override_read_status() == ReadStatus::Unavailable {
                row.status = EnvStatus::Unavailable;
                plan.notes.push("无法读取 Windows 代理例外，保留 NO_PROXY 原值。".into());
                continue;
            }
            let bypass = proxy_config::plan_no_proxy(
                proxy,
                actual,
                Some(jchtools_codeagent::sharing::CENTER_IP.into()),
            );
            plan.notes.extend(bypass.notes);
            expected[i] = bypass.replacement;
            bypass.check
        } else {
            let desired = expected[i].as_deref();
            if desired.is_some_and(|value| proxy_config::normalize_proxy(value).is_none()) {
                row.status = EnvStatus::InvalidSystemEndpoint;
                plan.notes
                    .push(format!("{name} 对应的 Windows 代理地址无效，保留原值。"));
                continue;
            }
            proxy_config::check_endpoint(desired, actual)
        };
        row.status = EnvStatus::Checked(check);
        if !row.status.bad() {
            continue;
        }
        let old_user = user.raw;
        if name == "no_proxy" {
            if expected[i].as_deref() == Some("") {
                if old_user.is_some()
                    && machine.current().is_some_and(|value| !value.trim().is_empty())
                {
                    plan.notes.push(
                        "不能清除用户级 NO_PROXY：这样会启用无法清除的系统级例外，保留原值。".into(),
                    );
                    continue;
                }
                expected[i] = None;
            } else if actual.is_some() {
                plan.notes.insert(
                    0,
                    "确认同步后将覆盖 NO_PROXY，不保留旧列表中的额外例外。".into(),
                );
            }
        }
        let desired = expected[i].as_deref();
        if desired.is_none() && machine.unavailable {
            plan.notes.push(format!("{name} 的系统级配置无法确认，保留用户级原值。"));
            continue;
        }
        if desired.is_none() && machine.raw.is_some() {
            plan.notes.push(format!(
                "{name} 有系统级配置，本页不能清除；{}",
                if old_user.is_some() {
                    "清除用户级后仍以系统级值为准。"
                } else {
                    "保留现状。"
                }
            ));
        }
        if user.current() != desired {
            plan.changes.push(SyncChange {
                name,
                old_user: old_user.map(str::to_owned),
                machine_value: machine.raw.map(str::to_owned),
                expanded: definition.expanded.map(str::to_owned),
                new_value: expected[i].take(),
            });
        }
    }
    (rows, plan)
}

fn process_note(
    persisted: EnvValues<'_>,
    mut process: impl FnMut(&str) -> Option<String>,
) -> String {
    let diffs: Vec<_> = PROXY_ENV_NAMES
        .into_iter()
        .enumerate()
        .filter_map(|(index, name)| {
            let effective = persisted.effective(index);
            let process = process(name);
            (!effective.unavailable && process.as_deref() != effective.current())
                .then(|| format!("{name}（进程值：{}）", display_value(process.as_deref())))
        })
        .collect();
    if diffs.is_empty() {
        String::new()
    } else {
        format!(
            "注意：当前进程继承值可能过期（{}），诊断以持久值为准。",
            diffs.join("；")
        )
    }
}

fn build_snapshot(source: &impl ProxySource, repo_path: Option<String>) -> Snapshot {
    let proxy = source.system();
    let persisted = source.persisted();
    snapshot_from(
        &proxy,
        persisted.values(),
        repo_path,
        source.git(),
        git::Git::global,
        git::Git::repo_result,
        |name| {
            source
                .process_value(name)
                .and_then(|value| value.into_string().ok())
        },
    )
}

fn snapshot_from<G>(
    proxy: &SystemProxy,
    persisted: EnvValues<'_>,
    repo_path: Option<String>,
    git: Result<G, String>,
    global: impl FnOnce(&G) -> Result<git::Global, String>,
    repo_result: impl FnOnce(&G, &Path) -> Result<String, String>,
    process: impl FnMut(&str) -> Option<String>,
) -> Snapshot {
    let (env_rows, env_plan) = plan_env(proxy, persisted);
    let sync_available = env_plan.sync_available;
    let unknown_system = !system_readable(proxy);
    let no_system_endpoint = !unknown_system && proxy.manual_proxy_enabled() && !sync_available;
    let desired_git = git::system_endpoint(proxy);
    let mut git_effective = "—".to_owned();
    let mut git_input = String::new();
    let mut git_note =
        "Git 命令行不自动借用系统代理；工具箱里的 Git 工具在没有显式配置时才借用系统代理。"
            .to_owned();
    let (git_problem, git_found, git_editable, git_unavailable) = match &git {
        Ok(git) => match global(git) {
            Ok(config) => {
                git_effective = git::shown(config.effective.as_ref());
                let actual = config.effective.as_ref().map(|item| item.text.as_str());
                git_input = actual.unwrap_or_default().to_owned();
                let problem = match &desired_git {
                    Ok(desired) => {
                        let check = match actual {
                            None => ProxyCheck::Missing,
                            Some("") => ProxyCheck::Empty,
                            Some(actual) => match proxy_config::normalize_proxy(actual) {
                                None => ProxyCheck::Malformed,
                                Some(actual)
                                    if proxy_config::normalize_proxy(desired).as_ref()
                                        == Some(&actual) =>
                                {
                                    ProxyCheck::Ok
                                }
                                Some(_) => ProxyCheck::Mismatch,
                            },
                        };
                        (check != ProxyCheck::Ok).then(|| format!("Git 全局代理{}", check.label()))
                    }
                    Err(reason) => Some((*reason).to_owned()),
                };
                if sync_available {
                    if let Err(reason) = &desired_git {
                        git_note = format!("{reason} {git_note}");
                    }
                }
                if !config.editable {
                    git_note =
                        format!("不能确认配置文件属于当前用户的全局代理设置，只读。 {git_note}");
                }
                (problem, true, config.editable, None)
            }
            Err(error) => {
                git_effective = format!("读取失败：{error}");
                (Some("Git 全局代理无法读取".to_owned()), false, false, None)
            }
        },
        Err(error) => {
            git_note = format!("{error}；{git_note}");
            (None, false, false, Some("Git 不可用"))
        }
    };
    let git_has_issue = git_problem.is_some();
    let conclusion = if sync_available {
        let problems: Vec<_> = PROXY_ENV_NAMES
            .into_iter()
            .zip(&env_rows)
            .filter(|(_, row)| row.status.bad())
            .map(|(name, row)| format!("{name} {}", row.status.label()))
            .chain(git_problem)
            .collect();
        if !problems.is_empty() {
            let mut text = "系统代理已开启；".to_owned();
            if env_rows
                .iter()
                .any(|row| matches!(row.status, EnvStatus::Checked(ProxyCheck::Missing)))
            {
                text.push_str("部分代理环境变量未配置，命令行可能无法联网；");
            }
            text.push_str(&problems.join("；"));
            if let Some(label) = git_unavailable {
                text.push_str(&format!("；{label}（未检查 Git 全局代理）"));
            }
            text.push('。');
            text
        } else if let Some(label) = git_unavailable {
            if env_plan.notes.is_empty() {
                format!("系统代理已开启；环境变量与系统配置一致；{label}（未检查 Git 全局代理）。")
            } else {
                format!("代理地址一致，命令行例外已适配；{label}（未检查 Git 全局代理）。")
            }
        } else if !env_plan.notes.is_empty() {
            "代理地址一致，命令行例外已适配。部分地址的访问路径可能与 Windows 不同。".to_owned()
        } else {
            "环境变量与 Git 通用代理均与系统配置一致；实际连通性可用下方测试确认。".to_owned()
        }
    } else if unknown_system {
        "无法读取 Windows 系统代理设置，不判断是否一致或进行同步。".to_owned()
    } else if no_system_endpoint {
        format!("{SYSTEM_PROXY_NO_ENDPOINT}，无法比较或同步；请先检查 Windows 代理设置。")
    } else {
        "系统代理未开启。只显示配置，不判断是否一致。".to_owned()
    };
    let system_bypass = proxy.bypass_entries().collect::<Vec<_>>().join(";");
    let mut process_note = process_note(persisted, process);
    for note in &env_plan.notes {
        if !process_note.is_empty() {
            process_note.push('\n');
        }
        process_note.push_str(note);
    }
    let repo_result = match (repo_path, &git) {
        (Some(path), Ok(git)) => {
            repo_result(git, Path::new(path.trim())).unwrap_or_else(|error| error)
        }
        _ => String::new(),
    };
    Snapshot {
        conclusion,
        system_state: if unknown_system {
            "无法确认"
        } else if sync_available {
            "已开启"
        } else if no_system_endpoint {
            "已开启，无有效地址"
        } else {
            "未开启（直连）"
        },
        sync_available,
        has_issues: unknown_system || no_system_endpoint
            || (sync_available && (env_rows.iter().any(|row| row.status.bad()) || git_has_issue)),
        system_http: display_value(proxy.http_endpoint()),
        system_https: display_value(proxy.https_endpoint()),
        system_socks: display_value(proxy.socks_endpoint()),
        system_bypass: if proxy.override_read_status() == ReadStatus::Unavailable {
            "（无法读取）".into()
        } else if system_bypass.is_empty() {
            "（无）".into()
        } else {
            system_bypass
        },
        env_rows,
        process_note,
        env_plan,
        git_found,
        git_editable,
        git_effective,
        git_input,
        git_system_available: git_editable && desired_git.is_ok(),
        git_note,
        repo_result,
    }
}

fn sync_confirm_text(plan: &EnvPlan) -> String {
    let mut lines = Vec::new();
    if !plan.changes.is_empty() {
        lines.push("将修改用户级环境变量（不写系统级）：".to_owned());
        for change in &plan.changes {
            let old = change
                .old_user
                .as_deref()
                .or(change.machine_value.as_deref());
            let after = change.new_value.as_deref().unwrap_or("清除");
            let scope = if change.old_user.is_some() {
                "用户级"
            } else {
                "用户级未设置，当前值"
            };
            let old = display_env(EnvEntry {
                raw: old,
                expanded: change.expanded.as_deref(),
                unavailable: false,
            });
            lines.push(format!("{}：{scope} {old} → {after}", change.name));
        }
    }
    if lines.is_empty() {
        if plan.notes.is_empty() {
            return "环境变量已与系统代理一致，无需同步。".to_owned();
        }
        lines.push("当前没有需要写入的变更。".into());
    }
    lines.extend(plan.notes.iter().cloned());
    lines.join("\n")
}

use slint::SharedString;

fn proxy_commands_allowed(ui: &AppWindow) -> bool {
    ui.get_confirm_kind() == 0 && !ui.get_close_draining()
}

fn open_confirm(ui: &AppWindow, shared: &Shared) {
    if !proxy_commands_allowed(ui) || !ui.get_proxy_sync_available() || ui.get_proxy_pending() {
        return;
    }
    let plan = shared.last_plan.lock().unwrap();
    ui.set_proxy_sync_confirm_text(sync_confirm_text(&plan).into());
    ui.set_proxy_sync_confirm_available(!plan.changes.is_empty());
}

fn clear_confirm(ui: &AppWindow) {
    ui.set_proxy_sync_confirm_text("".into());
    ui.set_proxy_sync_confirm_available(false);
}

fn apply_snapshot(ui: &AppWindow, snapshot: &Snapshot) {
    ui.set_proxy_pending(false);
    ui.set_proxy_conclusion(snapshot.conclusion.as_str().into());
    ui.set_proxy_system_state(snapshot.system_state.into());
    ui.set_proxy_system_http(snapshot.system_http.as_str().into());
    ui.set_proxy_system_https(snapshot.system_https.as_str().into());
    ui.set_proxy_system_socks(snapshot.system_socks.as_str().into());
    ui.set_proxy_system_bypass(snapshot.system_bypass.as_str().into());
    type SetText = fn(&AppWindow, SharedString);
    type SetFlag = fn(&AppWindow, bool);
    let setters: [(SetText, SetText, SetText, SetFlag); 4] = [
        (
            AppWindow::set_proxy_env_http_value,
            AppWindow::set_proxy_env_http_source,
            AppWindow::set_proxy_env_http_status,
            AppWindow::set_proxy_env_http_bad,
        ),
        (
            AppWindow::set_proxy_env_https_value,
            AppWindow::set_proxy_env_https_source,
            AppWindow::set_proxy_env_https_status,
            AppWindow::set_proxy_env_https_bad,
        ),
        (
            AppWindow::set_proxy_env_all_value,
            AppWindow::set_proxy_env_all_source,
            AppWindow::set_proxy_env_all_status,
            AppWindow::set_proxy_env_all_bad,
        ),
        (
            AppWindow::set_proxy_env_noproxy_value,
            AppWindow::set_proxy_env_noproxy_source,
            AppWindow::set_proxy_env_noproxy_status,
            AppWindow::set_proxy_env_noproxy_bad,
        ),
    ];
    for (row, (value, source, status, bad)) in snapshot.env_rows.iter().zip(setters) {
        value(ui, row.value.as_str().into());
        source(ui, row.source.as_str().into());
        status(ui, row.status.label().into());
        bad(ui, row.status.bad());
    }
    ui.set_proxy_process_note(snapshot.process_note.as_str().into());
    ui.set_proxy_sync_available(snapshot.sync_available);
    ui.set_proxy_has_issues(snapshot.has_issues);
    ui.set_proxy_git_found(snapshot.git_found);
    ui.set_proxy_git_editable(snapshot.git_editable);
    ui.set_proxy_git_system_available(snapshot.git_system_available);
    ui.set_proxy_git_http_effective(snapshot.git_effective.as_str().into());
    ui.set_proxy_git_note(snapshot.git_note.as_str().into());
    ui.set_proxy_repo_result(snapshot.repo_result.as_str().into());
}

fn spawn_snapshot_work(ui: &AppWindow, shared: &Arc<Shared>, request: SnapshotRequest) {
    let weak = ui.as_weak();
    let shared = Arc::downgrade(shared);
    // 入口均由 proxy-pending 串行化，完成回调是唯一解除 pending 的位置。
    std::thread::spawn(move || {
        let result = request.run(&WindowsProxySource);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if let Some(shared) = shared.upgrade() {
                result.apply(&ui, &shared);
            }
        });
    });
}

struct SnapshotRequest {
    repo_path: Option<String>,
    action: SnapshotAction,
    work: SnapshotWork,
}

struct SnapshotResult {
    action: SnapshotAction,
    action_error: Option<String>,
    snapshot: Snapshot,
}

impl SnapshotRequest {
    fn run(self, source: &impl ProxySource) -> SnapshotResult {
        let _operation = logging::operation_span("proxy_management", "配置操作").entered();
        let action_error = self.work.run(source).err();
        let snapshot = build_snapshot(source, self.repo_path);
        SnapshotResult {
            action: self.action,
            action_error,
            snapshot,
        }
    }
}

impl SnapshotResult {
    fn apply(self, ui: &AppWindow, shared: &Shared) {
        clear_confirm(ui);
        let saved = self.action_error.is_none()
            && matches!(self.action, SnapshotAction::SaveGit | SnapshotAction::UseSystemGit);
        if !matches!(self.action, SnapshotAction::Visible) {
            ui.set_proxy_action_target(self.action.target());
            ui.set_proxy_error(self.action_error.unwrap_or_default().into());
        }
        apply_snapshot(ui, &self.snapshot);
        let mut previous = shared.last_git_input.lock().unwrap();
        let refreshed = SharedString::from(self.snapshot.git_input.as_str());
        if saved
            || matches!(self.action, SnapshotAction::Refresh)
            || (!self.action.writes() && ui.get_proxy_git_http_input() == *previous)
        {
            ui.set_proxy_git_http_input(refreshed.clone());
        }
        *previous = refreshed;
        *shared.last_plan.lock().unwrap() = self.snapshot.env_plan;
        ui.set_proxy_writing(false);
    }
}

fn apply_env_plan(source: &impl ProxySource, expected: &EnvPlan) -> Result<(), String> {
    let proxy = source.system();
    let persisted = source.persisted();
    apply_env_plan_with(expected, &proxy, persisted.values(), |name, value| {
        source.write_user(name, value)
    })
}

fn apply_env_plan_with(
    expected: &EnvPlan,
    proxy: &SystemProxy,
    persisted: EnvValues<'_>,
    mut write_user: impl FnMut(&str, Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
    if !expected
        .basis
        .as_ref()
        .is_some_and(|basis| basis.matches(proxy, persisted))
    {
        tracing::warn!(
            event = "proxy_sync_stale",
            manual_enabled = proxy.manual_proxy_enabled(),
            usable_proxy = has_sync_endpoint(proxy),
            "配置已变化，未写入代理环境变量"
        );
        return Err("系统代理或环境变量已变化，未写入。请查看刷新结果并重新确认。".to_owned());
    }
    let mut applied = 0;
    for change in &expected.changes {
        tracing::info!(
            event = "proxy_sync_write_requested",
            name = change.name,
            old_user_present = change.old_user.is_some(),
            old_user_endpoint = change
                .old_user
                .as_deref()
                .map(|value| proxy_config::sanitized_value(change.name, value)),
            system_endpoint = change
                .machine_value
                .as_deref()
                .map(|value| proxy_config::sanitized_value(change.name, value)),
            new_user_present = change.new_value.is_some(),
            new_user_endpoint = change
                .new_value
                .as_deref()
                .map(|value| proxy_config::sanitized_value(change.name, value)),
            "按已确认的变更修改用户级环境变量"
        );
        write_user(change.name, change.new_value.as_deref())
            .map_err(|error| format!("已处理 {applied} 项；{error}"))?;
        applied += 1;
    }
    tracing::info!(
        event = "proxy_sync_completed",
        applied,
        "已处理确认的环境变量变更"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum SnapshotAction {
    Visible,
    Refresh,
    RepoCheck,
    Sync,
    SaveGit,
    UseSystemGit,
}

impl SnapshotAction {
    fn writes(self) -> bool {
        matches!(self, Self::Sync | Self::SaveGit | Self::UseSystemGit)
    }

    fn target(self) -> i32 {
        match self {
            Self::Sync => 1,
            Self::SaveGit | Self::UseSystemGit => 2,
            Self::RepoCheck => 3,
            Self::Visible | Self::Refresh => 0,
        }
    }

    fn allowed(self, screen: PageKey, pending: bool, confirmed: bool) -> bool {
        !pending
            && match self {
                Self::Visible => screen == PageKey::ProxyManagement,
                Self::Sync => confirmed,
                _ => true,
            }
    }
}

fn snapshot_handler(
    ui: &AppWindow,
    shared: &Arc<Shared>,
    action: SnapshotAction,
    launch: &std::rc::Rc<impl Fn(&AppWindow, &Arc<Shared>, SnapshotRequest) + 'static>,
) -> impl Fn() + 'static {
    let weak = ui.as_weak();
    let shared = Arc::clone(shared);
    let launch = std::rc::Rc::clone(launch);
    move || {
        if let Some(ui) = weak.upgrade() {
            if let Some(request) = begin_snapshot(&ui, &shared, action) {
                launch(&ui, &shared, request);
            }
        }
    }
}

fn begin_snapshot(
    ui: &AppWindow,
    shared: &Shared,
    action: SnapshotAction,
) -> Option<SnapshotRequest> {
    if !proxy_commands_allowed(ui)
        || !action.allowed(
            ui.get_active_page(),
            ui.get_proxy_pending(),
            ui.get_proxy_sync_confirm_available(),
        )
    {
        return None;
    }
    let work = match action {
        SnapshotAction::Visible | SnapshotAction::Refresh | SnapshotAction::RepoCheck => {
            SnapshotWork::Read
        }
        SnapshotAction::Sync => {
            let plan = shared.last_plan.lock().unwrap().clone();
            clear_confirm(ui);
            SnapshotWork::Sync(plan)
        }
        SnapshotAction::SaveGit => SnapshotWork::SaveGit(ui.get_proxy_git_http_input().to_string()),
        SnapshotAction::UseSystemGit => SnapshotWork::UseSystemGit,
    };
    ui.set_proxy_pending(true);
    ui.set_proxy_writing(action.writes());
    let repo_path = current_repo_path(ui.get_proxy_repo_path().to_string());
    Some(SnapshotRequest {
        repo_path,
        work,
        action,
    })
}

enum SnapshotWork {
    Read,
    Sync(EnvPlan),
    SaveGit(String),
    UseSystemGit,
}

impl SnapshotWork {
    fn run(self, source: &impl ProxySource) -> Result<(), String> {
        match self {
            Self::Read => Ok(()),
            Self::Sync(plan) => apply_env_plan(source, &plan),
            Self::SaveGit(value) => source.git()?.save(&value),
            Self::UseSystemGit => {
                let value = git::system_endpoint(&source.system()).map_err(str::to_owned)?;
                source.git()?.save(&value)
            }
        }
    }
}

pub(super) fn wire_proxy_management(ui: &AppWindow) {
    wire_proxy_management_with(ui, spawn_snapshot_work, spawn_test);
}

pub(super) fn stop_for_exit(ui: &AppWindow) {
    ui.invoke_proxy_stop_for_exit();
}

fn wire_proxy_management_with(
    ui: &AppWindow,
    launch_snapshot: impl Fn(&AppWindow, &Arc<Shared>, SnapshotRequest) + 'static,
    launch_test: impl Fn(&AppWindow, &Arc<Shared>, Arc<latency::ProbeBatch>) + 'static,
) {
    let shared = Arc::new(Shared::default());
    let launch = std::rc::Rc::new(launch_snapshot);
    let handler = |action| snapshot_handler(ui, &shared, action, &launch);
    ui.on_proxy_visibility_changed(handler(SnapshotAction::Visible));
    ui.on_proxy_refresh(handler(SnapshotAction::Refresh));
    ui.on_proxy_repo_check(handler(SnapshotAction::RepoCheck));
    ui.on_proxy_sync_confirm(handler(SnapshotAction::Sync));
    ui.on_proxy_git_save(handler(SnapshotAction::SaveGit));
    ui.on_proxy_git_apply_system(handler(SnapshotAction::UseSystemGit));
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_sync_open(move || {
            let Some(ui) = weak.upgrade() else { return };
            open_confirm(&ui, &shared);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_proxy_sync_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                if proxy_commands_allowed(&ui) {
                    clear_confirm(&ui);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_test_start(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(batch) = begin_test(&ui, &shared) {
                launch_test(&ui, &shared, batch);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_test_cancel(move || {
            if let Some(ui) = weak.upgrade().filter(proxy_commands_allowed) {
                cancel_test(&ui, &shared);
            }
        });
    }
    let weak = ui.as_weak();
    ui.on_proxy_stop_for_exit(move || {
        if let Some(ui) = weak.upgrade() {
            cancel_test(&ui, &shared);
        }
    });
}

fn begin_test(ui: &AppWindow, shared: &Shared) -> Option<Arc<latency::ProbeBatch>> {
    if !proxy_commands_allowed(ui) {
        return None;
    }
    let mut state = shared.testing.lock().unwrap();
    if state.is_some() {
        return None;
    }
    let batch = Arc::new(latency::ProbeBatch::default());
    *state = Some(RunningTest {
        batch: Arc::clone(&batch),
        completed: 0,
        cancelled: false,
    });
    drop(state);
    ui.set_proxy_testing(true);
    for index in 0..6 {
        set_test_result(ui, index, TEST_RUNNING);
    }

    Some(batch)
}

fn spawn_test(ui: &AppWindow, shared: &Arc<Shared>, batch: Arc<latency::ProbeBatch>) {
    let weak = Mutex::new(ui.as_weak());
    let state = Arc::downgrade(shared);
    std::thread::spawn(move || {
        run_test_batch(
            &state,
            &batch,
            |batch, report| batch.run(report),
            |message| {
                let ui_weak = weak.lock().unwrap().clone();
                let _ = ui_weak.upgrade_in_event_loop(move |ui| message.apply(&ui));
            },
        );
    });
}

enum TestUpdate {
    Path(usize, String),
    Finished,
}

struct TestMessage {
    state: std::sync::Weak<Shared>,
    batch: Arc<latency::ProbeBatch>,
    update: TestUpdate,
}

impl TestMessage {
    fn apply(self, ui: &AppWindow) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        match self.update {
            TestUpdate::Path(index, value) => finish_path(ui, &state, &self.batch, index, &value),
            TestUpdate::Finished => finish_test(ui, &state, &self.batch),
        }
    }
}

fn run_test_batch(
    state: &std::sync::Weak<Shared>,
    batch: &Arc<latency::ProbeBatch>,
    run: impl FnOnce(&latency::ProbeBatch, &(dyn Fn(usize, String) + Sync)),
    post: impl Fn(TestMessage) + Sync,
) {
    let send = |update| {
        post(TestMessage {
            state: state.clone(),
            batch: Arc::clone(batch),
            update,
        })
    };
    run(batch, &|index, value| send(TestUpdate::Path(index, value)));
    send(TestUpdate::Finished);
}

fn finish_path(
    ui: &AppWindow,
    shared: &Shared,
    batch: &Arc<latency::ProbeBatch>,
    index: usize,
    value: &str,
) {
    let mut state = shared.testing.lock().unwrap();
    if let Some(run) = state
        .as_mut()
        .filter(|run| !run.cancelled && Arc::ptr_eq(&run.batch, batch))
    {
        run.completed |= 1 << index;
        set_test_result(ui, index, value);
    }
}

fn finish_test(ui: &AppWindow, shared: &Shared, batch: &Arc<latency::ProbeBatch>) {
    let mut state = shared.testing.lock().unwrap();
    if !state
        .as_ref()
        .is_some_and(|run| Arc::ptr_eq(&run.batch, batch))
    {
        return;
    }
    let run = state.take().unwrap();
    drop(state);
    if !run.cancelled {
        finish_pending_paths(ui, run.completed, "失败：未收到结果");
    }
    ui.set_proxy_testing(false);
}

fn cancel_test(ui: &AppWindow, shared: &Shared) {
    let mut state = shared.testing.lock().unwrap();
    if let Some(run) = state.as_mut().filter(|run| !run.cancelled) {
        run.cancelled = true;
        let completed = run.completed;
        let batch = Arc::clone(&run.batch);
        drop(state);
        batch.cancel();
        finish_pending_paths(ui, completed, "已取消");
    }
}

fn finish_pending_paths(ui: &AppWindow, completed: u8, label: &str) {
    for index in pending_paths(completed) {
        set_test_result(ui, index, label);
    }
}

fn pending_paths(completed: u8) -> impl Iterator<Item = usize> {
    (0..6).filter(move |&index| completed & (1 << index) == 0)
}

fn current_repo_path(text: String) -> Option<String> {
    (!text.trim().is_empty()).then_some(text)
}

fn set_test_result(ui: &AppWindow, index: usize, value: &str) {
    let value = value.into();
    match index {
        0 => ui.set_proxy_test_google_system(value),
        1 => ui.set_proxy_test_google_cli(value),
        2 => ui.set_proxy_test_github_system(value),
        3 => ui.set_proxy_test_github_cli(value),
        4 => ui.set_proxy_test_baidu_system(value),
        5 => ui.set_proxy_test_baidu_cli(value),
        _ => unreachable!("仅有 6 条测速路径"),
    }
}

#[cfg(test)]
mod audit {
    use std::{
        collections::BTreeMap,
        sync::{
            atomic::{AtomicU64, Ordering},
            Mutex,
        },
    };
    use tracing::{
        field::{Field, Visit},
        span::{Attributes, Id, Record},
        Event, Metadata, Subscriber,
    };

    #[derive(Default)]
    pub(super) struct Fields(BTreeMap<&'static str, String>);

    impl Fields {
        pub(super) fn get(&self, key: &str) -> Option<&str> {
            self.0.get(key).map(String::as_str)
        }

        pub(super) fn contains_value(&self, needle: &str) -> bool {
            self.0.values().any(|value| value.contains(needle))
        }
    }

    impl Visit for Fields {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name(), value.to_owned());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name(), format!("{value:?}"));
        }
    }

    #[derive(Default)]
    struct Capture {
        next_span: AtomicU64,
        events: std::sync::Arc<Mutex<Vec<Fields>>>,
    }

    impl Subscriber for Capture {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed) + 1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.events.lock().unwrap().push(fields);
        }
    }

    pub(super) fn capture<T>(run: impl FnOnce() -> T) -> (T, Vec<Fields>) {
        let subscriber = Capture::default();
        let events = subscriber.events.clone();
        let result = tracing::subscriber::with_default(subscriber, run);
        let events = std::mem::take(&mut *events.lock().unwrap());
        (result, events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(user: [Option<&'a str>; 4], machine: [Option<&'a str>; 4]) -> EnvValues<'a> {
        EnvValues {
            user: user.map(EnvEntry::plain),
            machine: machine.map(EnvEntry::plain),
        }
    }

    use std::{cell::RefCell, os::windows::process::ExitStatusExt};

    #[derive(Clone, Default)]
    struct MemoryEnv {
        user: [Option<String>; 4],
        machine: [Option<String>; 4],
    }

    impl EnvSnapshot for MemoryEnv {
        fn values(&self) -> EnvValues<'_> {
            env(
                self.user.each_ref().map(Option::as_deref),
                self.machine.each_ref().map(Option::as_deref),
            )
        }
    }

    struct MemorySource {
        proxy: RefCell<SystemProxy>,
        environment: RefCell<MemoryEnv>,
        process: [Option<OsString>; 4],
        git_value: RefCell<Option<String>>,
        git_included: RefCell<Option<String>>,
        directory: tempfile::TempDir,
    }

    impl MemorySource {
        fn new(proxy: SystemProxy) -> Self {
            let directory = tempfile::tempdir().unwrap();
            for name in ["synthetic.cfg", "included.cfg"] {
                std::fs::write(directory.path().join(name), "").unwrap();
            }
            Self {
                proxy: RefCell::new(proxy),
                environment: RefCell::new(MemoryEnv::default()),
                process: Default::default(),
                git_value: RefCell::new(None),
                git_included: RefCell::new(None),
                directory,
            }
        }

        fn git_command(&self, command: &mut Command) -> io::Result<Output> {
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            let current = |includes: bool| {
                if includes {
                    if let Some(value) = self.git_included.borrow().as_deref() {
                        return (0, format!("global\tfile:included.cfg\t{value}\n"));
                    }
                }
                self.git_value.borrow().as_deref().map_or_else(
                    || (1, String::new()),
                    |value| (0, format!("global\tfile:synthetic.cfg\t{value}\n")),
                )
            };
            let value_only = |includes: bool| {
                if includes {
                    if let Some(value) = self.git_included.borrow().as_deref() {
                        return (0, format!("global\t{value}\n"));
                    }
                }
                self.git_value.borrow().as_deref().map_or_else(
                    || (1, String::new()),
                    |value| (0, format!("global\t{value}\n")),
                )
            };
            let (status, stdout) = match args.as_slice() {
                ["rev-parse", "--git-dir"] => (0, ".git\n".into()),
                ["symbolic-ref", "--quiet", "HEAD"] => (1, String::new()),
                ["remote"] => (0, "origin\n".into()),
                ["remote", "get-url", "--", "origin"] => (0, "https://repo.invalid/project\n".into()),
                ["config", "--includes", "--null", "--show-origin", "--show-scope", "--get-all", "http.proxy"] => {
                    let mut text = String::new();
                    if let Some(value) = self.git_value.borrow().as_deref() {
                        text.push_str(&format!("global\0file:synthetic.cfg\0{value}\0"));
                    }
                    if let Some(value) = self.git_included.borrow().as_deref() {
                        text.push_str(&format!("global\0file:included.cfg\0{value}\0"));
                    }
                    (u32::from(text.is_empty()), text)
                }
                ["config", "--show-origin", "--show-scope", "--get", "remote.origin.proxy"] => {
                    (1, String::new())
                }
                ["config", "--show-origin", "--show-scope", "--get", "http.proxy"] => {
                    current(true)
                }
                ["config", "--show-scope", "--get-urlmatch", "http.proxy", "https://repo.invalid/project"] => {
                    value_only(true)
                }
                ["config", "--global", "--replace-all", "http.proxy", value] => {
                    self.git_value.replace(Some((*value).to_owned()));
                    (0, String::new())
                }
                ["config", "--file", file, "--replace-all", "http.proxy", value] => {
                    let target = if file.ends_with("included.cfg") { &self.git_included } else { &self.git_value };
                    target.replace(Some((*value).to_owned()));
                    (0, String::new())
                }
                ["config", "--file", file, "--unset-all", "http.proxy"] => {
                    let target = if file.ends_with("included.cfg") { &self.git_included } else { &self.git_value };
                    target.take();
                    (0, String::new())
                }
                _ => panic!("内存 Git 不支持此请求"),
            };
            Ok(Output {
                status: std::process::ExitStatus::from_raw(status),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    impl ProxySource for MemorySource {
        fn system(&self) -> SystemProxy {
            self.proxy.borrow().clone()
        }

        fn persisted(&self) -> impl EnvSnapshot {
            self.environment.borrow().clone()
        }

        fn git(
            &self,
        ) -> Result<git::Git<impl Fn(&mut Command) -> io::Result<Output> + '_>, String> {
            Ok(git::Git::with_executor(
                "git.exe".into(),
                self.directory.path().into(),
                |command| self.git_command(command),
            ))
        }

        fn process_value(&self, name: &str) -> Option<OsString> {
            let index = PROXY_ENV_NAMES.iter().position(|key| *key == name)?;
            self.process[index].clone()
        }

        fn write_user(&self, name: &str, value: Option<&str>) -> Result<(), String> {
            let index = PROXY_ENV_NAMES.iter().position(|key| *key == name).unwrap();
            self.environment.borrow_mut().user[index] = value.map(str::to_owned);
            Ok(())
        }
    }

    #[test]
    fn sync_audit_records_partial_application_without_disclosing_proxy_credentials() {
        let proxy = SystemProxy::from_registry_values(1, Some("shared:8080"), None);
        let input = env(
            [
                Some("http://person:proxy-password@old:8080/?opaque=query-secret"),
                None,
                None,
                None,
            ],
            [
                Some("http://account:system-password@system:8080"),
                None,
                None,
                None,
            ],
        );
        let (_, plan) = plan_env(&proxy, input);
        let (result, events) = audit::capture(|| {
            apply_env_plan_with(&plan, &proxy, input, |name, _| {
                if name == "https_proxy" {
                    Err("拒绝写入".into())
                } else {
                    Ok(())
                }
            })
        });
        assert!(result.unwrap_err().contains("已处理 1 项"));
        let first = events
            .iter()
            .find(|fields| {
                fields.get("event") == Some("proxy_sync_write_requested")
                    && fields.get("name") == Some("http_proxy")
            })
            .unwrap();
        assert!(first
            .get("old_user_endpoint")
            .unwrap()
            .contains("http://old:8080"));
        assert!(first
            .get("system_endpoint")
            .unwrap()
            .contains("http://system:8080"));
        assert!(!events
            .iter()
            .any(|fields| fields.get("event") == Some("proxy_sync_completed")));
        for secret in ["proxy-password", "query-secret", "system-password"] {
            assert!(!events.iter().any(|fields| fields.contains_value(secret)));
        }
    }

    #[test]
    fn mixed_bypass_preview_overrides_machine_rules_without_modifying_them() {
        let entries = "*.corp.example;127.0.0.1;<local>;host.example;192.0.2.1:443;192.168.*";
        let source = MemorySource::new(SystemProxy::from_registry_values(
            1,
            Some("shared:8080"),
            Some(entries),
        ));
        source.environment.borrow_mut().machine[3] = Some(".existing.example".into());
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);
        ui.invoke_proxy_refresh();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_system_bypass().as_str(), entries);
        ui.invoke_proxy_sync_open();
        let preview = ui.get_proxy_sync_confirm_text();
        let expected =
            ".corp.example,.host.example,localhost,loopback,127.0.0.1,192.168.0.0/16,::1";
        for text in [expected, "<local>", "host.example", "192.0.2.1:443", "覆盖"] {
            assert!(preview.contains(text), "{preview}");
        }
        ui.invoke_proxy_sync_cancel();
        assert!(source.environment.borrow().user.iter().all(Option::is_none));
        ui.invoke_proxy_sync_open();
        ui.invoke_proxy_sync_confirm();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_env_noproxy_value().as_str(), expected);
        assert_eq!(
            source.environment.borrow().machine[3].as_deref(),
            Some(".existing.example")
        );
        assert!(!ui.get_proxy_env_noproxy_bad());
        assert_eq!(ui.get_proxy_env_noproxy_status().as_str(), "已适配");
        assert!(ui.get_proxy_process_note().contains("<local>"));
        ui.invoke_proxy_sync_open();
        assert!(!ui.get_proxy_sync_confirm_available());
    }

    #[test]
    fn legacy_windows_tokens_and_custom_hosts_are_replaced_from_system_only() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("proxy:8080"),
            Some(concat!(
                "*-dev.cloud.example;*.corp.example;*.chip.*;*paper.example;",
                "10.*;100.10*;100.11*;100.120.*;100.7*;127.0.0.1;127.0.0.1*;",
                "172.16.*;7.*;test.*.console.example;his.example;wo-dr*.example;",
                "10.242.201.214;<local>"
            )),
        );
        let source = MemorySource::new(proxy);
        source.git_value.replace(Some("http://proxy:8080".into()));
        let original = concat!(
            "*-dev.cloud.example,*.CORP.example,*.chip.*,*paper.example,",
            "10.*,100.10*,100.11*,100.120.*,100.7*,127.0.0.1,127.0.0.1*,",
            "172.16.*,7.*,test.*.console.example,his.example,wo-dr*.example,",
            "custom.example,localhost,::1,10.242.201.214"
        );
        source.environment.borrow_mut().user = [
            Some("http://proxy:8080".into()),
            Some("http://proxy:8080".into()),
            None,
            Some(original.into()),
        ];
        let snapshot = build_snapshot(&source, None);
        assert_eq!(snapshot.env_rows[3].status.label(), "格式错误");
        assert!(snapshot.process_note.contains("覆盖"));
        assert!(!snapshot.process_note.contains("无法确认"));
        let preview = sync_confirm_text(&snapshot.env_plan);
        assert!(preview.contains(original));
        assert!(preview.contains("100.100.0.0/14"));
        source.environment.borrow_mut().user[3] = Some("changed.example".into());
        assert!(apply_env_plan(&source, &snapshot.env_plan)
            .unwrap_err()
            .contains("重新确认"));
        assert_eq!(
            source.environment.borrow().user[3].as_deref(),
            Some("changed.example")
        );
        source.environment.borrow_mut().user[3] = Some(original.into());
        apply_env_plan(&source, &snapshot.env_plan).unwrap();
        let refreshed = build_snapshot(&source, None);
        let value = &refreshed.env_rows[3].value;
        for token in [
            ".corp.example",
            ".his.example",
            ".paper.example",
            "10.242.201.214",
            "7.0.0.0/8",
            "10.0.0.0/8",
            "100.120.0.0/16",
            "172.16.0.0/16",
            "localhost",
            "::1",
        ] {
            assert_eq!(
                value.split(',').filter(|s| *s == token).count(),
                1,
                "{value}"
            );
        }
        assert!(!value.contains("custom.example"));
        assert!(!value.contains('*'));
        assert_eq!(refreshed.env_rows[3].status.label(), "已适配");
        assert!(!refreshed.has_issues, "{}", refreshed.conclusion);
        assert!(!refreshed.conclusion.contains("均与系统配置一致"));
        assert!(refreshed.env_plan.changes.is_empty());
        source.git_value.replace(Some("http://other:8080".into()));
        let changed = build_snapshot(&source, None);
        assert!(changed.has_issues);
        assert!(changed.conclusion.contains("Git 全局代理不一致"));
    }

    #[test]
    fn no_representable_windows_entries_clear_the_old_user_list() {
        let proxy = SystemProxy::from_registry_values(1, Some("shared:8080"), Some("*.chip.*"));
        let input = env([None, None, None, Some("*.example;localhost")], [None; 4]);
        let (rows, plan) = plan_env(&proxy, input);
        assert_eq!(rows[3].status.label(), "格式错误");
        assert!(sync_confirm_text(&plan).contains("*.example;localhost → 清除"));
        let mut writes = Vec::new();
        apply_env_plan_with(&plan, &proxy, input, |name, value| {
            writes.push((name.to_owned(), value.map(str::to_owned)));
            Ok(())
        })
        .unwrap();
        assert_eq!(writes.last(), Some(&("no_proxy".to_owned(), None)));
    }

    #[test]
    fn proxy_sync_keeps_machine_only_variables_and_clears_only_user_overrides() {
        let proxy = SystemProxy::from_registry_values(1, Some("shared:8080"), None);
        let persisted = env(
            [
                Some(""),
                Some("http://shared:8080"),
                Some("localhost:9090"),
                None,
            ],
            [Some("machine:8010"), None, None, Some("example.invalid")],
        );
        let (rows, plan) = plan_env(&proxy, persisted);
        assert!(rows[0].status.bad());
        assert_eq!(rows[0].source, "用户级");
        assert_eq!(rows[0].value, "（已设置为空）");
        assert!(!rows[1].status.bad());
        assert_eq!(rows[3].source, "系统级");
        let text = sync_confirm_text(&plan);
        assert!(text.contains("example.invalid → 10.242.201.214"));
        assert!(text.contains("all_proxy：用户级 localhost:9090 → 清除"));
        let mut writes = Vec::new();
        apply_env_plan_with(&plan, &proxy, persisted, |name, value| {
            writes.push((name.to_owned(), value.map(str::to_owned)));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            writes,
            [
                (
                    "http_proxy".to_owned(),
                    Some("http://shared:8080".to_owned())
                ),
                ("all_proxy".to_owned(), None),
                ("no_proxy".to_owned(), Some("10.242.201.214".to_owned())),
            ]
        );
    }

    #[test]
    fn sync_never_reveals_wider_system_bypass_and_rechecks_unwritten_inputs() {
        let proxy = SystemProxy::from_registry_values(1, Some("shared:8080"), Some("*.chip.*"));
        let input = env(
            [None, None, None, Some("only.example")],
            [None, None, None, Some("*")],
        );
        let (_, plan) = plan_env(&proxy, input);
        let mut written = Vec::new();
        apply_env_plan_with(&plan, &proxy, input, |name, _| {
            written.push(name.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(written, ["http_proxy", "https_proxy"]);
        assert!(sync_confirm_text(&plan).contains("保留原值"));

        let original = env([None; 4], [None, None, None, Some("first.example")]);
        let (_, plan) = plan_env(&proxy, original);
        let changed = env([None; 4], [None, None, None, Some("second.example")]);
        assert!(apply_env_plan_with(&plan, &proxy, changed, |_, _| {
            panic!("仅系统级保留值变化时仍须重新确认")
        })
        .unwrap_err()
        .contains("重新确认"));
    }

    #[test]
    fn proxy_sync_rechecks_preview_before_writing_and_reports_partial_failures() {
        let proxy = SystemProxy::from_registry_values(1, Some("shared:8080"), None);
        let persisted = env([None; 4], [None; 4]);
        let (_, preview) = plan_env(&proxy, persisted);
        assert!(
            apply_env_plan_with(&preview, &SystemProxy::default(), persisted, |_, _| {
                panic!("系统代理关闭后不得按旧预览写入")
            })
            .unwrap_err()
            .contains("重新确认")
        );

        let changed = env([None; 4], [Some("changed:8080"), None, None, None]);
        assert!(apply_env_plan_with(&preview, &proxy, changed, |_, _| {
            panic!("持久值变动后不得按旧预览写入")
        })
        .unwrap_err()
        .contains("重新确认"));

        let error = apply_env_plan_with(&preview, &proxy, persisted, |name, _| match name {
            "http_proxy" => Ok(()),
            "https_proxy" => Err("用户级写入被拒绝".into()),
            _ => panic!("首个失败后不得继续修改"),
        })
        .unwrap_err();
        assert_eq!(error, "已处理 1 项；用户级写入被拒绝");
    }

    fn fixture_global(output: &str) -> Result<git::Global, String> {
        Ok(git::Global {
            effective: git::parse_scoped_value(output)?,
            editable: true,
        })
    }

    #[test]
    fn snapshot_shows_why_git_cannot_match_without_claiming_write_access() {
        let enabled = SystemProxy::from_registry_values(1, Some("shared:8080"), None);
        let equal = env(
            [
                Some("http://shared:8080"),
                Some("http://shared:8080"),
                None,
                Some("10.242.201.214"),
            ],
            [None; 4],
        );
        for (value, expected) in [
            ("", "空值"),
            ("bad host", "格式"),
            ("other:8080", "不一致"),
            ("shared:8080", "均与系统配置一致"),
        ] {
            let snapshot = snapshot_from(
                &enabled,
                equal,
                Some(" repo ".into()),
                Ok(()),
                |_| fixture_global(&format!("global\tfile:global.cfg\t{value}\n")),
                |_, path| Err(format!("不是仓库：{}", path.display())),
                |name| (name == "http_proxy").then(|| "stale:8080".into()),
            );
            assert!(snapshot.git_found && snapshot.git_system_available);
            assert!(
                snapshot.conclusion.contains(expected),
                "{}",
                snapshot.conclusion
            );
            assert_eq!(snapshot.has_issues, expected != "均与系统配置一致");
            assert!(snapshot.process_note.contains("stale:8080"));
            assert_eq!(snapshot.repo_result, "不是仓库：repo");
            assert_eq!(snapshot.git_input, value);
        }

        let snapshot = snapshot_from(
            &enabled,
            equal,
            None,
            Ok(()),
            |_| Err("权限不足".into()),
            |_, _| panic!("无路径时不应查询仓库"),
            |_| None,
        );
        assert!(!snapshot.git_found && !snapshot.git_system_available);
        assert!(snapshot.git_effective.contains("权限不足"));

        let snapshot = snapshot_from(
            &SystemProxy::from_registry_values(0, None, None),
            env([None; 4], [None; 4]),
            None,
            Err::<(), _>("未安装 Git".into()),
            |_| panic!("不应查询 Git 配置"),
            |_, _| panic!("不应解析仓库"),
            |_| None,
        );
        assert!(snapshot.git_note.contains("未安装 Git"));
        assert!(snapshot
            .git_note
            .contains("Git 命令行不自动借用系统代理"));
        assert!(snapshot.conclusion.contains("只显示配置"));
        assert!(!snapshot.has_issues);
        assert!(snapshot.process_note.is_empty());
    }

    #[test]
    fn snapshot_retains_raw_git_policy_when_system_uses_split_endpoints() {
        let enabled = SystemProxy::from_registry_values(
            1,
            Some("http=first:8080;https=second:8080"),
            Some("localhost"),
        );
        let snapshot = snapshot_from(
            &enabled,
            env([None; 4], [None; 4]),
            Some("repo".into()),
            Ok(()),
            |_| fixture_global("global\tfile:global.cfg\tfirst:8080\n"),
            |_, _| Ok("仓库使用自身配置".into()),
            |_| None,
        );
        assert!(snapshot.git_found);
        assert!(!snapshot.git_system_available);
        assert!(snapshot.git_note.contains("使用不同的代理"));
        assert!(snapshot.conclusion.contains("使用不同的代理"));
        assert_eq!(snapshot.system_bypass, "localhost");
        assert_eq!(snapshot.git_input, "first:8080");
        assert_eq!(snapshot.repo_result, "仓库使用自身配置");

        let snapshot = snapshot_from(
            &enabled,
            env([None; 4], [None; 4]),
            None,
            Ok(()),
            |_| fixture_global(""),
            |_, _| panic!("无路径时不得查询仓库"),
            |_| None,
        );
        assert_eq!(snapshot.git_effective, "未配置");
        assert!(snapshot.git_input.is_empty());
    }

    #[derive(Default)]
    struct PendingProxyWork {
        snapshot: RefCell<Option<(Arc<Shared>, SnapshotRequest)>>,
        latency: RefCell<Option<(Arc<Shared>, Arc<latency::ProbeBatch>)>>,
    }

    impl PendingProxyWork {
        fn wire(ui: &AppWindow) -> std::rc::Rc<Self> {
            let pending = std::rc::Rc::new(Self::default());
            let snapshot = pending.clone();
            let latency = pending.clone();
            wire_proxy_management_with(
                ui,
                move |_, shared, request| {
                    assert!(
                        snapshot
                            .snapshot
                            .replace(Some((Arc::clone(shared), request)))
                            .is_none(),
                        "前一项配置未完成时不得开始另一项"
                    );
                },
                move |_, shared, batch| {
                    assert!(
                        latency
                            .latency
                            .replace(Some((Arc::clone(shared), batch)))
                            .is_none(),
                        "测速未完成时不得替换批次"
                    );
                },
            );
            pending
        }

        fn complete_config(&self, ui: &AppWindow, source: &impl ProxySource) {
            let (shared, request) = self.snapshot.take().expect("完成用户已发起的配置操作");
            request.run(source).apply(ui, &shared);
        }

        fn running_test(&self) -> (Arc<Shared>, Arc<latency::ProbeBatch>) {
            self.latency.take().expect("更新用户已发起的测速")
        }
    }

    #[test]
    fn cancelled_batch_stays_finished_and_late_results_cannot_overwrite_new_batch() {
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);
        ui.invoke_proxy_test_start();
        let (shared, old) = pending.running_test();
        finish_path(&ui, &shared, &old, 2, "8 ms");
        ui.invoke_proxy_test_start();
        assert_eq!(ui.get_proxy_test_github_system().as_str(), "8 ms");
        ui.invoke_proxy_test_cancel();
        assert!(ui.get_proxy_testing());
        assert_eq!(ui.get_proxy_test_github_system().as_str(), "8 ms");
        assert_eq!(ui.get_proxy_test_baidu_cli().as_str(), "已取消");
        finish_test(&ui, &shared, &old);
        assert!(!ui.get_proxy_testing());

        ui.invoke_proxy_test_start();
        let (_, new) = pending.running_test();
        finish_path(&ui, &shared, &old, 0, "过期结果");
        finish_test(&ui, &shared, &old);
        assert!(ui.get_proxy_testing());
        assert_eq!(ui.get_proxy_test_google_system().as_str(), TEST_RUNNING);
        finish_path(&ui, &shared, &new, 4, "15 ms");
        finish_test(&ui, &shared, &new);
        assert!(!ui.get_proxy_testing());
        assert_eq!(
            ui.get_proxy_test_google_system().as_str(),
            "失败：未收到结果"
        );
        assert_eq!(ui.get_proxy_test_github_cli().as_str(), "失败：未收到结果");
        assert_eq!(ui.get_proxy_test_baidu_system().as_str(), "15 ms");
    }

    #[test]
    fn latency_worker_keeps_reported_paths_and_ignores_results_after_page_destruction() {
        let ui = crate::gui::model_fixture::model();
        let state = Arc::new(Shared::default());
        let batch = begin_test(&ui, &state).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        run_test_batch(
            &Arc::downgrade(&state),
            &batch,
            |_, report| {
                report(5, "33 ms（HTTP 200）".into());
                report(0, "11 ms（HTTP 204）".into());
            },
            |update| tx.send(update).unwrap(),
        );
        for message in rx.try_iter() {
            message.apply(&ui);
        }
        assert_eq!(
            ui.get_proxy_test_google_system().as_str(),
            "11 ms（HTTP 204）"
        );
        assert_eq!(ui.get_proxy_test_baidu_cli().as_str(), "33 ms（HTTP 200）");
        assert_eq!(
            ui.get_proxy_test_github_system().as_str(),
            "失败：未收到结果"
        );
        assert!(!ui.get_proxy_testing());

        let batch = begin_test(&ui, &state).unwrap();
        run_test_batch(
            &Arc::downgrade(&state),
            &batch,
            |_, report| report(1, "窗口关闭前启动的旧结果".into()),
            |update| tx.send(update).unwrap(),
        );
        drop(state);
        // 不依赖原生窗口或真实网络；一旦生命周期回退导致未取消，这些边界会先失败。
        batch.run_with(
            |_, value| assert_eq!(value, "已取消"),
            || -> (SystemProxy, PersistedEnv, io::Result<std::path::PathBuf>) {
                panic!("销毁后不能读取代理配置")
            },
            |_| panic!("销毁后不能发送系统请求"),
            |_| panic!("销毁后不能启动 curl"),
        );
        for message in rx.try_iter() {
            message.apply(&ui);
        }
        assert_eq!(ui.get_proxy_test_google_cli().as_str(), TEST_RUNNING);
    }

    #[test]
    fn modal_blocks_proxy_commands_without_blocking_existing_worker_results() {
        let ui = crate::gui::model_fixture::model();
        ui.set_active_page(PageKey::ProxyManagement);
        let pending = PendingProxyWork::wire(&ui);
        ui.invoke_proxy_test_start();
        let (shared, batch) = pending.running_test();
        ui.invoke_proxy_refresh();
        assert!(ui.get_proxy_pending());

        ui.set_confirm_kind(2);
        ui.invoke_proxy_test_cancel();
        assert!(ui.get_proxy_testing());
        finish_path(&ui, &shared, &batch, 0, "12 ms");
        finish_test(&ui, &shared, &batch);
        assert_eq!(ui.get_proxy_test_google_system().as_str(), "12 ms");
        assert_eq!(ui.get_proxy_test_google_cli().as_str(), "失败：未收到结果");
        assert!(!ui.get_proxy_testing());

        let source = MemorySource::new(SystemProxy::from_registry_values(
            1,
            Some("shared:8080"),
            None,
        ));
        pending.complete_config(&ui, &source);
        assert!(!ui.get_proxy_pending());
        assert_eq!(ui.get_proxy_system_state().as_str(), "已开启");
        assert!(ui.get_proxy_has_issues());

        ui.invoke_proxy_sync_open();
        assert!(ui.get_proxy_sync_confirm_text().is_empty());
        ui.set_confirm_kind(0);
        ui.invoke_proxy_sync_open();
        assert!(ui.get_proxy_sync_confirm_text().contains("shared:8080"));
        ui.set_confirm_kind(2);
        ui.invoke_proxy_visibility_changed();
        ui.invoke_proxy_refresh();
        ui.invoke_proxy_repo_check();
        ui.invoke_proxy_sync_confirm();
        ui.invoke_proxy_git_save();
        ui.invoke_proxy_git_apply_system();
        ui.invoke_proxy_test_start();
        ui.invoke_proxy_sync_cancel();
        assert!(ui.get_proxy_sync_confirm_text().contains("shared:8080"));
        assert!(!ui.get_proxy_pending() && !ui.get_proxy_testing());

        ui.set_confirm_kind(0);
        ui.invoke_proxy_sync_cancel();
        assert!(ui.get_proxy_sync_confirm_text().is_empty());
        ui.invoke_proxy_sync_confirm();
        assert!(!ui.get_proxy_pending());
        ui.invoke_proxy_sync_open();
        ui.invoke_proxy_sync_confirm();
        assert!(ui.get_proxy_pending());
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_env_http_value().as_str(), "http://shared:8080");
        ui.invoke_proxy_test_start();
        let (_, batch) = pending.running_test();
        ui.invoke_proxy_refresh();
        assert!(ui.get_proxy_pending() && !ui.get_proxy_writing());
        ui.set_confirm_kind(3);
        stop_for_exit(&ui);
        assert!(ui.get_proxy_testing());
        finish_path(&ui, &shared, &batch, 0, "已取消批次的晚到结果");
        assert_eq!(ui.get_proxy_test_google_system().as_str(), "已取消");
        finish_test(&ui, &shared, &batch);
        assert!(!ui.get_proxy_testing() && ui.get_proxy_pending());
    }

    fn offline_snapshot(
        proxy: SystemProxy,
        persisted: EnvValues<'_>,
        path: Option<String>,
    ) -> Snapshot {
        snapshot_from(
            &proxy,
            persisted,
            path,
            Ok(()),
            |_| fixture_global(""),
            |_, path| Ok(format!("仓库：{}", path.display())),
            |_| None,
        )
    }

    #[test]
    fn stale_proxy_sync_refreshes_preview_and_releases_pending_before_retry() {
        let ui = crate::gui::model_fixture::model();
        ui.set_active_page(PageKey::ProxyManagement);
        let pending = PendingProxyWork::wire(&ui);
        let source = MemorySource::new(SystemProxy::from_registry_values(
            1,
            Some("shared:8080"),
            None,
        ));
        source.environment.borrow_mut().user[0] = Some("http://old:8888".into());
        ui.set_proxy_repo_path(format!(" {} ", source.directory.path().display()).into());
        ui.invoke_proxy_visibility_changed();
        assert!(ui.get_proxy_pending());
        ui.set_proxy_git_http_input("pending-draft:8080".into());
        ui.invoke_proxy_git_save();
        pending.complete_config(&ui, &source);
        assert!(source.git_value.borrow().is_none());

        assert_eq!(ui.get_proxy_system_state().as_str(), "已开启");
        assert_eq!(ui.get_proxy_env_http_source().as_str(), "用户级");
        assert_eq!(ui.get_proxy_env_http_value().as_str(), "http://old:8888");
        assert!(ui.get_proxy_env_http_bad());
        assert!(ui.get_proxy_repo_result().contains("无 Git 专用代理"));
        assert!(ui.get_proxy_sync_available());

        ui.invoke_proxy_sync_open();
        assert!(ui.get_proxy_sync_confirm_text().contains("old:8888"));
        assert!(ui.get_proxy_sync_confirm_available());
        ui.invoke_proxy_sync_confirm();
        assert!(ui.get_proxy_sync_confirm_text().is_empty() && ui.get_proxy_writing());
        ui.set_active_page(PageKey::Organizer);
        source.environment.borrow_mut().user[0] = Some("http://changed:7777".into());
        pending.complete_config(&ui, &source);

        assert!(!ui.get_proxy_pending() && !ui.get_proxy_sync_confirm_available());
        assert!(!ui.get_proxy_writing());
        ui.set_active_page(PageKey::ProxyManagement);
        ui.invoke_proxy_visibility_changed();
        pending.complete_config(&ui, &source);
        assert!(ui.get_proxy_error().contains("重新确认"));
        assert_eq!(ui.get_proxy_action_target(), 1);
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "pending-draft:8080");
        assert_eq!(
            ui.get_proxy_env_http_value().as_str(),
            "http://changed:7777"
        );
        ui.invoke_proxy_sync_open();
        assert!(ui.get_proxy_sync_confirm_text().contains("changed:7777"));
        assert!(!ui.get_proxy_sync_confirm_text().contains("old:8888"));

        ui.invoke_proxy_sync_confirm();
        pending.complete_config(&ui, &source);
        assert!(ui.get_proxy_error().is_empty());
        assert_eq!(ui.get_proxy_env_http_value().as_str(), "http://shared:8080");
        assert_eq!(
            ui.get_proxy_env_https_value().as_str(),
            "http://shared:8080"
        );
        ui.invoke_proxy_sync_open();
        assert!(!ui.get_proxy_sync_confirm_available());
        assert!(ui.get_proxy_sync_confirm_text().contains("无需同步"));
    }

    #[test]
    fn git_snapshot_operations_refresh_saved_value_but_reject_split_system_proxy() {
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);
        ui.set_proxy_git_http_input("proxy:8888".into());
        let source = MemorySource::new(SystemProxy::from_registry_values(
            1,
            Some("http=first:8080;https=second:8080"),
            None,
        ));
        ui.invoke_proxy_git_save();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "proxy:8888");
        assert!(ui.get_proxy_git_http_effective().contains("proxy:8888"));
        assert!(ui.get_proxy_error().is_empty());

        ui.invoke_proxy_git_apply_system();
        pending.complete_config(&ui, &source);
        assert!(!ui.get_proxy_pending());
        assert!(ui.get_proxy_error().contains("使用不同的代理"));
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "proxy:8888");

        source.proxy.replace(SystemProxy::from_registry_values(
            1,
            Some("shared:8080"),
            None,
        ));
        ui.invoke_proxy_git_apply_system();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "http://shared:8080");
        assert!(ui.get_proxy_error().is_empty());
        assert!(ui.get_proxy_git_system_available());

        source.proxy.replace(SystemProxy::from_registry_values(0, None, None));
        ui.set_proxy_repo_path(source.directory.path().display().to_string().into());
        ui.invoke_proxy_repo_check();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_system_state().as_str(), "未开启（直连）");
        assert!(!ui.get_proxy_sync_available());
        assert!(!ui.get_proxy_has_issues());
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "http://shared:8080");
        assert!(ui.get_proxy_repo_result().contains("http://shared:8080"));

        source.git_included.replace(Some("override:9090".into()));
        ui.invoke_proxy_refresh();
        pending.complete_config(&ui, &source);
        assert!(ui.get_proxy_git_editable());
        assert!(ui.get_proxy_git_http_effective().contains("included.cfg"));
        assert!(ui.get_proxy_repo_result().contains("override:9090"));

        ui.set_proxy_git_http_input(" ".into());
        ui.invoke_proxy_git_save();
        pending.complete_config(&ui, &source);
        assert!(ui.get_proxy_error().is_empty());
        assert!(ui.get_proxy_git_http_input().is_empty());
        assert!(ui.get_proxy_repo_result().contains("无 Git 专用代理"));
        assert!(source.git_included.borrow().is_none());
        assert!(source.git_value.borrow().is_none());
    }

    #[test]
    fn failed_git_save_keeps_invalid_draft_for_correction() {
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);
        let source = MemorySource::new(SystemProxy::default());
        source.git_value.replace(Some("old:8080".into()));
        ui.set_proxy_git_http_input("not a proxy address".into());
        ui.invoke_proxy_git_save();
        pending.complete_config(&ui, &source);
        assert!(ui.get_proxy_error().contains("Git 代理地址不正确"));
        assert_eq!(
            ui.get_proxy_git_http_input().as_str(),
            "not a proxy address"
        );
        assert!(ui.get_proxy_git_http_effective().contains("old:8080"));

        ui.set_proxy_git_http_input("fixed:9090".into());
        ui.invoke_proxy_git_save();
        pending.complete_config(&ui, &source);
        assert!(ui.get_proxy_error().is_empty());
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "fixed:9090");
        assert!(ui.get_proxy_git_http_effective().contains("fixed:9090"));
    }

    #[test]
    fn snapshot_actions_respect_pending_visibility_and_confirmation() {
        for action in [
            SnapshotAction::Visible,
            SnapshotAction::Refresh,
            SnapshotAction::RepoCheck,
            SnapshotAction::Sync,
            SnapshotAction::SaveGit,
            SnapshotAction::UseSystemGit,
        ] {
            assert!(!action.allowed(PageKey::ProxyManagement, true, true));
            assert!(action.allowed(PageKey::ProxyManagement, false, true));
        }
        assert!(!SnapshotAction::Visible.allowed(PageKey::Organizer, false, true));
        assert!(!SnapshotAction::Sync.allowed(PageKey::ProxyManagement, false, false));
        assert!(SnapshotAction::Refresh.allowed(PageKey::ProxyManagement, false, false));
        assert_eq!(current_repo_path("  ".into()), None);
        assert_eq!(
            current_repo_path(" repo ".into()).as_deref(),
            Some(" repo ")
        );
    }

    // PM-02 / PM-04：系统只列出无法转换的例外时，不额外扩大直连范围。
    #[test]
    fn proxy_env_sync_keeps_unrepresentable_bypass() {
        let persisted = PersistedEnv::default();
        let disabled = SystemProxy::from_registry_values(0, Some("127.0.0.1:7890"), None);
        let (rows, plan) = plan_env(&disabled, (&persisted).into());
        assert!(rows
            .iter()
            .all(|row| row.status.label() == "只显示" && !row.status.bad()));
        assert!(plan.changes.is_empty());

        let enabled =
            SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("*.chip.*"));
        let (rows, plan) = plan_env(&enabled, (&persisted).into());
        assert_eq!(rows[0].status.label(), "未配置");
        assert_eq!(rows[3].status.label(), "已适配");
        assert!(!rows[3].status.bad());
        let names: Vec<_> = plan.changes.iter().map(|change| change.name).collect();
        assert_eq!(names, ["http_proxy", "https_proxy"]);
        assert!(sync_confirm_text(&plan).contains("NO_PROXY"));
    }

    #[test]
    fn blank_proxy_slots_use_actual_fallback_and_keep_equivalent_expanded_bypass() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("http=shared:8080;https=;socks="),
            Some("*.corp.example"),
        );
        let mut persisted = env([None, None, Some("socks5://old:1080"), None], [None; 4]);
        persisted.user[3] = EnvEntry {
            raw: Some("%CORP_BYPASS%"),
            expanded: Some(".corp.example"),
            unavailable: false,
        };
        let (rows, plan) = plan_env(&proxy, persisted);
        assert!(!rows[3].status.bad());
        assert!(rows[3].value.contains("%CORP_BYPASS%") && rows[3].value.contains(".corp.example"));
        assert_eq!(git::system_endpoint(&proxy).as_deref(), Ok("http://shared:8080"));
        let mut writes = Vec::new();
        apply_env_plan_with(&plan, &proxy, persisted, |name, value| {
            writes.push((name.to_owned(), value.map(str::to_owned)));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            writes,
            [
                ("http_proxy".to_owned(), Some("http://shared:8080".to_owned())),
                ("https_proxy".to_owned(), Some("http://shared:8080".to_owned())),
                ("all_proxy".to_owned(), None),
            ]
        );
    }

    #[test]
    fn malformed_windows_endpoint_never_overwrites_a_valid_user_proxy() {
        let sys =
            SystemProxy::from_registry_values(1, Some("http=proxy:invalid;https=valid:8080"), None);
        let persisted = env([Some("http://user:8080"), None, None, None], [None; 4]);
        let (rows, plan) = plan_env(&sys, persisted);
        assert_eq!(rows[0].status.label(), "系统端点无效");
        assert_eq!(rows[0].value, "http://user:8080");
        assert_eq!(
            plan.changes
                .iter()
                .map(|change| change.name)
                .collect::<Vec<_>>(),
            ["https_proxy", "no_proxy"]
        );
        assert!(sync_confirm_text(&plan).contains("Windows 代理地址无效，保留原值"));
        let snapshot = offline_snapshot(sys, persisted, None);
        assert!(snapshot.git_note.contains("系统代理地址不正确"));
        assert!(!snapshot.git_system_available);
    }

    #[test]
    fn proxy_display_and_empty_plan_text() {
        assert_eq!(display_value(None), "（未设置）");
        assert_eq!(display_value(Some("")), "（已设置为空）");
        assert_eq!(display_value(Some("127.0.0.1:7890")), "127.0.0.1:7890");
        assert_eq!(
            sync_confirm_text(&EnvPlan::default()),
            "环境变量已与系统代理一致，无需同步。"
        );
        let plan = EnvPlan {
            sync_available: true,
            changes: vec![SyncChange {
                name: "http_proxy",
                old_user: None,
                machine_value: Some("127.0.0.1:1".into()),
                expanded: None,
                new_value: Some("127.0.0.1:7890".into()),
            }],
            notes: vec!["no_proxy 无法等价转换".into()],
            ..Default::default()
        };
        let text = sync_confirm_text(&plan);
        assert!(text.contains("http_proxy"), "{text}");
        assert!(text.contains("127.0.0.1:1 → 127.0.0.1:7890"), "{text}");
        assert!(text.contains("no_proxy 无法等价转换"), "{text}");
    }

    #[test]
    fn sync_clears_stale_socks_but_preserves_user_bypass_when_system_would_take_over() {
        let proxy = SystemProxy::from_registry_values(1, Some("shared:8080"), Some("*.chip.*"));
        let persisted = env(
            [
                Some("http://shared:8080"),
                Some("http://shared:8080"),
                Some("socks5://user:1080"),
                Some("junk.example"),
            ],
            [
                None,
                None,
                Some("socks5://machine:1080"),
                Some("machine.example"),
            ],
        );
        let (rows, plan) = plan_env(&proxy, persisted);
        assert!(rows[2].status.bad() && rows[3].status.bad());
        let names: Vec<_> = plan.changes.iter().map(|change| change.name).collect();
        assert_eq!(names, ["all_proxy"]);
        assert_eq!(plan.changes[0].new_value, None);
        assert!(plan.changes.iter().all(|change| change.old_user.is_some()));
        let text = sync_confirm_text(&plan);
        assert!(text.contains("all_proxy") && text.contains("不能清除用户级 NO_PROXY"));
        assert!(text.contains("清除"));
        assert!(text.contains("系统级"));
        let mut writes = Vec::new();
        apply_env_plan_with(&plan, &proxy, persisted, |name, value| {
            writes.push((name.to_owned(), value.map(str::to_owned)));
            Ok(())
        })
        .unwrap();
        assert_eq!(writes, [("all_proxy".to_owned(), None)]);

        let machine_only = env(
            [None; 4],
            [
                Some("http://shared:8080"),
                Some("http://shared:8080"),
                Some("socks5://machine:1080"),
                Some("machine.example"),
            ],
        );
        let (_, plan) = plan_env(&proxy, machine_only);
        assert!(plan.changes.is_empty());
        assert!(plan.notes.iter().any(|note| note.contains("保留现状")));
    }

    #[test]
    fn missing_persisted_proxy_variable_warns_at_top_even_if_process_has_a_value() {
        let mut source = MemorySource::new(SystemProxy::from_registry_values(
            1,
            Some("shared:8080"),
            Some("*.corp.example"),
        ));
        source.environment.borrow_mut().user = [
            None,
            Some("http://shared:8080".into()),
            None,
            Some(".corp.example".into()),
        ];
        source.process[0] = Some("http://old:8080".into());
        source.git_value.replace(Some("http://shared:8080".into()));
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);

        ui.invoke_proxy_refresh();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_env_http_status().as_str(), "未配置");
        assert_eq!(ui.get_proxy_env_all_status().as_str(), "正常");
        assert!(ui.get_proxy_conclusion().contains("命令行可能无法联网"));
        assert!(ui.get_proxy_sync_available());

        source.environment.borrow_mut().user[0] = Some("http://shared:8080".into());
        ui.invoke_proxy_refresh();
        pending.complete_config(&ui, &source);
        assert!(!ui.get_proxy_conclusion().contains("命令行可能无法联网"));
        assert!(!ui.get_proxy_has_issues());
    }

    #[test]
    fn enabled_proxy_without_a_usable_address_is_not_off_and_does_not_sync() {
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);
        let source = MemorySource::new(SystemProxy::from_registry_values(
            1,
            Some("shared:8080"),
            None,
        ));
        source.environment.borrow_mut().user[0] = Some("http://old:8080".into());
        source.git_value.replace(Some("http://old:8080".into()));
        ui.invoke_proxy_refresh();
        pending.complete_config(&ui, &source);
        ui.invoke_proxy_sync_open();
        assert!(ui.get_proxy_sync_confirm_available());

        // 确认前 Windows 仍开启手动代理，但有效地址已被清除。
        source
            .proxy
            .replace(SystemProxy::from_registry_values(1, None, None));
        ui.invoke_proxy_sync_confirm();
        pending.complete_config(&ui, &source);
        assert!(ui.get_proxy_error().contains("未写入"));
        assert_eq!(
            source.environment.borrow().user[0].as_deref(),
            Some("http://old:8080")
        );
        assert!(source.environment.borrow().user[3].is_none());

        for address in [None, Some(""), Some("http=bad:port;socks=wrong:port")] {
            source
                .proxy
                .replace(SystemProxy::from_registry_values(1, address, None));
            ui.invoke_proxy_refresh();
            pending.complete_config(&ui, &source);
            let state = ui.get_proxy_system_state();
            assert!(
                state.contains("已开启") && state.contains("无有效地址"),
                "{state}"
            );
            assert!(ui.get_proxy_conclusion().contains("没有有效的代理地址"));
            assert!(ui.get_proxy_has_issues());
            assert_eq!(ui.get_proxy_env_http_status().as_str(), "只显示");
            assert!(!ui.get_proxy_sync_available());
            assert!(!ui.get_proxy_git_system_available());

            ui.invoke_proxy_sync_open();
            assert!(ui.get_proxy_sync_confirm_text().is_empty());
            ui.invoke_proxy_git_apply_system();
            pending.complete_config(&ui, &source);
            assert!(ui.get_proxy_error().contains("没有有效的代理地址"));
            assert_eq!(source.git_value.borrow().as_deref(), Some("http://old:8080"));
        }
    }

    #[test]
    fn disabled_system_proxy_still_shows_saved_endpoints_and_bypass() {
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);
        let source = MemorySource::new(SystemProxy::from_registry_values(
            0,
            Some("http=stored:8080;https=secure:8443;socks=socks:1080"),
            Some("*.corp.example;<local>"),
        ));
        ui.invoke_proxy_refresh();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_system_state().as_str(), "未开启（直连）");
        assert_eq!(ui.get_proxy_system_http().as_str(), "http://stored:8080");
        assert_eq!(ui.get_proxy_system_https().as_str(), "http://secure:8443");
        assert_eq!(ui.get_proxy_system_socks().as_str(), "socks5://socks:1080");
        assert_eq!(
            ui.get_proxy_system_bypass().as_str(),
            "*.corp.example;<local>"
        );
        assert!(!ui.get_proxy_sync_available());
        assert_eq!(ui.get_proxy_env_http_status().as_str(), "只显示");
        assert!(ui.get_proxy_conclusion().contains("只显示配置"));
    }

    #[test]
    fn unreadable_effective_variable_prevents_an_all_clear_sync_preview() {
        let proxy = SystemProxy::from_registry_values(1, Some("shared:8080"), Some("127.0.0.1"));
        for user_unavailable in [true, false] {
            let mut values = env(
                [None, Some("http://shared:8080"), None, Some("127.0.0.1")],
                [None; 4],
            );
            values.user[0].unavailable = user_unavailable;
            values.machine[0].unavailable = !user_unavailable;
            let (rows, plan) = plan_env(&proxy, values);
            assert_eq!(rows[0].status.label(), "无法确认");
            assert!(plan.changes.is_empty());
            let preview = sync_confirm_text(&plan);
            assert!(preview.contains("检查不完整"), "{preview}");
            assert!(preview.contains("http_proxy"), "{preview}");
            assert!(!preview.contains("已与系统代理一致"), "{preview}");
        }
    }

    #[test]
    fn missing_git_keeps_g_17_note_and_does_not_fail_env_check() {
        let enabled = SystemProxy::from_registry_values(1, Some("shared:8080"), None);
        let equal = env(
            [
                Some("http://shared:8080"),
                Some("http://shared:8080"),
                None,
                Some("10.242.201.214"),
            ],
            [None; 4],
        );
        let snapshot = snapshot_from(
            &enabled,
            equal,
            None,
            Err::<(), _>("未安装 Git".into()),
            |_| panic!("Git 不可用时不应读取配置"),
            |_, _| panic!("无仓库路径时不应查询仓库"),
            |_| None,
        );
        assert!(!snapshot.git_found);
        assert!(!snapshot.git_system_available);
        assert!(!snapshot.has_issues);
        assert!(snapshot.git_note.contains("未安装 Git"));
        assert!(snapshot
            .git_note
            .contains("Git 命令行不自动借用系统代理"));
        assert!(snapshot.conclusion.contains("环境变量与系统配置一致"));
        assert!(snapshot.conclusion.contains("Git 不可用"));
        assert!(!snapshot.conclusion.contains("均与系统配置一致"));
    }

    #[test]
    fn repo_check_preserves_git_draft_while_refresh_reloads_saved_value() {
        let ui = crate::gui::model_fixture::model();
        let pending = PendingProxyWork::wire(&ui);
        let source = MemorySource::new(SystemProxy::default());
        source.git_value.replace(Some("saved:8080".into()));
        ui.set_proxy_repo_path(source.directory.path().display().to_string().into());
        ui.set_proxy_git_http_input("draft:9090".into());
        ui.invoke_proxy_repo_check();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "draft:9090");
        assert!(ui.get_proxy_repo_result().contains("saved:8080（全局）"));

        ui.invoke_proxy_refresh();
        pending.complete_config(&ui, &source);
        assert_eq!(ui.get_proxy_git_http_input().as_str(), "saved:8080");
    }

    #[test]
    fn sync_audit_logs_no_proxy_changes_instead_of_invalid_url() {
        let proxy = SystemProxy::from_registry_values(
            1,
            Some("shared:8080"),
            Some("*.corp.example;<local>"),
        );
        let persisted = env(
            [
                Some("http://shared:8080"),
                Some("http://shared:8080"),
                None,
                Some("old.example"),
            ],
            [None; 4],
        );
        let (_, plan) = plan_env(&proxy, persisted);
        let (result, events) = audit::capture(|| {
            apply_env_plan_with(&plan, &proxy, persisted, |_, _| Ok(()))
        });
        result.unwrap();
        let change = events
            .iter()
            .find(|fields| {
                fields.get("event") == Some("proxy_sync_write_requested")
                    && fields.get("name") == Some("no_proxy")
            })
            .unwrap();
        let old = change.get("old_user_endpoint").unwrap();
        let new = change.get("new_user_endpoint").unwrap();
        assert!(old.contains("old.example"), "{old}");
        assert!(!old.contains("[invalid_url]"), "{old}");
        assert!(new.contains(".corp.example"), "{new}");
        assert!(!new.contains("[invalid_url]"), "{new}");
    }
}
