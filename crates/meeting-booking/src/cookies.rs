//! 仅由单个会议 Client 持有。只记选择依据和数量，禁止记录原始字段、名称或值。
use cookie_store::{Cookie, CookieDomain, CookieError, CookieStore, StoreAction};
use url::Url;

const XSRF: &str = "X-XSRF-TOKEN";
const SERVICE: &str = "inner.welink.huawei.com";

#[derive(Default)]
pub(super) struct SessionCookies {
    jar: CookieStore,
    // 只保留最近一次业务域令牌的索引，取值时再次校验有效期。
    xsrf_key: Option<(String, String)>,
}

impl SessionCookies {
    pub(super) fn receive(&mut self, url: &Url, raw: &str) {
        let parsed = Cookie::parse(raw, url);
        let mut cookie = match parsed {
            Ok(c) => c,
            Err(error) => {
                let reason = if error == CookieError::DomainMismatch {
                    "domain_mismatch"
                } else {
                    "invalid_format"
                };
                tracing::warn!(
                    event = "meeting_cookie_rejected",
                    reason,
                    "忽略不适用的会话字段"
                );
                return;
            }
        };
        // 外部认证站点的会话只在原主机使用，不能扩大到父域或公共后缀。
        if let CookieDomain::Suffix(domain) = &cookie.domain {
            if domain != "huawei.com" && !domain.ends_with(".huawei.com") {
                if url.host_str() != Some(domain.as_str()) || cookie.name().starts_with("__Host-") {
                    tracing::warn!(
                        event = "meeting_cookie_rejected",
                        reason = "domain_scope",
                        "拒绝扩大外部站点会话作用域"
                    );
                    return;
                }
                cookie.domain = CookieDomain::HostOnly(domain.clone());
            }
        }
        let domain = cookie.domain.as_cow().unwrap_or_default();
        let host_only = matches!(cookie.domain, CookieDomain::HostOnly(_));
        let secure = cookie.secure().unwrap_or(false);
        let name = cookie.name();
        if name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
            || cookie.value().chars().any(char::is_control)
            || (name.starts_with("__Secure-") && !secure)
            || (name.starts_with("__Host-")
                && !(secure
                    && host_only
                    && cookie.path.is_from_path_attr()
                    && cookie.path.as_ref() == "/"))
        {
            tracing::warn!(
                event = "meeting_cookie_rejected",
                reason = "invalid_attributes",
                "拒绝不安全的会话字段"
            );
            return;
        }
        let _span = tracing::info_span!("meeting_cookie_scope", %domain, host_only, secure,
            http_only=cookie.http_only().unwrap_or(false), path_explicit=cookie.path.is_from_path_attr(),
            root_path=cookie.path.as_ref()=="/", persistent=cookie.is_persistent(), is_xsrf=name==XSRF).entered();
        let key = (name == XSRF && service_scope(&cookie))
            .then(|| (domain.to_string(), cookie.path.to_string()));
        let action = match self.jar.insert(cookie.into_owned(), url) {
            Ok(action @ (StoreAction::Inserted | StoreAction::UpdatedExisting)) => {
                if key.is_some() {
                    self.xsrf_key = key;
                }
                if action == StoreAction::Inserted {
                    "insert"
                } else {
                    "replace"
                }
            }
            Ok(StoreAction::ExpiredExisting) => "delete",
            Err(CookieError::Expired) => "already_expired",
            Err(_) => "reject",
        };
        tracing::debug!(
            event = "meeting_cookie_update",
            action,
            active_count = self.jar.iter_unexpired().count(),
            "更新内存会话"
        );
    }

    fn xsrf(&self) -> Option<&Cookie<'_>> {
        let (domain, path) = self.xsrf_key.as_ref()?;
        self.jar
            .get(domain, path, XSRF)
            .filter(|c| !c.value().is_empty() && service_scope(c))
    }

    pub(super) fn has_xsrf(&self) -> bool {
        self.xsrf().is_some()
    }

    pub(super) fn append(&self, url: &Url, auth: bool, headers: &mut String) {
        let mut selected = self.jar.matches(url);
        selected.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        let mut host_only_count = 0;
        for (index, c) in selected.iter().enumerate() {
            host_only_count += usize::from(matches!(c.domain, CookieDomain::HostOnly(_)));
            headers.push_str(if index == 0 { "Cookie: " } else { "; " });
            headers.push_str(c.name());
            headers.push('=');
            headers.push_str(c.value());
        }
        if !selected.is_empty() {
            headers.push_str("\r\n");
        }
        let mut source = "not_requested";
        if auth && url.host_str() == Some(SERVICE) {
            // 独立的 XSRF 头沿用 httpx 按名称取值的行为。同名多路径时使用
            // 最新的业务域令牌，过期或删除后不回退到另一条旧令牌。
            let value = if let Some(c) = self.xsrf() {
                source = if c.matches(url) {
                    "matched"
                } else {
                    "latest_domain"
                };
                c.value()
            } else {
                source = "missing";
                ""
            };
            headers.push_str("x-xsrf-token: ");
            headers.push_str(value);
            headers.push_str("\r\n");
        }
        tracing::debug!(
            event = "meeting_cookie_selection",
            active_count = self.jar.iter_unexpired().count(),
            selected_count = selected.len(),
            host_only_count,
            domain_count = selected.len() - host_only_count,
            xsrf_source = source,
            "按目标域和路径选择会话字段"
        );
    }
}

fn service_scope(cookie: &Cookie<'_>) -> bool {
    match &cookie.domain {
        CookieDomain::HostOnly(host) => host == SERVICE,
        CookieDomain::Suffix(domain) => matches!(
            domain.as_str(),
            SERVICE | "welink.huawei.com" | "huawei.com"
        ),
        _ => false,
    }
}
