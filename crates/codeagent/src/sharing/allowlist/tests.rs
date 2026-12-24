use super::*;
use std::io::Write;

fn entry(account: &str, name: Option<&str>) -> Entry {
    Entry {
        account: account.into(),
        name: name.map(str::to_owned),
    }
}

#[test]
fn sharing_settings_and_ledger_select_one_complete_generation() {
    use jchtools_foundation::app_paths::{group_dir, read_group_dir, Group};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let old_settings = settings::open(root).unwrap();
    let old_node = settings::node_id(&old_settings).unwrap();
    let old_ledger = local_with(true, || Ok(root.to_path_buf())).unwrap();
    add_to(&old_ledger, "existing_account").unwrap();

    let selected = group_dir(root, Group::CodeAgentSharing).unwrap();
    assert_ne!(selected, root);
    remove_from(&old_ledger, "existing_account").unwrap();

    let selected = read_group_dir(root, Group::CodeAgentSharing).unwrap();
    let current_settings = settings::open(&selected).unwrap();
    assert_eq!(settings::node_id(&current_settings).unwrap(), old_node);
    let current_ledger = local_with(true, || Ok(selected)).unwrap();
    assert_eq!(list(&current_ledger).unwrap(), ["existing_account"]);
}

// CS-11/19：保留文本前导零，默认增量，校验过期预览与事务回滚。
#[test]
fn account_import_is_atomic_case_insensitive_and_persistent() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("test.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../allowlist.sql")).unwrap();
    assert_eq!(lookup(&db, "demo_a").unwrap(), None);
    assert!(Preview::build(vec![], vec![]).is_err());
    assert!(Preview::build(vec![], vec![entry("bad name", None)]).is_err());
    let initial = Preview::build(
        vec![],
        vec![entry("Demo_A", None), entry("demo_a", None), entry("0001", None)],
    )
    .unwrap();
    assert_eq!((initial.duplicates, initial.added), (1, 2));
    initial.write(&mut db, false).unwrap();
    assert_eq!(lookup(&db, "DEMO_A").unwrap().as_deref(), Some("demo_a"));
    let preview = |db: &Connection| {
        Preview::build(entries(db).unwrap(), vec![entry("DEMO_A", None), entry("sample_b", None)]).unwrap()
    };
    let stale = preview(&db);
    assert_eq!((stale.added, stale.removed), (1, 1));
    preview(&db).write(&mut db, false).unwrap();
    assert!(stale.write(&mut db, true).is_err());
    let merged = list(&db).unwrap();
    assert_eq!(merged, ["0001", "demo_a", "sample_b"]);
    db.execute_batch("CREATE TRIGGER abort_test BEFORE INSERT ON allowed_accounts BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    assert!(preview(&db).write(&mut db, true).is_err());
    assert_eq!(list(&db).unwrap(), merged);
    db.execute_batch("DROP TRIGGER abort_test").unwrap();
    preview(&db).write(&mut db, true).unwrap();
    drop(db);
    assert_eq!(
        list(&Connection::open(path).unwrap()).unwrap(),
        ["DEMO_A", "sample_b"]
    );
}

#[test]
fn names_are_atomic_and_follow_current_allowlist_membership() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE allowed_accounts(account TEXT PRIMARY KEY COLLATE NOCASE) STRICT;").unwrap();
    add_to(&db, "Demo_001").unwrap();
    db.execute_batch(include_str!("../allowlist.sql")).unwrap();
    assert_eq!(entries(&db).unwrap(), [entry("Demo_001", None)]);

    let preview = |db: &Connection, name| {
        Preview::build(entries(db).unwrap(), vec![entry("demo_001", name)]).unwrap()
    };
    let stale = preview(&db, None);
    Preview::build(
        entries(&db).unwrap(),
        vec![entry("DEMO_001", Some("样例甲")), entry("demo_001", None)],
    ).unwrap().write(&mut db, false).unwrap();
    assert_eq!(lookup(&db, "demo_001").unwrap().as_deref(), Some("Demo_001"));
    assert_eq!(list(&db).unwrap(), ["Demo_001"]);
    assert_eq!(entries(&db).unwrap(), [entry("Demo_001", Some("样例甲"))]);
    assert!(stale.write(&mut db, true).is_err());

    drop(preview(&db, Some("取消用的姓名")));
    preview(&db, None).write(&mut db, false).unwrap();
    assert_eq!(entries(&db).unwrap(), [entry("Demo_001", Some("样例甲"))]);

    db.execute_batch(
        "CREATE TRIGGER abort_names BEFORE INSERT ON allowed_account_names
         BEGIN SELECT RAISE(ABORT,'test'); END;",
    ).unwrap();
    assert!(preview(&db, Some("未保存")).write(&mut db, true).is_err());
    assert_eq!(entries(&db).unwrap(), [entry("Demo_001", Some("样例甲"))]);
    db.execute_batch("DROP TRIGGER abort_names;").unwrap();
    preview(&db, None).write(&mut db, true).unwrap();
    assert_eq!(entries(&db).unwrap(), [entry("demo_001", None)]);
    preview(&db, Some("样例乙")).write(&mut db, false).unwrap();
    remove_from(&db, "DEMO_001").unwrap();
    add_to(&db, "DEMO_001").unwrap();
    assert_eq!(entries(&db).unwrap(), [entry("DEMO_001", None)]);
}

// CS-19：虚构工作簿，账号列不固定，混合富文本、共享字符串、空行及普通字符串。
#[test]
fn imports_account_and_optional_name_from_workbook() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sample.xlsx");
    let write = |header: &str, rows: &str| {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let parts=[
            ("xl/workbook.xml",r#"<workbook xmlns:r="urn:test"><sheets><sheet r:id="s"/></sheets></workbook>"#.to_owned()),
            ("xl/_rels/workbook.xml.rels",r#"<Relationships><Relationship Id="s" Type="urn:test/worksheet" Target="/xl/worksheets/demo.xml"/><Relationship Id="styles" Type="urn:test/styles" Target="styles.xml"/></Relationships>"#.to_owned()),
            ("xl/sharedStrings.xml",format!("<sst><si><t>{header}</t></si><si><r><t>demo_</t></r><r><t>007</t></r></si></sst>")),
            ("xl/styles.xml",r#"<styleSheet><numFmts count="1"><numFmt numFmtId="164" formatCode="000000"/></numFmts><cellXfs count="2"><xf numFmtId="0"/><xf numFmtId="164" applyNumberFormat="1"/></cellXfs></styleSheet>"#.to_owned()),
            ("xl/worksheets/demo.xml",format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"))
        ];
        for (name, content) in parts {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    };
    let rows = r#"
        <row><c r="A1" t="inlineStr"><is><t>工号</t></is></c><c r="B1" t="str"><v>姓名</v></c><c r="AA1" t="s"><v>0</v></c></row>
        <row><c r="A2"><v>111111</v></c><c r="B2" t="str"><v> 样例甲 </v></c><c r="AA2" t="s"><v>1</v></c></row>
        <row/><row><c r="AA4" t="inlineStr"><is><t> Demo2 </t></is></c></row>
        <row><c r="AA5" t="str"><v xml:space="preserve">   </v></c></row>
        <row><c r="AA6" s="1"/></row>
        <row><c r="AA7" t="str"><v> 000123 </v></c></row>"#;
    write("账号", rows);
    let local = || local_with(true, || Ok(root.path().to_owned()));
    let mut db = local().unwrap();
    add_to(&db, "legacy").unwrap();
    let preview = preview_from(&path, || check_center(true), local).unwrap();
    assert_eq!((preview.current_count(), preview.unique_count(), preview.added, preview.removed), (1, 3, 3, 1));
    preview.write(&mut db, true).unwrap();
    assert_eq!(list(&db).unwrap(), ["000123", "Demo2", "demo_007"]);
    assert_eq!(entries(&db).unwrap(), [
        entry("000123", None),
        entry("Demo2", None),
        entry("demo_007", Some("样例甲")),
    ]);
    // 已有账号再次增量导入时，也应从公司表格的「中文名」列更新姓名。
    write("账号", &rows.replace("姓名", "中文名").replace("样例甲", "样例乙"));
    preview_from(&path, || check_center(true), local)
        .unwrap()
        .write(&mut db, false)
        .unwrap();
    assert_eq!(entries(&db).unwrap()[2], entry("demo_007", Some("样例乙")));
    write("其他", rows);
    assert!(xlsx::read(&path).is_err());
    for cell in [
        r#"<c r="AA8" s="1"><v>123</v></c>"#,
        r#"<c r="AA8" t="n"><v>123</v></c>"#,
        r#"<c r="AA8" t="b"><v>1</v></c>"#,
        r#"<c r="AA8" t="e"><v>#N/A</v></c>"#,
        r#"<c r="AA8" t="d"><v>2026-12-16</v></c>"#,
        r#"<c r="AA8" t="str"><f>"123"</f><v>123</v></c>"#,
    ] {
        write("账号", &format!("{rows}<row>{cell}</row>"));
        assert!(xlsx::read(&path).unwrap_err().contains("第 8 行账号无效"));
    }

    write(
        "账号",
        r#"
        <row><c t="inlineStr"><is><t>工号</t></is></c><c r="Z1"/><c t="s"><v>0</v></c></row>
        <row><c r="Z2" t="n"><v>111111</v></c><c t="s"><v>1</v></c><c t="n"><v>222222</v></c></row>
        <row><c r="AB3"/><c t="n"><v>333333</v></c></row>
        <row><c t="str"><v>非账号</v></c><c r="AA4" t="inlineStr"><is><t>000123</t></is></c></row>"#,
    );
    assert_eq!(xlsx::read(&path).unwrap(), [entry("demo_007", None), entry("000123", None)]);
    write(
        "账号",
        r#"<row><c t="s"><v>0</v></c></row><row><c t="s"><v>1</v></c></row>"#,
    );
    assert_eq!(xlsx::read(&path).unwrap(), [entry("demo_007", None)]);
    for (cell, error) in [
        (r#"<c r="XFE2" t="str"><v>demo</v></c>"#, "无法解析工作簿"),
        (r#"<c r="2" t="str"><v>demo</v></c>"#, "无法解析工作簿"),
        (r#"<c r="AA2" t="s"><v>99</v></c>"#, "无法解析工作簿"),
    ] {
        write("账号", &format!(r#"<row><c r="AA1" t="s"><v>0</v></c></row><row>{cell}</row>"#));
        assert!(xlsx::read(&path).unwrap_err().contains(error));
    }
    write(
        "账号",
        r#"<row><c t="s"><v>0</v></c><c t="str"><v>账号</v></c></row>"#,
    );
    assert!(xlsx::read(&path).unwrap_err().contains("多个「账号」列"));
    write(
        "账号",
        r#"<row><c t="s"><v>0</v></c><c t="str"><v>姓名</v></c><c t="str"><v>姓名</v></c></row>"#,
    );
    assert!(xlsx::read(&path).unwrap_err().contains("多个「姓名」列"));
    std::fs::write(&path, "invalid").unwrap();
    assert!(xlsx::read(&path).unwrap_err().contains("无法解析工作簿"));
}

#[test]
fn valid_rejects_non_account_characters_and_empty() {
    for name in [
        "", " ", "bad name", "bad-name", "bad.name", "bad@x", "é", "账号",
    ] {
        assert!(!valid(name), "{name:?}");
    }
    for name in ["a", "A1_", "000123", "_"] {
        assert!(valid(name), "{name}");
    }
}

#[test]
fn add_and_remove_validate_and_report_duplicates() {
    let root = tempfile::tempdir().unwrap();
    let db = Connection::open(root.path().join("test.db")).unwrap();
    db.execute_batch(include_str!("../allowlist.sql")).unwrap();
    add_to(&db, " demo_1 ").unwrap();
    assert_eq!(lookup(&db, "demo_1").unwrap().as_deref(), Some("demo_1"));
    assert!(add_to(&db, "demo_1").is_err());
    assert!(add_to(&db, "bad name").is_err());
    assert!(add_to(&db, "").is_err());
    remove_from(&db, "demo_1").unwrap();
    assert_eq!(lookup(&db, "demo_1").unwrap(), None);
    assert!(remove_from(&db, "demo_1").is_err());
}

#[test]
fn non_center_cannot_mutate_accounts_and_reads_use_authoritative_source() {
    let root = tempfile::tempdir().unwrap();
    let local = || local_with(true, || Ok(root.path().to_owned()));
    let db = local().unwrap();
    add_to(&db, "Stored_1").unwrap();
    let err = local_with(false, || panic!("节点不应打开中心账本")).err().unwrap();
    assert!(err.contains("当前电脑不是中心节点"));
    let upload = root.path().join("missing.xlsx");
    let err = preview_from(&upload, || check_center(false), local).err().unwrap();
    assert!(err.contains("当前电脑不是中心节点"));
    assert_eq!(load_from(true, local, || Err("远端不可用".into())).unwrap(), ["Stored_1"]);
    assert_eq!(load_from(false, local, || Ok(vec!["Remote_2".into()])).unwrap(), ["Remote_2"]);
    assert_eq!(load_from(false, local, || Err("远端不可用".into())).unwrap_err(), "远端不可用");
}

#[test]
fn opening_allowlist_does_not_close_in_progress_requests() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sharing-usage.sqlite3");
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE attempts(completed INTEGER);
         INSERT INTO attempts VALUES (0);",
    ).unwrap();
    let db = local_with(true, || Ok(root.path().to_owned())).unwrap();
    add_to(&db, "Demo_1").unwrap();
    assert_eq!(list(&db).unwrap(), ["Demo_1"]);
    let open: i32 = db.query_row("SELECT completed FROM attempts", [], |row| row.get(0)).unwrap();
    assert_eq!(open, 0);
}
