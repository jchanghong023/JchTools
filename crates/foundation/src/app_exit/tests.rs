//! U-09 / XB-23：用隔离子进程验证真实退出通信，不接触桌面和用户服务。
#![allow(clippy::unwrap_used)]
use super::{coordinate, listen, register, ControlEndpoint, Phase};
use std::io::BufRead;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

// P-18：首个窗口还没有启动监听时，后续入口也只能转发，不能再建立一份控制端点。
#[test]
fn duplicate_foreground_claim_reuses_the_existing_endpoint() -> Result<(), String> {
    let endpoint = ControlEndpoint::Foreground;
    let first = endpoint.claim()?.expect("首个窗口已有控制端点");
    assert!(endpoint.claim()?.is_none(), "重复启动应进入转发分支");
    drop(first);
    assert!(endpoint.claim()?.is_some(), "前一个窗口退出后可以重新打开");
    Ok(())
}

#[test]
fn tray_exit_coordinates_only_this_instance() -> Result<(), String> {
    const CHILD: &str = "JCHTOOLS_EXIT_TEST_CHILD";
    if let Some(role) = std::env::var_os(CHILD) {
        if !register(false)? {
            println!("启动被阻止");
            return Ok(());
        }
        let (stop, done) = std::sync::mpsc::channel();
        listen(move |phase| {
            match phase {
                Phase::Prepare => return Ok(vec![role.to_string_lossy().into_owned()]),
                Phase::Cancel => (),
                Phase::Stop => stop.send(()).map_err(|e| e.to_string())?,
            }
            Ok(Vec::new())
        })?;
        println!("服务就绪");
        done.recv_timeout(Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let exe = std::env::current_exe().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let other = other_dir.path().join(exe.file_name().unwrap());
    std::fs::copy(&exe, &other).unwrap();
    let spawn = |path: &Path, role: &str, expected: &str| {
        let mut child = Command::new(path)
            .args([
                "--exact",
                "app_exit::tests::tray_exit_coordinates_only_this_instance",
                "--nocapture",
            ])
            .env(CHILD, role)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = std::io::BufReader::new(child.stdout.as_mut().unwrap());
        assert!(output.lines().any(|s| s.unwrap().contains(expected)));
        child
    };
    let mut gui = spawn(&exe, "主界面任务", "服务就绪");
    let mut service = spawn(&exe, "独立记录", "服务就绪");
    let mut external = spawn(&other, "另一副本", "服务就绪");
    let cancelled = coordinate(
        Vec::new(),
        |labels| {
            assert!(labels.iter().any(|s| s == "独立记录"));
            assert!(labels.iter().any(|s| s == "主界面任务"));
            assert!(coordinate(Vec::new(), |_| true, || ()).is_err());
            false
        },
        || panic!("取消不应开始停止"),
    )?;
    assert!(cancelled.is_none());
    assert!(gui.try_wait().unwrap().is_none());
    assert!(service.try_wait().unwrap().is_none());
    let guard = coordinate(Vec::new(), |labels| labels.len() == 2, || ())?;
    assert!(guard.is_some());
    assert!(gui.try_wait().unwrap().unwrap().success());
    assert!(service.try_wait().unwrap().unwrap().success());
    assert!(external.try_wait().unwrap().is_none());
    external.kill().unwrap();
    external.wait().unwrap();
    assert!(spawn(&exe, "迟到后台", "启动被阻止")
        .wait()
        .unwrap()
        .success());
    drop(guard);
    assert!(coordinate(Vec::new(), |_| panic!("空闲不应确认"), || ())?.is_some());
    Ok(())
}
