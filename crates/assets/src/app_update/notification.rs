//! Windows 协议可以被外部调用。安装动作只接受本机刚发出的、与版本绑定的一次性票据。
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
    verify_activation(uri).is_some_and(|version| ACTIVATION.set(version).is_ok())
}

/// 在实际处理窗口凭票，转发端不得提前消耗安装票据。
pub fn verify_activation(uri: &str) -> Option<String> {
    verify_activation_with(uri, directory)
}

fn verify_activation_with(
    uri: &str,
    directory: impl FnOnce() -> Result<std::path::PathBuf, String>,
) -> Option<String> {
    if uri == ABOUT {
        Some(String::new())
    } else {
        consume(&directory().ok()?, uri)
    }
}

fn consume(dir: &Path, uri: &str) -> Option<String> {
    let ticket = uri.strip_prefix(INSTALL)?;
    let (version, nonce) = ticket.split_once('/')?;
    if !valid_version(version) || Uuid::parse_str(nonce).is_err() {
        return None;
    }
    let _guard = lock(dir).ok()??;
    if fs::read_to_string(dir.join(TICKET)).ok()? != ticket {
        return None;
    }
    // 只撤销动作，不清除通知历史；安装入口仍会重验就绪版本和实际文件。
    store(dir, TICKET, version.as_bytes()).ok()?;
    Some(version.to_owned())
}

fn valid_version(version: &str) -> bool {
    version.split('.').count() == 3
        && version.split('.').all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && part.parse::<u64>().is_ok()
        })
}

pub(super) fn notify(dir: &Path, version: &str) -> Result<(), String> {
    notify_with(dir, version, show)
}

fn notify_with(
    dir: &Path,
    version: &str,
    send: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    if !valid_version(version) {
        return Err("通知版本无效".into());
    }
    if fs::read_to_string(dir.join(TICKET)).is_ok_and(|s| s.split('/').next() == Some(version)) {
        return Ok(());
    }
    let ticket = format!("{version}/{}", Uuid::new_v4());
    store(dir, TICKET, ticket.as_bytes())?;
    let xml = format!(
        r#"<toast activationType="protocol" launch="{ABOUT}"><visual><binding template="ToastGeneric"><text>秒启工具箱新版本已下载</text><text>版本 {version} 已就绪。确认安装后，工具箱后台和运行中的任务可能停止。</text></binding></visual><actions><action content="立即安装" activationType="protocol" arguments="{INSTALL}{ticket}"/><action content="稍后再说" activationType="system" arguments="dismiss"/></actions></toast>"#
    );
    if let Err(error) = send(&xml) {
        store(dir, TICKET, version.as_bytes())?;
        return Err(error);
    }
    Ok(())
}

#[cfg(windows)]
fn show(xml: &str) -> Result<(), String> {
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    fn deliver(xml: &str) -> windows::core::Result<()> {
        // SAFETY: 更新线程不运行 UI 消息循环。每次成功初始化都在本线程配对释放。
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                // SAFETY: 本线程的所有 WinRT 对象已先行析构。
                unsafe {
                    RoUninitialize();
                }
            }
        }
        let _apartment = Apartment;
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from("JchTools.Update"))?
            .Show(&toast)
    }
    deliver(xml).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn show(_: &str) -> Result<(), String> {
    Err("此平台不支持 Windows 通知".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P-17：只有最近通知能触发一次安装；重复检查不再次提示。
    #[test]
    fn activation_is_version_bound_and_single_use() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        let issue = |version| {
            let mut uri = String::new();
            notify_with(dir, version, |xml| {
                let arg = xml.split_once(INSTALL).ok_or("没有安装操作")?.1;
                uri = format!("{INSTALL}{}", arg.split_once('"').ok_or("缺少操作参数")?.0);
                Ok(())
            })?;
            Ok::<_, String>(uri)
        };
        let old = issue("1.0.1")?;
        let current = issue("1.0.2")?;
        assert_eq!(issue("1.0.2")?, "");
        for invalid in [
            old,
            current.replace("1.0.2", "2.0.0"),
            format!("{current}/other"),
            ABOUT.to_owned(),
        ] {
            assert_eq!(consume(dir, &invalid), None);
        }
        assert_eq!(consume(dir, &current).as_deref(), Some("1.0.2"));
        assert_eq!(consume(dir, &current), None);
        assert_eq!(issue("1.0.2")?, "");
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
    fn notify_and_consume_reject_malformed_versions_and_tickets() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        for invalid in ["", "1.0", "1.0.0.0", "01.0.0", "v1.0.0", "1..0", "99999999999999999999.0.0"] {
            assert!(valid_version(invalid) == (invalid == "01.0.0"), "{invalid}");
            assert_eq!(notify_with(dir, invalid, |_| Ok(())).is_err(), invalid != "01.0.0", "{invalid}");
        }
        // 票据形状：无斜杠、版本段非法、nonce 非 UUID。
        for bad in [
            "jchtools-update:install/1.0.0",
            "jchtools-update:install/x.y.z/123e4567-e89b-12d3-a456-426614174000",
            "jchtools-update:install/1.0.0/not-a-uuid",
            "other:install/1.0.0/123e4567-e89b-12d3-a456-426614174000",
        ] {
            assert_eq!(consume(dir, bad), None, "{bad}");
        }
        // ABOUT 协议不触碰缓存目录即可识别；安装票据在无缓存目录时不可达。
        assert_eq!(verify_activation(ABOUT), Some(String::new()));
        Ok(())
    }

    #[test]
    fn install_activation_is_not_consumed_while_the_update_cache_is_locked() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        notify_with(dir, "3.2.1", |_| Ok(()))?;
        let ticket = fs::read_to_string(dir.join(TICKET)).map_err(super::super::io_error)?;
        let uri = format!("{INSTALL}{ticket}");
        assert_eq!(verify_activation_with(&uri, || Err("缓存不可用".into())), None);
        let guard = lock(dir)?.ok_or("未取得更新锁")?;
        assert_eq!(verify_activation_with(&uri, || Ok(dir.to_owned())), None);
        drop(guard);
        assert_eq!(
            verify_activation_with(&uri, || Ok(dir.to_owned())).as_deref(),
            Some("3.2.1")
        );
        assert_eq!(verify_activation_with(&uri, || Ok(dir.to_owned())), None);
        Ok(())
    }

    #[test]
    fn notify_send_failure_revokes_ticket_to_plain_version() -> Result<(), String> {
        let tmp = tempfile::tempdir().map_err(super::super::io_error)?;
        let dir = tmp.path();
        let error = notify_with(dir, "3.2.1", |_| Err("发送失败".to_string()))
            .expect_err("发送失败必须上抛");
        assert_eq!(error, "发送失败");
        // 发送失败后只保留纯版本号：同版本不再重复提示，旧票据不可消费。
        assert_eq!(
            fs::read_to_string(dir.join(TICKET)).expect("读取票据文件"),
            "3.2.1"
        );

        notify_with(dir, "3.2.1", |_| panic!("同版本不应再次发送"))?;
        Ok(())
    }
}
