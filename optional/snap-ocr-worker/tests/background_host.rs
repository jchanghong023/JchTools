//! P-18 / XB-22：无托盘临时入口复用同一宿主，最后一个连接关闭后自然退出。
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    os::windows::io::AsRawHandle,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
}

struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn launch(state: &Path) -> std::io::Result<OwnedChild> {
    Command::new(env!("CARGO_BIN_EXE_snap-ocr-worker"))
        .arg("--service--xberg")
        .env("JCHTOOLS_TEST_STATE_DIR", state)
        .env("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT", state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(OwnedChild)
}

fn connect(child: &mut Child, state: &Path) -> Result<File, Box<dyn std::error::Error>> {
    let mut session = 0;
    // SAFETY: 当前测试进程的 PID 有效，session 是可写 DWORD。
    assert_ne!(
        unsafe { ProcessIdToSessionId(std::process::id(), &raw mut session) },
        0
    );
    let hash = Sha256::digest(format!("{}:{session}", state.display()).as_bytes());
    let pipe = format!(r"\\.\pipe\jchtools-xberg-{}", hex::encode(hash));
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(connection) = OpenOptions::new().read(true).write(true).open(&pipe) {
            let mut pid = 0;
            // SAFETY: connection 是已连接的一端，pid 用于接收对应宿主 PID。
            assert_ne!(
                unsafe { GetNamedPipeServerProcessId(connection.as_raw_handle(), &raw mut pid) },
                0
            );
            assert_eq!(pid, child.id(), "引擎的控制端点必须由后台自身承载");
            return Ok(connection);
        }
        assert!(child.try_wait()?.is_none(), "后台在发布控制管道前退出");
        assert!(Instant::now() < deadline, "后台没有发布控制管道");
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn temporary_requests_share_a_host_and_release_it() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let state = root.path().canonicalize()?;
    let mut host = launch(&state)?;
    let first = connect(&mut host.0, &state)?;
    let mut duplicate = launch(&state)?;
    assert!(duplicate.0.wait()?.success());
    let second = connect(&mut host.0, &state)?;
    drop(first);
    // 跨过三秒空闲宽限期；不能只在退休计时生效前检查连接。
    std::thread::sleep(Duration::from_millis(3200));
    assert!(host.0.try_wait()?.is_none(), "其他连接尚未关闭");
    drop(second);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = host.0.try_wait()? {
            assert!(status.success(), "临时宿主应自然退出");
            return Ok(());
        }
        assert!(Instant::now() < deadline, "临时宿主不能留下孤立进程");
        std::thread::sleep(Duration::from_millis(15));
    }
}
