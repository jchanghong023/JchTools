use super::super::{allowlist, http as center_http, settings, Catalog, Config};
use super::model_test::client::{Client, Failure};
use super::{http, Event, Fault};
use crate::codeagent::{self, CheckResult};
use jchtools_foundation::realtest::{log, run};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(45);
const GREETING: &str = "你好！请只回复两个字：你好。不要加标点。";
const UNKNOWN: &str = "推理可能已生效，未确认完整回执；本机未重发";

type Result = std::result::Result<(), &'static str>;

thread_local! {
    static NETWORK_AUTHORIZED: Cell<bool> = const { Cell::new(false) };
}

pub(in crate::sharing) fn network_authorized() -> bool {
    NETWORK_AUTHORIZED.get()
}

fn with_authorized_network(call: impl FnOnce() -> Result) -> Result {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            NETWORK_AUTHORIZED.set(false);
        }
    }

    // 只对当前已授权的用例线程生效，不影响同时运行的隔离测试。
    NETWORK_AUTHORIZED.set(true);
    let _reset = Reset;
    call()
}

fn body() -> Value {
    json!({
        "model": settings::MODEL,
        "messages": [{"role": "user", "content": GREETING}],
        "max_tokens": 16,
        "n": 1,
        "stream": true,
        "store": false,
        "thinking": {"type": "disabled"}
    })
}

#[derive(Default)]
struct Reply {
    text: [u8; 32],
    used: usize,
    invalid: bool,
}

impl Reply {
    fn observe(&mut self, delta: &Value) {
        let text = delta["content"].as_str().unwrap_or_default().as_bytes();
        if delta["tool_calls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty())
            || delta["refusal"].as_str().is_some_and(|s| !s.is_empty())
            || text.len() > self.text.len() - self.used
        {
            self.invalid = true;
        }
        if !self.invalid {
            let end = self.used + text.len();
            self.text[self.used..end].copy_from_slice(text);
            self.used = end;
        }
    }

    fn verify(&self, finished: bool) -> Result {
        if finished
            && !self.invalid
            && std::str::from_utf8(&self.text[..self.used]).is_ok_and(|text| text.trim() == "你好")
        {
            return Ok(());
        }
        Err("服务已回应，但未给出完整且符合预期的短问候")
    }
}

#[test]
fn token() {
    run("token", |_| {
        log("检查本机凭据，仅在值变化时更新当前用户注册表");
        let result = codeagent::check_local_credentials();
        match result {
            CheckResult::Updated | CheckResult::Unchanged => {
                log(result.text());
                Ok(())
            }
            CheckResult::ReadFailed => Err("未确认或读取到本机安全凭据文件，未写入注册表"),
            _ => Err(result.text()),
        }
    });
}

#[test]
fn model() {
    run("model", |_| {
        let token = codeagent::read_token().map_err(|_| "未读取到本机凭据，无推理请求")?;
        if token.trim().is_empty() || token.bytes().any(|byte| byte.is_ascii_control()) {
            return Err("本机凭据格式无效，无推理请求");
        }
        with_authorized_network(|| {
            log("开始连接固定网关并校验证书");
            let mut sent = false;
            let mut stop = false;
            let mut reply = Reply::default();
            let (_, fault) = super::call(
                &body(),
                &token,
                Instant::now() + LIMIT,
                &mut |event| {
                    match event {
                        Event::Started => {
                            sent = true;
                            log("网关证书已校验，准备发送一次合成推理请求");
                        }
                        Event::Chunk(chunk) => {
                            if let Some(choice) = chunk["choices"].get(0) {
                                reply.observe(&choice["delta"]);
                                stop |= choice["finish_reason"] == "stop";
                            }
                        }
                        _ => (),
                    }
                    true
                },
                &|| false,
            );
            match fault {
                None => reply.verify(stop),
                Some(fault) if !sent => {
                    log("未发送推理请求");
                    Err(fault.message())
                }
                Some(
                    fault @ (Fault::Auth
                    | Fault::Forbidden
                    | Fault::UnknownModel
                    | Fault::UpstreamNotFound
                    | Fault::Rate(_)
                    | Fault::Quota(_)
                    | Fault::Invalid),
                ) => Err(fault.message()),
                Some(_) => Err(UNKNOWN),
            }
        })
    });
}

#[derive(Deserialize)]
struct Health {
    status: String,
    catalog: Catalog,
    models: BTreeMap<String, usize>,
}

#[test]
fn sharing() {
    run("sharing", |_| {
        let account = std::env::var("REALTEST_SHARING_ACCOUNT")
            .ok()
            .filter(|account| account.len() <= 128 && allowlist::valid(account))
            .ok_or("未指定有效的本人公司账号，无网络请求")?;
        with_authorized_network(|| {
            let started = Instant::now();
            let cfg = Config::default();
            log("查询固定共享中心，仅复用已有服务");
            let health: Health = center_http::query(&cfg, "health")
                .map_err(|_| "固定共享中心健康查询失败，无推理请求")?;
            if health.status != "ok"
                || health.catalog.validate().is_err()
                || !health
                    .catalog
                    .models
                    .iter()
                    .any(|model| model == settings::MODEL)
                || health
                    .models
                    .get(settings::MODEL)
                    .is_none_or(|&count| count == 0)
            {
                return Err("固定共享中心未确认指定模型有可用节点，无推理请求");
            }
            let client = Client::new(&account, cfg.target());
            let time = http::Time::new(started + LIMIT, &|| false, started);
            let mut sent = false;
            let mut reply = Reply::default();
            match client.complete(
                &body().to_string(),
                started,
                &time,
                || {
                    sent = true;
                    log("准备发送一次合成共享推理请求");
                },
                |delta| reply.observe(delta),
            ) {
                Ok(_) => reply.verify(true),
                Err(_) if !sent => Err("共享推理未建立连接，无推理请求"),
                Err(Failure::Http(400 | 401 | 403 | 404 | 429, _)) => {
                    Err("共享服务明确拒绝本轮推理")
                }
                Err(_) => Err(UNKNOWN),
            }
        })
    });
}
