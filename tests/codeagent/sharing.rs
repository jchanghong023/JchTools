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
        };
        m.select();
        credentials(&m.root.path().join("credentials.json"), &protect(secret));
        m
    }
    fn select(&self) {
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
    fn check_logs(&self) {
        for file in walkdir::WalkDir::new(self.root.path().join("logs"))
            .into_iter()
            .flatten()
            .filter(|f| f.file_type().is_file())
        {
            safe(&String::from_utf8_lossy(
                &std::fs::read(file.path()).unwrap(),
            ));
        }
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
fn safe(text: &str) {
    for sentinel in [
        OLD,
        NEW,
        REMOTE,
        "internal-error-sentinel",
        "prompt-sentinel",
        "argument-sentinel",
        "tool-result-sentinel",
        "answer-sentinel",
    ] {
        assert!(!text.contains(sentinel), "脱敏失败");
    }
}
struct Gateway {
    port: u16,
    calls: Arc<Mutex<Vec<String>>>,
    held: Arc<(Mutex<bool>, Condvar)>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Gateway {
    fn new() -> Self {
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
                );
                let secret = request
                    .lines()
                    .find_map(|s| s.strip_prefix("X-Auth-Token: "))
                    .unwrap();
                capture.lock().unwrap().push(secret.to_owned());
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
                let (code, body) = if secret == OLD {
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
                    ("200 OK",concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"推理\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer-sentinel\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":7,\"total_tokens\":10}}\n\ndata: [DONE]\n\n"))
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
        self.calls.lock().unwrap().clone()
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
fn two_machines_one_http_center() {
    // 不与其他真实后台回归共享进程环境变量。
    if std::env::var_os("JCHTOOLS_SHARING_FIXTURE").is_none() {
        assert!(Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sharing::two_machines_one_http_center",
                "--nocapture"
            ])
            .env("JCHTOOLS_SHARING_FIXTURE", "1")
            .status()
            .unwrap()
            .success());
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
        model: "missing".into(),
        ..cfg.clone()
    };
    assert!(api::test_center(&missing)
        .unwrap_err()
        .contains("未配置当前模型"));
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
    assert_eq!(gateway.calls(), Vec::<String>::new());
    cfg.sharing = true;
    cfg.daily_limit = Some(10);
    api::save(&cfg).unwrap();
    let (code, text) = request(&cfg, "00000001", Some(&body));
    assert_eq!(code, 200, "{text}");
    assert_eq!(gateway.calls(), [OLD, NEW]);
    assert_eq!(
        std::fs::read_to_string(center.root.path().join("fixture-count")).unwrap(),
        "2"
    );
    assert!(text.contains("answer-sentinel") && text.contains("推理"));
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
    let mut remote_cfg = cfg.clone();
    remote_cfg.daily_limit = None;
    remote_cfg.models.truncate(1);
    // 第二台后台只保存共享设置，即可自动加入中心。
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
    assert_eq!(calls[4..].iter().filter(|s| *s == REMOTE).count(), 2);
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
