//! 内网会议室协议。传输层不自动跟随跳转；只读请求可以在重新认证后重试一次。
use crate::{now, Room};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use url::Url;

const BASE: &str = "https://inner.welink.huawei.com";
const PAGE: &str = "https://inner.welink.huawei.com/meetingroom/";
const LOGIN: &str = "https://login.huawei.com/login1/rest/hwidcenter/login";
const REDIRECT: &str = "https://login.inner.welink.huawei.com/sso/v1/loginenduser";
const CALLBACK: &str = "https://login.inner.welink.huawei.com/sso/v3/auth/callbackCode/switch";
const TOKEN: &str = "https://inner.welink.huawei.com/sso/v1/session/token";
const BOOK: &str = "https://inner.welink.huawei.com/meetingroom/schedule/v1/bookings";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Network,
    Auth,
    #[cfg(windows)]
    Certificate,
    Redirect,
    Protocol,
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
            #[cfg(windows)]
            Self::Certificate => "证书或安全连接验证失败，已停止",
            Self::Redirect => "登录跳转异常，请检查是否需要交互验证",
            Self::Protocol => "会议服务响应格式异常",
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
    fn request(&mut self, url: &Url, headers: &str, body: Option<&[u8]>) -> Reply<Response>;
}
#[cfg(not(windows))]
struct Unsupported;
#[cfg(not(windows))]
impl Transport for Unsupported {
    fn request(&mut self, _: &Url, _: &str, _: Option<&[u8]>) -> Reply<Response> {
        Err(Error::Unavailable)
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
    xsrf: String,
}
pub(crate) fn open(user: String, password: String) -> crate::Result<Client> {
    #[cfg(windows)]
    let io = crate::windows::Http::new().map_err(Error::text)?;
    #[cfg(not(windows))]
    let io = Unsupported;
    Ok(Client::new(Box::new(io), user, password))
}

pub(crate) fn allowed(u: &Url) -> bool {
    u.scheme() == "https"
        && u.port_or_known_default() == Some(443)
        && u.username().is_empty()
        && u.password().is_none()
        && matches!(
            u.host_str(),
            Some("login.huawei.com" | "login.inner.welink.huawei.com" | "inner.welink.huawei.com")
        )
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
        // 只接受脚本显式零码且无错误信号的终态。没有证据的缺码响应由用户核对。
        Some(0)
            if matches!(r.status, 200 | 201)
                && (b["code"].as_u64() == Some(0) || b["code"] == "0")
                && b["error"].is_null()
                && b["errors"].is_null()
                && ["success", "ok"]
                    .iter()
                    .all(|k| b.get(*k).is_none_or(|v| v.as_bool() == Some(true)))
                && b["status"].is_null()
                && b["errorCode"].is_null() =>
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
            xsrf: String::new(),
        }
    }
    fn send(
        &mut self,
        u: &Url,
        body: Option<Value>,
        auth: bool,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Response> {
        if !allowed(u) {
            return Err(Error::Redirect);
        }
        let mut headers = String::from("Accept: application/json\r\n");
        if body.is_some() {
            headers.push_str("Content-Type: application/json\r\n");
        }
        if auth || u.as_str() == TOKEN {
            headers.push_str("Referer: ");
            headers.push_str(PAGE);
            headers.push_str("\r\nx-welink-source: 0\r\n");
        }
        if auth {
            if u.host_str() != Some("inner.welink.huawei.com")
                || self.token.is_empty()
                || !clean(&self.token)
                || !clean(&self.xsrf)
            {
                return Err(Error::Protocol);
            }
            headers.push_str("Authorization: ");
            headers.push_str(&self.token);
            headers.push_str("\r\nx-xsrf-token: ");
            headers.push_str(&self.xsrf);
            headers.push_str("\r\n");
        }
        let bytes = body.map(|v| v.to_string());
        if cancel() {
            return Err(Error::Cancelled);
        }
        let started = std::time::Instant::now();
        let r = self
            .io
            .request(u, &headers, bytes.as_deref().map(str::as_bytes))?;
        tracing::info!(event="meeting_request",host=u.host_str().unwrap_or_default(),status=r.status,elapsed_ms=?started.elapsed().as_millis(),"会议服务响应");
        for cookie in r.values("Set-Cookie") {
            let mut parts = cookie.split(';');
            let Some(value) = parts
                .next()
                .and_then(|s| s.trim().strip_prefix("X-XSRF-TOKEN="))
            else {
                continue;
            };
            let mut domain = u.host_str().unwrap_or_default().to_ascii_lowercase();
            let mut expired = false;
            for part in parts {
                if let Some((k, v)) = part.trim().split_once('=') {
                    if k.eq_ignore_ascii_case("domain") {
                        domain = v.trim_start_matches('.').to_ascii_lowercase();
                    }
                    if k.eq_ignore_ascii_case("max-age")
                        && v.parse::<i64>().is_ok_and(|age| age <= 0)
                    {
                        expired = true;
                    }
                }
            }
            let host = u.host_str().unwrap_or_default();
            if matches!(
                domain.as_str(),
                "inner.welink.huawei.com" | "welink.huawei.com" | "huawei.com"
            ) && (host == domain || host.ends_with(&format!(".{domain}")))
            {
                self.xsrf = if expired {
                    String::new()
                } else {
                    value.to_owned()
                };
            }
        }
        Ok(r)
    }
    fn follow(
        &mut self,
        mut u: Url,
        cancel: &dyn Fn() -> bool,
        trace: &mut LoginTrace,
    ) -> Reply<(Url, Response)> {
        for _ in 0..10 {
            if !allowed(&u) {
                return Err(trace.reject("origin_denied"));
            }
            let valid = match u.host_str() {
                Some("inner.welink.huawei.com") => {
                    u.path().trim_end_matches('/') == "/meetingroom"
                        || u.path().starts_with("/sso/")
                }
                Some("login.inner.welink.huawei.com") => u.path().starts_with("/sso/"),
                Some("login.huawei.com") => {
                    u.path().starts_with("/login1/") || u.path().starts_with("/oauth2/")
                }
                _ => false,
            };
            if !valid {
                return Err(trace.reject("path_denied"));
            }
            let r = self.send(&u, None, false, cancel)?;
            trace.last_status = Some(r.status);
            if !matches!(r.status, 301 | 302 | 303 | 307 | 308) {
                return Ok((u, r));
            }
            let next = r
                .values("Location")
                .next()
                .ok_or_else(|| trace.reject("missing_location"))?;
            u = u.join(next).map_err(|_| trace.reject("invalid_location"))?;
            trace.redirects += 1;
        }
        Err(trace.reject("redirect_limit"))
    }
    pub(crate) fn login(&mut self, cancel: &dyn Fn() -> bool) -> Reply<()> {
        let mut trace = LoginTrace {
            stage: "w3_login",
            ..LoginTrace::default()
        };
        let result = self.login_inner(cancel, &mut trace);
        match result {
            Ok(()) => tracing::info!(event = "meeting_login_succeeded", "会议室登录成功"),
            Err(Error::Cancelled) => {
                tracing::debug!(event = "meeting_login_cancelled", "会议室登录已取消");
            }
            Err(error) => tracing::error!(
                event = "meeting_login_failed",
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
        self.xsrf.clear();
        let payload = json!({"lang":"zh_CN","loginAccount":self.user,"uid":self.user,"password":self.password});
        let r = self.send(&parse(LOGIN)?, Some(payload), false, cancel)?;
        trace.last_status = Some(r.status);
        r.check().map_err(|e| {
            if matches!(e, Error::Network | Error::Rate(_)) {
                e
            } else {
                Error::Auth
            }
        })?;
        if !r.body["statusCode"].is_null() && number(&r.body["statusCode"]) != Some(0) {
            return Err(Error::Auth);
        }
        trace.stage = "sso_redirect";
        let mut url = parse(REDIRECT)?;
        url.query_pairs_mut().append_pair("redirect_uri", PAGE);
        let (landed, response) = self.follow(url, cancel, trace)?;
        if response.status >= 400 {
            return response.check().and(Err(Error::Auth));
        }
        if landed.host_str() != Some("inner.welink.huawei.com")
            || landed.path().trim_end_matches('/') != "/meetingroom"
        {
            return Err(trace.reject("unexpected_landing"));
        }
        let code = landed
            .query_pairs()
            .find(|(k, v)| k == "code" && !v.is_empty())
            .ok_or_else(|| {
                trace.reason = Some("missing_code");
                Error::Auth
            })?
            .1;
        trace.stage = "sso_callback";
        let mut cb = parse(CALLBACK)?;
        cb.query_pairs_mut().append_pair("code", &code);
        let (_, callback) = self.follow(cb, cancel, trace)?;
        if callback.status >= 400 {
            return callback.check().and(Err(Error::Auth));
        }
        trace.stage = "session_token";
        trace.last_status = None;
        self.refresh(cancel, Some(trace))
    }
    fn refresh(&mut self, cancel: &dyn Fn() -> bool, trace: Option<&mut LoginTrace>) -> Reply<()> {
        let r = self.send(&parse(TOKEN)?, None, false, cancel)?;
        if let Some(trace) = trace {
            trace.last_status = Some(r.status);
            if (300..400).contains(&r.status) {
                return Err(trace.reject("unexpected_token_redirect"));
            }
        }
        r.check()?;
        ["data", "token"]
            .iter()
            .find_map(|key| r.body[*key].as_str().filter(|s| !s.is_empty() && clean(s)))
            .ok_or(Error::Protocol)?
            .clone_into(&mut self.token);
        Ok(())
    }
    pub(crate) fn recover(&mut self, cancel: &dyn Fn() -> bool) -> Reply<()> {
        match self.refresh(cancel, None) {
            Err(Error::Expired) => {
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
        if self.token.is_empty() {
            self.login(cancel)?;
        }
        let mut rooms = BTreeMap::new();
        for offset in (0_u64..150).step_by(30) {
            let url = parse(&format!(
                "{BASE}/meetingroom/schedule/v1/rooms:search?offset={offset}&limit=30"
            ))?;
            let payload = json!({"displayName":key});
            let mut r = self.send(&url, Some(payload.clone()), true, cancel)?;
            if matches!(r.status, 401 | 403) {
                self.recover(cancel)?;
                r = self.send(&url, Some(payload), true, cancel)?;
            }
            r.check()?;
            let list = r.body["rooms"].as_array().ok_or(Error::Protocol)?;
            for v in list {
                if let Some(room) = room(v, key, capacity) {
                    rooms.insert(room.key(), room);
                }
            }
            if list.len() < 30 || number(&r.body["totalSize"]).is_some_and(|n| offset + 30 >= n) {
                break;
            }
        }
        let mut found: Vec<_> = rooms.into_values().collect();
        found.sort_by(|a, b| (a.capacity, &a.name).cmp(&(b.capacity, &b.name)));
        Ok(found)
    }
    pub(crate) fn book(
        &mut self,
        room: &Room,
        t: &crate::Task,
        cancel: &dyn Fn() -> bool,
    ) -> Reply<Booking> {
        let body = json!({"topic":t.form.topic,"roomBookings":[{"roomId":room.id,"startTime":t.start,"length":t.duration}]});
        self.send(&parse(BOOK)?, Some(body), true, cancel)
            .map(|r| classify(&r))
    }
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
