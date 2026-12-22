//! 电源请求属于调用线程，只在常驻事件循环的同一线程申请和恢复。
use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};

pub(super) fn while_resident<T>(run: impl FnOnce() -> T) -> T {
    with_execution_state(
        |state| {
            // SAFETY: 只传入系统执行状态标志，无指针或跨线程句柄。
            unsafe { SetThreadExecutionState(state) }
        },
        run,
    )
}

fn with_execution_state<T>(mut set: impl FnMut(u32) -> u32, run: impl FnOnce() -> T) -> T {
    let request = ES_CONTINUOUS | ES_SYSTEM_REQUIRED;
    tracing::info!(event = "resident_power_request", request, "申请阻止空闲睡眠");
    let previous = set(request);
    if previous == 0 {
        tracing::warn!(event = "resident_power_denied", request, "系统未接受防睡眠请求，后台继续运行");
        return run();
    }
    tracing::info!(event = "resident_power_active", previous, "常驻防睡眠请求已生效");
    let outcome = run();
    let restore = previous | ES_CONTINUOUS;
    if set(restore) == 0 {
        tracing::warn!(event = "resident_power_restore_failed", restore, "恢复执行状态失败，请求将随线程退出而释放");
    } else {
        tracing::info!(event = "resident_power_restored", restore, "常驻防睡眠请求已释放");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use windows_sys::Win32::System::Power::ES_DISPLAY_REQUIRED;

    #[test]
    fn resident_keeps_only_system_awake_and_restores_prior_state_on_both_exits() {
        for result in [Ok(()), Err("事件循环失败")] {
            let previous = ES_CONTINUOUS | ES_DISPLAY_REQUIRED;
            let state = Cell::new(previous);
            let outcome = with_execution_state(
                |flags| state.replace(flags),
                || {
                    assert_eq!(state.get(), ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
                    result
                },
            );
            assert_eq!(outcome, result);
            assert_eq!(state.get(), previous);
        }
    }

    #[test]
    fn rejected_request_does_not_clear_another_request_or_block_service() {
        let mut requests = Vec::new();
        let result = with_execution_state(|flags| { requests.push(flags); 0 }, || 17);
        assert_eq!(result, 17);
        assert_eq!(requests, [ES_CONTINUOUS | ES_SYSTEM_REQUIRED]);
    }
}
