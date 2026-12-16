use super::{lock, timestamp, AppWindow, ComponentHandle, Duration};
use jchtools_scheduled_tasks::exceed::{self, Target};
use std::sync::{Arc, Mutex};

fn run(action: &str, draft: &Mutex<Option<Target>>) -> Result<(String, String), String> {
    match action {
        "pick" => {
            std::thread::sleep(Duration::from_secs(5));
            *lock(draft) = Some(exceed::capture()?);
        }
        "enable" => {
            let t = lock(draft).clone().ok_or("请先选点")?;
            exceed::configure(Some(&t))?;
            *lock(draft) = None;
        }
        "disable" => {
            exceed::configure(None)?;
            *lock(draft) = None;
        }
        _ => {}
    }
    let report = exceed::report()?;
    let status = report
        .active
        .map_or_else(|| "已停用".to_owned(), |label| format!("已启用 · {label}"));
    let log = report
        .events
        .into_iter()
        .map(|(at, result)| format!("{}  {result}", timestamp(at)))
        .collect::<Vec<_>>()
        .join("\n");
    Ok((status, log))
}

pub(super) fn wire(ui: &AppWindow) {
    let weak = ui.as_weak();
    let draft = Arc::new(Mutex::new(None));
    ui.on_exceed_action(move |action| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_exceed_busy() {
            return;
        }
        ui.set_exceed_busy(true);
        if action == "pick" {
            *lock(&draft) = None;
            ui.set_exceed_selection("".into());
            ui.set_exceed_status(
                "请在 5 秒内把鼠标移到 Exceed 远程桌面的空白处并停留，无需点击。".into(),
            );
        }
        let weak = ui.as_weak();
        let draft = Arc::clone(&draft);
        let action = action.to_string();
        std::thread::spawn(move || {
            let result = run(&action, &draft);
            let selection = lock(&draft).as_ref().map(Target::label).unwrap_or_default();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_exceed_busy(false);
                ui.set_exceed_selection(selection.into());
                match result {
                    Ok((status, log)) => {
                        ui.set_exceed_status(status.into());
                        ui.set_exceed_log(log.into());
                    }
                    Err(e) => ui.set_exceed_status(format!("{e}。请刷新确认当前状态").into()),
                }
            });
        });
    });
}
