//! 控制器 UT 的属性存储。用内存平台替换桌面，不启动事件循环、不显示或绘制界面。
use super::AppWindow;
use slint::platform::{
    software_renderer::MinimalSoftwareWindow, Platform, PlatformError, WindowAdapter,
};
use std::rc::Rc;

struct MemoryPlatform;

impl Platform for MemoryPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(Default::default()))
    }
}

pub(super) fn model() -> AppWindow {
    thread_local! {
        static PLATFORM: () = slint::platform::set_platform(Box::new(MemoryPlatform))
            .expect("只允许使用内存平台");
    }
    PLATFORM.with(|()| AppWindow::new().expect("创建控制器属性存储"))
}
