#![allow(clippy::unwrap_used)]

use super::*;
use std::sync::Arc;

fn arc(item: Item) -> Arc<Item> {
    Arc::new(item)
}

fn encoded(items: &[Arc<Item>]) -> Vec<u8> {
    let mut out = Vec::new();
    write(&mut out, items).unwrap();
    out
}

fn blob(items: &[Item], count: u16) -> Vec<u8> {
    // 手工组装帧以便注入非法字段；合法编码仍走 write 后篡改副本。
    let arcs: Vec<Arc<Item>> = items.iter().cloned().map(Arc::new).collect();
    let mut out = encoded(&arcs);
    out[MAGIC.len()..MAGIC.len() + 2].copy_from_slice(&count.to_le_bytes());
    out
}

#[test]
fn round_trip_preserves_order_binary_and_empty_file() {
    let items = vec![
        arc(Item::Text("前言\r\n𠮷\0尾".into())),
        arc(Item::Image(vec![0x89, 0x50, 0])),
        arc(Item::File("数据.bin".into(), (0..=255).collect())),
        arc(Item::File("空文件.txt".into(), Vec::new())),
        arc(Item::Text("尾声\n".into())),
    ];
    let raw = encoded(&items);
    assert!(raw.starts_with(MAGIC));
    let decoded = read(&raw).unwrap();
    assert_eq!(
        decoded.as_slice(),
        &items
            .iter()
            .map(|item| (**item).clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn round_trip_at_exactly_one_mib_of_raw_content() {
    let items = vec![
        arc(Item::Text("x".repeat(10))),
        arc(Item::File("big.bin".into(), vec![7u8; LIMIT - 10])),
    ];
    assert_eq!(validate(&items), Ok(()));
    assert_eq!(read(&encoded(&items)).unwrap().len(), 2);
}

#[test]
fn validate_rejects_empty_oversized_and_blank_items() {
    assert_eq!(validate(&[]).unwrap_err(), "内容为空，请添加内容后再发送。");
    assert_eq!(
        validate(&[arc(Item::Text(String::new()))]).unwrap_err(),
        "不能发送空文字。"
    );
    assert_eq!(
        validate(&[arc(Item::Image(Vec::new()))]).unwrap_err(),
        "不能发送空图片。"
    );
    assert_eq!(
        validate(&[arc(Item::File("../escape.txt".into(), vec![1]))]).unwrap_err(),
        "文件名无效或过长。"
    );
    assert_eq!(
        validate(&[arc(Item::File("a".repeat(1025), vec![1]))]).unwrap_err(),
        "文件名无效或过长。"
    );
    // 空文件本身合法，文件名过长才是拒绝原因。
    assert_eq!(
        validate(&[arc(Item::File("a.txt".into(), Vec::new()))]),
        Ok(())
    );
    assert_eq!(
        validate(&[
            arc(Item::Text("x".repeat(LIMIT / 2 + 1))),
            arc(Item::File("b.bin".into(), vec![0u8; LIMIT / 2])),
        ])
        .unwrap_err(),
        TOO_LARGE
    );
}

#[test]
fn validate_rejects_more_than_max_items_before_summing() {
    let items: Vec<Arc<Item>> = (0..=MAX_ITEMS)
        .map(|_| arc(Item::Text("x".into())))
        .collect();
    assert_eq!(
        validate(&items).unwrap_err(),
        "内容项过多，最多能发送 4096 项。"
    );
    let at_limit: Vec<Arc<Item>> = (0..MAX_ITEMS)
        .map(|_| arc(Item::File("f".into(), Vec::new())))
        .collect();
    assert_eq!(validate(&at_limit), Ok(()));
}

#[test]
fn write_reports_invalid_input_when_count_overflows_u16() {
    let items: Vec<Arc<Item>> = (0..=u16::MAX)
        .map(|_| arc(Item::Text("x".into())))
        .collect();
    let mut out = Vec::new();
    let error = write(&mut out, &items).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn read_rejects_bad_magic_truncated_count_and_bad_counts() {
    assert_eq!(read(b"").unwrap_err(), BAD_WIRE);
    assert_eq!(read(b"JCHCLIP1xxxx").unwrap_err(), BAD_WIRE);
    assert_eq!(read(MAGIC).unwrap_err(), BAD_WIRE);
    assert_eq!(
        read(&[MAGIC.as_slice(), &[1]].concat()).unwrap_err(),
        BAD_WIRE
    );

    let one = [Item::Text("文字".into())];
    assert_eq!(read(&blob(&one, 0)).unwrap_err(), BAD_WIRE);
    assert_eq!(
        read(&blob(&one, MAX_ITEMS as u16 + 1)).unwrap_err(),
        BAD_WIRE
    );
    // 计数大于实际项数时后续读取必然截断。
    assert_eq!(read(&blob(&one, 2)).unwrap_err(), BAD_WIRE);
}

#[test]
fn read_rejects_unknown_kind_zero_text_and_zero_image() {
    let mut raw = encoded(&[arc(Item::Text("x".into()))]);
    raw[MAGIC.len() + 2] = 99;
    assert_eq!(read(&raw).unwrap_err(), BAD_WIRE);

    // 手工帧：1 项空文字 / 空图片。
    let frame = |kind: u8| {
        let mut out = MAGIC.to_vec();
        out.extend(1u16.to_le_bytes());
        out.push(kind);
        out.extend(0u32.to_le_bytes());
        out
    };
    assert_eq!(read(&frame(TEXT)).unwrap_err(), BAD_WIRE);
    assert_eq!(read(&frame(IMAGE)).unwrap_err(), BAD_WIRE);
    // 空文件合法。
    let mut file_frame = MAGIC.to_vec();
    file_frame.extend(1u16.to_le_bytes());
    file_frame.push(FILE);
    file_frame.extend(0u32.to_le_bytes());
    file_frame.extend(1u16.to_le_bytes());
    file_frame.push(b'a');
    assert_eq!(
        read(&file_frame).unwrap(),
        [Item::File("a".into(), Vec::new())]
    );
}

#[test]
fn read_rejects_non_utf8_text_bad_names_and_truncation() {
    // 非 UTF-8 文字。
    let mut raw = MAGIC.to_vec();
    raw.extend(1u16.to_le_bytes());
    raw.push(TEXT);
    raw.extend(1u32.to_le_bytes());
    raw.push(0xff);
    assert_eq!(read(&raw).unwrap_err(), BAD_WIRE);

    // 路径型文件名。
    let raw = encoded(&[arc(Item::File("../x.txt".into(), vec![1]))]);
    assert_eq!(read(&raw).unwrap_err(), BAD_WIRE);
    // 保留名。
    let raw = encoded(&[arc(Item::File("CON".into(), vec![1]))]);
    assert_eq!(read(&raw).unwrap_err(), BAD_WIRE);
    // 文件名长度声明超出上限。
    let mut raw = MAGIC.to_vec();
    raw.extend(1u16.to_le_bytes());
    raw.push(FILE);
    raw.extend(1u32.to_le_bytes());
    raw.extend(((MAX_NAME + 1) as u16).to_le_bytes());
    raw.extend_from_slice(b"a");
    assert_eq!(read(&raw).unwrap_err(), BAD_WIRE);
    // 文件名不是 UTF-8。
    let mut raw = MAGIC.to_vec();
    raw.extend(1u16.to_le_bytes());
    raw.push(FILE);
    raw.extend(1u32.to_le_bytes());
    raw.extend(1u16.to_le_bytes());
    raw.push(0xff);
    raw.push(1);
    assert_eq!(read(&raw).unwrap_err(), BAD_WIRE);

    // 截断的正文与尾随字节都被拒绝。
    let raw = encoded(&[arc(Item::Text("hello".into()))]);
    assert_eq!(read(&raw[..raw.len() - 1]).unwrap_err(), BAD_WIRE);
    let mut trailing = raw.clone();
    trailing.push(0);
    assert_eq!(read(&trailing).unwrap_err(), BAD_WIRE);
    // 截断在文件名中。
    let raw = encoded(&[arc(Item::File("name.txt".into(), vec![1, 2]))]);
    let cut = MAGIC.len() + 2 + 1 + 4 + 2 + 3;
    assert_eq!(read(&raw[..cut]).unwrap_err(), BAD_WIRE);
}

#[test]
fn read_reports_remote_too_large_by_declared_sizes() {
    let mut raw = MAGIC.to_vec();
    raw.extend(1u16.to_le_bytes());
    raw.push(FILE);
    raw.extend(((LIMIT + 1) as u32).to_le_bytes());
    raw.extend(1u16.to_le_bytes());
    raw.push(b'a');
    assert_eq!(read(&raw).unwrap_err(), REMOTE_TOO_LARGE);

    // 两项各自未超限、合计超限：第二项声明处即拒绝。
    let mut raw = MAGIC.to_vec();
    raw.extend(2u16.to_le_bytes());
    for _ in 0..2 {
        raw.push(IMAGE);
        raw.extend(((LIMIT / 2 + 1) as u32).to_le_bytes());
        raw.extend(vec![0u8; LIMIT / 2 + 1]);
    }
    assert_eq!(read(&raw).unwrap_err(), REMOTE_TOO_LARGE);
}

#[test]
fn valid_name_helper_applies_length_and_reserved_rules() {
    assert!(valid_name("a".repeat(1024).as_str()));
    assert!(!valid_name("a".repeat(1025).as_str()));
    assert!(!valid_name("NUL"));
    assert!(valid_name("ok.txt"));
}
