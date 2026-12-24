use super::*;
use std::io::Write;

const SHEETS: &str = r#"<workbook xmlns:r="urn:test"><sheet r:id="a"/><sheet r:id="b"/></workbook>"#;
const ROWS: &str = r#"<worksheet><sheetData><row><c t="str"><v>账号</v></c></row><row><c t="inlineStr"><is><t>0001</t><rPh><t>ignored</t></rPh></is></c></row></sheetData></worksheet>"#;
const ONE_SHEET: &str = r#"<workbook xmlns:r="urn:test"><sheet r:id="a"/></workbook>"#;
const LOCAL: &str = r#"<Relationship Id="a" Type="test/worksheet" Target="worksheets/local.xml"/>"#;

fn book(path: &Path, sheets: &str, relationships: &str) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    let rels = format!("<Relationships>{relationships}</Relationships>");
    for (name, text) in [
        ("xl/workbook.xml", sheets),
        ("xl/_rels/workbook.xml.rels", rels.as_str()),
        ("xl/worksheets/local.xml", ROWS),
        ("xl/worksheets/second.xml", ROWS),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn rejects_oversized_files_and_accumulated_uncompressed_parts() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("accounts.XLSX");
    assert_eq!(read(&root.path().join("accounts.xls")).unwrap_err(), "请选择 .xlsx 文件。");
    assert_eq!(read(&path).unwrap_err(), "无法打开文件，请检查路径和读取权限。");
    book(&path, ONE_SHEET, LOCAL);
    assert_eq!(read(&path).unwrap(), [Entry { account: "0001".into(), name: None }]);
    let physical_size = File::open(&path).unwrap().metadata().unwrap().len();
    assert_eq!(read_with_limits(&path, physical_size - 1, u64::MAX - 1).unwrap_err(), LIMIT);
    let two_parts = (ONE_SHEET.len() + LOCAL.len() + "<Relationships></Relationships>".len()) as u64;
    assert_eq!(read_with_limits(&path, physical_size, two_parts + ROWS.len() as u64 - 1).unwrap_err(), LIMIT);
    assert_eq!(read_with_limits(&path, physical_size, two_parts + ROWS.len() as u64).unwrap(), [Entry { account: "0001".into(), name: None }]);
}

#[test]
fn workbook_cannot_select_an_external_sheet_or_choose_between_two_account_lists() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("accounts.xlsx");
    for (second, error) in [
        (r#"<Relationship Id="b" Type="test/worksheet" Target="worksheets/second.xml"/>"#, AMBIGUOUS),
        (r#"<Relationship Id="b" Type="test/worksheet" Target="worksheets/second.xml" TargetMode="External"/>"#, BAD),
        (r#"<Relationship Id="b" Type="test/worksheet"/>"#, BAD),
        (r#"<Relationship Id="b" Type="test/worksheet" Target="missing.xml"/>"#, BAD),
    ] {
        book(&path, SHEETS, &format!("{LOCAL}{second}"));
        assert_eq!(read(&path).unwrap_err(), error);
    }
    let chart = r#"<Relationship Id="b" Type="test/chartsheet" Target="missing.xml"/>"#;
    book(&path, SHEETS, &format!("{LOCAL}{chart}"));
    assert_eq!(read(&path).unwrap(), [Entry { account: "0001".into(), name: None }]);
}
