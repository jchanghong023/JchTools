use std::path::Path;

use jchtools_foundation::realtest::run;

#[test]
fn red() {
    run("red", |dir: &Path| -> Result<(), &'static str> {
        #[cfg(windows)]
        {
            use crate::{packet::Packet, source::Payload};
            use jchtools_foundation::realtest::log;
            use jchtools_welink_forwarding::greene_trans::upload_synthetic_clipboard;

            let batch = uuid::Uuid::new_v4().simple().to_string();
            let packet = Packet::pack(Payload::Text(format!("JchTools realtest {batch}\n")), dir)
                .map_err(|_| "红区合成包准备失败，未上传")?;
            upload_synthetic_clipboard(packet.path(), &batch)?;
            log("客户端确认本次红区上传；未回读、未验证对端接收");
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err("仅支持 Windows 11 x64，未上传")
        }
    });
}
