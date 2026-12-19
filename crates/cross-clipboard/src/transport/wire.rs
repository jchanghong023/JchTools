//! v2：魔数、项数，随后按顺序记录类型、原始字节数、文件名（仅文件项）与原始内容。
//! 数值为小端，文件名为 UTF-8；元数据单独限长，不占用内容额度。
use super::{Item, LIMIT, REMOTE_TOO_LARGE, TOO_LARGE};

#[cfg(test)]
mod tests;
use std::{io, io::Write, str, sync::Arc};

const MAGIC: &[u8; 8] = b"JCHCLIP2";
const MAX_ITEMS: usize = 4096;
const MAX_NAME: usize = 1024;
const TEXT: u8 = 1;
const IMAGE: u8 = 2;
const FILE: u8 = 3;

pub(super) const MAX_BLOB: usize = MAGIC.len() + 2 + MAX_ITEMS * (7 + MAX_NAME) + LIMIT;
pub(super) const BAD_WIRE: &str = "远端内容格式无效，未写入剪贴板。";

pub(super) fn validate(items: &[Arc<Item>]) -> Result<(), &'static str> {
    if items.is_empty() {
        return Err("内容为空，请添加内容后再发送。");
    }
    if items.len() > MAX_ITEMS {
        return Err("内容项过多，最多能发送 4096 项。");
    }
    let mut remaining = LIMIT;
    for item in items {
        remaining = remaining.checked_sub(item.len()).ok_or(TOO_LARGE)?;
        match item.as_ref() {
            Item::Text(text) if text.is_empty() => return Err("不能发送空文字。"),
            Item::Image(data) if data.is_empty() => return Err("不能发送空图片。"),
            Item::File(name, _) if !valid_name(name) => return Err("文件名无效或过长。"),
            _ => {}
        }
    }
    Ok(())
}

// 生产调用者在开始 Git 操作前已验证长度、数量和文件名。
pub(super) fn write(mut out: impl Write, items: &[Arc<Item>]) -> io::Result<()> {
    let too_long = |error| io::Error::new(io::ErrorKind::InvalidInput, error);
    out.write_all(MAGIC)?;
    out.write_all(&u16::try_from(items.len()).map_err(too_long)?.to_le_bytes())?;
    for item in items {
        let (kind, bytes) = match item.as_ref() {
            Item::Text(text) => (TEXT, text.as_bytes()),
            Item::Image(data) => (IMAGE, data.as_slice()),
            Item::File(_, data) => (FILE, data.as_slice()),
        };
        out.write_all(&[kind])?;
        out.write_all(&u32::try_from(bytes.len()).map_err(too_long)?.to_le_bytes())?;
        if let Item::File(name, _) = item.as_ref() {
            out.write_all(&u16::try_from(name.len()).map_err(too_long)?.to_le_bytes())?;
            out.write_all(name.as_bytes())?;
        }
        out.write_all(bytes)?;
    }
    Ok(())
}

pub(super) fn read(raw: &[u8]) -> Result<Vec<Item>, &'static str> {
    let mut data = raw.strip_prefix(MAGIC).ok_or(BAD_WIRE)?;
    let count = usize::from(u16::from_le_bytes(*take_chunk(&mut data)?));
    if !(1..=MAX_ITEMS).contains(&count) {
        return Err(BAD_WIRE);
    }

    let mut items = Vec::with_capacity(count);
    let mut remaining = LIMIT;
    for _ in 0..count {
        let [kind] = *take_chunk(&mut data)?;
        let size = u32::from_le_bytes(*take_chunk(&mut data)?) as usize;
        remaining = remaining.checked_sub(size).ok_or(REMOTE_TOO_LARGE)?;
        let name = if kind == FILE {
            let len = usize::from(u16::from_le_bytes(*take_chunk(&mut data)?));
            if len > MAX_NAME {
                return Err(BAD_WIRE);
            }
            let name = str::from_utf8(take(&mut data, len)?).map_err(|_| BAD_WIRE)?;
            if !valid_name(name) {
                return Err(BAD_WIRE);
            }
            name
        } else {
            ""
        };
        let bytes = take(&mut data, size)?;
        let item = match kind {
            TEXT if size != 0 => {
                Item::Text(str::from_utf8(bytes).map_err(|_| BAD_WIRE)?.to_owned())
            }
            IMAGE if size != 0 => Item::Image(bytes.to_vec()),
            FILE => Item::File(name.to_owned(), bytes.to_vec()),
            _ => return Err(BAD_WIRE),
        };
        items.push(item);
    }
    if !data.is_empty() {
        return Err(BAD_WIRE);
    }
    Ok(items)
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a [u8], &'static str> {
    let (prefix, rest) = data.split_at_checked(len).ok_or(BAD_WIRE)?;
    *data = rest;
    Ok(prefix)
}

fn take_chunk<'a, const N: usize>(data: &mut &'a [u8]) -> Result<&'a [u8; N], &'static str> {
    let (prefix, rest) = data.split_first_chunk().ok_or(BAD_WIRE)?;
    *data = rest;
    Ok(prefix)
}

fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME && Item::valid_name(name)
}
