use std::{
    fs::{File, OpenOptions},
    io::Read as _,
    os::windows::fs::OpenOptionsExt as _,
    path::Path,
    thread,
};

use jchtools_foundation::realtest::log;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use zip::ZipArchive;

use super::{
    final_path, is_reparse, same_path, verified_local_file, ClipboardFailure, ClipboardTransfer,
    CHILD_CLEANUP_UNCONFIRMED, CLIPBOARD_UPLOAD_INTERVAL, CLIPBOARD_ZIP,
};
use crate::service::{check_platform, Lease};

const PACKAGE_ERROR: &str = "合成包准备或校验失败，未上传";
const CHANNEL_ERROR: &str = "未验证：受管理通道或本机独占条件未确认，未上传";
const RED_PROTECTION: &str = "未验证：红区覆盖授权、在途冲突或未确认保护未通过，未上传";

/// 仅接受唯一预留名称、单个文字条目及本轮固定合成标识。不读取系统剪贴板。
pub fn upload_synthetic_clipboard(path: &Path, batch: &str) -> Result<(), &'static str> {
    let bytes = batch.as_bytes();
    if bytes.len() != 32
        || bytes[12] != b'4'
        || !matches!(bytes[16], b'8' | b'9' | b'a' | b'b')
        || !bytes
            .iter()
            .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || path.file_name().is_none_or(|name| name != CLIPBOARD_ZIP)
    {
        return Err(PACKAGE_ERROR);
    }
    let payload = format!("JchTools realtest {batch}\n");
    let _packet = protect_package(path, "clipboard.md", &payload)?;
    let _forwarding = lock_forwarding()?;
    let state = jchtools_foundation::xberg_settings::state_dir_unlogged()
        .map_err(|_| CHANNEL_ERROR)?
        .join("red-zone-clipboard");
    let transfer = ClipboardTransfer::configured_synthetic(&state).map_err(|_| RED_PROTECTION)?;
    log("已校验红区合成包和固定包名，受管理通道已取得本机独占");
    // 让可能刚释放互斥的发布者和本次发送相隔一个完整的产品上传间隔。
    thread::sleep(CLIPBOARD_UPLOAD_INTERVAL);
    let mut started = false;
    let result = transfer.upload_synthetic(path, |command| {
        let child = command.spawn()?;
        started = true;
        log("客户端已启动，等待本次红区上传回执");
        Ok(child)
    });
    upload_result(result, started, RED_PROTECTION)
}

#[cfg(test)]
pub(crate) fn upload_synthetic_green(dir: &Path) -> Result<(), &'static str> {
    use std::{io::Write as _, process::Command};
    use zip::{write::SimpleFileOptions, ZipWriter};

    use super::{Transfer, UploadKind, CLIPBOARD_LEASE_NAME, CONFIRM_TIMEOUT, PROCESS_TIMEOUT};

    let batch = uuid::Uuid::new_v4().simple().to_string();
    let path = dir.join(format!("jchtools_realtest_{batch}.zip"));
    let payload = format!("JchTools realtest {batch}\n");
    const MEMBER: &str = "realtest.txt";
    let mut zip = ZipWriter::new(File::create_new(&path).map_err(|_| PACKAGE_ERROR)?);
    zip.start_file(MEMBER, SimpleFileOptions::default())
        .map_err(|_| PACKAGE_ERROR)?;
    zip.write_all(payload.as_bytes())
        .map_err(|_| PACKAGE_ERROR)?;
    drop(zip.finish().map_err(|_| PACKAGE_ERROR)?);
    let _packet = protect_package(&path, MEMBER, &payload)?;
    let _forwarding = lock_forwarding()?;
    let _clipboard = Lease::named(CLIPBOARD_LEASE_NAME)
        .map_err(|_| CHANNEL_ERROR)?
        .ok_or("未验证：本机已有红区发布者，未上传")?;
    let client = Transfer::discover().map_err(|_| CHANNEL_ERROR)?;
    log("已校验绿传合成包，受管理通道已取得本机独占");
    let mut started = false;
    let result = client.invoke_with(
        Command::new(&client.tool),
        &path,
        UploadKind::SyntheticGreen,
        (PROCESS_TIMEOUT, CONFIRM_TIMEOUT),
        |command| {
            let child = command.spawn()?;
            started = true;
            log("客户端已启动，等待本次绿传上传回执");
            Ok(child)
        },
    );
    upload_result(result, started, CHANNEL_ERROR)
}

fn lock_forwarding() -> Result<Lease, &'static str> {
    check_platform().map_err(|_| CHANNEL_ERROR)?;
    Lease::try_acquire()
        .map_err(|_| CHANNEL_ERROR)?
        .ok_or("本机已有 WeLink 转发占用，未上传")
}

fn protect_package(path: &Path, member: &str, payload: &str) -> Result<File, &'static str> {
    let path = verified_local_file(path).map_err(|_| PACKAGE_ERROR)?;
    // 客户端只能以只读方式打开核准的包；保持句柄直到客户端完成。
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&path)
        .map_err(|_| PACKAGE_ERROR)?;
    let metadata = file.metadata().map_err(|_| PACKAGE_ERROR)?;
    if !metadata.is_file()
        || is_reparse(&metadata)
        || !final_path(&file).is_some_and(|real| same_path(&path, &real))
        || metadata.len() > 1024
    {
        return Err(PACKAGE_ERROR);
    }
    {
        let mut archive = ZipArchive::new(&mut file).map_err(|_| PACKAGE_ERROR)?;
        if archive.len() != 1 {
            return Err(PACKAGE_ERROR);
        }
        let mut entry = archive.by_index(0).map_err(|_| PACKAGE_ERROR)?;
        if entry.name_raw() != member.as_bytes() || entry.size() != payload.len() as u64 {
            return Err(PACKAGE_ERROR);
        }
        let mut bytes = [0; 64];
        let content = bytes.get_mut(..payload.len()).ok_or(PACKAGE_ERROR)?;
        entry.read_exact(content).map_err(|_| PACKAGE_ERROR)?;
        if content != payload.as_bytes() || !matches!(entry.read(&mut [0]), Ok(0)) {
            return Err(PACKAGE_ERROR);
        }
    }
    Ok(file)
}

fn upload_result(
    result: Result<(), ClipboardFailure>,
    started: bool,
    not_started: &'static str,
) -> Result<(), &'static str> {
    result.map_err(|error| match error {
        ClipboardFailure::Rejected(_) => "客户端记录服务端明确拒绝本次上传",
        ClipboardFailure::Unconfirmed(reason) if started && reason == CHILD_CLEANUP_UNCONFIRMED => {
            CHILD_CLEANUP_UNCONFIRMED
        }
        ClipboardFailure::Unconfirmed(_) if started => "上传可能已生效，未确认且不重发",
        ClipboardFailure::NotStarted(_) | ClipboardFailure::Unconfirmed(_) => not_started,
    })
}

#[cfg(test)]
mod package_guards {
    use super::*;
    use crate::greene_trans::{Receipt, UploadConfirmation};
    use std::{
        fs,
        io::{self, Write as _},
        time::{Duration, Instant},
    };
    use zip::{write::SimpleFileOptions, ZipWriter};

    #[test]
    fn upload_guard_rejects_other_content_in_a_valid_zip() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CLIPBOARD_ZIP);
        let packet = |member: &str, payload: &str| {
            let mut archive = ZipWriter::new(File::create(&path)?);
            archive
                .start_file(member, SimpleFileOptions::default())
                .map_err(io::Error::other)?;
            archive.write_all(payload.as_bytes())?;
            drop(archive.finish().map_err(io::Error::other)?);
            Ok::<_, io::Error>(())
        };
        const PAYLOAD: &str = "JchTools realtest 1ccf800bad064923879c28606caf43ee\n";
        packet("clipboard.md", PAYLOAD)?;
        assert!(protect_package(&path, "clipboard.md", PAYLOAD).is_ok());
        assert!(protect_package(&path, "different.md", PAYLOAD).is_err());
        assert!(protect_package(&path, "clipboard.md", &PAYLOAD.replacen('1', "2", 1)).is_err());
        Ok(())
    }

    #[test]
    fn green_requires_a_new_attributable_client_receipt() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log.txt");
        let name = "jchtools_realtest_1ccf800bad064923879c28606caf43ee.zip";
        let completed =
            format!("STOR {name}\r\n150 Opening data connection.\r\n226 Transfer complete.\r\n");
        fs::write(&path, &completed)?;
        let deadline = || Instant::now() + Duration::from_secs(1);
        let mut receipt = UploadConfirmation::at_boundary(&path, name, true)?;
        assert!(receipt.read_receipt(&path, deadline())?.is_none());
        let append = |line: &str| {
            OpenOptions::new()
                .append(true)
                .open(&path)?
                .write_all(line.as_bytes())
        };
        append(&format!("STOR {name}\r\n226 Transfer complete.\r\n"))?;
        assert_eq!(
            receipt
                .read_receipt(&path, deadline())
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        let mut fresh = UploadConfirmation::at_boundary(&path, name, true)?;
        append(&completed)?;
        assert!(matches!(
            fresh.read_receipt(&path, deadline())?,
            Some(Receipt::Confirmed)
        ));
        Ok(())
    }
}
