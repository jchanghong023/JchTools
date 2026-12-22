//! 开发时加载 Slint 源码，发布安装包使用 Slint 原生生成代码。
#![allow(clippy::unwrap_used, clippy::todo, unreachable_pub)]
#![cfg_attr(feature = "gui", allow(single_use_lifetimes))]

#[cfg(all(feature = "gui", not(feature = "live")))]
slint::include_modules!();

#[cfg(any(feature = "live", feature = "live-background"))]
mod live;
#[cfg(any(feature = "live", feature = "live-background"))]
pub use live::LiveWindow;

#[cfg(any(feature = "live", feature = "live-background"))]
pub trait LiveSpec: 'static {
    const FILE: &'static str;
    const NAME: &'static str;
    const INPUTS: &'static [(&'static str, &'static str)];
}

#[cfg(any(feature = "live", feature = "live-background"))]
macro_rules! window {
    ($name:ident, $spec:ident, $path:literal, $inputs:ident) => {
        pub enum $spec {}
        impl LiveSpec for $spec {
            const FILE: &'static str = $path;
            const NAME: &'static str = stringify!($name);
            const INPUTS: &'static [(&'static str, &'static str)] = $inputs;
        }
        pub type $name = LiveWindow<$spec>;
    };
}

#[cfg(feature = "live")]
window!(AppWindow, MainSpec, "ui/app.slint", LIVE_INPUTS);
#[cfg(feature = "live-background")]
window!(
    ResultWindow,
    ResultSpec,
    "apps/background/ui/result.slint",
    RESULT_INPUTS
);
#[cfg(feature = "live-background")]
window!(
    SettingsWindow,
    SettingsSpec,
    "apps/background/ui/result.slint",
    SETTINGS_INPUTS
);
#[cfg(feature = "live-background")]
window!(
    ProgressWindow,
    ProgressSpec,
    "apps/background/ui/result.slint",
    PROGRESS_INPUTS
);
#[cfg(feature = "live-background")]
window!(
    UpdatePromptWindow,
    UpdatePromptSpec,
    "apps/background/ui/result.slint",
    UPDATE_PROMPT_INPUTS
);

#[cfg(feature = "live-background")]
pub struct SnapTheme<'a, T: LiveSpec>(&'a LiveWindow<T>);

#[cfg(feature = "live-background")]
impl<'a, T: LiveSpec> SnapTheme<'a, T> {
    pub fn get(window: &'a LiveWindow<T>) -> Self {
        Self(window)
    }

    pub fn invoke_apply_dark(&self, dark: bool) {
        self.0.call("SnapTheme", "apply-dark", &[dark.into()]);
    }
}

#[cfg(any(feature = "live", feature = "live-background"))]
include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

#[cfg(all(test, feature = "live"))]
mod live_tests;
