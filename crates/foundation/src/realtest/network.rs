//! 仅输出本线程真实下载事件中预先批准的诊断类别，不转发生产日志字段。
use tracing::field::{Field, Visit};
use tracing_subscriber::{layer::Context, prelude::*, Layer};

use super::log;

/// 只观察调用方实际发出的请求，不另行探测域名、代理或证书。
pub fn observe<T>(run: impl FnOnce() -> T) -> T {
    tracing::subscriber::with_default(tracing_subscriber::registry().with(NetworkLog), run)
}

struct NetworkLog;

impl<S: tracing::Subscriber> Layer<S> for NetworkLog {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: Context<'_, S>,
    ) {
        if !matches!(
            attributes.metadata().name(),
            "download_http" | "asset_http_hop"
        ) {
            return;
        }
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        log(match fields.route {
            Some("proxy") => "路由：尝试经 Windows 手动系统代理发起",
            Some("direct_fallback") => "路由：按产品规则尝试直连回退",
            Some("direct") => "路由：尝试直连",
            _ => return,
        });
    }

    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        match fields.event {
            Some("proxy_selection_completed") if fields.bypass => {
                log("代理例外：实际目标命中 ProxyOverride，将直连");
            }
            Some("download_dns_finished") => log(
                match (fields.success, fields.literal, fields.proxy_endpoint) {
                    (Some(false), _, true) => "DNS：实际代理端系统解析失败",
                    (Some(false), _, false) => "DNS：源站系统解析失败",
                    (Some(true), true, _) => "解析：使用 IP 字面量，本次未验证 DNS",
                    (Some(true), false, true) => "DNS：实际代理端系统解析成功；不代表源站 DNS 通过",
                    (Some(true), false, false) => "DNS：源站系统解析成功",
                    (None, _, _) => return,
                },
            ),
            Some("download_connection_finished") => match fields.success {
                Some(true) => log("连接：实际连接或代理隧道建立成功"),
                Some(false) => log("连接：实际连接或代理隧道建立失败"),
                None => (),
            },
            Some("download_tls_finished") => match fields.success {
                Some(true) => log("证书：HTTPS 握手通过 Windows 信任链验证；未单独核验企业 CA"),
                Some(false) => log("证书：HTTPS 握手未通过，证书未获确认"),
                None => (),
            },
            Some("proxy_connect_retry") => {
                log("代理：CONNECT 网关错误，按产品规则在剩余预算内重建隧道");
                report_status(fields.status);
            }
            Some("download_proxy_connect_refused") => {
                log("代理：CONNECT 未建立隧道");
                report_status(fields.status);
            }
            Some(
                "download_response_received"
                | "asset_http_request_completed"
                | "asset_http_request_failed",
            ) => {
                report_status(fields.status);
            }
            Some("asset_redirect_followed") => log("跳转：下一跳已按许可校验，将重选系统代理"),
            Some("asset_redirect_scope_refused" | "image_redirect_scope_refused") => {
                log("跳转：下一跳不在本项许可范围，未连接");
            }
            _ => (),
        }
    }
}

#[derive(Default)]
struct Fields {
    event: Option<&'static str>,
    route: Option<&'static str>,
    status: Option<u64>,
    success: Option<bool>,
    bypass: bool,
    literal: bool,
    proxy_endpoint: bool,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        let (destination, allowed): (_, &[_]) = match field.name() {
            "event" => (
                &mut self.event,
                &[
                    "proxy_selection_completed",
                    "download_dns_finished",
                    "download_connection_finished",
                    "download_tls_finished",
                    "proxy_connect_retry",
                    "download_proxy_connect_refused",
                    "download_response_received",
                    "asset_http_request_completed",
                    "asset_http_request_failed",
                    "asset_redirect_followed",
                    "asset_redirect_scope_refused",
                    "image_redirect_scope_refused",
                ],
            ),
            "route" => (&mut self.route, &["proxy", "direct_fallback", "direct"]),
            "reason" if value == "bypass" => {
                self.bypass = true;
                return;
            }
            _ => return,
        };
        *destination = allowed
            .iter()
            .copied()
            .find(|candidate| *candidate == value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if matches!(field.name(), "status" | "http_status") {
            self.status = Some(value);
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        match field.name() {
            "success" => self.success = Some(value),
            "literal" => self.literal = value,
            "proxy_endpoint" => self.proxy_endpoint = value,
            _ => (),
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

fn report_status(status: Option<u64>) {
    if let Some(code @ 100..=599) = status {
        println!("[阶段] HTTP：{code}");
    }
}
