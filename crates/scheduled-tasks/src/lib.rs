//! Persistent, per-user scheduled command service.
#[cfg(any(windows, test))]
pub mod exceed;
mod runner;
mod service;
mod storage;

pub use storage::{validate_environment_names, Observer};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 在当前进程直接执行固定的 CodeAgent 刷新；不访问定时任务服务或记录。
/// 取消或执行超时时终止刷新进程树。调用方负责协调并发刷新。
pub fn refresh_codeagent(cancel: &dyn Fn() -> bool) -> Result<(), String> {
    if cancel() {
        return Err("CodeAgent 刷新已取消".into());
    }
    #[cfg(windows)]
    return runner::refresh_codeagent(cancel);
    #[cfg(not(windows))]
    Err("当前系统不支持 CodeAgent 刷新".into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntervalUnit {
    Minutes,
    Hours,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub name: String,
    pub command: String,
    pub working_directory: String,
    pub interval: u64,
    pub unit: IntervalUnit,
    pub enabled: bool,
    pub shell: String,
    pub environment: BTreeMap<String, String>,
    pub timeout_seconds: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct TaskStatus {
    pub task: Task,
    pub running: bool,
    pub running_run: Option<i64>,
    pub current_status: String,
    pub last_result: String,
    pub next_run: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub running: bool,
    pub pid: Option<u32>,
    pub tasks: Vec<TaskStatus>,
}

#[derive(Clone, Debug)]
pub struct RunRecord {
    pub id: i64,
    pub task_id: i64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub duration_ms: Option<u64>,
    pub trigger: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub command: String,
    pub working_directory: String,
    pub truncated: bool,
    pub launch_failure: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RunLog {
    pub record: RunRecord,
    pub stdout: String,
    pub stderr: String,
}

pub fn list() -> Result<Snapshot, String> {
    Observer::open()?.list()
}
pub fn save(task: &Task) -> Result<i64, String> {
    storage::save(task)
}
pub fn save_edit(task: &Task, update_enabled: bool) -> Result<i64, String> {
    storage::save_edit(task, update_enabled)
}
pub fn delete(task_id: i64) -> Result<(), String> {
    storage::delete(task_id)
}
pub fn set_enabled(task_id: i64, enabled: bool) -> Result<(), String> {
    storage::set_enabled(task_id, enabled)
}
pub fn run_now(task_id: i64) -> Result<(), String> {
    storage::request_run(task_id)
}
pub fn stop_run(task_id: i64, run_id: i64) -> Result<(), String> {
    storage::request_stop(task_id, run_id)
}
pub fn history(task_id: i64) -> Result<Vec<RunRecord>, String> {
    Observer::open()?.history(task_id)
}
pub fn read_log(run_id: i64) -> Result<RunLog, String> {
    Observer::open()?.read_log(run_id)
}
/// Start or reuse the independent service without querying the task list.
pub fn ensure_started() -> Result<(), String> {
    #[cfg(windows)]
    return service::ensure_hosted();
    #[cfg(not(windows))]
    service::ensure_started(std::env::current_exe().map_err(|_| "无法定位定时任务后台程序")?)
}
pub fn serve() -> Result<(), String> {
    service::serve()
}
pub fn stop_service() -> Result<(), String> {
    service::stop_service()
}
pub fn stop_if_idle(expected_pid: u32) -> Result<(), String> {
    service::stop_if_idle(expected_pid)
}

#[cfg(test)]
mod trace_fixture;
