use jchtools_foundation::realtest;

#[test]
fn component() {
    realtest::run("component", |dir| {
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err("未验证：此项需要 Windows 系统代理和信任链")
        }
        #[cfg(windows)]
        {
            use super::{load_receipt, AUDIO_ARCHIVE, XBERG_RELEASE_RECEIPT};
            use jchtools_foundation::xberg_settings::{
                check_local_realtest_path, readonly_effective_directory,
            };
            use std::sync::atomic::AtomicBool;

            realtest::network::observe(|| {
                let root = readonly_effective_directory()
                    .map_err(|_| "未验证：无法只读核定本机生效 Xberg，未联网")?
                    .ok_or("未验证：未找到本机生效 Xberg，未联网")?;
                check_local_realtest_path(&root.join(XBERG_RELEASE_RECEIPT))
                    .map_err(|_| "未验证：随包收据不在许可的本地路径，未联网")?;
                let receipt = load_receipt(&root)
                    .map_err(|_| "未验证：本机 Xberg 缺少有效的锁定音频组件收据，未联网")?;
                realtest::log("音频组件：生效 Xberg 的锁定版本与归档坐标已校验");
                let audio = receipt.audio_assets;
                jchtools_assets::snap_ocr_assets::download_audio_archive_for_realtest(
                    &audio.url,
                    &dir.join(AUDIO_ARCHIVE),
                    audio.component.size_bytes,
                    &audio.component.sha256,
                    &AtomicBool::new(false),
                )?;
                realtest::log("音频组件：归档大小及 SHA-256 校验通过；未解包或安装");
                Ok(())
            })
        }
    });
}
