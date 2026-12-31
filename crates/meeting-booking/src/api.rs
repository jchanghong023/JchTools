//! 内网会议室协议。传输层不自动跟随跳转；只读请求可以在重新认证后重试一次。
use crate::{now, Room, RoomSearch};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use url::Url;

const BASE: &str = "https://inner.welink.huawei.com";
const PAGE: &str = "https://inner.welink.huawei.com/meetingroom/";
const LOGIN: &str = "https://login.huawei.com/login1/rest/hwidcenter/login";
const REDIRECT: &str = "https://login.inner.welink.huawei.com/sso/v1/loginenduser";
const CALLBACK: &str = "https://login.inner.welink.huawei.com/sso/v3/auth/callbackCode/switch";
const TOKEN: &str = "https://inner.welink.huawei.com/sso/v1/session/token";
const SPANS: &str = "/meetingroom/schedule/v1/bookings/-/roomBookings/-/spans:search";
const BOOK: &str = "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Network,
    Auth,
    #[cfg(any(windows, test))]
    Certificate,
    Redirect,
    Protocol,
    PendingApproval,
    VerificationRestart,
    Cancelled,
    Rate(i64),
    Expired,
    #[cfg(not(windows))]
    Unavailable,
}
impl Error {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Network => "暂时无法连接内网服务，请检查网络或代理",
            Self::Auth => "登录未通过，请检查 W3 账号、密码或额外验证要求",
            #[cfg(any(windows, test))]
            Self::Certificate => "证书或安全连接验证失败",
            Self::Redirect => "登录跳转异常，请检查是否需要交互验证",
            Self::Protocol => "会议服务响应格式异常",
            Self::PendingApproval => "预约已提交，仍在审批中",
            Self::VerificationRestart => "预约查询会话已恢复，需要从首页重新核实",
            Self::Cancelled => "操作已取消",
            Self::Rate(_) => "服务限流，稍后重试",
            Self::Expired => "会话已失效，请检查账号",
            #[cfg(not(windows))]
            Self::Unavailable => "仅支持 Windows",
        }
    }
}
pub(crate) type Reply<T> = Result<T, Error>;
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) headers: String,
    pub(crate) body: Value,
}
impl Response {
    fn values<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers.lines().filter_map(move |line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(key).then(|| value.trim())
        })
    }
    fn retry(&self) -> i64 {
        let current = now();
        let wait = self.values("Retry-After").next().and_then(|v| {
            if let Ok(seconds) = v.parse::<i64>() {
                return Some(current.saturating_add(seconds.saturating_mul(1000)));
            }
            chrono::DateTime::parse_from_rfc2822(v)
                .ok()
                .map(|d| d.timestamp_millis())
        });
        wait.unwrap_or_default().max(current + 1500)
    }
    fn check(&self) -> Reply<()> {
        match self.status {
            401 | 403 => Err(Error::Expired),
            429 => Err(Error::Rate(self.retry())),
            408 | 500..=599 => Err(Error::Network),
            300..=399 => Err(Error::Redirect),
            200..=299 if self.body.is_object() => Ok(()),
            _ => Err(Error::Protocol),
        }
    }
}

pub(crate) trait Transport {
    fn reset(&mut self) -> Reply<()> {
        Ok(())
    }
    fn request(
        &mut self,
        url: &Url,
        headers: &str,
        body: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Response>;
}
#[cfg(not(windows))]
struct Unsupported;
#[cfg(not(windows))]
impl Transport for Unsupported {
    fn request(
        &mut self,
        _: &Url,
        _: &str,
        _: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Response> {
        Err(if cancel() {
            Error::Cancelled
        } else {
            Error::Unavailable
        })
    }
}

// 仅保存固定分类和数值，避免跳转地址、授权码及凭据进入日志。
#[derive(Default)]
struct LoginTrace {
    stage: &'static str,
    reason: Option<&'static str>,
    redirects: u8,
    last_status: Option<u16>,
}

impl LoginTrace {
    fn reject(&mut self, reason: &'static str) -> Error {
        self.reason = Some(reason);
        Error::Redirect
    }
}

pub(crate) struct Client {
    io: Box<dyn Transport>,
    user: String,
    password: String,
    token: String,
    verification_restarted: bool,
    pub(crate) last_status: String,
    cookies: crate::cookies::SessionCookies,
}
pub(crate) fn open(user: String, password: String) -> crate::Result<Client> {
    if user.trim().is_empty() || password.is_empty() {
        return Err("请先配置 W3 账号和密码".into());
    }
    #[cfg(windows)]
    let io = crate::windows::Http::new().map_err(Error::text)?;
    #[cfg(not(windows))]
    let io = Unsupported;
    Ok(Client::new(Box::new(io), user, password))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Navigation,
    Login,
    Session,
    Business,
}

fn https_target(u: &Url) -> bool {
    u.scheme() == "https"
        && u.host_str().is_some()
        && u.port_or_known_default() != Some(0)
        && u.username().is_empty()
        && u.password().is_none()
}

// 固定接口只允许原服务。动态 URL 只能通过 follow 的无正文 GET 进入。
pub(crate) fn allowed(u: &Url) -> bool {
    https_target(u)
        && u.port_or_known_default() == Some(443)
        && matches!(
            u.host_str(),
            Some("login.huawei.com" | "login.inner.welink.huawei.com" | "inner.welink.huawei.com")
        )
}

fn welink_origin(u: &Url) -> bool {
    u.host_str()
        .is_some_and(|h| h == "inner.welink.huawei.com" || h.ends_with(".inner.welink.huawei.com"))
}

fn redirect_denial(source: &Url, next: &Url) -> Option<&'static str> {
    // 固定换码接口只由 login_inner 构造，外部 Location 不能代为调用。
    if next.host_str() == Some("login.inner.welink.huawei.com")
        && next.path().trim_end_matches('/') == "/sso/v3/auth/callbackCode/switch"
    {
        return Some("callback_requires_local_code");
    }
    if welink_origin(next)
        && has_code(next)
        && !source
            .host_str()
            .is_some_and(|h| h == "huawei.com" || h.ends_with(".huawei.com"))
    {
        return Some("untrusted_code_issuer");
    }
    navigation_denial(next)
}

fn navigation_denial(u: &Url) -> Option<&'static str> {
    if !https_target(u) {
        return Some("origin_denied");
    }
    if u.host_str() == Some("inner.welink.huawei.com")
        && matches!(
            u.path(),
            SPANS
                | "/meetingroom/schedule/v1/bookings"
                | "/meetingroom/schedule/v1/rooms:search"
                | "/sso/v1/session/token"
        )
    {
        return Some("path_denied");
    }
    None
}

fn path_class(u: &Url) -> &'static str {
    let path = u.path();
    if matches!(
        path.trim_end_matches('/'),
        "/meetingroom" | "/meetingroom/index.html"
    ) {
        "meetingroom"
    } else if path.starts_with("/sso/") {
        "sso"
    } else if path.starts_with("/login1/") {
        "login"
    } else if path.starts_with("/oauth2/") {
        "oauth"
    } else if path == "/" {
        "root"
    } else {
        "other"
    }
}

fn has_code(u: &Url) -> bool {
    u.query_pairs().any(|(k, v)| k == "code" && !v.is_empty())
}

fn parse(s: &str) -> Reply<Url> {
    Url::parse(s).map_err(|_| Error::Redirect)
}
fn clean(s: &str) -> bool {
    !s.chars().any(char::is_control)
}
pub(crate) fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}
pub(crate) enum Booking {
    Success,
    Rejected(String),
    Refresh,
    Limited(i64),
    Unknown,
}
pub(crate) fn classify(r: &Response) -> Booking {
    match r.status {
        401 | 403 => return Booking::Refresh,
        429 => return Booking::Limited(r.retry()),
        200 | 201 | 400 | 409 | 422 => {}
        _ => return Booking::Unknown,
    }
    let b = &r.body;
    match number(&b["code"]) {
        Some(11007) => Booking::Rejected("超过最长预约时长".into()),
        Some(11008) => Booking::Rejected(number(&b["details"][0]["advanceDays"]).map_or_else(
            || "尚未开放预约".into(),
            |days| format!("尚未开放，最多提前 {days} 天"),
        )),
        // 只接受已知零码终态；不猜测附带消息的含义，交给原账号预约记录核实。
        Some(0)
            if matches!(r.status, 200 | 201)
                && (b["code"].as_u64() == Some(0) || b["code"] == "0")
                && b.as_object().is_some_and(|fields| {
                    fields.iter().all(|(key, value)| match key.as_str() {
                        "code" => true,
                        "success" | "ok" => value.as_bool() == Some(true),
                        _ => value.is_null(),
                    })
                }) =>
        {
            Booking::Success
        }
        _ => Booking::Unknown,
    }
}

impl Client {
    pub(crate) fn new(io: Box<dyn Transport>, user: String, password: String) -> Self {
        Self {
            io,
            user,
            password,
            token: String::new(),
            verification_restarted: false,
            last_status: String::new(),
            cookies: crate::cookies::SessionCookies::default(),
        }
    }
    fn send(
        &mut self,
        u: &Url,
        body: Option<Value>,
        purpose: Purpose,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Response> {
        self.send_attempt(
            u,
            body,
            purpose,
            cancel,
            &jchtools_foundation::logging::new_operation_id(),
            1,
        )
    }
    fn send_attempt(
        &mut self,
        u: &Url,
        body: Option<Value>,
        purpose: Purpose,
        cancel: &dyn Fn() -> bool,
        request_id: &str,
        attempt: u32,
    ) -> Reply<Response> {
        self.last_status.clear();
        let method = if body.is_some() { "POST" } else { "GET" };
        let target = u.origin().ascii_serialization();
        let route = match u.path() {
            "/login1/rest/hwidcenter/login"
            | "/sso/v1/loginenduser"
            | "/sso/v3/auth/callbackCode/switch"
            | "/meetingroom/"
            | "/meetingroom"
            | "/sso/v1/session/token"
            | "/meetingroom/schedule/v1/rooms:search"
            | SPANS
            | "/meetingroom/schedule/v1/bookings" => u.path(),
            _ => "redirect",
        };
        let _scope =
            tracing::info_span!("meeting_request", %request_id, attempt, method, %target, route)
                .entered();
        let auth = purpose == Purpose::Business;
        let permitted = match purpose {
            Purpose::Navigation => body.is_none() && navigation_denial(u).is_none(),
            Purpose::Login => body.is_some() && u.as_str() == LOGIN,
            Purpose::Session => body.is_none() && u.as_str() == TOKEN,
            Purpose::Business => {
                allowed(u)
                    && u.host_str() == Some("inner.welink.huawei.com")
                    && matches!(
                        u.path(),
                        "/meetingroom/schedule/v1/rooms:search"
                            | SPANS
                            | "/meetingroom/schedule/v1/bookings"
                    )
            }
        };
        if !permitted {
            tracing::warn!(
                event = "meeting_request_blocked",
                stage = "purpose",
                sent = false,
                "请求目标与用途不符"
            );
            return Err(Error::Redirect);
        }
        let accept = match purpose {
            Purpose::Navigation => "*/*",
            Purpose::Business => "application/json, text/plain, */*",
            Purpose::Login | Purpose::Session => "application/json",
        };
        let mut headers = format!("Accept: {accept}\r\n");
        if body.is_some() {
            headers.push_str("Content-Type: application/json\r\n");
        }
        if auth || purpose == Purpose::Session {
            headers.push_str("Referer: ");
            headers.push_str(PAGE);
            headers.push_str("\r\nx-welink-source: 0\r\n");
        }
        if auth {
            if u.host_str() != Some("inner.welink.huawei.com")
                || self.token.is_empty()
                || !clean(&self.token)
            {
                tracing::warn!(
                    event = "meeting_request_blocked",
                    stage = "auth_validation",
                    sent = false,
                    "会话校验失败"
                );
                return Err(Error::Protocol);
            }
            headers.push_str("Authorization: ");
            headers.push_str(&self.token);
            headers.push_str("\r\n");
        }
        let bytes = body.map(|v| v.to_string());
        self.cookies.append(u, auth, &mut headers);
        let started = std::time::Instant::now();
        tracing::info!(
            event = "meeting_request_started",
            accept,
            authenticated_api = auth,
            query_present = u.query().is_some(),
            request_bytes = bytes.as_ref().map_or(0, String::len),
            timeout_ms = 30000,
            "会议服务请求开始"
        );
        let r = match self
            .io
            .request(u, &headers, bytes.as_deref().map(str::as_bytes), cancel)
        {
            Ok(r) => r,
            Err(Error::Cancelled) => {
                tracing::info!(
                    event = "meeting_request_cancelled",
                    sent = false,
                    decision = "stop",
                    "请求已取消"
                );
                return Err(Error::Cancelled);
            }
            Err(error) => {
                tracing::warn!(event="meeting_request_failed", error_type=?error, elapsed_ms=jchtools_foundation::logging::elapsed_ms(started), "会议服务请求失败");
                return Err(error);
            }
        };
        tracing::info!(
            event = "meeting_request",
            status = r.status,
            set_cookie_count = r.values("Set-Cookie").count(),
            location_count = r.values("Location").count(),
            json_object = r.body.is_object(),
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "会议服务响应"
        );
        self.last_status = match number(&r.body["code"]) {
            Some(code) => format!("HTTP {} · 业务码 {code}", r.status),
            None => format!("HTTP {}", r.status),
        };
        for cookie in r.values("Set-Cookie") {
            self.cookies.receive(u, cookie);
        }
        Ok(r)
    }
    // 仅登录导航使用。密码 POST、带授权头的 API 和预约请求均不在这里重放。
    fn follow(
        &mut self,
        mut u: Url,
        cancel: &dyn Fn() -> bool,
        trace: &mut LoginTrace,
    ) -> Reply<(Url, Response)> {
        const MAX_REDIRECTS: u8 = 20;
        for hop in 0..=MAX_REDIRECTS {
            let _step =
                tracing::info_span!("meeting_navigation", stage = trace.stage, hop).entered();
            trace.last_status = None;
            let r = self
                .send(&u, None, Purpose::Navigation, cancel)
                .inspect_err(|_| {
                    trace.reason = Some("navigation_request_failed");
                })?;
            trace.last_status = Some(r.status);
            if !matches!(r.status, 301 | 302 | 303 | 307 | 308) {
                tracing::info!(event="meeting_landing", origin=%u.origin().ascii_serialization(),
                    status=r.status, code_present=has_code(&u), path_class=path_class(&u),
                    "登录导航结束");
                return Ok((u, r));
            }
            let mut locations = r.values("Location");
            let raw = locations
                .next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| trace.reject("missing_location"))?;
            if locations.next().is_some() {
                return Err(trace.reject("ambiguous_location"));
            }
            let next = u.join(raw).map_err(|_| trace.reject("invalid_location"))?;
            trace.redirects += 1;
            let denied = if hop == MAX_REDIRECTS {
                Some("redirect_limit")
            } else {
                redirect_denial(&u, &next)
            };
            tracing::info!(event="meeting_redirect", source=%u.origin().ascii_serialization(),
                status=r.status, destination_origin=%next.origin().ascii_serialization(),
                path_class=path_class(&next), path_depth=next.path_segments().map(|p| p.filter(|part| !part.is_empty()).count()),
                code_present=has_code(&next), query_present=next.query().is_some(),
                has_userinfo=!next.username().is_empty() || next.password().is_some(),
                decision=if denied.is_some() {"stop"} else {"follow"}, reason=denied,
                "会议登录跳转校验");
            if let Some(reason) = denied {
                return Err(trace.reject(reason));
            }
            u = next;
        }
        Err(trace.reject("redirect_limit"))
    }
    pub(crate) fn login(&mut self, cancel: &dyn Fn() -> bool) -> Reply<()> {
        let operation_id = jchtools_foundation::logging::new_operation_id();
        let started = std::time::Instant::now();
        let span = tracing::info_span!("meeting_login", %operation_id);
        let _entered = span.enter();
        let mut trace = LoginTrace {
            stage: "w3_login",
            ..LoginTrace::default()
        };
        tracing::info!(event="meeting_login_started", account=%self.user, stage=trace.stage, flow="w3_sso_v2", redirect_policy="dynamic_https_get", "会议室登录开始");
        let result = self.login_inner(cancel, &mut trace);
        let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
        match result {
            Ok(()) => {
                tracing::info!(event = "meeting_login_succeeded", elapsed_ms, redirects=trace.redirects, token_present=!self.token.is_empty(), xsrf_present=self.cookies.has_xsrf(), account = %self.user, "会议室登录成功");
            }
            Err(Error::Cancelled) => {
                tracing::info!(
                    event = "meeting_login_cancelled",
                    elapsed_ms,
                    stage = trace.stage,
                    "会议室登录已取消"
                );
            }
            Err(error) => tracing::error!(
                event = "meeting_login_failed", elapsed_ms,
                account = %self.user,
                stage = trace.stage,
                reason = trace.reason,
                redirects = trace.redirects,
                last_status = trace.last_status,
                error_type = ?error,
                "会议室登录失败"
            ),
        }
        result
    }
    fn login_inner(&mut self, cancel: &dyn Fn() -> bool, trace: &mut LoginTrace) -> Reply<()> {
        self.token.clear();
        let payload = json!({"lang":"zh_CN","loginAccount":self.user,"uid":self.user,"password":self.password});
        let r = self
            .send(&parse(LOGIN)?, Some(payload), Purpose::Login, cancel)
            .inspect_err(|_| {
                trace.reason = Some("w3_request_failed");
            })?;
        trace.last_status = Some(r.status);
        tracing::info!(
            event = "meeting_w3_response",
            status = r.status,
            status_code = number(&r.body["statusCode"]),
            status_code_present = !r.body["statusCode"].is_null(),
            json_object = r.body.is_object(),
            "W3 登录响应校验"
        );
        r.check().map_err(|e| {
            trace.reason = Some(if matches!(e, Error::Redirect) {
                "password_redirect_blocked"
            } else if r.status >= 400 {
                "w3_http_error"
            } else {
                "w3_invalid_response"
            });
            if matches!(e, Error::Network | Error::Rate(_)) {
                e
            } else {
                Error::Auth
            }
        })?;
        if !r.body["statusCode"].is_null() && number(&r.body["statusCode"]) != Some(0) {
            trace.reason = Some("w3_rejected");
            return Err(Error::Auth);
        }
        trace.stage = "sso_redirect";
        tracing::info!(
            event = "meeting_login_stage",
            stage = trace.stage,
            "会议登录阶段"
        );
        let mut url = parse(REDIRECT)?;
        url.query_pairs_mut().append_pair("redirect_uri", PAGE);
        let (landed, response) = self.follow(url, cancel, trace)?;
        if !(200..300).contains(&response.status) {
            trace.reason = Some("sso_http_error");
            return response.check().and(Err(Error::Auth));
        }
        // 与 httpx 一样在最终 URL 提取 code。来源与导航用途已逐跳验证，
        // 授权码仅发给固定 CALLBACK，不接受服务端提供的回调地址。
        let mut codes = landed.query_pairs().filter(|(key, _)| key == "code");
        let Some((_, code)) = codes.next().filter(|(_, value)| !value.is_empty()) else {
            if path_class(&landed) != "meetingroom" {
                return Err(trace.reject("unexpected_landing"));
            }
            trace.reason = Some("missing_code");
            return Err(Error::Auth);
        };
        if codes.next().is_some() {
            return Err(trace.reject("ambiguous_code"));
        }
        // 任意 HTTPS 站点可参与导航，只有 WeLink 返回的最终 code 可用于建立会议会话。
        if !welink_origin(&landed) {
            return Err(trace.reject("untrusted_code_source"));
        }
        tracing::info!(event="meeting_code_selected", origin=%landed.origin().ascii_serialization(),
            status=response.status, decision="fixed_callback", "使用最终落点的授权码验证会话");
        trace.stage = "sso_callback";
        tracing::info!(
            event = "meeting_login_stage",
            stage = trace.stage,
            "会议登录阶段"
        );
        let mut cb = parse(CALLBACK)?;
        cb.query_pairs_mut().append_pair("code", &code);
        let (callback_url, callback) = self.follow(cb, cancel, trace)?;
        tracing::info!(event="meeting_callback_result", status=callback.status,
            origin=%callback_url.origin().ascii_serialization(), path_class=path_class(&callback_url),
            decision=if callback.status >= 300 { "stop" } else { "verify_session" },
            "会议回调完成，按会话令牌判断登录结果");
        if callback.status >= 300 {
            trace.reason = Some("callback_http_error");
            return callback.check().and(Err(Error::Auth));
        }
        trace.stage = "session_token";
        tracing::info!(
            event = "meeting_login_stage",
            stage = trace.stage,
            "会议登录阶段"
        );
        trace.last_status = None;
        self.refresh(cancel, Some(trace))
    }
    fn refresh(&mut self, cancel: &dyn Fn() -> bool, trace: Option<&mut LoginTrace>) -> Reply<()> {
        let mut trace = trace;
        let r = self
            .send(&parse(TOKEN)?, None, Purpose::Session, cancel)
            .inspect_err(|_| {
                if let Some(t) = trace.as_deref_mut() {
                    t.reason = Some("session_request_failed");
                }
            })?;
        let token = ["data", "token"]
            .iter()
            .find_map(|key| r.body[*key].as_str().filter(|s| !s.is_empty() && clean(s)));
        tracing::info!(
            event = "meeting_session_response",
            status = r.status,
            token_present = token.is_some(),
            xsrf_present = self.cookies.has_xsrf(),
            "会议会话响应校验"
        );
        let result = r.check().and(token.ok_or(Error::Protocol));
        if let Some(trace) = trace {
            trace.last_status = Some(r.status);
            if result.is_err() {
                trace.reason = Some(match r.status {
                    300..=399 => "unexpected_token_redirect",
                    200..=299 => "missing_or_invalid_token",
                    _ => "session_http_error",
                });
            }
        }
        result?.clone_into(&mut self.token);
        Ok(())
    }
    pub(crate) fn recover(&mut self, cancel: &dyn Fn() -> bool) -> Reply<()> {
        tracing::info!(event = "meeting_recover_started", "刷新会议会话");
        match self.refresh(cancel, None) {
            Err(Error::Expired) => {
                tracing::info!(
                    event = "meeting_recover_decision",
                    decision = "reset_and_login",
                    "会话失效，重新登录"
                );
                // 同一账号恢复登录时保留未过期的 SSO 会话，重建底层连接不重放旧授权头。
                tracing::info!(
                    event = "meeting_cookie_recovery",
                    decision = "keep_unexpired",
                    "恢复同一账号的会话"
                );
                self.io.reset()?;
                self.login(cancel)
            }
            other => other,
        }
    }
    pub(crate) fn search(
        &mut self,
        key: &str,
        capacity: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Vec<Room>> {
        self.search_with_scope(key, capacity, cancel)
            .map(|result| result.rooms)
    }

    pub(crate) fn search_with_scope(
        &mut self,
        key: &str,
        capacity: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<RoomSearch> {
        let operation_id = jchtools_foundation::logging::new_operation_id();
        let span = tracing::info_span!("meeting_search", %operation_id);
        let _entered = span.enter();
        tracing::info!(event = "meeting_search_started", capacity, "开始搜索会议室");
        let result = self.search_inner(key, capacity, cancel);
        match &result {
            Ok(result) => tracing::info!(
                event = "meeting_search_completed",
                count = result.rooms.len(),
                truncated = result.truncated,
                "会议室搜索完成"
            ),
            Err(error) => {
                tracing::warn!(event="meeting_search_failed", error_type=?error, decision="stop", "会议室搜索结束");
            }
        }
        result
    }
    // 只读查询可在认证恢复后重放一次。预约提交不走这条路径。
    fn read_page(
        &mut self,
        url: &Url,
        payload: Value,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Response> {
        let request_id = jchtools_foundation::logging::new_operation_id();

        let mut r = self.send_attempt(
            url,
            Some(payload.clone()),
            Purpose::Business,
            cancel,
            &request_id,
            1,
        )?;
        if matches!(r.status, 401 | 403) {
            tracing::info!(
                event = "meeting_search_retry",
                status = r.status,
                decision = "recover_then_retry",
                "查询会话失效，恢复后重试"
            );
            self.recover(cancel)?;
            r = self.send_attempt(
                url,
                Some(payload),
                Purpose::Business,
                cancel,
                &request_id,
                2,
            )?;
        }
        Ok(r)
    }

    pub(crate) fn login_blocked(&self, error: Error) -> bool {
        #[cfg(any(windows, test))]
        if error == Error::Certificate {
            return true;
        }
        matches!(error, Error::Auth | Error::Expired)
            || (self.token.is_empty() && matches!(error, Error::Redirect | Error::Protocol))
    }

    pub(crate) fn booked(&mut self, task: &crate::Task, cancel: &dyn Fn() -> bool) -> Reply<bool> {
        if self.token.is_empty() {
            self.login(cancel)?;
        }
        let start = task.start / 1000;
        // 按开始时间查询原账号的目标时段，排除紧接本场结束时开始的下一场。
        let last = start + task.duration * 60 - 1;
        let payload = json!({"queryAll":false,"searchKey":"","state":"to_attend","timeOrder":"asc",
            "bookerId":"","bookerOrConvenerId":self.user,"completeRoomBooking":true,
            "startTimeFrom":start,"startTimeTo":last});
        let mut offset = 0;
        let mut total = None;
        let mut pending_approval = false;
        loop {
            let url = parse(&format!(
                "{BASE}{SPANS}?offset={offset}&limit=15&_t={}",
                now()
            ))?;
            tracing::debug!(event="meeting_spans_started",account=%self.user,task=%task.id,offset,start,"查询预约结果");
            let response = self.send(&url, Some(payload.clone()), Purpose::Business, cancel)?;
            if matches!(response.status, 401 | 403) {
                if self.verification_restarted {
                    return Err(Error::Expired);
                }
                tracing::info!(
                    event = "meeting_spans_restart",
                    status = response.status,
                    offset,
                    decision = "recover_then_restart_verification",
                    "预约核实会话失效，旧查询结果作废"
                );
                self.recover(cancel)?;
                self.verification_restarted = true;
                return Err(Error::VerificationRestart);
            }
            let page = spans_page(&response, offset, total, task, &mut pending_approval);
            tracing::info!(event="meeting_spans_result",status=response.status,business_code=?number(&response.body["code"]),offset,result=?page,"预约查询结果");
            let (size, found) = page?;
            if found {
                self.verification_restarted = false;
                return Ok(true);
            }
            if size.saturating_sub(offset) <= 15 {
                self.verification_restarted = false;
                // 后续页可能有有效预约；全部查完仍待审批时，保留原提交继续回查。
                return if pending_approval {
                    Err(Error::PendingApproval)
                } else {
                    Ok(false)
                };
            }
            total = Some(size);
            offset += 15;
        }
    }
    fn search_inner(
        &mut self,
        key: &str,
        capacity: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<RoomSearch> {
        if self.token.is_empty() {
            self.login(cancel)?;
        }
        let mut rooms = BTreeMap::new();
        let mut truncated = true;
        for offset in (0_u64..150).step_by(30) {
            let url = parse(&format!(
                "{BASE}/meetingroom/schedule/v1/rooms:search?offset={offset}&limit=30"
            ))?;
            let payload = json!({"displayName":key});
            let _page = tracing::info_span!("search_page", offset, limit = 30).entered();
            let r = self.read_page(&url, payload, cancel)?;
            tracing::debug!(event="meeting_search_response", status=r.status, business_code=?number(&r.body["code"]), "会议室搜索响应已分类");
            r.check()?;
            if !read_success(&r.body) {
                return Err(Error::Protocol);
            }
            let list = r.body["rooms"].as_array().ok_or(Error::Protocol)?;
            for v in list {
                if let Some(room) = room(v, key, capacity) {
                    rooms.insert(room.key(), room);
                }
            }
            if list.len() < 30 || number(&r.body["totalSize"]).is_some_and(|n| offset + 30 >= n) {
                truncated = false;
                break;
            }
        }
        let mut rooms: Vec<_> = rooms.into_values().collect();
        rooms.sort_by(|a, b| (a.capacity, &a.name).cmp(&(b.capacity, &b.name)));
        Ok(RoomSearch { rooms, truncated })
    }
    pub(crate) fn book(
        &mut self,
        room: &Room,
        t: &crate::Task,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Booking> {
        let operation_id = jchtools_foundation::logging::new_operation_id();
        let span = tracing::info_span!("meeting_booking", %operation_id);
        let _entered = span.enter();
        // 本地保存、停止和轮询都按毫秒计算，仅 WeLink 提交接口使用 Unix 秒。
        let start_seconds = t.start / 1_000;
        tracing::info!(event = "meeting_booking_started", task_id = %t.id, room_id = %room.key(), start_time_seconds = start_seconds, duration = t.duration, "开始预约会议室");
        let body = json!({"topic":t.form.topic,"roomBookings":[{"roomId":room.id,"startTime":start_seconds,"length":t.duration}]});
        let result = self.send(&parse(BOOK)?, Some(body), Purpose::Business, cancel).map(|r| {
            let booking = classify(&r);
            let classification = match &booking { Booking::Success => "success", Booking::Rejected(_) => "rejected", Booking::Refresh => "refresh", Booking::Limited(_) => "limited", Booking::Unknown => "unknown" };
            tracing::info!(event="meeting_booking_completed", status=r.status, business_code=?number(&r.body["code"]), classification, "预约响应已分类");
            booking
        });
        if let Err(error) = &result {
            tracing::warn!(event="meeting_booking_failed", error_type=?error, "预约请求结束");
        }
        result
    }
}

fn read_success(body: &Value) -> bool {
    body.get("code").is_none_or(|c| number(c) == Some(0))
        && ["error", "errors", "errorCode"]
            .iter()
            .all(|key| body[*key].is_null())
        && ["success", "ok"]
            .iter()
            .all(|key| body.get(*key).is_none_or(|v| v.as_bool() == Some(true)))
}

fn spans_page(
    r: &Response,
    offset: u64,
    expected: Option<u64>,
    task: &crate::Task,
    pending_approval: &mut bool,
) -> Reply<(u64, bool)> {
    r.check()?;
    let b = &r.body;
    if r.status != 200 || !read_success(b) {
        return Err(Error::Protocol);
    }
    let size = number(&b["totalSize"]).ok_or(Error::Protocol)?;
    let spans = b["spans"].as_array().ok_or(Error::Protocol)?;
    if expected.is_some_and(|n| n != size)
        || size.checked_sub(offset).map(|n| n.min(15)) != Some(spans.len() as u64)
    {
        return Err(Error::Protocol);
    }
    for span in spans {
        // 服务按账号、待参加状态和目标时段筛选。若记录还带有明细，排除显式冲突。
        if !span.is_object() {
            return Err(Error::Protocol);
        }
        if let Some(owner) = span.get("bookerOrConvenerId").and_then(Value::as_str) {
            if !owner.eq_ignore_ascii_case(&task.account) {
                continue;
            }
        }
        // 房间、起止时间和时长是判定命中的必需字段，缺任何一项都无法核实，按查询异常处理。
        let room = span.get("roomId").ok_or(Error::Protocol)?;
        let key = room
            .as_str()
            .map(str::to_owned)
            .or_else(|| room.as_u64().map(|v| v.to_string()))
            .ok_or(Error::Protocol)?;
        if key != task.room_id {
            continue;
        }
        let start = task.start / 1000;
        let mut matches = true;
        for (field, value) in [
            ("startTime", start),
            ("endTime", start + task.duration * 60),
            ("length", task.duration),
        ] {
            let actual = span.get(field).ok_or(Error::Protocol)?;
            matches &= number(actual).ok_or(Error::Protocol)? == value.unsigned_abs();
        }
        if !matches {
            continue;
        }
        match span.get("cancelled") {
            Some(Value::Bool(true)) => continue,
            None | Some(Value::Bool(false)) => {}
            _ => return Err(Error::Protocol),
        }
        // 待参加列表允许省略状态；显式状态必须能识别，审批通过也不能覆盖未知状态。
        if let Some(state) = span.get("state") {
            match state.as_str() {
                Some("cancelled" | "canceled" | "completed") => continue,
                Some("inProgress") => {}
                _ => return Err(Error::Protocol),
            }
        }
        match span.get("approveState") {
            None => return Ok((size, true)),
            Some(state) => match state.as_str() {
                Some("rejected") => continue,
                Some("pending") => *pending_approval = true,
                Some("approved" | "needless") => return Ok((size, true)),
                _ => return Err(Error::Protocol),
            },
        }
    }
    Ok((size, false))
}

pub(crate) fn room(v: &Value, key: &str, min: u32) -> Option<Room> {
    let name = v["displayName"].as_str()?;
    let capacity = number(&v["capacity"])?;
    let id = &v["id"];
    if !(id.is_u64() || id.as_str().is_some_and(|s| !s.trim().is_empty()))
        || capacity < u64::from(min)
        || (!v["state"].is_null() && v["state"] != "normal")
        || !name.to_lowercase().contains(&key.to_lowercase())
    {
        return None;
    }
    Some(Room {
        id: id.clone(),
        name: name.into(),
        capacity,
        advance: number(&v["advanceDays"]),
        limit: number(&v["maxBookingTime"]).filter(|n| *n > 0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resp(status: u16, headers: &str, body: Value) -> Response {
        Response {
            status,
            headers: headers.into(),
            body,
        }
    }

    fn url(s: &str) -> Url {
        match Url::parse(s) {
            Ok(u) => u,
            Err(e) => panic!("invalid test url {s}: {e}"),
        }
    }

    #[test]
    fn response_values_and_retry() {
        crate::tests::CLOCK.set(Some(1_893_481_200_000));
        let r = resp(
            429,
            "Retry-After: 120\r\nretry-after: 999\r\nX-Test:  a \r\nbrokenline\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2",
            Value::Null,
        );
        assert_eq!(r.values("retry-after").collect::<Vec<_>>(), ["120", "999"]);
        assert_eq!(r.values("X-TEST").collect::<Vec<_>>(), ["a"]);
        assert_eq!(r.values("missing").count(), 0);
        assert_eq!(r.retry(), 1_893_481_200_000 + 120_000);

        let later = chrono::DateTime::from_timestamp_millis(1_893_481_260_000)
            .ok_or("timestamp")
            .map(|d| d.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
            .unwrap_or_default();
        let dated = resp(429, &format!("Retry-After: {later}"), Value::Null);
        assert_eq!(dated.retry(), 1_893_481_260_000);
        for headers in ["Retry-After: soon", "Retry-After: -5", ""] {
            assert_eq!(
                resp(429, headers, Value::Null).retry(),
                1_893_481_200_000 + 1500,
                "{headers}"
            );
        }
    }

    #[test]
    fn response_check_table() {
        for (status, body, expect) in [
            (200, json!({}), "ok"),
            (201, json!({}), "ok"),
            (299, json!({}), "ok"),
            (200, json!([]), "protocol"),
            (204, json!({}), "ok"),
            (204, json!([]), "protocol"),
            (401, json!({}), "expired"),
            (403, json!({}), "expired"),
            (408, json!({}), "network"),
            (500, json!({}), "network"),
            (599, json!({}), "network"),
            (302, json!({}), "redirect"),
            (404, json!({}), "protocol"),
        ] {
            let result = resp(status, "", body).check();
            let matched = match expect {
                "ok" => result.is_ok(),
                "expired" => matches!(result, Err(Error::Expired)),
                "network" => matches!(result, Err(Error::Network)),
                "redirect" => matches!(result, Err(Error::Redirect)),
                _ => matches!(result, Err(Error::Protocol)),
            };
            assert!(matched, "status {status}: {result:?}");
        }
        assert!(matches!(
            resp(429, "", json!({})).check(),
            Err(Error::Rate(_))
        ));
    }

    #[test]
    fn error_texts() {
        assert_eq!(
            Error::Network.text(),
            "暂时无法连接内网服务，请检查网络或代理"
        );
        assert_eq!(
            Error::Auth.text(),
            "登录未通过，请检查 W3 账号、密码或额外验证要求"
        );
        #[cfg(windows)]
        assert_eq!(Error::Certificate.text(), "证书或安全连接验证失败");
        assert_eq!(
            Error::Redirect.text(),
            "登录跳转异常，请检查是否需要交互验证"
        );
        assert_eq!(Error::Protocol.text(), "会议服务响应格式异常");
        assert_eq!(Error::PendingApproval.text(), "预约已提交，仍在审批中");
        assert_eq!(Error::Cancelled.text(), "操作已取消");
        assert_eq!(Error::Rate(0).text(), "服务限流，稍后重试");
        assert_eq!(Error::Expired.text(), "会话已失效，请检查账号");
        #[cfg(not(windows))]
        assert_eq!(Error::Unavailable.text(), "仅支持 Windows");
    }

    #[test]
    fn url_policy_helpers() {
        assert!(https_target(&url("https://inner.welink.huawei.com:8443/")));
        assert!(!https_target(&url("http://inner.welink.huawei.com/")));
        assert!(!https_target(&url("https://user@inner.welink.huawei.com/")));
        assert!(!https_target(&url("https://inner.welink.huawei.com:0/")));
        assert!(welink_origin(&url("https://inner.welink.huawei.com/")));
        assert!(welink_origin(&url("https://api.inner.welink.huawei.com/")));
        assert!(!welink_origin(&url(
            "https://inner.welink.huawei.com.example.org/"
        )));
        assert!(!welink_origin(&url("https://huawei.com/")));

        assert_eq!(
            navigation_denial(&url(
                "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings"
            )),
            Some("path_denied")
        );
        assert_eq!(
            navigation_denial(&url(
                "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings/-/roomBookings/-/spans:search"
            )),
            Some("path_denied")
        );
        assert_eq!(
            navigation_denial(&url("https://inner.welink.huawei.com/sso/v1/session/token")),
            Some("path_denied")
        );
        assert_eq!(
            navigation_denial(&url("https://inner.welink.huawei.com/meetingroom/")),
            None
        );
        assert_eq!(
            navigation_denial(&url("http://login.huawei.com/")),
            Some("origin_denied")
        );
        assert_eq!(
            navigation_denial(&url(
                "https://api.inner.welink.huawei.com/meetingroom/schedule/v1/bookings"
            )),
            None
        );

        let trusted = url("https://login.huawei.com/");
        let untrusted = url("https://example.org/");
        assert_eq!(
            redirect_denial(
                &trusted,
                &url(
                    "https://login.inner.welink.huawei.com/sso/v3/auth/callbackCode/switch?code=x"
                )
            ),
            Some("callback_requires_local_code")
        );
        assert_eq!(
            redirect_denial(
                &untrusted,
                &url("https://inner.welink.huawei.com/meetingroom/?code=x")
            ),
            Some("untrusted_code_issuer")
        );
        assert_eq!(
            redirect_denial(
                &trusted,
                &url("https://inner.welink.huawei.com/meetingroom/?code=x")
            ),
            None
        );
        assert_eq!(
            redirect_denial(
                &untrusted,
                &url("https://inner.welink.huawei.com/meetingroom/?code=")
            ),
            None
        );
        assert_eq!(
            redirect_denial(&untrusted, &url("http://inner.welink.huawei.com/")),
            Some("origin_denied")
        );
    }

    #[test]
    fn path_class_code_clean_parse_and_number() {
        for (path, expected) in [
            ("https://inner.welink.huawei.com/meetingroom", "meetingroom"),
            (
                "https://inner.welink.huawei.com/meetingroom/index.html",
                "meetingroom",
            ),
            (
                "https://inner.welink.huawei.com/meetingroom/",
                "meetingroom",
            ),
            ("https://inner.welink.huawei.com/sso/finish", "sso"),
            ("https://login.huawei.com/login1/rest", "login"),
            ("https://login.huawei.com/oauth2/authorize", "oauth"),
            ("https://inner.welink.huawei.com/", "root"),
            ("https://inner.welink.huawei.com/other", "other"),
            ("https://inner.welink.huawei.com/meetingroom/other", "other"),
        ] {
            assert_eq!(path_class(&url(path)), expected, "{path}");
        }
        assert!(has_code(&url("https://inner.welink.huawei.com/?code=x")));
        assert!(!has_code(&url("https://inner.welink.huawei.com/?code=")));
        assert!(!has_code(&url(
            "https://inner.welink.huawei.com/?other=code"
        )));
        assert!(clean("plain-token"));
        assert!(!clean("bad\u{1}token"));
        assert!(!clean("bad\ntoken"));
        assert!(parse("https://inner.welink.huawei.com/").is_ok());
        assert!(matches!(parse("https://[bad"), Err(Error::Redirect)));
        assert_eq!(number(&json!(42)), Some(42));
        assert_eq!(number(&json!("42")), Some(42));
        assert_eq!(number(&json!("4x")), None);
        assert_eq!(number(&json!(-1)), None);
        assert_eq!(number(&json!(1.5)), None);
        assert_eq!(number(&json!(true)), None);
        assert_eq!(number(&json!(null)), None);
    }

    fn span_task() -> crate::Task {
        crate::Task {
            account: "user".into(),
            room_id: "17".into(),
            start: 1_893_481_200_000,
            duration: 90,
            ..crate::Task::default()
        }
    }

    #[test]
    fn span_without_room_or_time_is_query_error() {
        let task = span_task();
        let mut pending = false;
        for span in [
            json!({}),
            json!({"bookerOrConvenerId":"user"}),
            json!({"bookerOrConvenerId":"user","roomId":"17","startTime":1_893_481_200_u64,"length":90}),
            json!({"bookerOrConvenerId":"user","roomId":"17","startTime":1_893_481_200_u64,"endTime":1_893_486_600_u64}),
        ] {
            let r = resp(200, "", json!({"totalSize":1,"spans":[span.clone()]}));
            assert!(
                matches!(
                    spans_page(&r, 0, None, &task, &mut pending),
                    Err(Error::Protocol)
                ),
                "缺房间或起止时间的 span 应按查询异常处理：{span}"
            );
        }
        assert!(!pending);
    }

    #[test]
    fn span_with_room_and_matching_times_is_hit() {
        let task = span_task();
        let mut pending = false;
        let hit = resp(
            200,
            "",
            json!({"totalSize":1,"spans":[{"bookerOrConvenerId":"user","roomId":"17",
                "startTime":1_893_481_200_u64,"endTime":1_893_486_600_u64,"length":90}]}),
        );
        assert!(matches!(
            spans_page(&hit, 0, None, &task, &mut pending),
            Ok((1, true))
        ));
        assert!(!pending);
        let other_time = resp(
            200,
            "",
            json!({"totalSize":1,"spans":[{"bookerOrConvenerId":"user","roomId":"17",
                "startTime":1_893_481_201_u64,"endTime":1_893_486_600_u64,"length":90}]}),
        );
        assert!(matches!(
            spans_page(&other_time, 0, None, &task, &mut pending),
            Ok((1, false))
        ));
    }
}
