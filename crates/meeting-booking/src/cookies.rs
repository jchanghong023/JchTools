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

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        match Url::parse(s) {
            Ok(u) => u,
            Err(e) => panic!("invalid test url {s}: {e}"),
        }
    }

    fn service_url() -> Url {
        url("https://inner.welink.huawei.com/meetingroom/")
    }

    fn appended(jar: &SessionCookies, target: &Url, auth: bool) -> String {
        let mut headers = String::new();
        jar.append(target, auth, &mut headers);
        headers
    }

    #[test]
    fn host_only_and_path_selection() {
        let mut jar = SessionCookies::default();
        let service = service_url();
        jar.receive(&service_url(), "root=rootval; Path=/; Secure");
        jar.receive(&service_url(), "deep=deepval; Path=/meetingroom; Secure");
        let headers = appended(&jar, &service, false);
        assert!(headers.contains("Cookie: "));
        let deep_at = headers.find("deep=deepval");
        let root_at = headers.find("root=rootval");
        assert!(
            deep_at.is_some() && root_at.is_some() && deep_at < root_at,
            "{headers}"
        );
        // 主机限定 Cookie 不发送到其他主机。
        let other = url("https://login.huawei.com/");
        assert!(!appended(&jar, &other, false).contains("rootval"));
        assert!(!headers.contains("x-xsrf-token:"));
    }

    #[test]
    fn xsrf_scope_and_latest_value() {
        let mut jar = SessionCookies::default();
        jar.receive(&service_url(), "X-XSRF-TOKEN=one; Path=/; Secure");
        assert!(jar.has_xsrf());
        jar.receive(&service_url(), "X-XSRF-TOKEN=two; Path=/other; Secure");
        let headers = appended(&jar, &service_url(), true);
        assert!(headers.contains("Cookie: X-XSRF-TOKEN=one"), "{headers}");
        assert!(headers.contains("x-xsrf-token: two\r\n"), "{headers}");
        // 非业务请求不附加独立 XSRF 头。
        assert!(!appended(&jar, &service_url(), false).contains("x-xsrf-token:"));
        // 业务域以外的令牌不被选为 XSRF。
        let mut foreign = SessionCookies::default();
        foreign.receive(
            &url("https://login.huawei.com/"),
            "X-XSRF-TOKEN=foreignval; Path=/; Secure",
        );
        assert!(!foreign.has_xsrf());
        let headers = appended(&foreign, &service_url(), true);
        assert!(headers.contains("x-xsrf-token: \r\n"), "{headers}");
        assert!(!headers.contains("foreignval"));
    }

    #[test]
    fn suffix_domains_and_xsrf() {
        let mut jar = SessionCookies::default();
        jar.receive(
            &service_url(),
            "X-XSRF-TOKEN=sharedval; Domain=.huawei.com; Path=/; Secure",
        );
        assert!(jar.has_xsrf());
        assert!(appended(&jar, &service_url(), true).contains("x-xsrf-token: sharedval"));
        let mut external = SessionCookies::default();
        let example = url("https://example.org/");
        external.receive(&example, "ext=extval; Domain=.example.org; Path=/; Secure");
        assert!(appended(&external, &example, false).contains("ext=extval"));
        assert!(!appended(&external, &url("https://other.example.org/"), false).contains("extval"));
    }

    #[test]
    fn insecure_or_mis_scoped_cookies_rejected() {
        let service = service_url();
        for raw in [
            "__Secure-x=insecureval; Path=/",
            "__Host-x=insecureval; Secure; Path=/sub",
            "__Host-x=insecureval; Secure; Path=/; Domain=.huawei.com",
            "scoped=insecureval; Domain=.evil.example; Path=/; Secure",
            "",
        ] {
            let mut jar = SessionCookies::default();
            jar.receive(&service, raw);
            let headers = appended(&jar, &service, false);
            assert!(!headers.contains("insecureval"), "{raw}: {headers}");
        }
        // 合法的 __Host- Cookie（Secure、主机限定、Path=/）可保存。
        let mut jar = SessionCookies::default();
        jar.receive(&service, "__Host-x=hostval; Secure; Path=/");
        assert!(appended(&jar, &service, false).contains("__Host-x=hostval"));
        // 外部站点的 __Host- 前缀不得借父域扩大范围。
        let mut external = SessionCookies::default();
        let example = url("https://example.org/");
        external.receive(
            &example,
            "__Host-x=extval; Secure; Path=/; Domain=.example.org",
        );
        assert!(!appended(&external, &example, false).contains("extval"));
    }

    #[test]
    fn expired_and_empty_xsrf_are_not_reused() {
        let mut jar = SessionCookies::default();
        jar.receive(&service_url(), "X-XSRF-TOKEN=oldval; Path=/; Secure");
        assert!(jar.has_xsrf());
        jar.receive(&service_url(), "X-XSRF-TOKEN=; Path=/; Max-Age=0");
        assert!(!jar.has_xsrf());
        let headers = appended(&jar, &service_url(), true);
        assert!(headers.contains("x-xsrf-token: \r\n"), "{headers}");

        let mut empty = SessionCookies::default();
        empty.receive(&service_url(), "X-XSRF-TOKEN=; Path=/; Secure");
        assert!(!empty.has_xsrf());
    }

    #[test]
    fn service_scope_domains() {
        for (raw, base, expected) in [
            ("a=1; Secure", "https://inner.welink.huawei.com/", true),
            (
                "a=1; Domain=.welink.huawei.com; Secure",
                "https://inner.welink.huawei.com/",
                true,
            ),
            (
                "a=1; Domain=.inner.welink.huawei.com; Secure",
                "https://inner.welink.huawei.com/",
                true,
            ),
            ("a=1; Secure", "https://login.huawei.com/", false),
            (
                "a=1; Domain=.example.org; Secure",
                "https://example.org/",
                false,
            ),
            (
                "a=1; Domain=.huawei.com; Secure",
                "https://inner.welink.huawei.com/",
                true,
            ),
        ] {
            let base_url = url(base);
            let cookie = match Cookie::parse(raw, &base_url) {
                Ok(c) => c,
                Err(e) => panic!("cookie parse: {e}"),
            };
            assert_eq!(service_scope(&cookie), expected, "{raw} from {base}");
        }
    }
}
