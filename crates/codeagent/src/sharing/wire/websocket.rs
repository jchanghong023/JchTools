//! 增量读写节点 WebSocket，不阻塞同连接的其他任务。

use super::Fault;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::{digest, rand};
use serde::{de::DeserializeOwned, Serialize};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

#[cfg(test)]
#[path = "websocket_tests.rs"]
mod tests;

pub(super) const HANDSHAKE: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = 8 * 1024 * 1024 + 64 * 1024;
const MAX_HEADERS: usize = 16 * 1024;
const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BINARY: u8 = 2;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

type WireResult<T> = Result<T, Fault>;

/// WS 与 HTTP 共用的连接抽象：生产实现为 TcpStream，测试实现为内存双端流。
pub(crate) trait ConnStream: Read + Write {
    fn prepare(&mut self) -> WireResult<()>;
    fn shutdown_both(&mut self);
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()>;
    fn shutdown_write(&mut self) -> io::Result<()>;
    fn clone_stream(&self) -> io::Result<Self>
    where
        Self: Sized;
    fn peek(&self, buf: &mut [u8]) -> io::Result<usize>;
}

impl ConnStream for TcpStream {
    fn prepare(&mut self) -> WireResult<()> {
        self.set_nonblocking(true).map_err(|_| Fault::Offline)?;
        self.set_nodelay(true).map_err(|_| Fault::Offline)
    }

    fn shutdown_both(&mut self) {
        let _ = self.shutdown(Shutdown::Both);
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_write_timeout(self, timeout)
    }

    fn shutdown_write(&mut self) -> io::Result<()> {
        self.shutdown(Shutdown::Write)
    }

    fn clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        TcpStream::peek(self, buf)
    }
}

pub(super) fn random(bytes: &mut [u8]) -> WireResult<()> {
    rand::SecureRandom::fill(&rand::SystemRandom::new(), bytes).map_err(|_| Fault::Offline)
}

fn accept(key: &str) -> String {
    let mut sha = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    sha.update(key.as_bytes());
    sha.update(GUID);
    STANDARD.encode(sha.finish())
}

fn header<'a>(headers: &[httparse::Header<'a>], name: &str) -> Option<&'a str> {
    let mut matching = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
    let value = std::str::from_utf8(matching.next()?.value).ok()?.trim();
    matching.next().is_none().then_some(value)
}

fn header_has(headers: &[httparse::Header<'_>], name: &str, token: &str) -> bool {
    headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case(name))
        .any(|h| {
            std::str::from_utf8(h.value).is_ok_and(|v| {
                v.split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(token))
            })
        })
}

fn is_upgrade(headers: &[httparse::Header<'_>]) -> bool {
    header_has(headers, "Upgrade", "websocket") && header_has(headers, "Connection", "upgrade")
}

// 协商目录和资格帧；旧实现忽略扩展头，但会拒绝未知消息类型。
const CATALOG_HEADER: &str = "X-Node-Model-Catalog";
const CATALOG_VERSION: &str = "1";

fn catalog_protocol(headers: &[httparse::Header<'_>]) -> bool {
    header(headers, CATALOG_HEADER) == Some(CATALOG_VERSION)
}

fn catalog_header(enabled: bool) -> &'static str {
    if enabled {
        "X-Node-Model-Catalog: 1\r\n"
    } else {
        ""
    }
}

pub(super) fn server<S: ConnStream>(
    mut socket: S,
    headers: &[httparse::Header<'_>],
) -> WireResult<WebSocket<S>> {
    let key = header(headers, "Sec-WebSocket-Key")
        .filter(|value| STANDARD.decode(value).is_ok_and(|bytes| bytes.len() == 16));
    let Some(key) = key
        .filter(|_| is_upgrade(headers) && header(headers, "Sec-WebSocket-Version") == Some("13"))
    else {
        let _ = socket.write_all(
            b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        return Err(Fault::Broken);
    };
    let catalogs = catalog_protocol(headers);
    let extension = catalog_header(catalogs);
    write!(socket, "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {}\r\n{extension}\r\n", accept(key)).map_err(|_| Fault::Offline)?;
    WebSocket::new(socket, false, catalogs)
}

#[cfg(test)]
pub(super) fn read_headers<S: Read>(socket: &mut S, deadline: Instant) -> WireResult<Vec<u8>> {
    let mut bytes = Vec::new();
    while bytes.len() < MAX_HEADERS && Instant::now() < deadline {
        let mut byte = [0];
        socket.read_exact(&mut byte).map_err(|_| Fault::Offline)?;
        bytes.push(byte[0]);
        if bytes.ends_with(b"\r\n\r\n") {
            return Ok(bytes);
        }
    }
    Err(Fault::Broken)
}

// Advert 严格拒绝未知字段。把可选展示名放在升级请求中，旧中心会忽略它。
// Base64 仅解决非 ASCII 头字段编码，不提供保密或认证。
const LOGIN_HEADER: &str = "X-Node-Windows-Login";

pub(super) fn read_login(headers: &[httparse::Header<'_>]) -> String {
    header(headers, LOGIN_HEADER)
        .filter(|s| s.len() <= 1024)
        .and_then(|s| STANDARD.decode(s).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|name| super::super::login::valid(name))
        .unwrap_or_default()
}

pub(super) fn client<S: ConnStream>(
    mut socket: S,
    authority: &str,
    login: &str,
    catalogs: bool,
    cancel: &dyn Fn() -> bool,
) -> WireResult<WebSocket<S>> {
    if cancel() {
        return Err(Fault::Cancelled);
    }
    socket.prepare()?;
    let deadline = Instant::now() + HANDSHAKE;
    let extra = if super::super::login::valid(login) {
        format!("{LOGIN_HEADER}: {}\r\n", STANDARD.encode(login))
    } else {
        String::new()
    };
    let mut nonce = [0; 16];
    random(&mut nonce)?;
    let challenge = STANDARD.encode(nonce);
    let extension = catalog_header(catalogs);
    let request = format!("GET /internal/nodes HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {challenge}\r\n{extra}{extension}\r\n");
    let mut remaining = request.as_bytes();
    while !remaining.is_empty() {
        let count = upgrade_io(deadline, cancel, || socket.write(remaining))?;
        remaining = &remaining[count..];
    }
    let mut bytes = Vec::new();
    loop {
        if bytes.len() == MAX_HEADERS {
            return Err(Fault::Broken);
        }
        let mut byte = [0];
        upgrade_io(deadline, cancel, || socket.read(&mut byte))?;
        bytes.push(byte[0]);
        if bytes.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut response = httparse::Response::new(&mut headers);
    if !response
        .parse(&bytes)
        .map_err(|_| Fault::Broken)?
        .is_complete()
    {
        return Err(Fault::Broken);
    }
    if response.code != Some(101)
        || response.version != Some(1)
        || !is_upgrade(response.headers)
        || header(response.headers, "Sec-WebSocket-Accept") != Some(accept(&challenge).as_str())
        || response.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("Sec-WebSocket-Extensions")
                || h.name.eq_ignore_ascii_case("Sec-WebSocket-Protocol")
        })
    {
        return Err(Fault::Broken);
    }
    WebSocket::new(socket, true, catalogs && catalog_protocol(response.headers))
}

fn upgrade_io(
    deadline: Instant,
    cancel: &dyn Fn() -> bool,
    mut io: impl FnMut() -> io::Result<usize>,
) -> WireResult<usize> {
    loop {
        if cancel() {
            return Err(Fault::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Fault::Timeout);
        }
        match io() {
            Ok(0) => return Err(Fault::Offline),
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(remaining.min(super::POLL));
            }
            Err(_) => return Err(Fault::Offline),
        }
    }
}

struct Incoming {
    header: [u8; 14],
    header_read: usize,
    remaining: usize,
    offset: usize,
    opcode: u8,
    finished: bool,
    fragmented: bool,
    control: [u8; 125],
    message: Vec<u8>,
}

impl Incoming {
    fn new() -> Self {
        Self {
            header: [0; 14],
            header_read: 0,
            remaining: 0,
            offset: 0,
            opcode: 0,
            finished: false,
            fragmented: false,
            control: [0; 125],
            message: Vec::new(),
        }
    }

    fn header_len(&self, masked: bool) -> usize {
        (match self.header[1] & 127 {
            126 => 4,
            127 => 10,
            _ => 2,
        }) + if masked { 4 } else { 0 }
    }

    fn start_frame(&mut self, masked: bool) -> WireResult<()> {
        let first = self.header[0];
        let mask_and_len = self.header[1];
        self.opcode = first & 15;
        self.finished = first & 128 != 0;
        let size = u64::from(mask_and_len & 127);
        let length = match size {
            126 => u64::from(u16::from_be_bytes([self.header[2], self.header[3]])),
            127 => {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(&self.header[2..10]);
                u64::from_be_bytes(bytes)
            }
            _ => size,
        };
        let length = usize::try_from(length).map_err(|_| Fault::Broken)?;
        let valid_opcode = match self.opcode {
            0 => self.fragmented,
            BINARY => !self.fragmented,
            CLOSE => self.finished && length != 1 && size <= 125,
            PING | PONG => self.finished && size <= 125,
            _ => false,
        };
        if !valid_opcode
            || first & 0x70 != 0
            || (mask_and_len & 0x80 != 0) != masked
            || (size == 126 && length < 126)
            || (size == 127 && u16::try_from(length).is_ok())
            || length > MAX_FRAME
            || (self.opcode < CLOSE && length > MAX_FRAME - self.message.len())
        {
            return Err(Fault::Broken);
        }
        self.remaining = length;
        self.offset = 0;
        if self.opcode < CLOSE {
            self.message.resize(self.message.len() + length, 0);
        }
        Ok(())
    }

    fn unmask(&mut self, start: usize, len: usize) {
        let mask = self.header_len(true) - 4;
        let target = if self.opcode < CLOSE {
            &mut self.message[..]
        } else {
            &mut self.control[..]
        };
        for (index, value) in target[start..start + len].iter_mut().enumerate() {
            *value ^= self.header[mask + ((self.offset + index) & 3)];
        }
    }
}

pub(super) enum Packet<T> {
    Data(T),
    Close,
    Ping(Vec<u8>),
}

pub(super) struct WebSocket<S: ConnStream> {
    socket: S,
    client: bool,
    catalogs: bool,
    incoming: Incoming,
    pending: Vec<u8>,
    written: usize,
    writing_since: Instant,
}

impl<S: ConnStream> WebSocket<S> {
    fn new(mut socket: S, client: bool, catalogs: bool) -> WireResult<Self> {
        socket.prepare()?;
        Ok(Self {
            socket,
            client,
            catalogs,
            incoming: Incoming::new(),
            pending: Vec::new(),
            written: 0,
            writing_since: Instant::now(),
        })
    }

    pub(super) fn catalogs(&self) -> bool {
        self.catalogs
    }

    pub(super) fn ready(&self) -> bool {
        self.pending.is_empty()
    }

    pub(super) fn flush(&mut self) -> WireResult<bool> {
        self.flush_with(Write::write)
    }

    fn flush_with(&mut self, write: impl FnOnce(&mut S, &[u8]) -> io::Result<usize>) -> WireResult<bool> {
        if self.ready() {
            return Ok(false);
        }
        // TCP 写满时让出本轮，接收方向仍可以继续处理其他任务。
        match write(&mut self.socket, &self.pending[self.written..]) {
            Ok(0) => Err(Fault::Offline),
            Ok(count) => {
                self.written += count;
                if self.written == self.pending.len() {
                    self.pending.clear();
                } else if self.writing_since.elapsed() >= super::LEASE {
                    return Err(Fault::Timeout);
                }
                Ok(true)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                if self.writing_since.elapsed() >= super::LEASE {
                    Err(Fault::Timeout)
                } else {
                    Ok(false)
                }
            }
            Err(_) => Err(Fault::Offline),
        }
    }

    fn frame_pending(&mut self, opcode: u8) -> WireResult<()> {
        let length = self.pending.len() - 14;
        if length > MAX_FRAME {
            self.pending.clear();
            tracing::warn!(event = "sharing_frame_too_large", bytes = length, limit = MAX_FRAME, "序列化后超过共享帧上限，未发送");
            return Err(Fault::TooLarge(super::super::InputLimit::Unknown));
        }
        let length = u64::try_from(length).map_err(|_| Fault::Broken)?;
        let mut at = if self.client { 10 } else { 14 };
        if self.client {
            let mut mask = [0; 4];
            random(&mut mask)?;
            self.pending[10..14].copy_from_slice(&mask);
            for (index, byte) in self.pending[14..].iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }
        }
        let (flag, extended) = if length <= 125 {
            (u8::try_from(length).map_err(|_| Fault::Broken)?, 0)
        } else if u16::try_from(length).is_ok() {
            (126, 2)
        } else {
            (127, 8)
        };
        at -= extended;
        self.pending[at..at + extended].copy_from_slice(&length.to_be_bytes()[8 - extended..]);
        self.pending[at - 2] = 128 | opcode;
        self.pending[at - 1] = flag | if self.client { 128 } else { 0 };
        self.written = at - 2;
        self.writing_since = Instant::now();
        Ok(())
    }

    pub(super) fn send(&mut self, message: &impl Serialize) -> WireResult<()> {
        if !self.ready() {
            return Err(Fault::Broken);
        }
        self.pending.resize(14, 0);
        serde_json::to_writer(&mut self.pending, message).map_err(|_| Fault::Broken)?;
        self.frame_pending(BINARY)
    }

    pub(super) fn pong(&mut self, payload: &[u8]) -> WireResult<()> {
        self.control(PONG, payload)
    }

    fn control(&mut self, opcode: u8, payload: &[u8]) -> WireResult<()> {
        self.pending.resize(14, 0);
        self.pending.extend_from_slice(payload);
        self.frame_pending(opcode)
    }

    pub(super) fn close(&mut self) {
        if self.ready() {
            let _ = self.control(CLOSE, &1000u16.to_be_bytes());
            let _ = self.flush();
        }
        self.socket.shutdown_both();
    }

    pub(super) fn recv<T: DeserializeOwned>(&mut self) -> WireResult<Option<Packet<T>>> {
        let frame = &mut self.incoming;
        let masked = !self.client;
        for _ in 0..16 {
            if frame.header_read < 2 {
                let count = read(&mut self.socket, &mut frame.header[frame.header_read..2])?;
                if count == 0 {
                    break;
                }
                frame.header_read += count;
                if frame.header_read < 2 {
                    continue;
                }
                if frame.header_len(masked) == 2 {
                    frame.start_frame(masked)?;
                }
            }
            let header_len = frame.header_len(masked);
            if frame.header_read < header_len {
                let count = read(
                    &mut self.socket,
                    &mut frame.header[frame.header_read..header_len],
                )?;
                if count == 0 {
                    break;
                }
                frame.header_read += count;
                if frame.header_read < header_len {
                    continue;
                }
                frame.start_frame(masked)?;
            }
            if frame.remaining > 0 {
                let buffer = if frame.opcode < CLOSE {
                    &mut frame.message[..]
                } else {
                    &mut frame.control[..frame.offset + frame.remaining]
                };
                let start = buffer.len() - frame.remaining;
                let count = read(&mut self.socket, &mut buffer[start..])?;
                if count == 0 {
                    break;
                }
                if masked {
                    frame.unmask(start, count);
                }
                frame.remaining -= count;
                frame.offset += count;
                if frame.remaining > 0 {
                    continue;
                }
            }
            frame.header_read = 0;
            match frame.opcode {
                CLOSE => return Ok(Some(Packet::Close)),
                PING => return Ok(Some(Packet::Ping(frame.control[..frame.offset].to_vec()))),
                PONG => (),
                _ => {
                    frame.fragmented = !frame.finished;
                    if frame.finished {
                        let parsed =
                            serde_json::from_slice(&frame.message).map_err(|_| Fault::Broken);
                        frame.message.clear();
                        return parsed.map(|msg| Some(Packet::Data(msg)));
                    }
                }
            }
        }
        Ok(None)
    }
}

fn read<S: Read>(socket: &mut S, dst: &mut [u8]) -> WireResult<usize> {
    match socket.read(dst) {
        Ok(0) => Err(Fault::Offline),
        Ok(count) => Ok(count),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(0)
        }
        Err(_) => Err(Fault::Offline),
    }
}
