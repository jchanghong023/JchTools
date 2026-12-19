use std::fs::File;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use jchtools_foundation::{realtest, system_proxy};

use super::{copy_verified, ensure_running, network, Manifest, INDEX, REPOSITORY};

#[test]
fn update() {
    realtest::run("update", |dir| {
        if !cfg!(windows) {
            return Err("未验证：此项需要 Windows 系统代理和信任链");
        }
        if REPOSITORY != "https://maven.cnb.cool/jchanghong/maven/-/packages/com/jchtools" {
            return Err("未验证：此构建未绑定 CNB 正式版仓库，未联网");
        }
        realtest::network::observe(|| {
            let cancel = AtomicBool::new(false);
            let proxy = system_proxy::read();
            realtest::log("CNB：请求固定正式版清单");
            let body = network::get(
                &format!("{REPOSITORY}/{INDEX}"),
                &proxy,
                Duration::from_secs(30),
                &cancel,
            )
            .map_err(|_| "CNB 正式版清单请求失败")?;
            let (manifest, _) = Manifest::read(body.into_reader())
                .map_err(|_| "CNB 正式版清单、版本或安装包坐标无效")?;
            if manifest.size > 2 * 1024 * 1024 * 1024 {
                return Err("安装包超过本轮 2 GiB 下载上限");
            }
            realtest::log("CNB：正式版版本与安装包坐标已校验，开始下载安装包");
            let mut file = File::create_new(manifest.package(dir))
                .map_err(|_| "无法在隔离目录创建验收安装包文件")?;
            let body = network::get(
                &format!("{REPOSITORY}/{}", manifest.artifact),
                &proxy,
                Duration::from_mins(30),
                &cancel,
            )
            .map_err(|_| "CNB 正式版安装包请求失败")?;
            copy_verified(body.into_reader(), &mut file, &manifest, |_| {
                ensure_running(&cancel)
            })
            .map_err(|_| "CNB 安装包读取、大小或 SHA-256 校验失败")?;
            realtest::log("CNB：安装包大小及 SHA-256 校验通过；未安装、未改变更新状态");
            Ok(())
        })
    });
}
