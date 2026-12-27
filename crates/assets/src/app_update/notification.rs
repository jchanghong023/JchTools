//! 后台窗口只记录成功显示的版本。旧 Windows 通知仍须校验本机一次性票据。
use super::{directory, lock, store};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use uuid::Uuid;

static ACTIVATION: OnceLock<String> = OnceLock::new();
const TICKET: &str = "notification";
const ABOUT: &str = "jchtools-update:about";
const INSTALL: &str = "jchtools-update:install/";

pub fn activation() -> Option<&'static str> {
    ACTIVATION.get().map(String::as_str)
}

pub fn accept_activation(mut args: impl Iterator<Item = OsString>) -> bool {
    let Some(arg) = args.next() else { return false };
    let Some(uri) = arg.to_str() else {
        return false;
    };
    if args.next().is_some() {
        return false;
    }
    verify_activation(uri)
        .inspect_err(|reason| tracing::warn!(event = "update_notification_unavailable", %reason))
        .ok()
        .flatten()
        .is_some_and(|version| ACTIVATION.set(version).is_ok())
}

/// 在实际处理窗口凭票，转发端不得提前消耗安装票据。
pub fn verify_activation(uri: &str) -> Result<Option<String>, String> {
    verify_activation_with(uri, directory)
}

fn verify_activation_with(
    uri: &str,
    directory: impl FnOnce() -> Result<std::path::PathBuf, String>,
) -> Result<Option<String>, String> {
    if uri == ABOUT {
        Ok(Some(String::new()))
    } else {
        consume(&directory()?, uri)
    }
}

fn consume(dir: &Path, uri: &str) -> Result<Option<String>, String> {
    consume_with(dir, uri, std::thread::sleep)
}

fn consume_with(
    dir: &Path,
    uri: &str,
    mut wait: impl FnMut(std::time::Duration),
) -> Result<Option<String>, String> {
    let Some((ticket, (version, nonce))) = uri.strip_prefix(INSTALL)
        .and_then(|ticket| ticket.split_once('/').map(|parts| (ticket, parts))) else {
        return Ok(None);
    };
    // 只为已匹配的旧票据让位；持锁后二次核对，仍只允许一个入口消费。
    let matches_ticket = || fs::read_to_string(dir.join(TICKET)).is_ok_and(|saved| saved == ticket);
    if !valid_version(version) || Uuid::parse_str(nonce).is_err() || !matches_ticket() {
        return Ok(None);
    }
    let _guard = match lock(dir)? {
        Some(guard) => guard,
        None => {
            let _waiting = super::installation::InstallWait::begin(dir, super::NOTIFICATION_WAIT).ok();
            let mut acquired = None;
            // 转发入口的 IPC 响应预算为 3 秒；把等待留在同一条请求中。
            for _ in 0..20 {
                wait(std::time::Duration::from_millis(100));
                acquired = lock(dir)?;
                if acquired.is_some() {
                    break;
                }
            }
            acquired.ok_or("更新缓存正忙，请稍后重试")?
        }
    };
    if !matches_ticket() {
        return Ok(None);
    }
    // 只撤销动作，不清除通知历史；安装入口仍会重验就绪版本和实际文件。
    store(dir, TICKET, version.as_bytes())?;
    Ok(Some(version.to_owned()))
}

fn valid_version(version: &str) -> bool {
    version.split('.').count() == 3
        && version.split('.').all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && part.parse::<u64>().is_ok()
        })
}

const SHOWN: &str = "prompt-shown";

pub fn prompt_shown(version: &str) -> Result<bool, String> {
    shown_at(&directory()?, version)
}

pub(super) fn shown_at(dir: &Path, version: &str) -> Result<bool, String> {
    match fs::read(dir.join(SHOWN)) {
        Ok(saved) => Ok(saved == version.as_bytes()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(super::io_error(error)),
    }
}

pub fn mark_prompt_shown(version: &str) -> Result<(), String> {
    mark_at(&directory()?, version)
}

fn mark_at(dir: &Path, version: &str) -> Result<(), String> {
    store(dir, SHOWN, version.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_ticket(dir: &Path, version: &str) -> Result<String, String> {
        let ticket = format!("{version}/{}", Uuid::new_v4());
        store(dir, TICKET, ticket.as_bytes())?;
        Ok(format!("{INSTALL}{ticket}"))
    }

    /// P-17：旧通知仍须凭最近一次有效票据安装。
    #[test]
    fn activation_is_version_bound_and_single_use() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        let old = legacy_ticket(dir, "1.0.1")?;
        let current = legacy_ticket(dir, "1.0.2")?;
        for invalid in [
            old,
            current.replace("1.0.2", "2.0.0"),
            format!("{current}/other"),
            ABOUT.to_owned(),
        ] {
            assert_eq!(consume(dir, &invalid)?, None);
        }
        assert_eq!(consume(dir, &current)?.as_deref(), Some("1.0.2"));
        assert_eq!(consume(dir, &current)?, None);
        assert_eq!(fs::read_to_string(dir.join(TICKET)).unwrap(), "1.0.2");
        Ok(())
    }

    #[test]
    fn activation_rejects_malformed_argument_shapes() {
        use std::ffi::OsString;
        // 无参数 / 非 UTF-8 首参 / 多余参数：转发端形状不符直接拒绝，
        // 且在接触缓存目录之前返回（纯参数判据）。
        assert!(!accept_activation(std::iter::empty::<OsString>()));
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let bad = OsString::from_wide(&[0xD800]);
            assert!(!accept_activation([bad].into_iter()));
        }
        assert!(!accept_activation([
            OsString::from("jchtools-update:about"),
            OsString::from("extra"),
        ]
        .into_iter()));
    }

    #[test]
    fn local_about_activation_is_single_use_without_installing() {
        assert!(accept_activation([OsString::from(ABOUT)].into_iter()));
        assert_eq!(activation(), Some(""));
        assert!(!accept_activation([OsString::from(ABOUT)].into_iter()));
    }

    #[test]
    fn consume_rejects_malformed_versions_and_tickets() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        for invalid in ["", "1.0", "1.0.0.0", "01.0.0", "v1.0.0", "1..0", "99999999999999999999.0.0"] {
            assert!(valid_version(invalid) == (invalid == "01.0.0"), "{invalid}");
        }
        // 票据形状：无斜杠、版本段非法、nonce 非 UUID。
        for bad in [
            "jchtools-update:install/1.0.0",
            "jchtools-update:install/x.y.z/123e4567-e89b-12d3-a456-426614174000",
            "jchtools-update:install/1.0.0/not-a-uuid",
            "other:install/1.0.0/123e4567-e89b-12d3-a456-426614174000",
        ] {
            assert_eq!(consume(dir, bad)?, None, "{bad}");
        }
        // ABOUT 协议不触碰缓存目录即可识别；安装票据在无缓存目录时不可达。
        assert_eq!(verify_activation(ABOUT)?, Some(String::new()));
        Ok(())
    }

    #[test]
    fn install_activation_is_not_consumed_while_the_update_cache_is_locked() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        let uri = legacy_ticket(dir, "3.2.1")?;
        assert!(verify_activation_with(&uri, || Err("缓存不可用".into())).is_err());
        let guard = lock(dir)?.ok_or("未取得更新锁")?;
        let mut guard = Some(guard);
        assert_eq!(consume_with(dir, &uri, |_| {}).unwrap_err(), "更新缓存正忙，请稍后重试");
        assert_eq!(
            consume_with(dir, &uri, |_| {
                assert!(fs::read_to_string(dir.join(TICKET)).unwrap().contains('/'));
                drop(guard.take());
            })?.as_deref(),
            Some("3.2.1")
        );
        assert_eq!(verify_activation_with(&uri, || Ok(dir.to_owned()))?, None);
        Ok(())
    }

    #[test]
    fn only_confirmed_windows_suppress_the_same_version_across_restarts() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        let uri = legacy_ticket(dir, "3.2.1")?;
        assert!(!shown_at(dir, "3.2.1")?);
        assert_eq!(consume(dir, &uri)?.as_deref(), Some("3.2.1"));
        assert!(!shown_at(dir, "3.2.1")?, "旧通知失败也可能留下版本号");
        fs::create_dir(dir.join(SHOWN)).map_err(super::super::io_error)?;
        assert!(mark_at(dir, "3.2.1").is_err());
        fs::remove_dir(dir.join(SHOWN)).map_err(super::super::io_error)?;
        assert!(!shown_at(dir, "3.2.1")?);
        mark_at(dir, "3.2.1")?;
        assert!(shown_at(dir, "3.2.1")?);
        assert!(!shown_at(dir, "3.2.2")?);
        mark_at(dir, "3.2.2")?;
        assert!(shown_at(dir, "3.2.2")?);
        assert_eq!(consume(dir, &uri)?, None);
        Ok(())
    }
}
