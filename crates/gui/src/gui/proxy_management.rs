//! 代理管理（PM-01～PM-08）：三处配置查看、系统代理开启时的一致性判定、
//! 用户级环境变量与全局 Git 代理的直接配置、双路径延迟测试。仅 Windows 注册。
use super::{AppWindow, ComponentHandle};
use jchtools_foundation::{
    logging,
    proxy_config::{self, PersistedEnv, ProxyCheck, PROXY_ENV_NAMES},
    system_proxy::{self, SystemProxy},
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

mod git;
mod latency;

pub(super) const SCREEN: i32 = 15;

const TEST_RUNNING: &str = "测试中…";

#[derive(Clone, Default)]
struct EnvRow {
    value: String,
    source: String,
    status: String,
    bad: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct SyncChange {
    name: &'static str,
    old_user: Option<String>,
    machine_value: Option<String>,
    new_value: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct EnvPlan {
    changes: Vec<SyncChange>,
    blocked: Vec<String>,
}

struct Snapshot {
    conclusion: String,
    system_enabled: bool,
    system_http: String,
    system_https: String,
    system_socks: String,
    system_bypass: String,
    env_rows: [EnvRow; 4],
    process_note: String,
    env_plan: EnvPlan,
    git_found: bool,
    git_effective: String,
    git_input: String,
    git_system_available: bool,
    git_note: String,
    repo_result: String,
}

struct RunningTest {
    batch: Arc<latency::ProbeBatch>,
    completed: u8,
}

#[derive(Default)]
struct Shared {
    last_plan: Mutex<EnvPlan>,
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

/// PM-02 / PM-04：诊断针对生效值；预览只使用用户级可写且不会改变不相关配置的变更。
fn plan_env(proxy: &SystemProxy, persisted: &PersistedEnv) -> ([EnvRow; 4], EnvPlan) {
    let enabled = proxy.is_enabled();
    let bypass = proxy_config::no_proxy_syntax(proxy);
    let expected = [
        proxy_config::endpoint_for_scheme(proxy, "http"),
        proxy_config::endpoint_for_scheme(proxy, "https"),
        proxy.socks_endpoint().map(ToOwned::to_owned),
        bypass.as_ref().ok().cloned().flatten(),
    ];
    let mut rows: [EnvRow; 4] = Default::default();
    let mut plan = EnvPlan::default();
    for (i, name) in PROXY_ENV_NAMES.into_iter().enumerate() {
        let effective = persisted.effective(name);
        let actual = effective.map(|value| value.value);
        let desired = expected[i].as_deref();
        let row = &mut rows[i];
        row.value = display_value(actual);
        row.source = match effective {
            None => "未设置",
            Some(value) if value.from_user => "用户级",
            Some(_) => "系统级",
        }
        .to_owned();
        row.status = if enabled { "无法比较" } else { "只显示" }.to_owned();
        if !enabled {
            continue;
        }
        row.bad = true;
        let check = if name == "no_proxy" {
            if let Err(reason) = &bypass {
                row.status = "无法等价转换".into();
                plan.blocked.push(reason.clone());
                continue;
            }
            proxy_config::check_no_proxy(proxy, actual)
        } else {
            if desired.is_some_and(|value| proxy_config::normalize_proxy(value).is_none()) {
                row.status = "系统端点无效".into();
                plan.blocked
                    .push(format!("{name} 对应的 Windows 代理地址无效，保留原值。"));
                continue;
            }
            proxy_config::check_endpoint(desired, actual)
        };
        row.status = check.label().to_owned();
        row.bad = check != ProxyCheck::Ok;
        if !row.bad {
            continue;
        }
        let old_user = persisted.user_value(name);
        let machine = persisted.machine_value(name);
        if desired.is_none() && machine.is_some() {
            plan.blocked
                .push(format!("{name} 有系统级配置，本页不能清除；保留现状。"));
            continue;
        }
        if old_user != desired {
            plan.changes.push(SyncChange {
                name,
                old_user: old_user.map(ToOwned::to_owned),
                machine_value: machine.map(ToOwned::to_owned),
                new_value: expected[i].clone(),
            });
        }
    }
    (rows, plan)
}

fn process_note(persisted: &PersistedEnv) -> String {
    let diffs: Vec<_> = PROXY_ENV_NAMES
        .into_iter()
        .filter_map(|name| {
            let item = persisted.effective(name);
            let process = logging::environment_var(name).and_then(|value| value.into_string().ok());
            (process.as_deref() != item.map(|item| item.value))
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

fn build_snapshot(repo_path: Option<String>) -> Snapshot {
    let proxy = system_proxy::read();
    let persisted = PersistedEnv::read();
    let (env_rows, env_plan) = plan_env(&proxy, &persisted);
    let enabled = proxy.is_enabled();
    let git = git::Git::find();
    let desired_git = git::system_endpoint(&proxy);
    let mut git_effective = "—".to_owned();
    let mut git_input = String::new();
    let mut git_note =
        "Git 命令行不自动借用系统代理；工具箱里的 Git 工具在没有显式配置时才借用系统代理。"
            .to_owned();
    let (git_problem, git_writable) = match &git {
        Ok(git) => match git.global() {
            Ok(value) => {
                git_effective = git::shown(value.as_ref());
                let actual = value.as_ref().map(|item| item.text.as_str());
                git_input = actual.unwrap_or_default().to_owned();
                let problem = match &desired_git {
                    Ok(desired) => {
                        let check = match actual {
                            None => ProxyCheck::Missing,
                            Some("") => ProxyCheck::Empty,
                            Some(actual) => match git::normalized(actual) {
                                None => ProxyCheck::Malformed,
                                Some(actual)
                                    if git::normalized(desired).as_ref() == Some(&actual) =>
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
                if enabled {
                    if let Err(reason) = &desired_git {
                        git_note = format!("{reason} {git_note}");
                    }
                }
                (problem, true)
            }
            Err(error) => {
                git_effective = format!("读取失败：{error}");
                (Some("Git 全局代理无法读取".to_owned()), false)
            }
        },
        Err(error) => {
            git_note = error.clone();
            (Some("Git 不可用".to_owned()), false)
        }
    };
    let conclusion = if enabled {
        let problems: Vec<_> = PROXY_ENV_NAMES
            .into_iter()
            .zip(&env_rows)
            .filter(|(_, row)| row.bad)
            .map(|(name, row)| format!("{name} {}", row.status))
            .chain(git_problem)
            .collect();
        if problems.is_empty() {
            "环境变量与 Git 通用代理均与系统配置一致；实际连通性可用下方测试确认。".to_owned()
        } else {
            format!("系统代理已开启；{}。", problems.join("；"))
        }
    } else {
        "系统代理未开启。只显示配置，不判断是否一致。".to_owned()
    };
    let system_bypass = proxy.bypass_entries().join("；");
    let repo_result = match (repo_path, &git) {
        (Some(path), Ok(git)) => git
            .repo_result(Path::new(path.trim()))
            .unwrap_or_else(|error| error),
        _ => String::new(),
    };
    Snapshot {
        conclusion,
        system_enabled: enabled,
        system_http: display_value(proxy.http_endpoint()),
        system_https: display_value(proxy.https_endpoint()),
        system_socks: display_value(proxy.socks_endpoint()),
        system_bypass: if system_bypass.is_empty() {
            "（无）".into()
        } else {
            system_bypass
        },
        env_rows,
        process_note: process_note(&persisted),
        env_plan,
        git_found: git_writable,
        git_effective,
        git_input,
        git_system_available: git_writable && desired_git.is_ok(),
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
            lines.push(format!(
                "{}：{scope} {} → {after}",
                change.name,
                display_value(old)
            ));
        }
    }
    if lines.is_empty() && plan.blocked.is_empty() {
        return "环境变量已与系统代理一致，无需同步。".to_owned();
    }
    lines.extend(plan.blocked.iter().cloned());
    lines.join("\n")
}

fn clear_confirm(ui: &AppWindow) {
    ui.set_proxy_sync_confirm_text("".into());
    ui.set_proxy_sync_confirm_available(false);
}

fn apply_snapshot(ui: &AppWindow, snapshot: &Snapshot) {
    ui.set_proxy_pending(false);
    ui.set_proxy_conclusion(snapshot.conclusion.clone().into());
    ui.set_proxy_system_state(if snapshot.system_enabled {
        "已开启".into()
    } else {
        "未开启（直连）".into()
    });
    ui.set_proxy_system_http(snapshot.system_http.clone().into());
    ui.set_proxy_system_https(snapshot.system_https.clone().into());
    ui.set_proxy_system_socks(snapshot.system_socks.clone().into());
    ui.set_proxy_system_bypass(snapshot.system_bypass.clone().into());
    let names = ["http", "https", "all", "noproxy"];
    for (index, short) in names.iter().enumerate() {
        let row = &snapshot.env_rows[index];
        match *short {
            "http" => {
                ui.set_proxy_env_http_value(row.value.clone().into());
                ui.set_proxy_env_http_source(row.source.clone().into());
                ui.set_proxy_env_http_status(row.status.clone().into());
                ui.set_proxy_env_http_bad(row.bad);
            }
            "https" => {
                ui.set_proxy_env_https_value(row.value.clone().into());
                ui.set_proxy_env_https_source(row.source.clone().into());
                ui.set_proxy_env_https_status(row.status.clone().into());
                ui.set_proxy_env_https_bad(row.bad);
            }
            "all" => {
                ui.set_proxy_env_all_value(row.value.clone().into());
                ui.set_proxy_env_all_source(row.source.clone().into());
                ui.set_proxy_env_all_status(row.status.clone().into());
                ui.set_proxy_env_all_bad(row.bad);
            }
            _ => {
                ui.set_proxy_env_noproxy_value(row.value.clone().into());
                ui.set_proxy_env_noproxy_source(row.source.clone().into());
                ui.set_proxy_env_noproxy_status(row.status.clone().into());
                ui.set_proxy_env_noproxy_bad(row.bad);
            }
        }
    }
    ui.set_proxy_process_note(snapshot.process_note.clone().into());
    ui.set_proxy_sync_available(snapshot.system_enabled);
    ui.set_proxy_git_found(snapshot.git_found);
    ui.set_proxy_git_system_available(snapshot.git_system_available);
    ui.set_proxy_git_http_effective(snapshot.git_effective.clone().into());
    ui.set_proxy_git_http_input(snapshot.git_input.clone().into());
    ui.set_proxy_git_note(snapshot.git_note.clone().into());
    ui.set_proxy_repo_result(snapshot.repo_result.clone().into());
}

fn spawn_snapshot_work(
    weak: slint::Weak<AppWindow>,
    shared: Arc<Shared>,
    repo_path: Option<String>,
    work: impl FnOnce() -> Result<(), String> + Send + 'static,
) {
    // 入口均由 proxy-pending 串行化，完成回调是唯一解除 pending 的位置。
    std::thread::spawn(move || {
        let _operation = logging::operation_span("proxy_management", "配置操作").entered();
        let action_error = work().err();
        let snapshot = build_snapshot(repo_path);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            clear_confirm(&ui);
            ui.set_proxy_error(action_error.unwrap_or_default().into());
            apply_snapshot(&ui, &snapshot);
            *shared.last_plan.lock().unwrap() = snapshot.env_plan;
        });
    });
}

fn apply_env_plan(expected: &EnvPlan) -> Result<(), String> {
    let proxy = system_proxy::read();
    let persisted = PersistedEnv::read();
    let (_, current) = plan_env(&proxy, &persisted);
    if !proxy.is_enabled() || &current != expected {
        tracing::warn!(event = "proxy_sync_stale", "配置已变化，未写入代理环境变量");
        return Err("系统代理或环境变量已变化，未写入。请查看刷新结果并重新确认。".to_owned());
    }
    let mut applied = 0;
    for change in &current.changes {
        tracing::info!(
            event = "proxy_sync_write_requested",
            name = change.name,
            old_user_present = change.old_user.is_some(),
            old_user_endpoint = change.old_user.as_deref().map(logging::safe_endpoint),
            system_endpoint = change.machine_value.as_deref().map(logging::safe_endpoint),
            new_user_present = change.new_value.is_some(),
            new_user_endpoint = change.new_value.as_deref().map(logging::safe_endpoint),
            "按已确认的变更修改用户级环境变量"
        );
        proxy_config::write_user_proxy_var(change.name, change.new_value.as_deref())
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

pub(super) fn wire_proxy_management(ui: &AppWindow) {
    let shared = Arc::new(Shared::default());
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_visibility_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_screen() != SCREEN || ui.get_proxy_pending() {
                return;
            }
            ui.set_proxy_pending(true);
            ui.set_proxy_error("".into());
            let repo = current_repo_path(&ui);
            spawn_snapshot_work(weak.clone(), shared.clone(), repo, || Ok(()));
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_refresh(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_proxy_pending() {
                return;
            }
            ui.set_proxy_pending(true);
            ui.set_proxy_error("".into());
            let repo = current_repo_path(&ui);
            spawn_snapshot_work(weak.clone(), shared.clone(), repo, || Ok(()));
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_sync_open(move || {
            let Some(ui) = weak.upgrade() else { return };
            let plan = shared.last_plan.lock().unwrap();
            ui.set_proxy_sync_confirm_text(sync_confirm_text(&plan).into());
            ui.set_proxy_sync_confirm_available(!plan.changes.is_empty());
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_proxy_sync_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                clear_confirm(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_sync_confirm(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_proxy_pending() || !ui.get_proxy_sync_confirm_available() {
                return;
            }
            let plan = shared.last_plan.lock().unwrap().clone();
            clear_confirm(&ui);
            ui.set_proxy_pending(true);
            ui.set_proxy_error("".into());
            let repo = current_repo_path(&ui);
            spawn_snapshot_work(weak.clone(), shared.clone(), repo, move || {
                apply_env_plan(&plan)
            });
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_git_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_proxy_pending() {
                return;
            }
            let value = ui.get_proxy_git_http_input().to_string();
            ui.set_proxy_pending(true);
            ui.set_proxy_error("".into());
            let repo = current_repo_path(&ui);
            spawn_snapshot_work(weak.clone(), shared.clone(), repo, move || {
                git::Git::find()?.save(&value)
            });
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_git_apply_system(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_proxy_pending() {
                return;
            }
            ui.set_proxy_pending(true);
            ui.set_proxy_error("".into());
            let repo = current_repo_path(&ui);
            spawn_snapshot_work(weak.clone(), shared.clone(), repo, || {
                let value = git::system_endpoint(&system_proxy::read()).map_err(str::to_owned)?;
                git::Git::find()?.save(&value)
            });
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_repo_check(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_proxy_pending() {
                return;
            }
            ui.set_proxy_pending(true);
            ui.set_proxy_error("".into());
            let repo = current_repo_path(&ui);
            spawn_snapshot_work(weak.clone(), shared.clone(), repo, || Ok(()));
        });
    }
    {
        let weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_proxy_test_start(move || {
            let Some(ui) = weak.upgrade() else { return };
            start_test(&ui, &shared);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_proxy_test_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                cancel_test(&ui, &shared);
            }
        });
    }
}

fn start_test(ui: &AppWindow, shared: &Arc<Shared>) {
    let batch = Arc::new(latency::ProbeBatch::default());
    {
        let mut state = shared.testing.lock().unwrap();
        if state.is_some() {
            return;
        }
        *state = Some(RunningTest {
            batch: batch.clone(),
            completed: 0,
        });
    }
    ui.set_proxy_testing(true);
    for index in 0..6 {
        set_test_result(ui, index, TEST_RUNNING);
    }

    let weak = Mutex::new(ui.as_weak());
    let state = Arc::downgrade(shared);
    std::thread::spawn(move || {
        batch.run(|index, value| {
            let state = state.clone();
            let batch = batch.clone();
            let ui_weak = weak.lock().unwrap().clone();
            let _ = ui_weak.upgrade_in_event_loop(move |ui| {
                if let Some(state) = state.upgrade() {
                    finish_path(&ui, &state, &batch, index, &value);
                }
            });
        });
        let _ = weak.into_inner().unwrap().upgrade_in_event_loop(move |ui| {
            if let Some(state) = state.upgrade() {
                finish_test(&ui, &state, &batch);
            }
        });
    });
}

fn finish_path(
    ui: &AppWindow,
    shared: &Shared,
    batch: &Arc<latency::ProbeBatch>,
    index: usize,
    value: &str,
) {
    let mut state = shared.testing.lock().unwrap();
    if let Some(run) = state.as_mut().filter(|run| Arc::ptr_eq(&run.batch, batch)) {
        run.completed |= 1 << index;
        set_test_result(ui, index, value);
    }
}

fn finish_test(ui: &AppWindow, shared: &Shared, batch: &Arc<latency::ProbeBatch>) {
    let mut state = shared.testing.lock().unwrap();
    if state
        .as_ref()
        .is_some_and(|run| Arc::ptr_eq(&run.batch, batch))
    {
        let completed = state.take().unwrap().completed;
        finish_pending_paths(ui, completed, "失败：未收到结果");
    }
}

fn cancel_test(ui: &AppWindow, shared: &Shared) {
    if let Some(run) = shared.testing.lock().unwrap().take() {
        run.batch.cancel();
        finish_pending_paths(ui, run.completed, "已取消");
    }
}

fn finish_pending_paths(ui: &AppWindow, completed: u8, label: &str) {
    for index in 0..6 {
        if completed & (1 << index) == 0 {
            set_test_result(ui, index, label);
        }
    }
    ui.set_proxy_testing(false);
}

fn current_repo_path(ui: &AppWindow) -> Option<String> {
    let text = ui.get_proxy_repo_path().to_string();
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
mod tests {
    use super::*;

    // PM-02 / PM-04：不可等价转换的例外不会覆盖持久 NO_PROXY；其余仍可同步。
    #[test]
    fn proxy_env_sync_keeps_unrepresentable_bypass() {
        let persisted = PersistedEnv::default();
        let disabled = SystemProxy::from_registry_values(0, Some("127.0.0.1:7890"), None);
        let (rows, plan) = plan_env(&disabled, &persisted);
        assert!(rows.iter().all(|row| row.status == "只显示" && !row.bad));
        assert!(plan.changes.is_empty());

        let enabled = SystemProxy::from_registry_values(1, Some("127.0.0.1:7890"), Some("<local>"));
        let (rows, plan) = plan_env(&enabled, &persisted);
        assert_eq!(rows[0].status, "未配置");
        assert_eq!(rows[3].status, "无法等价转换");
        let names: Vec<_> = plan.changes.iter().map(|change| change.name).collect();
        assert_eq!(names, ["http_proxy", "https_proxy"]);
        assert!(sync_confirm_text(&plan).contains("NO_PROXY"));
    }

    // PM-07：取消保留已上屏结果；上一轮迟到的回调不能覆盖新一轮。
    #[test]
    fn proxy_test_cancellation_fences_late_results() {
        super::super::gui_tests::with_gui(|app| {
            let ui = &app.ui;
            let shared = Shared::default();
            let first = Arc::new(latency::ProbeBatch::default());
            *shared.testing.lock().unwrap() = Some(RunningTest {
                batch: first.clone(),
                completed: 0,
            });
            ui.set_proxy_testing(true);
            finish_path(ui, &shared, &first, 0, "15 ms");
            cancel_test(ui, &shared);
            assert_eq!(ui.get_proxy_test_google_system().as_str(), "15 ms");
            assert_eq!(ui.get_proxy_test_google_cli().as_str(), "已取消");

            let second = Arc::new(latency::ProbeBatch::default());
            *shared.testing.lock().unwrap() = Some(RunningTest {
                batch: second.clone(),
                completed: 0,
            });
            ui.set_proxy_testing(true);
            finish_path(ui, &shared, &first, 1, "旧结果");
            finish_test(ui, &shared, &first);
            assert!(ui.get_proxy_testing());
            assert_eq!(ui.get_proxy_test_google_cli().as_str(), "已取消");
            finish_path(ui, &shared, &second, 1, "11 ms");
            assert_eq!(ui.get_proxy_test_google_cli().as_str(), "11 ms");
        })
        .unwrap();
    }
}
