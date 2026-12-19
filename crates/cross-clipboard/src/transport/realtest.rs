use super::{prepare_send, wire, Item, Session};
use crate::Settings;
use jchtools_foundation::realtest::{log, run};
use jchtools_git_tools::realtest_support::{clipboard_url, GitBoundary};
use std::{
    env,
    fs::OpenOptions,
    io::Read,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

const CONFIG: &str = "未验证：本机跨机剪贴板配置缺失、未暂停或与独立核准的完整地址不一致";
const SENDER: &str = "跨机剪贴板发送准备失败；未推送";
const UNKNOWN: &str = "跨机剪贴板内容可能已推送；回执或隔离回读不足，未重试";

#[test]
fn p2p() {
    run("p2p", |dir: &Path| -> Result<(), &'static str> {
        if env::var("REALTEST_NO_AUTOMATION").as_deref() != Ok("1")
            || env::var("REALTEST_P2P_ISOLATED").as_deref() != Ok("1")
        {
            return Err("未验证：未确认跨机仓库可信私有、接收端隔离及远端自动化关闭");
        }
        let url = env::var("REALTEST_P2P_URL")
            .ok()
            .filter(|url| clipboard_url(url))
            .ok_or("未验证：缺少独立核准的跨机剪贴板完整 HTTPS 仓库地址")?;
        let settings = jchtools_foundation::xberg_settings::state_dir_unlogged()
            .map_err(|_| CONFIG)?
            .join("cross-clipboard.json");
        check_settings(&settings, &url)?;
        let boundary = GitBoundary::open(dir, &url)?;
        let cancel = AtomicBool::new(false);
        let mut sender = Session::new_in(&url, &cancel, false, Some(dir)).map_err(|_| SENDER)?;
        sender.boundary = Some(&boundary);
        let nonce = dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(SENDER)?;
        let sample = Arc::new(Item::Text(format!("JchTools realtest {nonce}")));
        let items = std::slice::from_ref(&sample);
        wire::validate(items).map_err(|_| SENDER)?;
        log("跨机剪贴板：本机配置与读写目标已核实，检查专用分支并准备合成内容");
        let (new, previous) = prepare_send(&sender, items).map_err(|_| SENDER)?;
        let mut receiver = Session::new_in(&url, &cancel, false, Some(dir)).map_err(|_| SENDER)?;
        receiver.boundary = Some(&boundary);
        let mut push = sender
            .push_command(&new, previous.as_deref())
            .map_err(|_| SENDER)?;
        check_settings(&settings, &url)?;
        log("跨机剪贴板：尝试一次带版本保护的合成内容推送");
        sender.push_once(&mut push).map_err(|_| UNKNOWN)?;
        log("跨机剪贴板：推送已获回执，隔离接收端回读本轮发送的提交");
        let (_, contents) = receiver
            .receive("", Some(&new))
            .map_err(|_| UNKNOWN)?
            .ok_or(UNKNOWN)?;
        if contents.as_slice() != std::slice::from_ref(sample.as_ref()) {
            return Err(UNKNOWN);
        }
        log("跨机剪贴板传输与隔离回读已核实；未测试桌面粘贴");
        Ok(())
    });
}

fn check_settings(path: &Path, url: &str) -> Result<(), &'static str> {
    const LIMIT: u64 = 1024 * 1024;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).map_err(|_| CONFIG)?;
    let meta = file.metadata().map_err(|_| CONFIG)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x0400 != 0 {
            // FILE_ATTRIBUTE_REPARSE_POINT
            return Err(CONFIG);
        }
    }
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(CONFIG);
    }
    let settings: Settings = serde_json::from_reader(file.take(LIMIT + 1)).map_err(|_| CONFIG)?;
    if !settings.paused || settings.repository.trim() != url {
        return Err(CONFIG);
    }
    Ok(())
}
