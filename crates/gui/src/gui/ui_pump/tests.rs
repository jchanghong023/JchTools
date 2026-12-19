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
    pump.drain(ui)
}

fn effects(ui: &MemoryView) -> Vec<Effect> {
    std::mem::take(&mut *ui.effects.borrow_mut())
}
