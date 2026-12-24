//! 只在本机内存读取工作簿的 XML 部件，不展开到磁盘、不执行公式或外部链接。
use super::{Entry, Result};
use roxmltree::{Document, Node, ParsingOptions};
use std::{borrow::Cow, fs::File, io::Read, path::Path};
use zip::ZipArchive;

#[cfg(test)]
mod tests;

const BAD: &str = "无法解析工作簿，请使用未加密的 .xlsx 文件。";
const LIMIT: &str = "工作簿过大，请仅保留名单工作表后重试。";
const AMBIGUOUS: &str = "找到多个「账号」列，请仅保留一张名单和一个账号列。";

struct Book {
    archive: ZipArchive<File>,
    remaining: u64,
}

impl Book {
    fn xml(&mut self, path: &str) -> Result<String> {
        let part = self.archive.by_name(path).map_err(|_| BAD)?;
        if part.size() > self.remaining {
            return Err(LIMIT.into());
        }
        let mut text = String::new();
        let size = part
            .take(self.remaining + 1)
            .read_to_string(&mut text)
            .map_err(|_| BAD)?;
        self.remaining = self.remaining.checked_sub(size as u64).ok_or(LIMIT)?;
        Ok(text)
    }
}

fn parse(text: &str) -> Result<Document<'_>> {
    Document::parse_with_options(
        text,
        ParsingOptions {
            nodes_limit: 2_000_000,
            ..Default::default()
        },
    )
    .map_err(|_| BAD.into())
}

fn rich_text(node: Node<'_, '_>) -> String {
    node.descendants()
        .filter(|n| n.has_tag_name("t") && !n.ancestors().any(|p| p.has_tag_name("rPh")))
        .filter_map(|n| n.text())
        .collect()
}

fn text<'a>(cell: Node<'a, '_>, strings: &'a [String]) -> Result<Option<Cow<'a, str>>> {
    if cell.children().any(|n| n.has_tag_name("f")) {
        return Ok(None);
    }
    let value = || {
        cell.children()
            .find(|n| n.has_tag_name("v"))
            .and_then(|n| n.text())
            .unwrap_or_default()
    };
    let text = match cell.attribute("t") {
        Some("s") => {
            let index = value().parse::<usize>().map_err(|_| BAD)?;
            Cow::Borrowed(strings.get(index).ok_or(BAD)?.as_str())
        }
        Some("inlineStr") => Cow::Owned(rich_text(cell)),
        Some("str") => Cow::Borrowed(value()),
        // 数值不等于 Excel 显示的文本；只允许空的数值单元格。
        None | Some("n") if value().trim().is_empty() => Cow::Borrowed(""),
        _ => return Ok(None),
    };
    Ok(Some(text))
}

fn column(cell: Node<'_, '_>, previous: usize) -> Result<usize> {
    const MAX: usize = 16_384;
    let Some(addr) = cell.attribute("r") else {
        return (previous < MAX).then_some(previous + 1).ok_or(BAD.into());
    };
    let mut index = 0;
    for b in addr.bytes().take_while(u8::is_ascii_uppercase) {
        index = index * 26 + usize::from(b - b'A') + 1;
        if index > MAX {
            return Err(BAD.into());
        }
    }
    if index == 0 {
        return Err(BAD.into());
    }
    Ok(index)
}

fn sheet(xml: &str, strings: &[String]) -> Result<Option<Vec<Entry>>> {
    let doc = parse(xml)?;
    let data = doc
        .descendants()
        .find(|n| n.has_tag_name("sheetData"))
        .ok_or(BAD)?;
    let mut key = None;
    let mut name_column = None;
    let mut entries = Vec::new();
    for (i, row) in data
        .children()
        .filter(|n| n.has_tag_name("row"))
        .enumerate()
    {
        let account_column = key;
        let mut previous = 0;
        let mut account = None;
        let mut name = None;
        let mut name_header = None;
        let mut duplicate_name_column = false;
        for c in row.children().filter(|n| n.has_tag_name("c")) {
            previous = column(c, previous)?;
            if account_column.is_none() {
                match text(c, strings)?.as_deref().map(str::trim) {
                    Some("账号") if key.replace(previous).is_some() => {
                        return Err(AMBIGUOUS.into());
                    }
                    Some("中文名" | "姓名") => {
                        duplicate_name_column |= name_header.replace(previous).is_some();
                    }
                    _ => {}
                }
                continue;
            }
            if account_column == Some(previous) {
                let value = text(c, strings)?;
                let value = value
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| account.is_none() && (s.is_empty() || super::valid(s)))
                    .ok_or_else(|| {
                        format!(
                            "第 {} 行账号无效，请使用纯文本账号。",
                            row.attribute("r")
                                .and_then(|r| r.parse().ok())
                                .unwrap_or(i + 1)
                        )
                    })?;
                account = Some(value.to_owned());
            } else if name_column == Some(previous) {
                name = text(c, strings)?
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
        }
        if account_column.is_none() && key.is_some() {
            if duplicate_name_column {
                return Err("找到多个「姓名」列（含「中文名」），请只保留其中一列。".into());
            }
            name_column = name_header;
        }
        if let Some(account) = account.filter(|s| !s.is_empty()) {
            entries.push(Entry { account, name });
        }
    }
    Ok(key.map(|_| entries))
}

pub(super) fn read(path: &Path) -> Result<Vec<Entry>> {
    read_with_limits(path, 32 * 1024 * 1024, 64 * 1024 * 1024)
}

fn read_with_limits(path: &Path, file_limit: u64, xml_limit: u64) -> Result<Vec<Entry>> {
    if !path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("xlsx"))
    {
        return Err("请选择 .xlsx 文件。".into());
    }
    let file = File::open(path).map_err(|_| "无法打开文件，请检查路径和读取权限。")?;
    if file.metadata().map_err(|_| BAD)?.len() > file_limit {
        return Err(LIMIT.into());
    }
    let mut book = Book {
        archive: ZipArchive::new(file).map_err(|_| BAD)?,
        remaining: xml_limit,
    };
    let shared = if book
        .archive
        .index_for_name("xl/sharedStrings.xml")
        .is_some()
    {
        let xml = book.xml("xl/sharedStrings.xml")?;
        parse(&xml)?
            .root_element()
            .children()
            .filter(|n| n.has_tag_name("si"))
            .map(rich_text)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let workbook = book.xml("xl/workbook.xml")?;
    let rels = book.xml("xl/_rels/workbook.xml.rels")?;
    let relationships = parse(&rels)?;
    let mut result = None;
    for tab in parse(&workbook)?
        .descendants()
        .filter(|n| n.has_tag_name("sheet"))
    {
        let id = tab
            .attributes()
            .find(|a| a.name() == "id")
            .ok_or(BAD)?
            .value();
        let rel = relationships
            .descendants()
            .find(|n| n.has_tag_name("Relationship") && n.attribute("Id") == Some(id))
            .ok_or(BAD)?;
        if !rel
            .attribute("Type")
            .is_some_and(|t| t.ends_with("/worksheet"))
        {
            continue;
        }
        if rel.attribute("TargetMode") == Some("External") {
            return Err(BAD.into());
        }
        let target = rel.attribute("Target").ok_or(BAD)?;
        let path = format!("xl/{}", target.strip_prefix("/xl/").unwrap_or(target));
        if let Some(names) = sheet(&book.xml(&path)?, &shared)? {
            if result.replace(names).is_some() {
                return Err(AMBIGUOUS.into());
            }
        }
    }
    result.ok_or_else(|| "未找到「账号」列，请检查表头。".into())
}
