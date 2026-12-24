//! 软件使用日按中心本地日期累计；客户端只保存本机已经尝试的日期。
use super::{allowlist, http, login, settings};
use chrono::{DateTime, Local, NaiveDate, TimeZone};
use jchtools_foundation::{app_paths, logging, APP_VERSION};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, path::Path, time::Duration};

const PRODUCT: &str = "秒启工具箱";
pub(super) const PATH: &str = "/software-usage";
pub(super) const SCHEMA: &str = include_str!("software_usage/center.sql");
const REPORT_UNAVAILABLE: &str = "无法读取软件活跃统计，请检查中心本机存储后重新进入此页。";
type Result<T, E = String> = std::result::Result<T, E>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Submission<'a> {
    #[serde(borrow)]
    pub(super) account: Cow<'a, str>,
    #[serde(borrow)]
    pub(super) product: Cow<'a, str>,
    #[serde(borrow)]
    pub(super) version: Cow<'a, str>,
}

impl<'a> Submission<'a> {
    pub(super) fn parse(body: &'a [u8]) -> Option<Self> {
        // 派生的结构反序列化也接受数组；协议仅允许 JSON 对象。
        if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return None;
        }
        let report: Self = serde_json::from_slice(body).ok()?;
        (allowlist::valid(&report.account)
            && matches!(report.product.as_ref(), "OMP" | PRODUCT)
            && !report.version.trim().is_empty())
        .then_some(report)
    }
}

pub(super) fn record<Z: TimeZone>(
    db: &Connection,
    report: &Submission<'_>,
    received: &DateTime<Z>,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO software_usage_days(account, product, day, version, received_at)
         VALUES (lower(?1), ?2, ?3, ?4, ?5)
         ON CONFLICT(account, product, day) DO UPDATE SET
            version = excluded.version, received_at = excluded.received_at
         WHERE excluded.received_at >= software_usage_days.received_at",
        params![
            report.account.as_ref(),
            report.product.as_ref(),
            received.date_naive().to_string(),
            report.version.as_ref(),
            received.timestamp_micros()
        ],
    )?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct SoftwareUsageRow {
    pub person: String,
    pub product: String,
    pub days: u64,
}

pub fn software_usage_report() -> Result<Vec<SoftwareUsageRow>> {
    let span = logging::operation_span("codeagent", "software_usage_report");
    let _entered = span.enter();
    let result = load_report(allowlist::is_center(), || allowlist::open_ledger(&settings::root()?));
    if let Err(error) = &result {
        tracing::warn!(event = "software_usage_report_unavailable", %error, "软件活跃统计读取未完成");
    }
    result
}

fn load_report(
    center: bool,
    open: impl FnOnce() -> Result<Connection>,
) -> Result<Vec<SoftwareUsageRow>> {
    if !center {
        return Err("仅中心本机可查看软件活跃统计。".into());
    }
    let db = open()?;
    let result = (|| {
        db.execute_batch(SCHEMA)?;
        let mut query = db.prepare(
            "SELECT u.account, u.product, u.days, n.name
             FROM (SELECT account, product, COUNT(*) AS days FROM software_usage_days
                   GROUP BY account, product) u
             LEFT JOIN allowed_accounts a ON a.account = u.account
             LEFT JOIN allowed_account_names n ON n.account = a.account
             ORDER BY u.account, u.product",
        )?;
        let rows = query.query_map([], |r| {
            let account: String = r.get(0)?;
            let name: Option<String> = r.get(3)?;
            Ok(SoftwareUsageRow {
                person: allowlist::person_label(&account, name.as_deref()).unwrap_or(account),
                product: r.get(1)?,
                days: r.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()
    })();
    result.map_err(|error| {
        tracing::warn!(event = "software_usage_report_storage_failed", %error, "无法查询软件使用日账本");
        REPORT_UNAVAILABLE.into()
    })
}

/// 仅由常驻后台在非启动的既有周期工作线程中调用；调用方退出时不等待。
pub fn report_software_usage() {
    report_with(
        login::session_account,
        APP_VERSION,
        Local::now().date_naive(),
        |account, day| {
            let root = app_paths::state_dir()?;
            std::fs::create_dir_all(&root).map_err(|error| {
                tracing::warn!(event = "software_usage_state_dir_failed", path = %root.display(), %error, error_code = ?error.raw_os_error(), "无法创建上报状态目录");
                "无法创建上报状态目录".to_owned()
            })?;
            let path = root.join("software-usage-attempts.sqlite3");
            claim(&path, account, day).map_err(|error| {
                tracing::warn!(event = "software_usage_claim_storage_failed", path = %path.display(), %error, "无法保存本日尝试状态");
                "无法占用本日上报机会".into()
            })
        },
        http::post_software_usage,
    );
}

fn report_with(
    account: impl FnOnce() -> Option<String>,
    version: &str,
    day: NaiveDate,
    claim: impl FnOnce(&str, NaiveDate) -> Result<bool>,
    post: impl FnOnce(&Submission<'_>) -> std::io::Result<u16>,
) {
    let span = logging::operation_span("codeagent", "report_software_usage");
    let _entered = span.enter();
    let account = account();
    let Some(account) = account.as_deref().filter(|account| {
        allowlist::valid(account) && account.bytes().any(|byte| byte.is_ascii_digit())
    }) else {
        tracing::info!(event = "software_usage_skipped", stage = "session_account", login = ?account, "当前 Windows 会话无法确认本人工号，跳过软件使用上报");
        return;
    };
    if version.trim().is_empty() {
        tracing::warn!(event = "software_usage_skipped", stage = "version", %account, "软件版本缺失，跳过软件使用上报");
        return;
    }
    match claim(account, day) {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(event = "software_usage_skipped", stage = "claimed", %account, %day, "本机当前用户今天已尝试上报");
            return;
        }
        Err(error) => {
            tracing::warn!(event = "software_usage_skipped", stage = "claim", %account, %day, %error, "本机上报状态不可用，跳过本次调度");
            return;
        }
    }
    let (host, port) = settings::target();
    tracing::info!(event = "software_usage_request", request_id = "software_usage", attempt = 1, %account, product = PRODUCT, %version, %host, port, path = PATH, method = "POST", route = "direct", timeout_ms = 2_000, "向固定中心上报软件使用");
    let report = Submission {
        account: account.into(),
        product: PRODUCT.into(),
        version: version.into(),
    };
    match post(&report) {
        Ok(204) => tracing::info!(event = "software_usage_response", request_id = "software_usage", attempt = 1, status = 204, "中心已确认软件使用"),
        Ok(status) => tracing::warn!(event = "software_usage_response", request_id = "software_usage", attempt = 1, status, "中心未确认软件使用，今天不再尝试"),
        Err(error) => tracing::warn!(event = "software_usage_request_failed", request_id = "software_usage", attempt = 1, error_type = ?error.kind(), error_code = ?error.raw_os_error(), %error, "未收到软件使用确认，今天不再尝试"),
    }
}

fn claim(path: &Path, account: &str, day: NaiveDate) -> rusqlite::Result<bool> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_millis(500))?;
    db.execute_batch(include_str!("software_usage/attempts.sql"))?;
    db.execute(
        "INSERT INTO software_usage_attempts(account, day) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![account, day.to_string()],
    )
    .map(|rows| rows == 1)
}

#[cfg(test)]
mod tests;
