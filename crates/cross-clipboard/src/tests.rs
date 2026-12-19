// CC-03：新版本或暂停取代旧任务，已取消的写入不得接触真实剪贴板。
#[test]
fn superseded_delivery_cannot_write() {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let old = super::Delivery {
        oid: "old".into(),
        cancel: cancel.clone(),
    };
    drop(old);
    assert!(cancel.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        super::write_clipboard("旧内容", &cancel, &false.into()).unwrap_err(),
        "已取消接收"
    );
}
