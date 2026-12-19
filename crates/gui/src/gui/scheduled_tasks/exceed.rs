use super::{lock, timestamp, AppWindow, ComponentHandle, Duration};
use jchtools_scheduled_tasks::exceed::{self, Target};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
enum Action {
    Pick,
    Enable,
    Disable,
    Refresh,
}

impl Action {
    fn from_input(value: &str) -> Self {
        match value {
            "pick" => Self::Pick,
            "enable" => Self::Enable,
            "disable" => Self::Disable,
            _ => Self::Refresh,
        }
    }
}

fn run(
    action: Action,
    draft: &Mutex<Option<Target>>,
    wait: impl FnOnce(Duration),
    capture: impl FnOnce() -> Result<Target, String>,
    configure: impl FnOnce(Option<&Target>) -> Result<(), String>,
    report: impl FnOnce() -> Result<exceed::Report, String>,
) -> Result<(String, String), String> {
    match action {
        Action::Pick => {
            wait(Duration::from_secs(5));
            *lock(draft) = Some(capture()?);
        }
        Action::Enable => {
            let t = lock(draft).clone().ok_or("请先选点")?;
            configure(Some(&t))?;
            *lock(draft) = None;
        }
        Action::Disable => {
            configure(None)?;
            *lock(draft) = None;
        }
        Action::Refresh => {}
    }
    let report = report()?;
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

fn begin(view: &AppWindow, action: Action, draft: &Mutex<Option<Target>>) -> bool {
    if view.get_exceed_busy() {
        return false;
    }
    view.set_exceed_busy(true);
    if matches!(action, Action::Pick) {
        *lock(draft) = None;
        view.set_exceed_selection("".into());
        view.set_exceed_status(
            "请在 5 秒内把鼠标移到 Exceed 远程桌面的空白处并停留，无需点击。".into(),
        );
    }
    true
}

struct Completion {
    selection: String,
    status: String,
    log: Option<String>,
}

fn complete(draft: &Mutex<Option<Target>>, result: Result<(String, String), String>) -> Completion {
    let selection = lock(draft).as_ref().map(Target::label).unwrap_or_default();
    let (status, log) = match result {
        Ok((status, log)) => (status, Some(log)),
        Err(error) => (format!("{error}。请刷新确认当前状态"), None),
    };
    Completion {
        selection,
        status,
        log,
    }
}

fn finish(view: &AppWindow, completion: Completion) {
    view.set_exceed_busy(false);
    view.set_exceed_selection(completion.selection.into());
    view.set_exceed_status(completion.status.into());
    if let Some(log) = completion.log {
        view.set_exceed_log(log.into());
    }
}

struct Attempt {
    action: Action,
    draft: Arc<Mutex<Option<Target>>>,
}

impl Attempt {
    fn perform(
        self,
        wait: impl FnOnce(Duration),
        capture: impl FnOnce() -> Result<Target, String>,
        configure: impl FnOnce(Option<&Target>) -> Result<(), String>,
        report: impl FnOnce() -> Result<exceed::Report, String>,
    ) -> Completion {
        let result = run(self.action, &self.draft, wait, capture, configure, report);
        complete(&self.draft, result)
    }
}

pub(super) fn wire(ui: &AppWindow) {
    wire_with(ui, |ui, attempt| {
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let completion = attempt.perform(
                std::thread::sleep,
                || exceed::capture().map_err(str::to_owned),
                exceed::configure,
                exceed::report,
            );
            let _ = weak.upgrade_in_event_loop(move |ui| finish(&ui, completion));
        });
    });
}

fn wire_with(ui: &AppWindow, submit: impl Fn(&AppWindow, Attempt) + 'static) {
    let weak = ui.as_weak();
    let draft = Arc::new(Mutex::new(None));
    ui.on_exceed_action(move |action| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let action = Action::from_input(action.as_str());
        if begin(&ui, action, &draft) {
            submit(
                &ui,
                Attempt {
                    action,
                    draft: Arc::clone(&draft),
                },
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    fn target() -> Target {
        serde_json::from_value(serde_json::json!({
            "root": 1, "window": 2, "pid": 3, "created": 4,
            "title": "会话 - Exceed onDemand Client",
            "width": 800, "height": 600, "x": 10, "y": 20
        }))
        .unwrap()
    }

    fn inactive() -> Result<exceed::Report, String> {
        Ok(exceed::Report {
            active: None,
            events: Vec::new(),
        })
    }

    #[test]
    fn failed_enable_keeps_selection_and_success_consumes_it() {
        let draft = Mutex::new(None);
        assert_eq!(
            run(
                Action::Enable,
                &draft,
                |_| panic!("启用无须等待选点"),
                || panic!("没有选点"),
                |_| panic!("没有选点不能启用"),
                || panic!("操作失败不刷新")
            )
            .unwrap_err(),
            "请先选点",
        );

        let expected = target();
        assert_eq!(
            run(
                Action::Pick,
                &draft,
                |_| {},
                || Ok(expected.clone()),
                |_| panic!("选点不启用"),
                inactive
            )
            .unwrap(),
            ("已停用".into(), String::new()),
        );
        assert_eq!(
            run(
                Action::Enable,
                &draft,
                |_| panic!("启用无须等待选点"),
                || panic!("不重新选点"),
                |_| Err("窗口已经失效".into()),
                || panic!("操作失败不刷新")
            )
            .unwrap_err(),
            "窗口已经失效",
        );

        assert_eq!(
            run(
                Action::Enable,
                &draft,
                |_| panic!("启用无须等待选点"),
                || panic!("不重新选点"),
                |chosen| {
                    assert_eq!(chosen, Some(&expected));
                    Ok(())
                },
                || Ok(exceed::Report {
                    active: Some(expected.label()),
                    events: vec![(1000, "已执行".into()), (0, "跳过".into())],
                })
            )
            .unwrap(),
            (
                "已启用 · 会话 - Exceed onDemand Client  (10, 20)".into(),
                "1970-01-01 00:00:01 UTC  已执行\n1970-01-01 00:00:00 UTC  跳过".into(),
            ),
        );
        assert!(lock(&draft).is_none());
    }

    #[test]
    fn disable_clears_draft_even_if_the_following_report_fails() {
        let draft = Mutex::new(Some(target()));
        assert_eq!(
            run(
                Action::Disable,
                &draft,
                |_| panic!("停用无须等待选点"),
                || panic!("停用无须选点"),
                |chosen| {
                    assert!(chosen.is_none());
                    Ok(())
                },
                || Err("无法读取状态".into())
            )
            .unwrap_err(),
            "无法读取状态",
        );
        assert!(lock(&draft).is_none());
        assert_eq!(
            run(
                Action::Refresh,
                &draft,
                |_| panic!("刷新无须等待选点"),
                || panic!("刷新不选点"),
                |_| panic!("刷新不修改配置"),
                inactive
            )
            .unwrap(),
            ("已停用".into(), String::new())
        );
    }

    #[test]
    fn failed_repick_cannot_reuse_the_old_target_or_clear_existing_history() {
        let view = super::super::super::model_fixture::model();
        let pending = Rc::new(std::cell::RefCell::new(std::collections::VecDeque::new()));
        wire_with(&view, {
            let pending = Rc::clone(&pending);
            move |_, attempt| pending.borrow_mut().push_back(attempt)
        });
        view.invoke_exceed_action("pick".into());
        assert!(view.get_exceed_busy());
        let first = pending.borrow_mut().pop_front().unwrap().perform(
            |_| {},
            || Ok(target()),
            |_| panic!("选点不能改配置"),
            || {
                Ok(exceed::Report {
                    active: None,
                    events: vec![(0, "已记录".into())],
                })
            },
        );
        finish(&view, first);
        assert!(view.get_exceed_selection().as_str().contains("会话"));
        let history = view.get_exceed_log();
        assert!(history.as_str().ends_with("已记录"));

        view.invoke_exceed_action("pick".into());
        view.invoke_exceed_action("enable".into());
        assert!(view.get_exceed_selection().is_empty());
        assert!(view.get_exceed_status().as_str().contains("无需点击"));
        let waited = std::cell::Cell::new(false);
        let completion = pending.borrow_mut().pop_front().unwrap().perform(
            |_| {
                assert!(view.get_exceed_status().as_str().contains("无需点击"));
                waited.set(true);
            },
            || {
                assert!(waited.get(), "不能在用户移动指针前选点");
                Err("不是有效窗口".into())
            },
            |_| panic!("选点不启用"),
            || panic!("选点失败不刷新"),
        );
        finish(&view, completion);
        assert!(!view.get_exceed_busy());
        assert!(view.get_exceed_selection().is_empty());
        assert_eq!(
            view.get_exceed_status().as_str(),
            "不是有效窗口。请刷新确认当前状态"
        );
        assert_eq!(view.get_exceed_log(), history);

        view.invoke_exceed_action("refresh".into());
        let completion = pending.borrow_mut().pop_front().unwrap().perform(
            |_| panic!("刷新不等待选点"),
            || panic!("刷新不选点"),
            |_| panic!("刷新不启用"),
            inactive,
        );
        finish(&view, completion);
        assert_eq!(view.get_exceed_status().as_str(), "已停用");
        assert!(view.get_exceed_log().is_empty());
    }
}
