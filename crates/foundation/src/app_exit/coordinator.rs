use super::{expected_exe, key, message, pipe_name, verified_process, ExitGuard};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::{
    ffi::OsStringExt,
    fs::OpenOptionsExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_MORE_FILES, ERROR_PIPE_BUSY, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{
        Pipes::{GetNamedPipeServerProcessId, PeekNamedPipe},
        Threading::WaitForSingleObject,
    },
};

struct Peer {
    pid: u32,
    process: OwnedHandle,
    pipe: File,
}

impl Peer {
    fn exited(&self) -> bool {
        // SAFETY: 持有已核验身份且具备同步权限的句柄。
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    fn receive(&mut self) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut bytes = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let mut available = 0;
            // SAFETY: 只查询未读字节数，避免等待卡住的界面时无限阻塞。
            if unsafe {
                PeekNamedPipe(
                    self.pipe.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &raw mut available,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(message(io::Error::last_os_error()));
            }
            if available != 0 {
                let count = self.pipe.read(&mut buf).map_err(message)?;
                bytes.extend_from_slice(&buf[..count]);
                if bytes.len() > 8192 || count == 0 {
                    return Err("退出响应无效".into());
                }
                if bytes.last() == Some(&b'\n') {
                    bytes.pop();
                    return String::from_utf8(bytes).map_err(|_| "退出响应编码无效".into());
                }
            } else if Instant::now() >= deadline {
                return Err("等待退出响应超时".into());
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn decide(&mut self, decision: u8) -> Result<(), String> {
        let reply = self
            .pipe
            .write_all(&[decision])
            .map_err(message)
            .and_then(|()| self.receive());
        if self.exited() {
            return Ok(());
        }
        let reply = reply?;
        if reply.as_bytes() != [decision] {
            return Err(reply.trim_start_matches('E').to_owned());
        }
        Ok(())
    }
}

fn connect(pid: u32, key: &str) -> Result<Option<Peer>, String> {
    let name = pipe_name(key, pid);
    let Ok(process) = verified_process(pid, false) else {
        return Ok(None);
    };
    let until = Instant::now() + Duration::from_secs(1);
    let pipe = loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&name)
        {
            Ok(pipe) => break pipe,
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed())
                    && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                // 隔离验证允许同一测试镜像在其他独立状态目录运行。
                if cfg!(any(test, feature = "test-hooks"))
                    && error.kind() == io::ErrorKind::NotFound
                {
                    return Ok(None);
                }
                // SAFETY: 只等待正常退出中的同安装进程，不发送停止请求。
                if unsafe { WaitForSingleObject(process.as_raw_handle(), 500) } == WAIT_OBJECT_0 {
                    return Ok(None);
                }
                return Err(format!("进程 {pid} 未提供兼容的退出通道：{error}"));
            }
        }
    };
    let mut server = 0;
    // SAFETY: 已连接的管道和有效的输出地址。
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &raw mut server) } == 0
        || server != pid
    {
        return Err(format!("无法核实进程 {pid} 的退出通道"));
    }
    Ok(Some(Peer { pid, process, pipe }))
}

fn participants() -> Result<Vec<Peer>, String> {
    let key = key()?;
    let exe = expected_exe(false)?;
    let name = exe.file_name().ok_or("找不到主程序")?;
    // SAFETY: 只读进程快照，不获取终止权限。
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(message(io::Error::last_os_error()));
    }
    // SAFETY: 快照句柄只关闭一次。
    let _snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: 此结构仅含整数及固定数组，按 API 要求设置长度。
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(std::mem::size_of_val(&entry)).map_err(|e| e.to_string())?;
    // SAFETY: 输出结构有效，快照在循环结束前保持打开。
    let mut found = unsafe { Process32FirstW(raw, &raw mut entry) };
    let mut peers = Vec::new();
    while found != 0 {
        let len = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        if entry.th32ProcessID != std::process::id()
            && OsString::from_wide(&entry.szExeFile[..len]).eq_ignore_ascii_case(name)
        {
            if let Some(peer) = connect(entry.th32ProcessID, &key)? {
                peers.push(peer);
            }
        }
        // SAFETY: 同一快照及输出缓冲区。
        found = unsafe { Process32NextW(raw, &raw mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES.cast_signed()) {
        return Err(message(error));
    }
    Ok(peers)
}

/// 托盘工作线程执行。所有参与方暂停接单后才询问；提交前的任何错误都通过断开管道撤销。
pub fn coordinate(
    mut local: Vec<String>,
    confirm: impl FnOnce(&[String]) -> bool,
    waiting: impl FnOnce(),
) -> Result<Option<ExitGuard>, String> {
    let guard = ExitGuard::acquire()?;
    let mut peers = Vec::new();
    for mut peer in participants()? {
        let response = peer.receive();
        if peer.exited() {
            continue;
        }
        let reply = response.map_err(|e| format!("进程 {}：{e}", peer.pid))?;
        if reply == "B" {
            continue;
        }
        let labels = reply
            .strip_prefix('P')
            .ok_or_else(|| format!("进程 {}：{}", peer.pid, reply.trim_start_matches('E')))?;
        local.extend(
            labels
                .split('\t')
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
        peers.push(peer);
    }
    local.sort_unstable();
    local.dedup();
    tracing::info!(
        participants = peers.len(),
        tasks = local.len(),
        "整应用退出预检完成"
    );
    if !local.is_empty() && !confirm(&local) {
        for peer in &mut peers {
            peer.decide(b'C')?;
        }
        tracing::info!("用户取消退出");
        return Ok(None);
    }
    waiting();
    let mut errors = Vec::new();
    for peer in &mut peers {
        if let Err(error) = peer.decide(b'S') {
            errors.push(format!("进程 {}：{error}", peer.pid));
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("；"));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while let Some(peer) = peers.iter().find(|p| !p.exited()) {
        if Instant::now() >= deadline {
            return Err(format!("进程 {} 仍在收尾，请稍后重试", peer.pid));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    tracing::info!("窗口和独立后台已结束");
    Ok(Some(guard))
}
