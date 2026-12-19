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
        r#"<toast activationType="protocol" launch="{ABOUT}"><visual><binding template="ToastGeneric"><text>秒启工具箱新版本已下载</text><text>版本 {version} 已就绪，可在工作结束后安装。</text></binding></visual><actions><action content="立即安装" activationType="protocol" arguments="{INSTALL}{ticket}"/><action content="稍后再说" activationType="system" arguments="dismiss"/></actions></toast>"#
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
}
