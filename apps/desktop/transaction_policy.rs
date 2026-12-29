//! 识别旧版安装的回退记录及命令归属；新包的文件发布由 deployment 负责。

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

const STAGING: &str = "staging";
const UNFINISHED: &str = "unfinished";
const COMMITTED: &str = "committed";
const ROLLED_BACK: &str = "rolled-back";
const MARKER_LIMIT: u64 = 256;

/// 返回值是安装器的进程退出协议：空闲、可清理、需恢复、任何未确认状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Disposition {
    Absent = 0,
    Refuse = 1,
    Cleanup = 10,
    Restore = 11,
}

pub(super) fn decide(dir: &Path, suffix: &str) -> u8 {
    let decision = decide_at(dir, suffix).unwrap_or_else(|error| {
        tracing::warn!(event = "installer_journal_unconfirmed", journal = %dir.display(), %error);
        Disposition::Refuse
    });
    tracing::info!(event = "installer_journal_decided", journal = %dir.display(), package = suffix, ?decision);
    decision as u8
}

fn decide_at(dir: &Path, suffix: &str) -> io::Result<Disposition> {
    match fs::symlink_metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Disposition::Absent),
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.is_dir() || reparse(&metadata) => return refused(),
        Ok(_) => {}
    }
    let read = |name| read_marker(&dir.join(name));
    Ok(disposition(
        suffix.as_bytes(),
        read(STAGING)?.as_deref(),
        read(UNFINISHED)?.as_deref(),
        read(COMMITTED)?.as_deref(),
        read(ROLLED_BACK)?.as_deref(),
        dir.join("inventory").symlink_metadata().is_ok_and(|metadata| metadata.is_file() && !reparse(&metadata)),
    ))
}

fn disposition(
    suffix: &[u8],
    staging: Option<&[u8]>,
    unfinished: Option<&[u8]>,
    committed: Option<&[u8]>,
    rolled_back: Option<&[u8]>,
    inventory: bool,
) -> Disposition {
    use Disposition::{Cleanup, Refuse, Restore};
    if staging != Some(suffix) || suffix.is_empty() {
        return Refuse;
    }
    match (unfinished, committed, rolled_back, inventory) {
        // 未写入冻结标记前，生产文件从未被改动。
        (None, None, None, _) => Cleanup,
        // 已提交或明确回退后，即使清理被中断也不能重做恢复。
        (pending, Some(done), None, _) | (pending, None, Some(done), _)
            if done == suffix && pending.is_none_or(|value| value == suffix) =>
        {
            Cleanup
        }
        (Some(pending), None, None, true) if pending == suffix => Restore,
        _ => Refuse,
    }
}

fn read_marker(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(value) => value,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || reparse(&metadata) || metadata.len() > MARKER_LIMIT {
        return refused();
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(MARKER_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MARKER_LIMIT {
        return refused();
    }
    Ok(Some(bytes))
}

fn refused<T>() -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::InvalidData, "回退目录或标记无法确认归属"))
}

// Inno Setup 6 的卸载日志（含校验的分块和记录）。只读检查，不调用旧程序。
// 固定入口必须曾由本 AppId 创建；“安装前已存在”不能证明这个入口属于它。
const INNO_HEADER: usize = 448;
const INNO_HEADER_CRC: usize = INNO_HEADER - 4;
const INNO_BLOCK_HEADER: usize = 12;
const INNO_RECORD_HEADER: usize = 10;
const INNO_DELETE_FILE: u16 = 0x82;
const INNO_EXISTED: u32 = 1;
// 旧版每次升级都向同一卸载日志追加文件记录和完整安装脚本。
const LEDGER_LIMIT: u64 = 128 * 1024 * 1024;
const LEGACY_HELP: &str = "jchocr - 从单张图片提取文字";
const IMAGE_LIMIT: u64 = 128 * 1024 * 1024;

pub(super) fn legacy_cli(ledger: &Path, app_id: &str, cli: &Path, installed: &Path) -> u8 {
    let owned = (|| {
        let target = cli.to_str()?.replace('/', "\\");
        if !target.rsplit('\\').next()?.eq_ignore_ascii_case("jchocr.exe") {
            return None;
        }
        let metadata = cli.symlink_metadata().ok()?;
        if !metadata.is_file() || reparse(&metadata) {
            return None;
        }
        if metadata.len() > IMAGE_LIMIT || !looks_like_legacy_cli(File::open(cli).ok()?).ok()? {
            return None;
        }
        // 旧卸载日志可能已被覆盖、缺失或损坏；与安装目录主程序内嵌清单完全一致时
        // 仍可确认同一发布，不必因记录不可读让命令永久停在旧版。
        if same_release(installed, cli) {
            return Some(true);
        }
        // 卸载清单只证明当年创建过入口；还要核实当前字节与原程序目录内的命令一致。
        let original = installed.join("jchocr.exe");
        let source = original.symlink_metadata().ok()?;
        if !source.is_file() || reparse(&source) || source.len() != metadata.len()
            || original.canonicalize().ok()? == cli.canonicalize().ok()?
            || !same_contents(File::open(&original).ok()?, File::open(cli).ok()?).ok()?
        {
            return None;
        }
        let metadata = ledger.symlink_metadata().ok()?;
        if !metadata.is_file() || reparse(&metadata) || metadata.len() > LEDGER_LIMIT {
            return None;
        }
        let mut bytes = Vec::new();
        File::open(ledger).ok()?.take(LEDGER_LIMIT + 1).read_to_end(&mut bytes).ok()?;
        if u64::try_from(bytes.len()).ok()? > LEDGER_LIMIT {
            return None;
        }
        Some(native_ledger_owns(&mut bytes, app_id, &target)?)
    })() == Some(true);
    u8::from(!owned)
}

fn same_contents(mut left: File, mut right: File) -> io::Result<bool> {
    let mut lhs = [0; 8192];
    let mut rhs = [0; 8192];
    loop {
        let count = left.read(&mut lhs)?;
        right.read_exact(&mut rhs[..count])?;
        if count == 0 {
            return Ok(right.read(&mut rhs[..1])? == 0);
        }
        if lhs[..count] != rhs[..count] {
            return Ok(false);
        }
    }
}

fn same_release(installed: &Path, cli: &Path) -> bool {
    let manifest = installed.join("resources/snap-ocr-assets.json");
    let Ok(meta) = fs::symlink_metadata(&manifest) else { return false };
    if !meta.is_file() || reparse(&meta) || meta.len() > 64 * 1024 { return false; }
    let Ok(bytes) = fs::read(manifest) else { return false };
    if !bytes.windows(b"snap-ocr-worker".len()).any(|part| part == b"snap-ocr-worker") {
        return false;
    }
    // 使用双方内嵌的整份清单（含本批后台摘要），不运行命令或读取用户配置。
    [cli, &installed.join("JchTools.exe")].into_iter().all(|file| {
        let Ok(meta) = fs::symlink_metadata(file) else { return false };
        if !meta.is_file() || reparse(&meta) || meta.len() > IMAGE_LIMIT { return false; }
        fs::read(file).is_ok_and(|image| image.windows(bytes.len()).any(|slice| slice == bytes))
    })
}

fn looks_like_legacy_cli(mut image: File) -> io::Result<bool> {
    let mut signature = [0; 2];
    image.read_exact(&mut signature)?;
    if signature != *b"MZ" {
        return Ok(false);
    }

    // 只读标识先排除普通 EXE；是否属于原安装由发布清单或原文件字节核实。
    // 不加载、不执行，保留块边界的少量数据即可。
    let mut image = image.take(IMAGE_LIMIT);
    let needle = LEGACY_HELP.as_bytes();
    let mut buffer = [0; 8192];
    let mut retained = 0;
    loop {
        let count = image.read(&mut buffer[retained..])?;
        if count == 0 {
            return Ok(false);
        }
        let end = retained + count;
        if buffer[..end].windows(needle.len()).any(|window| window == needle) {
            return Ok(true);
        }
        retained = end.min(needle.len() - 1);
        buffer.copy_within(end - retained..end, 0);
    }
}

// None 表示日志无效或没有目标记录；Some(false) 表示文件在安装前已存在。
fn native_ledger_owns(bytes: &mut [u8], app_id: &str, target: &str) -> Option<bool> {
    let header = bytes.get(..INNO_HEADER)?;
    if !header.starts_with(b"Inno Setup Uninstall Log (b)")
        || header[64..192].split(|&byte| byte == 0).next()? != app_id.as_bytes()
        || crc(&header[..INNO_HEADER_CRC]) != word(header, INNO_HEADER_CRC)?
    {
        return None;
    }
    let count = usize::try_from(word(header, 324)?).ok()?;
    let end = usize::try_from(word(header, 328)?).ok()?;
    let blocks = bytes.get_mut(INNO_HEADER..end)?;
    let (mut offset, mut written) = (0, 0);
    while offset < blocks.len() {
        let size = word(blocks, offset)?;
        if size == 0 || size > 4096 || size != !word(blocks, offset + 4)? {
            return None;
        }
        let start = offset + INNO_BLOCK_HEADER;
        let next = start + usize::try_from(size).ok()?;
        if crc(blocks.get(start..next)?) != word(blocks, offset + 8)? {
            return None;
        }
        blocks.copy_within(start..next, written);
        written += next - start;
        offset = next;
    }

    let mut remaining = &blocks[..written];
    let mut owned = None;
    for _ in 0..count {
        let kind = u16::from_le_bytes(remaining.get(..2)?.try_into().ok()?);
        let flags = word(remaining, 2)?;
        let size = usize::try_from(word(remaining, 6)?).ok()?;
        let data = remaining.get(INNO_RECORD_HEADER..INNO_RECORD_HEADER.checked_add(size)?)?;
        remaining = remaining.get(INNO_RECORD_HEADER + size..)?;
        if kind == INNO_DELETE_FILE && ledger_path(data).is_some_and(|name| paths_match(&name, target)) {
            owned = Some(owned.unwrap_or(false) || flags & INNO_EXISTED == 0);
        }
    }
    remaining.is_empty().then_some(owned).flatten()
}

fn ledger_path(data: &[u8]) -> Option<String> {
    // FE + 负数长度标识 Inno Unicode 字符串；第一个字段是绝对目标。
    if data.first() != Some(&0xfe) {
        return None;
    }
    let size = word(data, 1)?.cast_signed().checked_neg()?;
    let size = usize::try_from(size).ok()?;
    if size == 0 || !size.is_multiple_of(2) {
        return None;
    }
    let utf16 = data.get(5..5 + size)?.chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect::<Vec<_>>();
    String::from_utf16(&utf16).ok()
}

fn paths_match(path: &str, target: &str) -> bool {
    let absolute = |value: &str| value.trim_start_matches(r"\\?\").to_lowercase();
    absolute(path) == absolute(target)
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    let field: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(field))
}

fn crc(bytes: &[u8]) -> u32 {
    let mut value = u32::MAX;
    for &byte in bytes {
        value ^= u32::from(byte);
        for _ in 0..8 {
            value = (value >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(value & 1));
        }
    }
    !value
}

fn reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_preparation_does_not_claim_a_previous_version() -> io::Result<()> {
        let sandbox = tempfile::tempdir()?;
        let journal = sandbox.path().join("journal");
        assert_eq!(decide(&journal, "candidate"), Disposition::Absent as u8);
        fs::create_dir(&journal)?;
        fs::write(journal.join(STAGING), b"candidate")?;
        assert_eq!(decide(&journal, "candidate"), Disposition::Cleanup as u8);
        Ok(())
    }

    #[test]
    fn partial_replacement_requires_its_own_verified_recovery_record() -> io::Result<()> {
        let journal = tempfile::tempdir()?;
        let path = journal.path();
        fs::write(path.join(STAGING), b"candidate")?;
        fs::write(path.join(UNFINISHED), b"candidate")?;
        assert_eq!(decide(path, "candidate"), Disposition::Refuse as u8);
        fs::write(path.join("inventory"), b"old program and entry points")?;
        assert_eq!(decide(path, "different"), Disposition::Refuse as u8);
        assert_eq!(decide(path, "candidate"), Disposition::Restore as u8);
        Ok(())
    }

    #[test]
    fn failed_cleanup_cannot_convert_a_commit_back_to_restore() -> io::Result<()> {
        let journal = tempfile::tempdir()?;
        let path = journal.path();
        fs::write(path.join(STAGING), b"candidate")?;
        fs::write(path.join(UNFINISHED), b"candidate")?;
        fs::write(path.join(COMMITTED), b"candidate")?;
        assert_eq!(decide(path, "candidate"), Disposition::Cleanup as u8);
        fs::remove_file(path.join(UNFINISHED))?;
        assert_eq!(decide(path, "candidate"), Disposition::Cleanup as u8);
        fs::write(path.join(COMMITTED), vec![0; (MARKER_LIMIT + 1) as usize])?;
        assert_eq!(decide(path, "candidate"), Disposition::Refuse as u8);
        Ok(())
    }

    #[test]
    fn rollback_completion_cannot_reapply_partial_replacement() -> io::Result<()> {
        let journal = tempfile::tempdir()?;
        let path = journal.path();
        fs::write(path.join(STAGING), b"candidate")?;
        fs::write(path.join(UNFINISHED), b"candidate")?;
        fs::write(path.join(ROLLED_BACK), b"candidate")?;
        assert_eq!(decide(path, "candidate"), Disposition::Cleanup as u8);
        fs::write(path.join(COMMITTED), b"candidate")?;
        assert_eq!(decide(path, "candidate"), Disposition::Refuse as u8);
        Ok(())
    }

    // 固定的 Inno 6 字段位置、CRC 块、Unicode 首字段（WindowsApps 命令路径）。
    fn uninstall_fixture(app_id: &str, file: &str, flags: u32) -> Vec<u8> {
        uninstall_fixture_data(app_id, flags, &{
            let utf16 = file.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
            let size = i32::try_from(utf16.len()).unwrap_or_default();
            let mut data = vec![0xfe];
            data.extend((-size).to_le_bytes());
            data.extend(utf16);
            data.push(0xff);
            data
        })
    }

    fn uninstall_fixture_data(app_id: &str, flags: u32, data: &[u8]) -> Vec<u8> {
        let mut header = vec![0; 448];
        let id = b"Inno Setup Uninstall Log (b) 64-bit";
        header[..id.len()].copy_from_slice(id);
        header[64..64 + app_id.len()].copy_from_slice(app_id.as_bytes());
        header[324..328].copy_from_slice(&1u32.to_le_bytes());
        let mut record = Vec::new();
        record.extend([0x82, 0]);
        record.extend(flags.to_le_bytes());
        record.extend(u32::try_from(data.len()).unwrap_or_default().to_le_bytes());
        record.extend(data);
        let size = u32::try_from(record.len()).unwrap_or_default();
        header[328..332].copy_from_slice(&(460 + size).to_le_bytes());
        let header_crc = crc(&header[..444]).to_le_bytes();
        header[444..].copy_from_slice(&header_crc);
        header.extend(size.to_le_bytes());
        header.extend((!size).to_le_bytes());
        header.extend(crc(&record).to_le_bytes());
        header.extend(record);
        header
    }

    #[test]
    fn recovery_requires_a_real_journal_directory_and_candidate() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("file");
        fs::write(&file, b"not an installer journal")?;
        assert_eq!(decide(&file, "version"), Disposition::Refuse as u8);
        assert_eq!(decide(temp.path(), ""), Disposition::Refuse as u8);
        fs::create_dir(temp.path().join(STAGING))?;
        assert_eq!(decide(temp.path(), "version"), Disposition::Refuse as u8);
        Ok(())
    }

    #[test]
    fn command_migration_refuses_non_product_images_and_non_file_ledgers() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let ledger = temp.path().join("unins000.dat");
        let cli = temp.path().join("jchocr.exe");
        let different = temp.path().join("foreign.exe");
        let path = cli.to_string_lossy().replace('/', "\\");
        fs::write(&ledger, uninstall_fixture("app", &path, 0))?;
        fs::write(&different, format!("MZ{LEGACY_HELP}"))?;
        assert_eq!(legacy_cli(&ledger, "app", &different, ledger.parent().unwrap_or(Path::new(""))), 1);
        fs::create_dir(&cli)?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, ledger.parent().unwrap_or(Path::new(""))), 1);
        fs::remove_dir(&cli)?;
        fs::write(&cli, format!("XX{LEGACY_HELP}"))?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, ledger.parent().unwrap_or(Path::new(""))), 1);
        fs::write(&cli, format!("MZ{LEGACY_HELP}"))?;
        assert_eq!(legacy_cli(temp.path(), "app", &cli, ledger.parent().unwrap_or(Path::new(""))), 1);
        Ok(())
    }

    #[test]
    fn an_unreadable_legacy_record_never_claims_the_command() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let ledger = temp.path().join("unins000.dat");
        let cli = temp.path().join("jchocr.exe");
        let target = cli.to_string_lossy().replace('/', "\\");
        fs::write(&cli, format!("MZ{LEGACY_HELP}"))?;
        let installed = temp.path().join("installed");
        fs::create_dir(&installed)?;
        fs::copy(&cli, installed.join("jchocr.exe"))?;
        let valid = uninstall_fixture("app", &target, 0);
        fs::write(&ledger, &valid)?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, &installed), 0);
        for damaged in [
            {
                let mut reversed_length = valid.clone();
                reversed_length[INNO_HEADER + 4] ^= 1;
                reversed_length
            },
            {
                let mut corrupted = valid;
                corrupted[INNO_HEADER + INNO_BLOCK_HEADER] ^= 1;
                corrupted
            },
            uninstall_fixture_data("app", 0, &[0xff]),
            uninstall_fixture_data("app", 0, &[0xfe, 0, 0, 0, 0, 0xff]),
        ] {
            fs::write(&ledger, damaged)?;
            assert_eq!(legacy_cli(&ledger, "app", &cli, &installed), 1);
        }
        Ok(())
    }

    #[test]
    fn maintenance_cli_reports_distinct_exit_codes_only_for_a_proven_owner() -> io::Result<()> {
        use crate::{run, tests::OFFLINE, ServiceResult};
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use std::process::ExitCode;
        let temp = tempfile::tempdir()?;
        let ledger = temp.path().join("unins000.dat");
        let cli = temp.path().join("jchocr.exe");
        let target = cli.to_string_lossy().replace('/', "\\");
        fs::write(&cli, format!("MZ{LEGACY_HELP}"))?;
        fs::write(&ledger, uninstall_fixture("original-app", &target, 0))?;
        let installed = temp.path().join("installed");
        fs::create_dir(&installed)?;
        fs::copy(&cli, installed.join("jchocr.exe"))?;
        let invoke = |app_id: OsString, isolated, extra| {
            let mut args = vec![
                "--installer-legacy-cli".into(),
                ledger.clone().into_os_string(),
                app_id,
                cli.clone().into_os_string(),
                installed.as_os_str().to_owned(),
            ];
            if extra {
                args.push("unexpected".into());
            }
            run(
                args.into_iter(),
                isolated,
                &OFFLINE,
                || -> ServiceResult { panic!("旧命令归属检查不应打开界面") },
                |_| panic!("检查者根据退出码判断是否允许替换"),
            )
        };
        assert_eq!(invoke("original-app".into(), false, false), ExitCode::SUCCESS);
        assert_eq!(invoke("other-app".into(), false, false), ExitCode::FAILURE);
        assert_eq!(invoke("original-app".into(), true, false), ExitCode::FAILURE);
        assert_eq!(invoke("original-app".into(), false, true), ExitCode::FAILURE);
        assert_eq!(invoke(OsString::from_wide(&[0xd800]), false, false), ExitCode::FAILURE);
        Ok(())
    }

    #[test]
    fn upgraded_command_requires_matching_installed_build_even_with_a_creation_record() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let cli = root.join("jchocr.exe");
        let path = cli.to_string_lossy().replace('/', "\\");
        let ledger = root.join("unins000.dat");
        let manifest = r#"{"workers":[{"id":"snap-ocr-worker","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}]}"#;
        fs::create_dir(root.join("resources"))?;
        fs::write(root.join("resources/snap-ocr-assets.json"), manifest)?;
        fs::write(root.join("JchTools.exe"), format!("MZ{manifest}"))?;
        fs::write(&ledger, uninstall_fixture("app", &path, 0))?;
        fs::write(&cli, format!("MZ{LEGACY_HELP}另一个安装"))?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, root), 1, "旧日志不能认领来自另一发布的现文件");
        fs::write(&cli, format!("MZ{LEGACY_HELP}{manifest}"))?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, ledger.parent().unwrap_or(Path::new(""))), 0);
        fs::remove_file(&ledger)?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, ledger.parent().unwrap_or(Path::new(""))), 0);
        fs::write(root.join("JchTools.exe"), b"MZother")?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, ledger.parent().unwrap_or(Path::new(""))), 1);
        Ok(())
    }

    #[test]
    fn accumulated_uninstall_history_does_not_block_owned_command() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cli = temp.path().join("jchocr.exe");
        let ledger = temp.path().join("unins000.dat");
        fs::write(&cli, format!("MZ{LEGACY_HELP}"))?;
        let installed = temp.path().join("installed");
        fs::create_dir(&installed)?;
        fs::copy(&cli, installed.join("jchocr.exe"))?;
        let mut data = uninstall_fixture("app", &cli.to_string_lossy().replace('/', "\\"), 0);
        let mut entry = vec![0; 4096];
        entry[0] = 0x20;
        entry[6..10].copy_from_slice(&4086u32.to_le_bytes());
        let checksum = crc(&entry);
        for _ in 0..2048 {
            data.extend(4096u32.to_le_bytes());
            data.extend((!4096u32).to_le_bytes());
            data.extend(checksum.to_le_bytes());
            data.extend(&entry);
        }
        let size = data.len() as u32;
        data[324..328].copy_from_slice(&2049u32.to_le_bytes());
        data[328..332].copy_from_slice(&size.to_le_bytes());
        let check = crc(&data[..444]);
        data[444..448].copy_from_slice(&check.to_le_bytes());
        fs::write(&ledger, data)?;
        assert_eq!(legacy_cli(&ledger, "app", &cli, &installed), 0);
        Ok(())
    }

    #[test]
    fn legacy_cli_requires_exact_creation_record_and_valid_container() -> io::Result<()> {
        let sandbox = tempfile::tempdir()?;
        let ledger = sandbox.path().join("unins000.dat");
        let cli = sandbox.path().join("jchocr.exe");
        let Some(path) = cli.to_str() else { return Err(io::Error::other("夹具路径不是 Unicode")) };
        let path = path.replace('/', "\\");
        fs::write(&ledger, uninstall_fixture("app-id", &path, 0))?;
        assert_eq!(legacy_cli(&ledger, "app-id", &cli, ledger.parent().unwrap_or(Path::new(""))), 1);
        fs::write(&cli, b"MZ another application")?;
        assert_eq!(legacy_cli(&ledger, "app-id", &cli, ledger.parent().unwrap_or(Path::new(""))), 1);
        // 标识跨读取块时仍能识别原程序。
        let mut image = vec![0; 8190];
        image[..2].copy_from_slice(b"MZ");
        image.extend_from_slice(LEGACY_HELP.as_bytes());
        fs::write(&cli, image)?;
        let installed = sandbox.path().join("installed");
        fs::create_dir(&installed)?;
        assert_eq!(legacy_cli(&ledger, "app-id", &cli, &installed), 1);
        fs::copy(&cli, installed.join("jchocr.exe"))?;
        assert_eq!(legacy_cli(&ledger, "app-id", &cli, &installed), 0);
        assert_eq!(legacy_cli(&ledger, "other-app", &cli, &installed), 1);
        fs::write(&ledger, uninstall_fixture("app-id", &path, 1))?;
        assert_eq!(legacy_cli(&ledger, "app-id", &cli, &installed), 1);
        fs::write(&ledger, uninstall_fixture("app-id", &format!("{path}.another"), 0))?;
        assert_eq!(legacy_cli(&ledger, "app-id", &cli, &installed), 1);
        let mut damaged = uninstall_fixture("app-id", &path, 0);
        damaged.pop();
        fs::write(&ledger, damaged)?;
        assert_eq!(legacy_cli(&ledger, "app-id", &cli, &installed), 1);
        Ok(())
    }
}
