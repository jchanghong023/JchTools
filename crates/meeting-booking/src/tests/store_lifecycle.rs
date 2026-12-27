use super::*;
use crate::tests::{fresh, sample, set_clock, B};

#[test]
fn legacy_mask_cannot_authorize_a_different_or_reentered_account() -> Result<()> {
    fresh();
    configure(Some(("new-sample", "fixture-password")))?;
    let mut old = create(sample(), B, "old-epoch", "sample")?;
    old.account.clear();
    old.phase = Phase::Review;
    old.pending = Some("old-submission".into());
    modify(|_, task| {
        *task = old;
        Ok(())
    })?;
    let recovered = modify(prepare_recovery)?;
    assert_eq!(recovered.phase, Phase::Waiting);
    assert_eq!(recovered.pending.as_deref(), Some("old-submission"));
    assert!(recovered.account.is_empty());
    assert!(recovered.message.contains("无法核对原预约账号"));
    configure(Some(("sample", "replacement-password")))?;
    let retained = read(&connect()?)?;
    assert!(retained.message.contains("无法核对原预约账号"));
    assert!(retained.pending.is_some());
    Ok(())
}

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
fn recovery_proves_original_account_and_keeps_snapshot_read_only() -> Result<()> {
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
    let observed = snapshot()?;
    assert_eq!(observed.phase, Phase::Running);
    assert!(observed.account.is_empty());
    assert_eq!(read(&connect()?)?.phase, Phase::Running);
    let recovered = modify(prepare_recovery)?;
    assert_eq!(recovered.id, id);
    assert_eq!(recovered.room_id, "17");
    assert_eq!(recovered.account, "sample");
    assert_eq!(recovered.phase, Phase::Waiting);
    assert_eq!(recovered.pending.as_deref(), Some("original-submission"));
    assert!(recovered.message.contains("恢复预约结果查询"));

    set_clock(recovered.start);
    let expiring = snapshot()?;
    assert_eq!(expiring.phase, Phase::Stopping);
    assert_eq!(expiring.next, 0);
    assert_eq!(read(&connect()?)?.phase, Phase::Waiting);
    let expired = modify(prepare_recovery)?;
    assert_eq!(expired.phase, Phase::Expired);
    assert!(expired.pending.is_none());
    assert!(expired.summary().contains("预约结果未确认"));
    Ok(())
}
