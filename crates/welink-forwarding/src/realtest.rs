use std::path::Path;

#[cfg(windows)]
use jchtools_foundation::realtest::log;
use jchtools_foundation::realtest::run;

#[test]
fn database() {
    run("database", |_: &Path| -> Result<(), &'static str> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            crate::history::readonly_database::verify()?;
            log("已只读核对 WeLink 历史库结构和核准群身份，未采集消息");
            Ok(())
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        Err("仅支持 Windows 11 x64，未验证 WeLink 历史库")
    });
}

#[test]
fn green() {
    run("green", |dir: &Path| -> Result<(), &'static str> {
        #[cfg(windows)]
        {
            crate::greene_trans::upload_synthetic_green(dir)?;
            log("客户端确认本次绿传上传；未验证对端接收");
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err("仅支持 Windows 11 x64，未上传")
        }
    });
}
