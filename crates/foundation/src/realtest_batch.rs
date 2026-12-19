//! P-19：只编排现有 Rust 单元测试，不启动产品或普通回归。
use serde_json::Value;
use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

const CASES: &[(&str, &[&str])] = &[
    ("jchocr", &["jchocr::download::realtest::image"]),
    (
        "jchtools-assets",
        &["app_update::transfer::realtest::update"],
    ),
    (
        "jchtools-markdown",
        &["markdown_assets::audio::realtest::component"],
    ),
    ("jchtools-git-tools", &["git_tools::realtest::git"]),
    ("jchtools-cross-clipboard", &["transport::realtest::p2p"]),
    (
        "jchtools-codeagent",
        &[
            "sharing::gateway::realtest::token",
            "sharing::gateway::realtest::model",
            "sharing::gateway::realtest::sharing",
        ],
    ),
    (
        "jchtools-welink-forwarding",
        &["realtest::database", "realtest::green"],
    ),
    ("jchtools-red-zone-clipboard", &["realtest::red"]),
];

fn compile() -> HashMap<String, PathBuf> {
    let mut cargo = Command::new(env!("CARGO"));
    cargo.args([
        "test",
        "--locked",
        "--lib",
        "--features",
        "realtest",
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]);
    for (package, _) in CASES {
        cargo.args(["-p", package]);
    }
    let output = cargo
        .env_remove("JCHTOOLS_REALTEST_BATCH")
        .stderr(Stdio::inherit())
        .output()
        .expect("无法启动 Cargo");
    assert!(output.status.success(), "真实用例编译失败，未执行");
    let mut programs = HashMap::new();
    for line in output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
    {
        let event: Value = serde_json::from_slice(line).expect("无法解析 Cargo 构建结果");
        if event["reason"] == "compiler-artifact" && event["profile"]["test"] == true {
            if let (Some(name), Some(exe)) = (
                event["target"]["name"].as_str(),
                event["executable"].as_str(),
            ) {
                assert!(
                    programs
                        .insert(name.to_owned(), PathBuf::from(exe))
                        .is_none(),
                    "测试目标不唯一"
                );
            }
        }
    }
    programs
}

enum Outcome {
    Passed,
    Failed,
    Unverified,
}

fn execute(exe: &Path, name: &str) -> Outcome {
    let action = name.rsplit("::").next().unwrap();
    println!("[开始] {action}");
    let mut cmd = Command::new(exe);
    cmd.args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env_remove("JCHTOOLS_REALTEST_BATCH")
        .env("JCHTOOLS_REALTEST_CASE", action)
        .env_remove("JCHTOOLS_REALTEST_MODEL");
    if matches!(action, "model" | "sharing") {
        cmd.env("JCHTOOLS_REALTEST_MODEL", action);
    }
    let Ok(output) = cmd.output() else {
        println!("[未验证] 不能启动测试进程");
        return Outcome::Unverified;
    };
    // 不转发 libtest、子进程或 panic 的原始输出；空匹配即使返回 0 也不得报通过。
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut result = None;
    for line in stdout.lines() {
        if let Some(reason) = line.strip_prefix("[结果] ") {
            result = Some(reason);
        }
        if ["[阶段] ", "[结果] ", "[耗时] "]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            println!("{line}");
        }
    }
    match result {
        Some("通过") if output.status.success() => Outcome::Passed,
        Some(reason) if reason.contains("未验证") => Outcome::Unverified,
        None | Some("通过") => {
            println!("[失败] 未取得完整结果，可能已生效，请勿直接重试");
            Outcome::Failed
        }
        _ => Outcome::Failed,
    }
}

#[test]
fn run_all() -> Result<(), &'static str> {
    assert!(
        env::var_os("CI").is_none()
            && env::var("JCHTOOLS_REALTEST_BATCH").as_deref() == Ok("manual")
            && env::args_os().skip(1).eq([
                "--exact",
                "realtest_batch::run_all",
                "--nocapture",
                "--test-threads=1"
            ]),
        "仅允许在本机主动执行 cargo realtest"
    );
    let start = Instant::now();
    let programs = compile();
    #[cfg(windows)]
    crate::process_job::protect_child_tree().expect("无法隔离本轮测试进程，未执行");
    println!("\n--- realtest 可转发日志开始 ---\n版本 {}，本轮包含指定分支写入、凭据同步、两次模型调用及绿传和红区上传", crate::APP_VERSION);
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for (package, names) in CASES {
        let Some(exe) = programs.get(&package.replace('-', "_")) else {
            println!("[未验证] {package} 未生成测试程序");
            skipped += names.len();
            continue;
        };
        for name in *names {
            match execute(exe, name) {
                Outcome::Passed => passed += 1,
                Outcome::Failed => failed += 1,
                Outcome::Unverified => skipped += 1,
            }
        }
    }
    println!("[汇总] 通过 {passed}，失败 {failed}，未验证 {skipped}，共耗时 {:.1} 秒\n--- realtest 可转发日志结束 ---", start.elapsed().as_secs_f32());
    if passed > 0 && failed == 0 && skipped == 0 {
        Ok(())
    } else {
        Err("真实环境未全部通过，请查看脱敏汇总")
    }
}
