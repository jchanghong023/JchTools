use super::super::super::test_stream::MemStream;
use super::*;
use std::io::Cursor;

#[test]
fn upgrade_checks_key_version_and_connection_tokens() {
    let valid = [
        httparse::Header { name: "Upgrade", value: b"WebSocket" },
        httparse::Header { name: "Connection", value: b"keep-alive, UpGrAdE" },
        httparse::Header { name: "Sec-WebSocket-Version", value: b"13" },
        httparse::Header { name: "Sec-WebSocket-Key", value: b"dGhlIHNhbXBsZSBub25jZQ==" },
        httparse::Header { name: CATALOG_HEADER, value: b"1" },
    ];
    let (mut peer, socket) = MemStream::pair();
    let ws = server(socket, &valid).unwrap();
    let bytes = read_headers(&mut peer, Instant::now() + HANDSHAKE).unwrap();
    let response = String::from_utf8(bytes).unwrap();
    assert!(ws.catalogs());
    assert!(response.starts_with("HTTP/1.1 101 "));
    assert!(response.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"));
    for (index, bytes) in [(0, &b"websocket2"[..]), (1, &b"not-upgrade"[..]), (2, &b"12"[..]), (3, &b"AAAA"[..])] {
        let mut invalid = valid;
        invalid[index].value = bytes;
        let (mut peer, socket) = MemStream::pair();
        assert_eq!(server(socket, &invalid).err(), Some(Fault::Broken));
        let mut reply = String::new();
        peer.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 400 "));
    }
}

#[test]
fn cancelled_upgrade_does_not_send_a_login_or_wait_for_the_peer() {
    use std::cell::Cell;

    let (socket, mut peer) = MemStream::pair();
    assert_eq!(
        client(socket, "center.invalid", "synthetic-user", true, &|| true).err(),
        Some(Fault::Cancelled)
    );
    let mut request = Vec::new();
    peer.read_to_end(&mut request).unwrap();
    assert!(request.is_empty());

    let (socket, mut peer) = MemStream::pair();
    let mut request = Vec::new();
    peer.set_nonblocking(true).unwrap();
    let received = Cell::new(false);
    let cancel = || {
        if received.get() {
            return true;
        }
        let mut bytes = [0; 1024];
        if let Ok(size) = peer.peek(&mut bytes) {
            if size > 0 {
                received.set(true);
            }
        }
        false
    };
    assert_eq!(
        client(socket, "center.invalid", "synthetic-user", true, &cancel).err(),
        Some(Fault::Cancelled)
    );
    peer.read_to_end(&mut request).unwrap();
    assert!(String::from_utf8(request).unwrap().contains(LOGIN_HEADER));
}

#[test]
fn client_rejects_non_upgrades_and_bad_accept_values() {
    for reply in [
        "HTTP/1.1 200 OK\r\n\r\n",
        "HTTP/1.0 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\n\r\n",
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Accept: invalid\r\n\r\n",
        "not http\r\n\r\n",
    ] {
        let (mut peer, socket) = MemStream::pair();
        peer.write_all(reply.as_bytes()).unwrap();
        assert_eq!(client(socket, "node.invalid", "", true, &|| false).err(), Some(Fault::Broken));
    }
    assert_eq!(
        read_headers(&mut Cursor::new(vec![b'x'; MAX_HEADERS]), Instant::now() + HANDSHAKE),
        Err(Fault::Broken)
    );
    assert_eq!(
        read_headers(&mut Cursor::new(b"HTTP/1.1 101"), Instant::now() + HANDSHAKE),
        Err(Fault::Offline)
    );
}

fn masked_frame(peer: &mut MemStream, opcode: u8, payload: &[u8]) {
    let mask = [1, 77, 29, 255];
    peer.write_all(&[opcode, 128 | u8::try_from(payload.len()).unwrap()]).unwrap();
    peer.write_all(&mask).unwrap();
    for (index, byte) in payload.iter().enumerate() {
        peer.write_all(&[byte ^ mask[index % 4]]).unwrap();
    }
}

#[test]
fn partial_masked_fragment_survives_control_frames_before_final_json() {
    let (mut peer, socket) = MemStream::pair();
    peer.set_read_timeout(Some(HANDSHAKE)).unwrap();
    let mut ws = WebSocket::new(socket, false, false).unwrap();
    peer.write_all(&[BINARY]).unwrap();
    assert!(ws.recv::<String>().unwrap().is_none());
    peer.write_all(&[0x82, 1]).unwrap();
    assert!(ws.recv::<String>().unwrap().is_none());
    peer.write_all(&[77, 29, 255, b'"' ^ 1]).unwrap();
    assert!(ws.recv::<String>().unwrap().is_none());
    peer.write_all(&[b'a' ^ 77]).unwrap();
    masked_frame(&mut peer, 128 | PONG, b"ignored");
    masked_frame(&mut peer, 128 | PING, b"keep");
    let Some(Packet::Ping(payload)) = ws.recv::<String>().unwrap() else {
        panic!("missing ping between fragments");
    };
    assert_eq!(payload, b"keep");
    ws.pong(&payload).unwrap();
    assert!(ws.flush().unwrap());
    let mut pong = [0; 6];
    peer.read_exact(&mut pong).unwrap();
    assert_eq!(&pong, b"\x8a\x04keep");
    masked_frame(&mut peer, 128, b"b\"");
    let Some(Packet::Data(value)) = ws.recv::<String>().unwrap() else {
        panic!("missing final message");
    };
    assert_eq!(value, "ab");
    masked_frame(&mut peer, 128 | CLOSE, &1000u16.to_be_bytes());
    assert!(matches!(ws.recv::<String>(), Ok(Some(Packet::Close))));
}

#[test]
fn invalid_frame_headers_and_non_json_fail_the_link() {
    for frame in [
        &b"\x81\0"[..],
        &b"\xc2\0"[..],
        &b"\x80\0"[..],
        &b"\x88\x01x"[..],
        &b"\x09\0"[..],
        &b"\x82\x7e\0\x7d"[..],
        &b"\x82\x7f\0\0\0\0\0\0\xff\xff"[..],
        &b"\x82\x7f\0\0\0\0\x01\0\0\0"[..],
        &b"\x82\x80"[..],
        &b"\x82\x01x"[..],
        &b"\x02\0\x82\0"[..],
    ] {
        let (mut peer, socket) = MemStream::pair();
        let mut ws = WebSocket::new(socket, true, false).unwrap();
        peer.write_all(frame).unwrap();
        assert_eq!(ws.recv::<String>().err(), Some(Fault::Broken), "{frame:x?}");
    }
}

#[test]
fn protocol_pong_does_not_replace_an_already_queued_reply() {
    use super::super::Protocol;

    let (peer, socket) = MemStream::pair();
    let mut sender = WebSocket::new(socket, true, false).unwrap();
    let mut receiver = Protocol::new(WebSocket::new(peer, false, false).unwrap());
    sender.control(PING, b"ping").unwrap();
    sender.flush().unwrap();
    receiver.send("queued").unwrap();
    assert_eq!(receiver.recv::<String>().unwrap(), (None, true));
    assert!(receiver.flush().unwrap());
    assert!(receiver.flush().unwrap());
    let Some(Packet::Data(value)) = sender.recv::<String>().unwrap() else {
        panic!("pong displaced the queued data");
    };
    assert_eq!(value, "queued");
    let mut echoed = [0; 6];
    sender.socket.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"\x8a\x04ping");
}

#[test]
fn partial_write_and_backpressure_preserve_frames_until_write_lease_expires() {
    let (peer, socket) = MemStream::pair();
    let mut sender = WebSocket::new(socket, false, false).unwrap();
    let mut receiver = WebSocket::new(peer, true, false).unwrap();
    sender.send(&"first reply").unwrap();
    assert!(sender.flush_with(|socket, bytes| socket.write(&bytes[..3])).unwrap());
    assert!(receiver.recv::<String>().unwrap().is_none());
    assert!(!sender.flush_with(|_, _| Err(io::ErrorKind::WouldBlock.into())).unwrap());
    assert!(receiver.recv::<String>().unwrap().is_none());
    sender.flush().unwrap();
    assert!(matches!(receiver.recv::<String>(), Ok(Some(Packet::Data(value))) if value == "first reply"));

    for successful_partial_write in [false, true] {
        sender.send(&"timed-out reply").unwrap();
        sender.writing_since = Instant::now() - super::super::LEASE;
        let expired = sender.flush_with(|socket, bytes| {
            if successful_partial_write {
                socket.write(&bytes[..1])
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        });
        assert_eq!(expired, Err(Fault::Timeout));
        assert!(!sender.ready());
        if !successful_partial_write {
            sender.flush().unwrap();
            assert!(matches!(receiver.recv::<String>(), Ok(Some(Packet::Data(value))) if value == "timed-out reply"));
        }
    }
}

#[test]
fn failed_frame_write_does_not_look_like_a_successful_flush() {
    let (_peer, socket) = MemStream::pair();
    let mut sender = WebSocket::new(socket, false, false).unwrap();
    sender.send(&"reply").unwrap();
    assert_eq!(sender.flush_with(|_, _| Ok(0)), Err(Fault::Offline));
    sender.socket.shutdown_write().unwrap();
    assert_eq!(sender.flush(), Err(Fault::Offline));
    assert!(!sender.ready());
}

#[test]
fn client_rejects_unsolicited_extensions_and_subprotocols() {
    for field in ["Sec-WebSocket-Extensions: permessage-deflate", "Sec-WebSocket-Protocol: unexpected"] {
        let (socket, mut peer) = MemStream::pair();
        let timeout = Some(Duration::from_secs(2));
        socket.set_read_timeout(timeout).unwrap();
        peer.set_read_timeout(timeout).unwrap();
        let server = std::thread::spawn(move || {
            let bytes = read_headers(&mut peer, Instant::now() + HANDSHAKE).unwrap();
            let mut headers = [httparse::EMPTY_HEADER; 32];
            let mut request = httparse::Request::new(&mut headers);
            assert!(request.parse(&bytes).unwrap().is_complete());
            let key = header(request.headers, "Sec-WebSocket-Key").unwrap();
            write!(peer, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Accept: {}\r\n{field}\r\n\r\n", accept(key)).unwrap();
        });
        assert_eq!(client(socket, "center.invalid", "", true, &|| false).err(), Some(Fault::Broken));
        server.join().unwrap();
    }
}

#[test]
fn oversized_dispatch_rejects_only_its_own_attempt_and_keeps_the_link_writable() {
    use super::super::{Event, Job, Protocol, RemoteEndpoint, ToNode, Uuid};
    use serde_json::Value;

    let (socket, peer) = MemStream::pair();
    let mut session = Protocol::new(WebSocket::new(socket, false, false).unwrap());
    let mut node = WebSocket::new(peer, true, false).unwrap();
    let endpoint = RemoteEndpoint::default();
    let submit = |body| {
        let attempt = Uuid::new_v4();
        let rx = endpoint
            .submit(Job {
                request: Uuid::new_v4(),
                proof: 1,
                attempt,
                day: 1,
                body,
                retry: false,
                remaining_ms: 30_000,
            })
            .unwrap();
        (attempt, rx)
    };
    let (live, active) = submit(Value::Null);
    endpoint
        .send_command(&mut session, endpoint.next_command().unwrap())
        .unwrap();
    session.flush().unwrap();
    assert!(matches!(node.recv::<ToNode<'static>>().unwrap(),
        Some(Packet::Data(ToNode::Dispatch(job))) if job.attempt == live));
    endpoint.reply(live, Ok(Event::Started)).unwrap();
    // 正文本身未超限，计入序列化分派信封后才超限。
    let (_, rejected) = submit(Value::String("a".repeat(MAX_FRAME - 16)));
    endpoint
        .send_command(&mut session, endpoint.next_command().unwrap())
        .unwrap();
    assert!(matches!(rejected.try_recv(), Ok(Err(Fault::TooLarge(_)))));
    endpoint
        .reply(live, Ok(Event::Chunk(Value::Bool(true))))
        .unwrap();
    assert!(matches!(active.try_recv(), Ok(Ok(Event::Started))));
    assert!(matches!(
        active.try_recv(),
        Ok(Ok(Event::Chunk(Value::Bool(true))))
    ));
    session.send(ToNode::Heartbeat).unwrap();
    session.flush().unwrap();
    assert!(matches!(
        node.recv::<ToNode<'static>>().unwrap(),
        Some(Packet::Data(ToNode::Heartbeat))
    ));
}

#[test]
fn medium_frames_use_extended_length_and_cannot_be_overwritten() {
    let (peer, socket) = MemStream::pair();
    let mut sender = WebSocket::new(socket, true, false).unwrap();
    let mut receiver = WebSocket::new(peer, false, false).unwrap();
    let message = "é".repeat(500);
    sender.send(&message).unwrap();
    assert_eq!(sender.send(&"replacement"), Err(Fault::Broken));
    assert!(sender.flush().unwrap());
    let Some(Packet::Data(value)) = receiver.recv::<String>().unwrap() else {
        panic!("missing extended frame");
    };
    assert_eq!(value, message);
    sender.close();
    assert!(matches!(receiver.recv::<String>(), Ok(Some(Packet::Close))));
    assert_eq!(receiver.recv::<String>().err(), Some(Fault::Offline));
}
