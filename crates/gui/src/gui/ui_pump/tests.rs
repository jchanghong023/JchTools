//! 仅发送内存事件、记录界面输出与后台请求；绝不启动窗口或后台模块。
use super::super::{run::initial_state, Event};
use super::{control, view::Effect, MemoryView, PumpView, Rc, RefCell, UiPump};

mod converter;
mod events;
mod plans;
mod settings;
mod snap;
mod state;

fn fixture() -> (UiPump, MemoryView) {
    let (out, receiver) = control::event_channel();
    let state = Rc::new(RefCell::new(initial_state()));
    (
        UiPump::new(receiver, state, super::EventSender::new(out)),
        MemoryView::default(),
    )
}

fn send(pump: &UiPump, event: Event) {
    pump.out.channel.try_send(event).unwrap();
}

fn dispatch(pump: &UiPump, ui: &MemoryView, event: Event) -> bool {
    send(pump, event);
    pump.drain_batch(ui)
}

fn effects(ui: &MemoryView) -> Vec<Effect> {
    std::mem::take(&mut *ui.effects.borrow_mut())
}

#[test]
fn slow_failure_query_survives_refresh_ticks_and_error_is_not_an_empty_page() {
    use super::super::{fail_list::FailPage, FailChannelMsg, PageKey, RuntimeMode};
    use super::{Instant, FAIL_REFRESH_MIN};

    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::Extract);
    ui.set_panel(2);
    ui.set_busy(true);
    pump.state.borrow_mut().runtime = RuntimeMode::Extract;
    pump.associate_extract_task(&ui, "本次解压".into());
    assert_eq!(effects(&ui), [Effect::FailPage(0)]);
    let now = Instant::now() + FAIL_REFRESH_MIN * 3;
    pump.refresh_fail_list(&ui, || now);
    assert!(effects(&ui).is_empty());
    let reply = |generation, error| {
        pump.state
            .borrow()
            .fail_sender
            .send(FailChannelMsg::Page(FailPage {
                task: "本次解压".into(),
                generation,
                page: 0,
                items: Vec::new(),
                total: 0,
                has_more: false,
                last_id: 0,
                error,
            }))
            .unwrap();
        pump.apply_fail_messages(&ui);
    };
    let generation = pump.state.borrow().fail_gen;
    reply(generation, Some("任务库繁忙".into()));
    assert!(ui.get_fail_page_label().contains("任务库繁忙"));
    assert!(!ui.get_fail_ready());
    pump.refresh_fail_list(&ui, || now);
    assert_eq!(effects(&ui), [Effect::FailPage(0)]);
    // 手动翻页可取代轮询；过期回包不能解除新请求的等待。
    pump.state.borrow_mut().fail_gen += 1;
    reply(generation, None);
    pump.refresh_fail_list(&ui, || now + FAIL_REFRESH_MIN);
    assert!(effects(&ui).is_empty());
    assert!(!ui.get_fail_ready());
    reply(generation + 1, None);
    assert!(ui.get_fail_ready());
    assert_eq!(*ui.fail_total.borrow(), 0);
}

#[test]
fn file_results_defer_log_rendering_until_converter_is_visible() {
    use super::PageKey;

    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::Extract);
    for result in [
        "1|0|0|部分.pdf|缺页",
        "0|0|0|失败.pdf|损坏",
        "0|1|1|快速.pdf|",
    ] {
        send(
            &pump,
            Event::Status(format!("CONVERTER_FILE_FINISHED|{result}")),
        );
    }
    pump.run_with_clock(&ui, super::Instant::now);
    assert!(ui.convert_log_text.borrow().is_empty());
    ui.set_active_page(PageKey::MarkdownConverter);
    pump.run_with_clock(&ui, super::Instant::now);
    let log = ui.convert_log_text.borrow();
    assert!(log.contains("部分提取：部分.pdf · 缺页"));
    assert!(log.contains("失败：失败.pdf · 损坏"));
    assert!(log.contains("快速提取：快速.pdf"));
}
