use super::{prepare_send, wire, Item, Session};
use crate::Settings;
use jchtools_foundation::realtest::{log, run};
use jchtools_git_tools::realtest_support::{clipboard_url, require_no_automation, GitBoundary};
use std::{
    env,
    fs::OpenOptions,
    io::Read,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

const CONFIG: &str = "未验证：无法安全读取有效的本机跨机剪贴板配置；未推送";
const PAUSED: &str = "未验证：本机跨机剪贴板接收未暂停；未推送";
const TARGET: &str = "未验证：本机配置与独立核准的私有仓库完整地址不一致；未推送";
const SENDER: &str = "未验证：无法安全准备跨机剪贴板发送或核实专用分支；未推送";
const UNKNOWN: &str = "未验证：跨机剪贴板内容可能已推送；回执或隔离回读不足，未重试";

#[test]
fn p2p() {
    run("p2p", |dir: &Path| -> Result<(), &'static str> {
        let settings = jchtools_foundation::xberg_settings::state_dir_unlogged()
            .map_err(|_| CONFIG)?
            .join("cross-clipboard.json");
        let local = paused_settings(&settings)?;
        let url = local.repository.trim();

        // 现用地址和本机暂停状态都不是独立核准或其他接收端隔离的证明。
        let approved = env::var("REALTEST_P2P_URL")
            .ok()
            .filter(|url| clipboard_url(url))
            .ok_or("未验证：缺少独立核准的私有仓库完整地址；未连接")?;
        if url != approved.as_str() {
            return Err(TARGET);
        }
        require_p2p_safety()?;
        let boundary = GitBoundary::open(dir, url)?;
        let cancel = AtomicBool::new(false);
        let mut sender = Session::new_in(url, &cancel, false, Some(dir)).map_err(|_| SENDER)?;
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
        let mut receiver = Session::new_in(url, &cancel, false, Some(dir)).map_err(|_| SENDER)?;
        receiver.boundary = Some(&boundary);
        let mut push = sender
            .push_command(&new, previous.as_deref())
            .map_err(|_| SENDER)?;
        if paused_settings(&settings)?.repository.trim() != url {
            return Err(TARGET);
        }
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

fn require_p2p_safety() -> Result<(), &'static str> {
    if env::var("REALTEST_P2P_ISOLATED").as_deref() != Ok("1") {
        return Err("未验证：未确认跨机仓库可信私有且接收端已隔离；未推送");
    }
    require_no_automation()
}

fn paused_settings(path: &Path) -> Result<Settings, &'static str> {
    const LIMIT: u64 = 1024 * 1024;
    #[cfg(windows)]
    jchtools_foundation::xberg_settings::check_local_realtest_path(path).map_err(|_| CONFIG)?;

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
    if !settings.paused {
        return Err(PAUSED);
    }
    if settings.repository.trim().is_empty() {
        return Err(CONFIG);
    }
    Ok(settings)
}
