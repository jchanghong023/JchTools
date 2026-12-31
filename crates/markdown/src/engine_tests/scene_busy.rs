use super::*;

#[test]
fn busy_rejection_fails_only_the_unsubmitted_file() {
    let batch = Batch::new(vec![FormatGroup::Pdf]);
    batch.input("00-busy.pdf");
    batch.input("01-next.pdf");
    let mut failed = Vec::new();
    let summary = with_broker(
        |request, _| match request["command"].as_str() {
            Some("formats") => Ok(format_response()),
            Some("extract") if request["path"].as_str().unwrap().ends_with("00-busy.pdf") => {
                Ok(json!({"ok":false, "error_kind":"scene_busy",
                    "error":"该场景的上一个请求尚未确认结束，请等待其终态；其他场景可继续使用"}))
            }
            Some("extract") => Ok(json!({"ok":true, "document":{"content":"# 后续文件\n"}})),
            other => panic!("意外请求：{other:?}"),
        },
        || {
            markdown::run(&batch.options, &AtomicBool::new(false), |event| {
                if let Event::FileFinished { relative, success: false, message, .. } = event {
                    assert!(message.contains("该场景的上一个请求尚未确认结束"));
                    failed.push(relative);
                }
            }).unwrap()
        },
    );
    assert!(!summary.request_unconfirmed);
    assert_eq!((summary.failed, summary.success, summary.not_started), (1, 1, 0));
    assert_eq!(failed, [PathBuf::from("00-busy.pdf")]);
    assert!(!batch.output("00-busy_pdf.md").exists());
    assert_eq!(fs::read_to_string(batch.output("01-next_pdf.md")).unwrap(), "# 后续文件\n");
}
