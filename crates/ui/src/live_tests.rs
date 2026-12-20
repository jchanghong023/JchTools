//! 仅使用内存窗口验证解释器状态，不连接桌面或外部服务。
use super::*;
use slint::{
    platform::{software_renderer::MinimalSoftwareWindow, Platform, WindowAdapter},
    ComponentHandle, Model,
};
use std::{cell::Cell, rc::Rc, time::Duration};

thread_local! {
    static CLOCK: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

fn tick() {
    CLOCK.set(CLOCK.get() + Duration::from_millis(300));
    slint::platform::update_timers_and_animations();
}

struct MemoryPlatform;
impl Platform for MemoryPlatform {
    fn duration_since_start(&self) -> Duration {
        CLOCK.get()
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(Default::default()))
    }
}

fn init() {
    thread_local! {
        static PLATFORM: () = slint::platform::set_platform(Box::new(MemoryPlatform)).expect("安装内存窗口平台");
    }
    PLATFORM.with(|()| ());
}

#[test]
fn embedded_window_keeps_models_callbacks_and_weak_handles() {
    init();
    let window = AppWindow::new_embedded().expect("从内嵌界面创建主窗口");
    let weak = window.as_weak();
    window.set_active_page(PageKey::Meeting);
    let meeting = window.global::<Meeting<'_>>();
    meeting.set_topic("周会".into());
    let rows = Rc::new(slint::VecModel::from(vec![MeetingRoom {
        name: "甲".into(),
        ..Default::default()
    }]));
    meeting.set_rooms(rows.clone().into());
    let chosen = Rc::new(Cell::new(None));
    let seen = chosen.clone();
    meeting.on_choose(move |index, selected| seen.set(Some((index, selected))));
    window.on_md_split_size_error(|value, unit| format!("{value}:{unit}").into());
    window.reload().expect("热更新内嵌界面");
    let current = weak.upgrade().expect("原有控制器仍可更新窗口");
    assert_eq!(current.get_active_page(), PageKey::Meeting);
    assert_eq!(current.invoke_md_split_size_error("12".into(), 2), "12:2");
    let active = current.global::<Meeting<'_>>();
    assert_eq!(active.get_topic(), "周会");
    rows.push(MeetingRoom {
        name: "乙".into(),
        ..Default::default()
    });
    assert_eq!(
        active.get_rooms().row_data(1).expect("新增的会议室").name,
        "乙"
    );
    active.invoke_choose(1, true);
    assert_eq!(chosen.get(), Some((1, true)));
    drop(active);
    drop(meeting);
    drop(current);
    drop(window);
    assert!(weak.upgrade().is_none());
}

#[test]
fn broken_source_keeps_working_window_until_next_valid_edit() {
    init();
    struct Sample;
    impl LiveSpec for Sample {
        const NAME: &'static str = "Sample";
        const FILE: &'static str = "ui/app.slint";
        const INPUTS: &'static [(&'static str, &'static str)] = &[("", "counter")];
    }
    let dir = tempfile::tempdir().expect("创建临时目录");
    let path = dir.path().join(Sample::FILE);
    std::fs::create_dir(dir.path().join("ui")).unwrap();
    let source = "export component Sample inherits Window { in-out property <int> counter; out property <int> doubled: counter * 2; }";
    std::fs::write(&path, source).unwrap();
    let window = LiveWindow::<Sample>::new_from_root(dir.path().to_owned()).unwrap();
    window.write("", "counter", 7.into());
    std::fs::write(&path, "export component Sample inherits Window {").unwrap();
    assert!(window.reload().is_err());
    assert_eq!(window.read("", "doubled"), 14.into());
    std::fs::write(&path, source.replace("* 2", "* 10")).unwrap();
    tick();
    assert_eq!(window.read("", "doubled"), 14.into());
    // 连续保存只应用最后一版，不在文件仍变化时切换。
    std::fs::write(&path, source.replace("* 2", "* 123")).unwrap();
    tick();
    assert_eq!(window.read("", "doubled"), 14.into());
    tick();
    assert_eq!(window.read("", "doubled"), 861.into());
}
