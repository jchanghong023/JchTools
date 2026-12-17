//! CS-01～CS-19：隔离 Windows 用户目录、注册表、真实 HTTP/WS 共享后台及 TLS 模拟网关。
#![allow(clippy::unwrap_used)] // 隔离夹具与协议断言出错即失败。
use super::{codeagent, credentials, protect, wait_for, wide, Command, Duration, Path, PathBuf};
use jchtools_codeagent::sharing as api;
use jchtools_scheduled_tasks as scheduled;
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig, ServerConnection, StreamOwned,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread;
use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};

const OLD: &str = "synthetic-before-rotation";
const NEW: &str = "synthetic-after-rotation";
const REMOTE: &str = "synthetic-remote-account";
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/codeagent/tests/tls")
        .join(name)
}
fn app() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_JchTools"))
}

pub(super) fn refresh_fixture() {
    let dir = PathBuf::from(std::env::var_os("JCHTOOLS_TEST_STATE_DIR").unwrap());
    assert!(dir.is_absolute());
    let file = dir.join("fixture-count");
    let n = std::fs::read_to_string(&file).map_or(0, |v| v.parse::<usize>().unwrap());
    credentials(
        &dir.join("credentials.json"),
        &protect(if n == 0 { OLD } else { NEW }),
    );
    std::fs::write(file, (n + 1).to_string()).unwrap();
}
struct Machine {
    root: tempfile::TempDir,
    key: String,
    center: bool,
    gateway_port: std::ffi::OsString,
}
impl Machine {
    fn new(secret: &str, center: bool) -> Self {
        let m = Self {
            root: tempfile::tempdir().unwrap(),
            key: format!(
                "Software\\JchTools\\Tests\\CodeAgent\\sharing-{}",
                uuid::Uuid::new_v4()
            ),
            center,
            gateway_port: std::env::var_os("JCHTOOLS_TEST_GATEWAY_LOOPBACK_PORT").unwrap(),
        };
        m.select();
        credentials(&m.root.path().join("credentials.json"), &protect(secret));
        m
    }
    fn select(&self) {
        std::env::set_var("JCHTOOLS_TEST_GATEWAY_LOOPBACK_PORT", &self.gateway_port);
        std::env::set_var("JCHTOOLS_TEST_STATE_DIR", self.root.path());
        std::env::set_var(
            "JCHTOOLS_TEST_CODEAGENT_CREDENTIALS",
            self.root.path().join("credentials.json"),
        );
        std::env::set_var("JCHTOOLS_TEST_CODEAGENT_REGISTRY", &self.key);
        std::env::set_var(
            "JCHTOOLS_TEST_SHARING_CENTER",
            if self.center { "1" } else { "0" },
        );
    }
    fn start(&self) {
        self.select();
        codeagent::ensure_started_for_test(app()).unwrap();
        wait_for(|| api::monitor().is_ok() && codeagent::status().unwrap().last_check.is_some());
    }
    fn check_logs(&self) -> bool {
        let mut events = 0;
        let mut started = std::collections::BTreeSet::new();
        let mut finished = std::collections::BTreeSet::new();
        for file in walkdir::WalkDir::new(self.root.path().join("logs"))
            .into_iter()
            .map(Result::unwrap)
            .filter(|f| f.file_type().is_file())
        {
            let bytes = std::fs::read(file.path()).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            safe(&text);
            for line in text.lines().filter(|line| line.contains("event=")) {
                events += 1;
                let ids = if line.contains("event=sharing_manual_started") {
                    &mut started
                } else if line.contains("event=sharing_manual_finished") {
                    &mut finished
                } else {
                    continue;
                };
                let id = line
                    .split_once("request_id=")
                    .unwrap()
                    .1
                    .trim_start_matches('"');
                ids.insert(uuid::Uuid::parse_str(&id[..36]).unwrap());
            }
        }
        assert!(events > 0);
        assert_eq!(started, finished);
        !started.is_empty()
    }
}
impl Drop for Machine {
    fn drop(&mut self) {
        self.select();
        let _ = codeagent::stop();
        let _ = scheduled::stop_service();
        // SAFETY: 每个实例使用随机生成的独占 HKCU 测试子树。
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.key).as_ptr()) };
    }
}
fn reserve_center() {
    let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
    std::env::set_var(
        "JCHTOOLS_TEST_SHARING_PORT",
        reserved.local_addr().unwrap().port().to_string(),
    );
}
fn selected(cfg: &api::Config, model: &str) -> api::Config {
    api::Config {
        selected_model: model.into(),
        ..cfg.clone()
    }
}
fn available(cfg: &api::Config, model: &str, count: u32) -> bool {
    api::test_center(&selected(cfg, model))
        .is_ok_and(|s| s.starts_with(&format!("{count} 个可用节点")))
}
fn completion(cfg: &api::Config, model: &str, account: &str) -> (u16, String) {
    request(
        cfg,
        account,
        Some(&json!({
            "model": model,
            "messages": [{"role":"user", "content":"prompt-sentinel"}],
        })),
    )
}
fn safe(text: &str) {
    for sentinel in [
        OLD,
        NEW,
        REMOTE,
        "internal-error-sentinel",
        "prompt-sentinel",
        "请回复 OK。",
        "argument-sentinel",
        "tool-result-sentinel",
        "answer-sentinel",
    ] {
        assert!(!text.contains(sentinel), "脱敏失败");
    }
}
#[derive(Clone, Debug)]
struct GatewayCall {
    secret: String,
    body: Value,
}
impl GatewayCall {
    fn probe(&self) -> bool {
        self.body["messages"][0]["content"] == "请回复 OK。"
    }
}
const PROBE_ANSWER: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\ndata: [DONE]\n\n"
);
const ANSWER: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"推理\"}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer-sentinel\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":7,\"total_tokens\":10}}\n\ndata: [DONE]\n\n"
);
struct Gateway {
    port: u16,
    calls: Arc<Mutex<Vec<GatewayCall>>>,
    held: Arc<(Mutex<bool>, Condvar)>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Gateway {
    fn new() -> Self {
        Self::responding(|_| None)
    }
    fn responding(
        respond: impl Fn(&GatewayCall) -> Option<(&'static str, &'static str)> + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::env::set_var("JCHTOOLS_TEST_GATEWAY_LOOPBACK_PORT", port.to_string());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let capture = calls.clone();
        let held = Arc::new((Mutex::new(true), Condvar::new()));
        let hold = held.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let thread = thread::spawn(move || {
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let server = Arc::new(
                ServerConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_no_client_auth()
                    .with_single_cert(
                        vec![CertificateDer::from_pem_file(fixture("loopback.pem")).unwrap()],
                        PrivateKeyDer::from_pem_file(fixture("loopback.key")).unwrap(),
                    )
                    .unwrap(),
            );
            while let Ok((socket, _)) = listener.accept() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut conn =
                    StreamOwned::new(ServerConnection::new(server.clone()).unwrap(), socket);
                let mut request = Vec::new();
                let mut buf = [0; 2048];
                loop {
                    let n = conn.read(&mut buf).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|v| v == b"\r\n\r\n") {
                        let header = std::str::from_utf8(&request[..end]).unwrap();
                        let size = header
                            .lines()
                            .find_map(|s| s.strip_prefix("Content-Length: "))
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        if request.len() >= end + 4 + size {
                            break;
                        }
                    }
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with("POST /api/v2/chat/completions HTTP/1.1\r\nHost: snapengine.cida.cce.prod-szv-y.dragon.tools.huawei.com\r\n"));
                assert!(
                    !request.to_ascii_lowercase().contains("authorization:")
                        && !request.contains("00000001")
                        && !request.contains("demo_client")
                );
                let secret = request
                    .lines()
                    .find_map(|s| s.strip_prefix("X-Auth-Token: "))
                    .unwrap();
                let call = GatewayCall {
                    secret: secret.to_owned(),
                    body: serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap(),
                };
                capture.lock().unwrap().push(call.clone());
                if request.contains("held-monitor-request") {
                    let (waiting, release) = &*hold;
                    drop(
                        release
                            .wait_timeout_while(
                                waiting.lock().unwrap(),
                                Duration::from_secs(4),
                                |waiting| *waiting,
                            )
                            .unwrap(),
                    );
                }
                let (code, body) = if let Some(response) = respond(&call) {
                    response
                } else if call.probe() {
                    ("200 OK", PROBE_ANSWER)
                } else if secret == OLD {
                    ("401 Unauthorized", "internal-error-sentinel")
                } else if request.contains("reject-me") {
                    ("403 Forbidden", "internal-error-sentinel")
                } else if request.contains("tool-result-sentinel") {
                    assert!(request.contains(r#""tool_call_id":"call_xyz""#));
                    assert!(request.contains("argument-sentinel"));
                    ("200 OK",concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"round-two\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}\n\ndata: [DONE]\n\n"))
                } else if request.contains("request-tool") {
                    ("200 OK",concat!(
                        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_xyz","type":"function","function":{"name":"lookup","arguments":"{\"name\":"}}]}}]}"#,
                        "\n\n",
                        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"argument-sentinel\"}"}}]},"finish_reason":"tool_calls"}]}"#,
                        "\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\n"))
                } else if request.contains("truncate-me") {
                    ("200 OK","data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n")
                } else {
                    ("200 OK", ANSWER)
                };
                write!(conn,"HTTP/1.1 {code}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                conn.flush().unwrap();
            }
        });
        Self {
            port,
            calls,
            held,
            stop,
            thread: Some(thread),
        }
    }
    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| !call.probe())
            .map(|call| call.secret.clone())
            .collect()
    }
    fn counts(&self) -> (usize, usize) {
        let calls = self.calls.lock().unwrap();
        let probes = calls.iter().filter(|call| call.probe()).count();
        (probes, calls.len() - probes)
    }
    fn probe_models(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.probe())
            .map(|call| {
                assert_eq!(call.body["max_tokens"], 16);
                assert_eq!(
                    call.body["messages"],
                    json!([{"role":"user","content":"请回复 OK。"}])
                );
                call.body["model"].as_str().unwrap().to_owned()
            })
            .collect()
    }
    fn release_request(&self) {
        *self.held.0.lock().unwrap() = false;
        self.held.1.notify_one();
    }
}
impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.thread.take() {
            let result = h.join();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }
}

fn request(cfg: &api::Config, id: &str, body: Option<&Value>) -> (u16, String) {
    let (host, port) = cfg.target();
    let mut conn = TcpStream::connect((host, port)).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    let path = if body.is_none() {
        "GET /v1/models"
    } else {
        "POST /v1/chat/completions"
    };
    let body = body.map(ToString::to_string).unwrap_or_default();
    let auth = if id.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {id}\r\n")
    };
    write!(conn,"{path} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    conn.flush().unwrap();
    let mut text = String::new();
    conn.read_to_string(&mut text).unwrap();
    let (head, text) = text.split_once("\r\n\r\n").unwrap();
    (
        head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        text.into(),
    )
}

#[test]
fn only_verified_nodes_receive_one_hundred_identical_requests() {
    if !isolated("sharing::only_verified_nodes_receive_one_hundred_identical_requests") {
        return;
    }
    reserve_center();

    let good = Gateway::new();
    let center = Machine::new(NEW, true);
    center.start();
    api::allowlist::add("demo_client").unwrap();
    let mut cfg = api::load().unwrap();
    cfg.sharing = true;
    api::save(&cfg).unwrap();

    let denied = Gateway::responding(|_| Some(("403 Forbidden", "internal-error-sentinel")));
    let remote = Machine::new(REMOTE, false);
    remote.start();
    // 旧版可保存同一模型，新版必须从中心取得同一模型。
    let _ = api::test_center(&cfg);
    let mut remote_cfg = api::load().unwrap();
    remote_cfg.sharing = true;
    api::save(&remote_cfg).unwrap();
    center.select();
    wait_for(|| {
        let online = api::node_report(&cfg)
            .is_ok_and(|(_, rows)| rows.iter().filter(|node| node.online).count() == 2);
        online
            && (api::test_center(&cfg).is_ok_and(|s| s.starts_with("2 个可用节点"))
                || (good.counts().0 == 1
                    && denied.counts().0 == 1
                    && api::test_center(&cfg).is_ok_and(|s| s.starts_with("1 个可用节点"))))
    });

    let payload = json!({
        "model":cfg.model,"messages":[{"role":"user","content":"prompt-sentinel"}]
    });
    let failures: Vec<_> = (1..=100)
        .map(|attempt| (attempt, request(&cfg, "demo_client", Some(&payload)).0))
        .filter(|(_, status)| *status != 200)
        .collect();
    let (good_counts, denied_counts) = (good.counts(), denied.counts());
    eprintln!("甲 (探测, 业务) {good_counts:?}；乙 (探测, 业务) {denied_counts:?}");
    assert_eq!(denied_counts.1, 0, "未验证的乙收到业务调用");
    assert!(failures.is_empty(), "业务请求失败：{failures:?}");
    assert_eq!(good_counts, (1, 100));
    assert_eq!(denied_counts, (1, 0));
}

#[test]
fn catalog_updates_and_model_specific_recovery() {
    if !isolated("sharing::catalog_updates_and_model_specific_recovery") {
        return;
    }
    const A: &str = "fixture-model-A";
    const B: &str = "fixture-model-B";
    const C: &str = "fixture-model-C";
    const RENAMED: &str = "fixture-model-renamed";
    const DENIED: &str = "fixture-denied";
    const EMPTY: &str = "fixture-empty";
    const TRUNCATED: &str = "fixture-truncated";
    const ACCOUNT: &str = "demo_client";
    const REJECT: (&str, &str) = ("403 Forbidden", "internal-error-sentinel");

    reserve_center();
    let local_gateway = Gateway::responding(|call| {
        assert_eq!(call.secret, NEW);
        (call.body["model"] == B || call.body["model"] == DENIED).then_some(REJECT)
    });
    let mut center = Machine::new(NEW, true);
    center.start();
    let mut cfg = api::load().unwrap();
    cfg.models = [A, B, C, DENIED].map(str::to_owned).into();
    cfg.model = A.into();
    cfg.selected_model = A.into();
    api::save(&cfg).unwrap();
    assert_eq!(request(&cfg, ACCOUNT, None).0, 403);

    let deny_a = Arc::new(AtomicBool::new(false));
    let rotate = deny_a.clone();
    let missing_b = Arc::new(AtomicBool::new(false));
    let remove_b = missing_b.clone();
    let remote_gateway = Gateway::responding(move |call| {
        assert!(call.secret == REMOTE || call.secret == OLD);
        let model = call.body["model"].as_str().unwrap();
        match model {
            C | DENIED => Some(REJECT),
            A if !call.probe() && rotate.load(Ordering::Acquire) => Some(REJECT),
            B if !call.probe() && remove_b.load(Ordering::Acquire) => Some(("404 Not Found", r#"{"error":{"code":"model_not_found"}}"#)),
            EMPTY => Some(("200 OK", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" \"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")),
            TRUNCATED => Some(("200 OK", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n")),
            _ if call.probe() => Some(("200 OK", PROBE_ANSWER)),
            _ => Some(("200 OK", ANSWER)),
        }
    });
    let remote = Machine::new(REMOTE, false);
    remote.start();
    let store =
        rusqlite::Connection::open(remote.root.path().join("codeagent-sharing.sqlite3")).unwrap();
    let old_config = json!({
        "models": ["legacy-only"], "model":"legacy-only","selected_model":"legacy-only",
        "capacity": 2, "daily_limit": null, "sharing":false
    });
    store
        .execute(
            "INSERT OR REPLACE INTO settings(k,v) VALUES ('config', ?)",
            [old_config.to_string()],
        )
        .unwrap();
    drop(store);
    let unsynced = api::load().unwrap();
    assert!(unsynced.models.is_empty());
    assert!(unsynced.model.is_empty() && unsynced.selected_model.is_empty());
    assert_eq!(unsynced.capacity, 2);
    assert_eq!(remote_gateway.counts(), (0, 0));
    assert_eq!(local_gateway.counts(), (0, 0));
    assert!(api::test_center(&unsynced).is_err_and(|s| s.contains("暂无可用节点")));
    assert_eq!(remote_gateway.counts(), (0, 0));
    assert_eq!(local_gateway.counts(), (0, 0));
    let mut remote_cfg = api::load().unwrap();
    assert_eq!(remote_cfg.models, cfg.models);
    assert_eq!(remote_cfg.model, A);
    let mut forged = remote_cfg.clone();
    forged.models.push("remote-only".into());
    forged.model = "remote-only".into();
    assert!(api::save(&forged).is_err());
    assert_eq!(api::load().unwrap(), remote_cfg);

    remote_cfg.selected_model = B.into();
    remote_cfg.sharing = true;
    api::save(&remote_cfg).unwrap();
    center.select();
    api::allowlist::add(ACCOUNT).unwrap();
    cfg.sharing = true;
    api::save(&cfg).unwrap();
    wait_for(|| {
        available(&cfg, A, 2)
            && available(&cfg, B, 1)
            && available(&cfg, C, 1)
            && api::monitor()
                .unwrap()
                .model_states
                .get(DENIED)
                .is_some_and(|s| s.starts_with("未通过"))
    });
    remote.select();
    wait_for(|| {
        api::monitor()
            .unwrap()
            .model_states
            .get(DENIED)
            .is_some_and(|s| s.starts_with("未通过"))
    });
    assert_eq!(api::load().unwrap().selected_model, B);
    center.select();
    assert_eq!(local_gateway.probe_models(), [A, B, C, DENIED]);
    assert_eq!(remote_gateway.probe_models(), [A, B, C, DENIED]);
    let (status, models) = request(&cfg, ACCOUNT, None);
    assert_eq!(status, 200);
    let models: Value = serde_json::from_str(&models).unwrap();
    let ids: Vec<_> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [A, B, C, DENIED]);
    assert_eq!(completion(&cfg, "remote-only", ACCOUNT).0, 404);
    assert_eq!(completion(&cfg, "legacy-only", ACCOUNT).0, 404);
    assert_eq!(completion(&cfg, DENIED, ACCOUNT).0, 503);

    assert_eq!(completion(&cfg, B, ACCOUNT).0, 200);
    assert_eq!(completion(&cfg, C, ACCOUNT).0, 200);
    assert_eq!(
        (local_gateway.counts().1, remote_gateway.counts().1),
        (1, 1)
    );
    let (status, error) = completion(&cfg, A, "unlisted_client");
    assert_eq!(status, 403);
    assert!(error.contains("account_not_allowed"));
    assert_eq!(
        (local_gateway.counts().1, remote_gateway.counts().1),
        (1, 1)
    );
    deny_a.store(true, Ordering::Release);
    // 两台均可用且 A 没有历史分配，至多两次一定会选中普通节点。
    let mut rejected = false;
    for _ in 0..2 {
        let before = local_gateway.counts().1 + remote_gateway.counts().1;
        let (status, response) = completion(&cfg, A, ACCOUNT);
        assert_eq!(
            local_gateway.counts().1 + remote_gateway.counts().1,
            before + 1
        );
        if status == 403 {
            safe(&response);
            assert!(response.contains("permission_denied"), "{response}");
            rejected = true;
            break;
        }
        assert_eq!(status, 200);
    }
    assert!(rejected);
    wait_for(|| available(&cfg, A, 1));
    let remote_business = remote_gateway.counts().1;
    assert_eq!(completion(&cfg, A, ACCOUNT).0, 200);
    assert_eq!(remote_gateway.counts().1, remote_business);
    assert_eq!(completion(&cfg, B, ACCOUNT).0, 200);
    assert_eq!(remote_gateway.counts().1, remote_business + 1);
    assert_eq!(remote_gateway.probe_models(), [A, B, C, DENIED]);

    deny_a.store(false, Ordering::Release);
    remote.select();
    assert!(api::test_local(&selected(&api::load().unwrap(), A)).is_ok());
    center.select();
    wait_for(|| available(&cfg, A, 2));
    assert_eq!(remote_gateway.probe_models(), [A, B, C, DENIED, A]);
    let business = remote_gateway.counts().1;
    for _ in 0..2 {
        assert_eq!(completion(&cfg, A, ACCOUNT).0, 200);
    }
    assert!(remote_gateway.counts().1 > business);

    // 仅调整顺序和默认项不重测；普通节点仍保留自己的有效选择。
    cfg.models.swap(0, 2);
    cfg.model = C.into();
    api::save(&cfg).unwrap();
    remote.select();
    wait_for(|| api::load().is_ok_and(|loaded| loaded.model == C));
    assert_eq!(api::load().unwrap().selected_model, B);
    center.select();
    assert_eq!(remote_gateway.probe_models(), [A, B, C, DENIED, A]);

    // 删除后立即拒绝新请求；同名重新添加必须重新走探测。
    cfg.models.retain(|model| model != A);
    cfg.selected_model = C.into();
    api::save(&cfg).unwrap();
    wait_for(|| completion(&cfg, A, ACCOUNT).0 == 404);
    cfg.models.push(A.into());
    api::save(&cfg).unwrap();
    wait_for(|| available(&cfg, A, 2));
    assert_eq!(local_gateway.probe_models(), [A, B, C, DENIED, A]);
    assert_eq!(remote_gateway.probe_models(), [A, B, C, DENIED, A, A]);

    // 节点凭据一旦更换，已经通过的模型也要按新凭据重新验证。
    remote.select();
    credentials(&remote.root.path().join("credentials.json"), &protect(OLD));
    assert!(!codeagent::check_once().failed());
    assert_eq!(super::registry_value(&remote.key).1, wide(OLD));
    wait_for(|| {
        remote_gateway
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.probe() && call.secret == OLD && call.body["model"] == A)
    });
    center.select();
    wait_for(|| available(&cfg, A, 2));
    let probes_before = remote_gateway.probe_models();
    assert_eq!(probes_before[6..], [C, B, DENIED, A]);
    codeagent::stop().unwrap();
    let probe_count = local_gateway.counts().0;
    assert!(api::test_local(&cfg).is_ok());
    assert_eq!(local_gateway.counts().0, probe_count + 1);
    remote.select();
    let cached = api::load().unwrap();
    assert!(api::test_center(&cached).is_err());
    assert_eq!(api::load().unwrap(), cached);
    center.start();
    wait_for(|| available(&cfg, A, 2) && available(&cfg, B, 1));
    assert_eq!(remote_gateway.probe_models(), probes_before);

    missing_b.store(true, Ordering::Release);
    let before = remote_gateway.counts();
    assert_eq!(completion(&cfg, B, ACCOUNT).0, 404);
    assert_eq!(completion(&cfg, B, ACCOUNT).0, 503);
    assert_eq!(remote_gateway.counts(), (before.0, before.1 + 1));
    assert!(available(&cfg, A, 2));

    // 改名是撤销旧项再验证新项，不得把旧 ID 当作别名继续接单。
    let index = cfg.models.iter().position(|id| id == B).unwrap();
    cfg.models[index] = RENAMED.into();
    api::save_catalog(&cfg).unwrap();
    assert_eq!(completion(&cfg, B, ACCOUNT).0, 404);
    wait_for(|| available(&cfg, RENAMED, 2));
    assert_eq!(&remote_gateway.probe_models()[before.0..], [RENAMED]);
    assert_eq!(completion(&cfg, RENAMED, ACCOUNT).0, 200);
    remote.select();
    assert_eq!(api::load().unwrap().selected_model, C);
    center.select();

    // 空正文及收到正文后断流均不能给普通节点增加资格。
    cfg.models.extend([EMPTY, TRUNCATED].map(str::to_owned));
    api::save(&cfg).unwrap();
    remote.select();
    wait_for(|| {
        api::monitor()
            .unwrap()
            .model_states
            .get(TRUNCATED)
            .is_some_and(|s| s.contains("未通过"))
    });
    let states = api::monitor().unwrap().model_states;
    assert!(states[TRUNCATED].contains("未通过"));
    assert_ne!(states[EMPTY], "可用");
    let probes = remote_gateway.probe_models();
    assert_eq!(&probes[..probes_before.len()], probes_before.as_slice());
    assert!(probes[probes_before.len()..].contains(&EMPTY.to_owned()));
    assert!(probes[probes_before.len()..].contains(&TRUNCATED.to_owned()));
    center.select();
    wait_for(|| available(&cfg, EMPTY, 1) && available(&cfg, TRUNCATED, 1));
    cfg.models.retain(|model| model != RENAMED);
    api::save(&cfg).unwrap();
    assert_eq!(completion(&cfg, RENAMED, ACCOUNT).0, 404);
    remote.select();
    wait_for(|| api::load().is_ok_and(|loaded| loaded.selected_model == C));
    assert_eq!(api::load().unwrap().model, C);
    assert_eq!(completion(&cfg, B, ACCOUNT).0, 404);
    center.select();
    // 原中心失去角色后，历史本地目录也不能绕过当前角色检查。
    cfg.sharing = false;
    api::save(&cfg).unwrap();
    codeagent::stop().unwrap();
    center.center = false;
    center.start();
    let mut downgraded = api::load().unwrap();
    downgraded.models.push("not-a-center".into());
    downgraded.model = "not-a-center".into();
    assert!(api::save(&downgraded).is_err());
    assert!(TcpStream::connect(cfg.target()).is_err());
    center.check_logs();
    assert!(remote.check_logs());
}

#[test]
fn automatic_probe_uses_capacity_and_only_local_daily_quota() {
    if !isolated("sharing::automatic_probe_uses_capacity_and_only_local_daily_quota") {
        return;
    }
    const ACCOUNT: &str = "demo_client";
    const NEW_MODEL: &str = "fixture-next";
    const BUSINESS: &str = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer-sentinel\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":12,\"total_tokens\":20}}\n\ndata: [DONE]\n\n"
    );
    reserve_center();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let blocked = gate.clone();
    let gateway = Gateway::responding(move |call| {
        assert_eq!(call.secret, NEW);
        if call.probe() {
            let (lock, signal) = &*blocked;
            drop(
                signal
                    .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(5), |go| !*go)
                    .unwrap(),
            );
            Some(("200 OK", PROBE_ANSWER))
        } else {
            Some(("200 OK", BUSINESS))
        }
    });
    let center = Machine::new(NEW, true);
    center.start();
    api::allowlist::add(ACCOUNT).unwrap();
    let mut cfg = api::load().unwrap();
    cfg.sharing = true;
    cfg.capacity = 1;
    cfg.daily_limit = Some(25);
    api::save(&cfg).unwrap();
    wait_for(|| {
        gateway.counts().0 == 1
            && api::monitor().is_ok_and(|m| m.active == 1)
            && api::node_report(&cfg)
                .is_ok_and(|(_, nodes)| nodes.iter().any(|node| node.online && node.active == 1))
    });
    assert_eq!(completion(&cfg, &cfg.model, ACCOUNT).0, 503);
    assert_eq!(gateway.counts(), (1, 0));
    *gate.0.lock().unwrap() = true;
    gate.1.notify_one();

    wait_for(|| available(&cfg, &cfg.model, 1) && api::monitor().is_ok_and(|m| m.today == 5));
    let empty = api::usage(&cfg).unwrap();
    // 已注册的节点在贡献表中始终有一行，自动验证不能产生任何贡献或缺失记录。
    for range in &empty.ranges {
        assert!(range.employees.is_empty());
        assert_eq!(range.nodes.len(), 1);
        assert_eq!(range.nodes[0].tokens, api::Totals::default());
        assert_eq!(range.missing, 0);
    }
    assert_eq!(completion(&cfg, &cfg.model, ACCOUNT).0, 200);
    wait_for(|| api::monitor().is_ok_and(|m| m.today == 25));
    let usage = api::usage(&cfg).unwrap();
    for range in &usage.ranges {
        assert_eq!(range.employees.len(), 1);
        assert_eq!(range.employees[0].id, ACCOUNT);
        assert_eq!(range.employees[0].tokens.total, 20);
        assert_eq!(range.nodes.len(), 1);
        assert_eq!(range.nodes[0].tokens.total, 20);
    }
    assert_eq!(completion(&cfg, &cfg.model, ACCOUNT).0, 429);

    cfg.models.push(NEW_MODEL.into());
    api::save(&cfg).unwrap();
    wait_for(|| api::monitor().is_ok_and(|m| m.model_states.contains_key(NEW_MODEL)));
    assert_eq!(completion(&cfg, NEW_MODEL, ACCOUNT).0, 503);
    assert_eq!(gateway.counts(), (1, 1));
    assert!(api::test_local(&cfg).is_ok());
    assert_eq!(api::monitor().unwrap().today, 25);
    assert_eq!(
        serde_json::to_value(api::usage(&cfg).unwrap().ranges).unwrap(),
        serde_json::to_value(usage.ranges).unwrap(),
    );
    cfg.daily_limit = None;
    api::save(&cfg).unwrap();
    wait_for(|| available(&cfg, NEW_MODEL, 1) && api::monitor().is_ok_and(|m| m.today == 30));
    assert_eq!(
        gateway.probe_models(),
        [cfg.model.as_str(), cfg.model.as_str(), NEW_MODEL]
    );
}

fn isolated(test: &str) -> bool {
    // 不与其他真实后台回归共享进程环境变量。
    if std::env::var_os("JCHTOOLS_SHARING_FIXTURE").is_some() {
        return true;
    }
    assert!(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("JCHTOOLS_SHARING_FIXTURE", "1")
        .status()
        .unwrap()
        .success());
    false
}

#[test]
fn two_machines_one_http_center() {
    if !isolated("sharing::two_machines_one_http_center") {
        return;
    }
    let gateway = Gateway::new();
    let center = Machine::new(OLD, true);
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    std::env::set_var("JCHTOOLS_TEST_SHARING_PORT", port.to_string());
    std::env::set_var(
        "JCHTOOLS_TEST_SCHEDULED_REFRESH_FIXTURE",
        std::env::current_exe().unwrap(),
    );
    scheduled::ensure_started_for_test(app()).unwrap();
    wait_for(|| {
        center.root.path().join("fixture-count").exists()
            && scheduled::list().is_ok_and(|s| s.tasks.iter().any(|t| !t.running))
    });
    // 即使 TCP 端口冲突，中心机仍应启动独立的凭据维护，且不改绑端口。
    center.start();
    let blocked = api::monitor().unwrap();
    assert!(!blocked.center);
    assert!(blocked
        .center_status
        .contains(&format!("无法监听 127.0.0.1:{port}")));
    assert_eq!(blocked.node_status, "未共享");
    let mut cfg = api::load().unwrap();
    assert_eq!(cfg.base_url(), format!("http://127.0.0.1:{port}/v1"));
    assert!(!cfg.sharing);
    cfg.models.push("other-model".into());
    api::save(&cfg).unwrap();
    let existing = codeagent::status().unwrap().pid;
    drop(occupied);
    // CS-10：重开时端口已释放。即使监控暂时无法发布，也必须复用原后台恢复监听。
    let store =
        rusqlite::Connection::open(center.root.path().join("codeagent-sharing.sqlite3")).unwrap();
    store
        .execute_batch(
            "DELETE FROM settings WHERE k='monitor';
         CREATE TRIGGER delay_monitor BEFORE INSERT ON settings WHEN NEW.k='monitor'
         BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    assert!(api::monitor().is_err());
    api::start_center_if_local();
    wait_for(|| matches!(api::node_report(&cfg), Ok((_, rows)) if rows.is_empty()));
    store.execute_batch("DROP TRIGGER delay_monitor;").unwrap();
    drop(store);
    wait_for(|| api::monitor().is_ok_and(|state| state.center));
    assert_eq!(codeagent::status().unwrap().pid, existing);
    api::start_center_if_local();
    assert!(api::monitor().unwrap().center);
    codeagent::stop().unwrap();
    center.start();
    assert!(api::monitor().unwrap().center);
    assert_eq!(api::load().unwrap(), cfg);
    let empty = api::test_center(&cfg).unwrap_err();
    assert!(empty.contains("暂无可用节点"), "{empty}");
    let missing = api::Config {
        selected_model: "missing".into(),
        ..cfg.clone()
    };
    let fallback = api::test_center(&missing).unwrap_err();
    assert!(
        fallback.contains("原选择已移除，改用默认模型"),
        "{fallback}"
    );
    let mut bad = cfg.clone();
    bad.capacity = 0;
    assert!(api::save(&bad).is_err());
    assert_eq!(api::load().unwrap(), cfg);
    let mut body =
        json!({"model":cfg.model,"messages":[{"role":"user","content":"prompt-sentinel"}]});
    for id in ["", "１２３４５６", "00 0001", "000.001", "+000001"] {
        for payload in [None, Some(&body)] {
            let (code, text) = request(&cfg, id, payload);
            assert_eq!(code, 401);
            assert!(text.contains("invalid_api_key"));
        }
    }
    // CS-11/19：格式正确但未授权也不得调用，包含曾被旧格式拒绝的短账号和混合账号。
    for id in ["00001", "0a0001", "000002", "demo_trial"] {
        for payload in [None, Some(&body)] {
            let (code, text) = request(&cfg, id, payload);
            assert_eq!(code, 403);
            assert!(text.contains("account_not_allowed"));
        }
    }
    api::allowlist::add("Demo_trial").unwrap();
    assert!(api::allowlist::add("demo_TRIAL").is_err());
    assert_eq!(request(&cfg, "DEMO_TRIAL", None).0, 200);
    assert_eq!(request(&cfg, "demo_trial", Some(&body)).0, 503);
    api::allowlist::remove("demo_trial").unwrap();
    assert_eq!(request(&cfg, "demo_trial", None).0, 403);
    for id in ["00000001", "000002", "00000002"] {
        api::allowlist::add(id).unwrap();
        let (code, text) = request(&cfg, id, None);
        assert_eq!(code, 200);
        assert!(text.contains("other-model"));
    }
    assert_eq!(request(&cfg, "000002", Some(&body)).0, 503);
    assert_eq!(gateway.counts(), (0, 0));
    cfg.sharing = true;
    api::save(&cfg).unwrap();
    // 两项自动验证各计 5 Token。只有真实业务请求才收到 401 并触发原机刷新。
    wait_for(|| api::monitor().is_ok_and(|report| report.today == 10));
    wait_for(|| api::test_center(&cfg).is_ok());
    let (code, text) = request(&cfg, "00000001", Some(&body));
    assert_eq!(code, 200, "{text}");
    assert_eq!(gateway.calls(), [OLD, NEW]);
    assert_eq!(
        std::fs::read_to_string(center.root.path().join("fixture-count")).unwrap(),
        "2"
    );
    assert!(text.contains("answer-sentinel") && text.contains("推理"));
    let other = api::Config {
        selected_model: "other-model".into(),
        ..cfg.clone()
    };
    wait_for(|| api::test_center(&cfg).is_ok() && api::test_center(&other).is_ok());
    wait_for(|| api::monitor().is_ok_and(|report| report.today >= 20));
    cfg.daily_limit = Some(api::monitor().unwrap().today);
    api::save(&cfg).unwrap();
    assert_eq!(request(&cfg, "000002", Some(&body)).0, 429);
    // CS-09：重开客户端复用原后台；注册表保留直连凭据，直连不走中心限额和记账。
    let running = codeagent::status().unwrap().pid.unwrap();
    assert_eq!(
        codeagent::ensure_started_for_test(app()).unwrap().pid,
        Some(running)
    );
    assert!(api::monitor().unwrap().center);
    assert_eq!(super::registry_value(&center.key).1, wide(NEW));
    let totals = || serde_json::to_value(api::usage(&cfg).unwrap().ranges).unwrap();
    let before_probe = totals();
    assert!(api::test_local(&cfg).is_ok());
    assert_eq!(Some(api::monitor().unwrap().today), cfg.daily_limit);
    assert_eq!(totals(), before_probe);
    let remote = Machine::new(REMOTE, false);
    remote.start();
    assert_eq!(
        api::allowlist::load().unwrap(),
        ["00000001", "00000002", "000002"]
    );
    assert!(api::allowlist::add("demo_remote")
        .unwrap_err()
        .contains("中心节点"));
    assert!(api::allowlist::remove("000002").is_err());
    assert!(api::allowlist::preview(Path::new("unused.xlsx"))
        .err()
        .unwrap()
        .contains("中心节点"));
    let idle = api::monitor().unwrap();
    assert!(!idle.center);
    assert!(idle.center_status.is_empty());
    assert_eq!(idle.node_status, "未共享");
    let (_, rows) = api::node_report(&cfg).unwrap();
    let [sole] = rows.as_slice() else {
        panic!("未开启共享的后台不得注册");
    };
    assert!(sole.online && !sole.ready);
    let center_node = sole.id.clone();
    let mut remote_cfg = api::load().unwrap();
    assert!(remote_cfg.models.is_empty());
    assert!(remote_cfg.model.is_empty() && remote_cfg.selected_model.is_empty());
    // 第二台后台只保存本机开关，即可自动加入中心并取得目录。
    remote_cfg.sharing = true;
    api::save(&remote_cfg).unwrap();
    center.select();
    wait_for(|| api::test_center(&cfg).is_ok());
    body["stream"] = json!(true);
    let (code, sse) = request(&cfg, "000002", Some(&body));
    assert_eq!(code, 200);
    assert_eq!(sse.matches("[DONE]").count(), 1);
    assert!(!sse.contains("usage"));
    assert_eq!(gateway.calls().last().unwrap(), REMOTE);
    cfg.daily_limit = None;
    api::save(&cfg).unwrap();
    // 普通电脑读到同一中心的两个不同节点及实际并发，不依赖本机中心角色。
    remote.select();
    wait_for(|| api::test_center(&cfg).is_ok_and(|s| s.contains("2 个可用节点")));
    let (summary, rows) = api::node_report(&cfg).unwrap();
    assert!(
        summary.contains("在线 2") && summary.contains("可用 2"),
        "{summary}"
    );
    let [first, second] = rows.as_slice() else {
        panic!("应报告两个实际注册的节点");
    };
    assert_ne!(first.id, second.id);
    assert_ne!(first.ip, second.ip);
    assert!(rows
        .iter()
        .all(|row| row.online && row.ready && row.active == 0 && row.capacity == 3));
    let remote_node = if first.id == center_node {
        &second.id
    } else {
        assert_eq!(second.id, center_node);
        &first.id
    };
    center.select();
    body["stream_options"] = json!({"include_usage":true});
    for _ in 0..4 {
        let (code, sse) = request(&cfg, "00000002", Some(&body));
        assert_eq!(code, 200);
        assert!(sse.contains("total_tokens"));
    }
    let calls = gateway.calls();
    assert_eq!(calls[3..].iter().filter(|s| *s == REMOTE).count(), 2);
    let before = api::usage(&cfg).unwrap();
    for range in &before.ranges {
        assert_eq!(range.employees.len(), 3);
        assert_eq!(range.nodes.len(), 2);
        assert_eq!(range.missing, 1);
        assert_eq!(
            range.employees.iter().map(|r| r.tokens.total).sum::<u64>(),
            60
        );
        assert_eq!(range.nodes.iter().map(|r| r.tokens.total).sum::<u64>(), 60);
    }
    body["messages"][0]["content"] = json!("reject-me argument-sentinel");
    let (code, error) = request(&cfg, "000002", Some(&body));
    assert_eq!(code, 403);
    safe(&error);
    assert_eq!(gateway.calls().len(), calls.len() + 1);
    wait_for(|| api::test_center(&cfg).is_ok_and(|s| s.contains("1 个可用节点")));
    if gateway.calls().last().unwrap() == REMOTE {
        remote.select();
    }
    assert!(api::test_local(&api::load().unwrap()).is_ok());
    center.select();
    wait_for(|| api::test_center(&cfg).is_ok_and(|s| s.contains("2 个可用节点")));
    body["messages"][0]["content"] = json!("truncate-me");
    let (code, partial) = request(&cfg, "000002", Some(&body));
    assert_eq!(code, 200);
    assert!(!partial.contains("[DONE]"));
    assert_eq!(gateway.calls().len(), calls.len() + 2);
    safe(&serde_json::to_string(&api::monitor().unwrap()).unwrap());
    codeagent::stop().unwrap();
    let store =
        rusqlite::Connection::open(center.root.path().join("codeagent-sharing.sqlite3")).unwrap();
    store
        .execute(
            "UPDATE settings SET v=json_set(v,'$.host','legacy.invalid','$.port',1234) WHERE k='config'",
            [],
        )
        .unwrap();
    drop(store);
    center.start();
    assert!(api::monitor().unwrap().center);
    assert_eq!(api::load().unwrap(), cfg);
    wait_for(|| api::test_center(&cfg).is_ok_and(|s| s.contains("2 个可用节点")));
    assert_eq!(
        api::usage(&cfg).unwrap().ranges[2].employees[0]
            .tokens
            .total,
        40
    );
    // CS-04：在真实 API 上对照工具分片与非流式聚合，并把工具结果送入下一轮。
    let mut tools = json!({
        "model":cfg.model,"messages":[{"role":"user","content":"request-tool"}],
        "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]
    });
    let (status, response) = request(&cfg, "000002", Some(&tools));
    assert_eq!(status, 200, "{response}");
    let reply: Value = serde_json::from_str(&response).unwrap();
    let choice = &reply["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    let call = &choice["message"]["tool_calls"][0];
    assert_eq!(call["id"], "call_xyz");
    assert_eq!(
        call["function"]["arguments"],
        r#"{"name":"argument-sentinel"}"#
    );
    tools["stream"] = json!(true);
    let (status, stream) = request(&cfg, "000002", Some(&tools));
    assert_eq!(status, 200);
    let frames: Vec<Value> = stream
        .lines()
        .filter_map(|line| line.strip_prefix("data: {"))
        .map(|json| serde_json::from_str(&format!("{{{json}")).unwrap())
        .collect();
    assert_eq!(
        frames[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
        call["id"]
    );
    assert_eq!(frames[1]["choices"][0]["finish_reason"], "tool_calls");
    let arguments: String = frames
        .iter()
        .filter_map(|frame| {
            frame["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
        })
        .collect();
    assert_eq!(arguments, call["function"]["arguments"]);
    assert_eq!(stream.matches("[DONE]").count(), 1);
    let history = tools["messages"].as_array_mut().unwrap();
    history.push(choice["message"].clone());
    history.push(json!({"role":"tool","tool_call_id":call["id"],"content":"tool-result-sentinel"}));
    tools["model"] = json!(format!("codeagent/{}", cfg.model));
    tools["temperature"] = Value::Null;
    tools["top_p"] = Value::Null;
    tools["tool_choice"] = Value::Null;
    tools["stream_options"] = Value::Null;
    tools["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":"继续","tool_calls":[]}),
        json!({"role":"user","content":"确认"}),
    ]);
    let (status, next) = request(&cfg, "000002", Some(&tools));
    assert_eq!(status, 200, "{next}");
    assert!(next.contains("round-two"));
    assert!(!next.contains("codeagent/"));
    // CS-01：人为阻断状态发布，但不能退出已工作的中心或重复应用控制命令。
    let store =
        rusqlite::Connection::open(center.root.path().join("codeagent-sharing.sqlite3")).unwrap();
    store
        .execute_batch(
            "CREATE TRIGGER fail_report BEFORE INSERT ON settings WHEN NEW.k='monitor'
        BEGIN SELECT RAISE(FAIL, '模拟状态写入失败'); END;",
        )
        .unwrap();
    api::save(&cfg).unwrap();
    assert!(api::test_center(&cfg).unwrap().contains("2 个可用节点"));
    let previous = codeagent::status().unwrap().last_check;
    codeagent::save_interval("1").unwrap();
    wait_for(|| codeagent::status().unwrap().last_check != previous);
    store.execute_batch("DROP TRIGGER fail_report;").unwrap();
    drop(store);
    remote.select();
    remote_cfg = api::load().unwrap();
    remote_cfg.sharing = false;
    api::save(&remote_cfg).unwrap();
    center.select();
    wait_for(|| {
        api::node_report(&cfg).is_ok_and(|(_, nodes)| {
            nodes
                .iter()
                .any(|node| &node.id == remote_node && !node.online)
                && nodes
                    .iter()
                    .any(|node| node.id == center_node && node.ready)
        })
    });
    remote.select();
    remote_cfg.sharing = true;
    api::save(&remote_cfg).unwrap();
    center.select();
    wait_for(|| api::test_center(&cfg).is_ok_and(|s| s.contains("2 个可用节点")));
    body["messages"][0]["content"] = json!("held-monitor-request");
    thread::scope(|scope| {
        let previous = gateway.calls().len();
        let response = scope.spawn(|| request(&cfg, "000002", Some(&body)));
        wait_for(|| gateway.calls().len() > previous);
        let report = api::node_report(&cfg);
        gateway.release_request();
        let (_, rows) = report.unwrap();
        assert_eq!(rows.iter().map(|row| row.active).sum::<u32>(), 1);
        assert_eq!(response.join().unwrap().0, 200);
    });
    assert!(Command::new(app())
        .args(["--codeagent-service", "--stop"])
        .status()
        .unwrap()
        .success());
    assert!(!codeagent::status().unwrap().running);
    assert!(TcpStream::connect(cfg.target()).is_err());
    assert!(api::usage(&cfg).is_err());
    scheduled::stop_service().unwrap();
    center.check_logs();
    remote.select();
    codeagent::stop().unwrap();
    remote.check_logs();
}
