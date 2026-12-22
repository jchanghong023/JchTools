use super::*;
use crate::tests::{fresh, sample, set_clock, B};

#[test]
fn launch_failure_rolls_back_new_task_and_allows_retry() -> Result<()> {
    fresh();
    configure(Some(("sample", "fixture-password")))?;
    let (_, epoch) = account()?;
    let submitted = start_with(sample(), &epoch, |_| Err("后台暂不可用".into()));
    assert!(matches!(submitted, Err(StartError::Operation(error)) if error == "后台暂不可用"));
    assert_eq!(read(&connect()?)?.phase, Phase::Idle);

    start_with(sample(), &epoch, |_| Ok(()))?;
    let waiting = read(&connect()?)?;
    assert_eq!(waiting.phase, Phase::Waiting);
    assert_eq!(waiting.epoch, epoch);
    assert_eq!(waiting.owner, "***mple");
    assert!(waiting
        .logs
        .iter()
        .any(|line| line.contains("预约任务已启动")));
    Ok(())
}

#[test]
fn snapshot_recovery_preserves_submission_and_records_activation_failure() -> Result<()> {
    fresh();
    configure(Some(("sample", "fixture-password")))?;
    let (_, epoch) = account()?;
    let mut task = create(sample(), B, &epoch, "sample")?;
    task.phase = Phase::Running;
    task.account.clear();
    task.room = "U8-A (17)".into();
    task.pending = Some("original-submission".into());
    let id = task.id.clone();
    modify(|_, current| {
        *current = task;
        Ok(())
    })?;

    set_clock(B + 15_001);
    let recovered = snapshot_with(|_| Err("后台暂不可用".into()))?;
    assert_eq!(recovered.id, id);
    assert_eq!(recovered.room_id, "17");
    assert_eq!(recovered.account, "sample");
    assert_eq!(recovered.phase, Phase::Waiting);
    assert_eq!(recovered.pending.as_deref(), Some("original-submission"));
    assert_eq!(recovered.message, "后台暂不可用，稍后重试");
    let saved = snapshot_with(|_| panic!("重试冷却时间内不得重新激活"))?;
    assert_eq!(saved.launched, B + 15_001);
    assert!(saved
        .logs
        .iter()
        .any(|line| line.contains("后台暂不可用，稍后重试")));

    set_clock(saved.start);
    let expired = snapshot_with(|_| panic!("到达会议时间后不得重新激活"))?;
    assert_eq!(expired.phase, Phase::Expired);
    assert!(expired.pending.is_none());
    Ok(())
}
