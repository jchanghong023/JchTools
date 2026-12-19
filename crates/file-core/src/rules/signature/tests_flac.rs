use super::valid_flac;
use crate::control::Control;
use std::io::Cursor;

fn stream_info(
    minimum: u16,
    maximum: u16,
    rate: u32,
    depth: u8,
    channels: u8,
    samples: u64,
) -> Vec<u8> {
    let mut stream = b"fLaC\x80\0\0\x22".to_vec();
    stream.extend(minimum.to_be_bytes());
    stream.extend(maximum.to_be_bytes());
    stream.extend([0; 6]);
    let packed = (u64::from(rate) << 44)
        | (u64::from(channels - 1) << 41)
        | (u64::from(depth - 1) << 36)
        | samples;
    stream.extend(packed.to_be_bytes());
    stream.extend([0; 16]);
    stream
}

// Checksums are generated independently of the decoder so malformed structures still have
// valid checksums; rejecting them specifically requires checking the encoded audio layout.
fn checksum(bytes: &[u8], mut crc: u16, top: u16, polynomial: u16) -> u16 {
    for byte in bytes {
        crc ^= u16::from(*byte) * (top >> 7);
        for _ in 0..8 {
            crc = ((crc & (top - 1)) << 1) ^ if crc & top != 0 { polynomial } else { 0 };
        }
    }
    crc
}

fn frame(mut header: Vec<u8>, body: &[u8]) -> Vec<u8> {
    header.push(u8::try_from(checksum(&header, 0, 0x80, 7)).unwrap());
    header.extend(body);
    header.extend(checksum(&header, 0, 0x8000, 0x8005).to_be_bytes());
    header
}

fn block(number: u8, samples: u8, body: &[u8]) -> Vec<u8> {
    frame(vec![0xff, 0xf8, 0x69, 8, number, samples - 1], body)
}

fn classify(stream: Vec<u8>) -> bool {
    let length = u64::try_from(stream.len()).unwrap();
    valid_flac(&mut Cursor::new(stream), length, &Control::default()).unwrap_or(false)
}

#[test]
fn audio_stream_requires_consistent_metadata_and_frame_sequence() {
    let first = block(0, 16, &[0, 0, 0]);
    let last = block(1, 8, &[0, 0, 0]);
    let make = |total, frames: &[&[u8]]| {
        let mut stream = stream_info(16, 16, 44_100, 16, 1, total);
        stream.extend(frames.iter().flat_map(|bytes| bytes.iter().copied()));
        stream
    };
    assert!(classify(make(24, &[&first, &last])));
    assert!(
        classify(make(0, &[&first, &last])),
        "unknown total may be zero"
    );
    assert!(!classify(make(25, &[&first, &last])));
    assert!(!classify(make(
        24,
        &[&block(0, 8, &[0, 0, 0]), &block(1, 16, &[0, 0, 0])]
    )));
    assert!(
        !classify(make(32, &[&first, &first])),
        "duplicate frame number"
    );
    assert!(
        !classify(make(
            24,
            &[&first, &frame(vec![0xff, 0xf9, 0x69, 8, 16, 7], &[0, 0, 0])]
        )),
        "mixed blocking strategy"
    );
    for (minimum, maximum, rate, depth) in [
        (15, 16, 44_100, 16),
        (32, 16, 44_100, 16),
        (16, 16, 0, 16),
        (16, 16, 700_000, 16),
        (16, 16, 44_100, 3),
    ] {
        let mut stream = stream_info(minimum, maximum, rate, depth, 1, 16);
        stream.extend(&first);
        assert!(!classify(stream), "{minimum}, {maximum}, {rate}, {depth}");
    }
    let mut wrong_stream_info = make(16, &[&first]);
    wrong_stream_info[4] = 0x81;
    assert!(!classify(wrong_stream_info));
    for (kind, body, accepted) in [
        (1, &[0, 0][..], true),
        (2, b"ABCD", true),
        (2, b"ABC", false),
        (3, &[0; 18], true),
        (3, &[0; 17], false),
        (0, &[], false),
        (127, &[], false),
    ] {
        let mut stream = stream_info(16, 16, 44_100, 16, 1, 16);
        stream[4] = 0;
        stream.extend([0x80 | kind, 0, 0, u8::try_from(body.len()).unwrap()]);
        stream.extend(body);
        stream.extend(&first);
        assert_eq!(
            classify(stream),
            accepted,
            "metadata type {kind}, length {}",
            body.len()
        );
    }
    let mut stream = make(16, &[]);
    stream[4] = 0;
    stream.extend([0x81, 0, 0, 24]);
    assert!(!classify(stream), "metadata body must fit the file");
}

#[test]
fn sample_rate_block_size_and_channel_codes_must_agree_with_streaminfo() {
    for (code, rate) in [
        (0, 44_100),
        (1, 88_200),
        (2, 176_400),
        (3, 192_000),
        (4, 8_000),
        (5, 16_000),
        (6, 22_050),
        (7, 24_000),
        (8, 32_000),
        (9, 44_100),
        (10, 48_000),
        (11, 96_000),
        (12, 48_000),
        (13, 44_100),
        (14, 96_000),
        (15, 44_100),
    ] {
        let mut header = vec![0xff, 0xf8, 0x60 | code, 8, 0, 15];
        match code {
            12 => header.push(48),
            13 => header.extend(44_100u16.to_be_bytes()),
            14 => header.extend(9_600u16.to_be_bytes()),
            _ => {}
        }
        let mut stream = stream_info(16, 16, rate, 16, 1, 16);
        stream.extend(frame(header, &[0, 0, 0]));
        assert_eq!(classify(stream), code != 15, "rate code {code}");
    }
    for (code, samples) in [(0, 16), (1, 192), (2, 576), (7, 513), (8, 256)] {
        let mut header = vec![0xff, 0xf8, (code << 4) | 9, 8, 0];
        if code == 7 {
            header.extend(512u16.to_be_bytes());
        }
        let encoded = frame(header, &[0, 0, 0]);
        let mut stream = stream_info(16, samples, 44_100, 16, 1, u64::from(samples));
        stream.extend(&encoded);
        assert_eq!(classify(stream), code != 0, "block size code {code}");
        if samples > 16 {
            let mut stream = stream_info(16, samples - 1, 44_100, 16, 1, u64::from(samples));
            stream.extend(encoded);
            assert!(
                !classify(stream),
                "encoded block exceeds STREAMINFO maximum"
            );
        }
    }
    for (depth_code, depth, accepted) in [
        (0, 16, true),
        (1, 8, true),
        (2, 12, true),
        (3, 16, false),
        (4, 16, true),
        (5, 20, true),
        (6, 24, true),
        (7, 32, true),
        (6, 16, false),
    ] {
        let mut stream = stream_info(16, 16, 44_100, depth, 1, 16);
        let sample = vec![0; 1 + usize::from(depth).div_ceil(8)];
        stream.extend(frame(
            vec![0xff, 0xf8, 0x69, depth_code << 1, 0, 15],
            &sample,
        ));
        assert_eq!(
            classify(stream),
            accepted,
            "depth code {depth_code} at {depth} bits"
        );
    }
    for (assignment, channels, accepted) in [
        (0, 2, false),
        (1, 2, true),
        (8, 2, true),
        (9, 2, true),
        (10, 2, true),
        (11, 2, false),
    ] {
        let mut stream = stream_info(16, 16, 44_100, 16, channels, 16);
        let bytes = if assignment >= 8 { 7 } else { 6 };
        stream.extend(frame(
            vec![0xff, 0xf8, 0x69, (assignment << 4) | 8, 0, 15],
            &vec![0; bytes],
        ));
        assert_eq!(
            classify(stream),
            accepted,
            "channel assignment {assignment}"
        );
    }
}

#[test]
fn variable_block_positions_require_canonical_utf8_integers() {
    let mut prefix = stream_info(16, 128, 44_100, 16, 1, 144);
    prefix.extend(frame(vec![0xff, 0xf9, 0x69, 8, 0, 127], &[0, 0, 0]));
    for (number, accepted) in [
        (&[0xc2, 0x80][..], true),
        (&[0xe0, 0x82, 0x80], false),
        (&[0xc2, 0x40], false),
        (&[0xff], false),
        (&[0x80], false),
        (&[0x7f], false),
    ] {
        let mut header = vec![0xff, 0xf9, 0x69, 8];
        header.extend(number);
        header.push(15);
        let mut stream = prefix.clone();
        stream.extend(frame(header, &[0, 0, 0]));
        assert_eq!(classify(stream), accepted, "{number:x?}");
    }
}

fn packed(fields: &[(u64, u8)]) -> Vec<u8> {
    let mut result = Vec::new();
    let mut pos = 0usize;
    for &(value, width) in fields {
        for bit in (0..width).rev() {
            if pos % 8 == 0 {
                result.push(0u8);
            }
            *result.last_mut().unwrap() |= u8::from((value >> bit) & 1 != 0) << (7 - pos % 8);
            pos += 1;
        }
    }
    result
}

#[test]
fn subframes_validate_predictors_wasted_bits_and_rice_partitions() {
    let classify_body = |body: &[u8], samples| {
        let mut stream = stream_info(16, 32, 44_100, 16, 1, u64::from(samples));
        stream.extend(block(0, samples, body));
        classify(stream)
    };
    assert!(
        classify_body(&[&[2][..], &[0; 32]].concat(), 16),
        "verbatim samples"
    );
    assert!(
        classify_body(&packed(&[(1, 8), (1, 1), (0, 15)]), 16),
        "one wasted bit"
    );
    assert!(
        !classify_body(&packed(&[(1, 8), (1, 16), (0, 8)]), 16),
        "no sample bits left"
    );
    assert!(
        !classify_body(&[1, 0, 0, 0], 16),
        "unterminated wasted-bit unary field"
    );
    assert!(!classify_body(&[4, 0, 0], 16), "reserved subframe type");
    assert!(
        !classify_body(&[126, 0, 0], 16),
        "predictor order exceeds samples"
    );
    assert!(
        !classify_body(&packed(&[(64, 8), (0, 16), (15, 4)]), 16),
        "invalid LPC precision"
    );
    // LPC order one with warm-up sample, a two-bit coefficient and two Rice2 partitions.
    // The first partition uses Rice with nonzero remainder width; the second uses escape coding.
    let mut lpc = vec![
        (64, 8),
        (0, 16),
        (1, 4),
        (0, 5),
        (1, 2),
        (1, 2),
        (1, 4),
        (1, 5),
    ];
    lpc.extend([(2, 2); 7]);
    lpc.extend([(31, 5), (3, 5), (0, 24)]);
    assert!(classify_body(&packed(&lpc), 16));
    let mut padding = packed(&lpc);
    *padding.last_mut().unwrap() |= 1;
    assert!(
        !classify_body(&padding, 16),
        "nonzero byte-alignment padding"
    );
    assert!(
        !classify_body(&packed(&[(16, 8), (2, 2), (0, 4)]), 16),
        "reserved residual coding method"
    );
    assert!(
        !classify_body(&packed(&[(16, 8), (0, 2), (1, 4)]), 17),
        "uneven residual partitions"
    );
    assert!(
        !classify_body(&packed(&[(24, 8), (0, 64), (0, 2), (3, 4)]), 16),
        "partition too small for warm-up samples"
    );
    assert!(
        !classify_body(&packed(&[(16, 8), (1, 2), (0, 4), (30, 5), (1, 5)]), 16),
        "Rice residual over signed-32-bit range"
    );
}

#[test]
fn checksum_truncation_and_cancellation_do_not_authorize_flac() {
    let mut stream = stream_info(16, 16, 44_100, 16, 1, 16);
    let offset = stream.len();
    stream.extend(block(0, 16, &[0, 0, 0]));
    let length = u64::try_from(stream.len()).unwrap();
    for index in [offset, offset + 3, offset + 6, stream.len() - 1] {
        let mut corrupted = stream.clone();
        corrupted[index] ^= 1;
        assert!(!classify(corrupted), "corruption at {index}");
    }
    assert!(!classify(stream[..stream.len() - 1].to_vec()));
    let control = Control::default();
    control.cancel();
    let error = valid_flac(&mut Cursor::new(stream), length, &control).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
}
