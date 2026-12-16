use super::*;
use std::io::Write;

// CS-11/19：保留文本前导零，默认增量，校验过期预览与事务回滚。
#[test]
fn account_import_is_atomic_case_insensitive_and_persistent() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("test.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../allowlist.sql")).unwrap();
    assert_eq!(lookup(&db, "demo_a").unwrap(), None);
    assert!(Preview::build(vec![], vec![]).is_err());
    assert!(Preview::build(vec![], vec!["bad name".into()]).is_err());
    let initial = Preview::build(
        vec![],
        vec!["Demo_A".into(), "demo_a".into(), "0001".into()],
    )
    .unwrap();
    assert_eq!((initial.duplicates, initial.added), (1, 2));
    initial.write(&mut db, false).unwrap();
    assert_eq!(lookup(&db, "DEMO_A").unwrap().as_deref(), Some("demo_a"));
    let preview = |db: &Connection| {
        Preview::build(list(db).unwrap(), vec!["DEMO_A".into(), "sample_b".into()]).unwrap()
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

// CS-19：虚构工作簿，账号列不固定，混合富文本、共享字符串、空行及普通字符串。
#[test]
fn imports_only_account_column_from_workbook() {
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
        <row><c r="A1" t="inlineStr"><is><t>工号</t></is></c><c r="AA1" t="s"><v>0</v></c></row>
        <row><c r="A2"><v>111111</v></c><c r="AA2" t="s"><v>1</v></c></row>
        <row/><row><c r="AA4" t="inlineStr"><is><t> Demo2 </t></is></c></row>
        <row><c r="AA5" t="str"><v xml:space="preserve">   </v></c></row>
        <row><c r="AA6" s="1"/></row>
        <row><c r="AA7" t="str"><v> 000123 </v></c></row>"#;
    write("账号", rows);
    assert_eq!(xlsx::read(&path).unwrap(), ["demo_007", "Demo2", "000123"]);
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
    assert_eq!(xlsx::read(&path).unwrap(), ["demo_007", "000123"]);
    write(
        "账号",
        r#"<row><c t="s"><v>0</v></c></row><row><c t="s"><v>1</v></c></row>"#,
    );
    assert_eq!(xlsx::read(&path).unwrap(), ["demo_007"]);
    std::fs::write(&path, "invalid").unwrap();
    assert!(xlsx::read(&path).is_err());
}
