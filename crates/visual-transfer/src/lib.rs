//! 视觉文件传输核心。发送端只提供灰度单元；接收端只读取调用方提供的选区像素。
//!
//! Windows 适配器为每次框选创建 `Receiver` 和共享的 `Cancellation`，把每张图像交给
//! `Receiver::ingest`。`Unreadable`、`OtherFile` 和 `Duplicate` 均不会清空已有进度。
//! `Complete` 后停止采集，在工作线程先 `verify`，再 `save`。停采时丢弃 `Receiver`；
//! 校验/保存期间调用同一 `Cancellation::cancel`。成品发布后取消不生效，不回删文件。

mod matrix;
mod packet;
mod save;

#[cfg(test)]
mod tests;

use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

pub use matrix::{Image, MATRIX_SIZE, MIN_DECODE_SIZE};
pub use packet::PAYLOAD_BYTES;
pub use save::{Cancellation, VerifiedFile};

pub const MAX_FILE_BYTES: usize = 100_000_000;

#[derive(Debug)]
pub enum Error {
    Arguments,
    AbsolutePathRequired,
    NotRegularFile,
    InvalidLength,
    UnsafeName,
    Incomplete,
    Integrity,
    Cancelled,
    Read(io::Error),
    Save(io::Error),
    Cleanup {
        path: std::path::PathBuf,
        error: io::Error,
        cause: Option<Box<Self>>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arguments => f.write_str("请仅指定一个文件绝对路径：jchsend /绝对路径/文件"),
            Self::AbsolutePathRequired => f.write_str("文件路径必须是绝对路径"),
            Self::NotRegularFile => f.write_str("只支持普通文件"),
            Self::InvalidLength => f.write_str("文件大小超出 100 MB 限制"),
            Self::UnsafeName => f.write_str("原文件名不能安全地保存在 Windows"),
            Self::Incomplete => f.write_str("尚未接收完整文件"),
            Self::Integrity => f.write_str("文件长度或完整性校验不符"),
            Self::Cancelled => f.write_str("已停止"),
            Self::Read(error) => write!(f, "无法读取原文件：{error}"),
            Self::Save(error) => write!(f, "无法保存接收文件：{error}"),
            Self::Cleanup { path, error, cause } => {
                if let Some(cause) = cause {
                    write!(f, "{cause}；")?;
                }
                write!(f, "清理失败：{error}；临时文件可能残留在 {}", path.display())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) | Self::Save(error) | Self::Cleanup { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// 文件快照及其循环播放的 VFT 帧。输入文件只读，不随播放过程变化。
pub struct Sender {
    name: Vec<u8>,
    bytes: Vec<u8>,
    digest: [u8; 32],
}

impl Sender {
    /// 接收不含程序名的参数，只允许一个可读普通文件的绝对路径。
    pub fn from_args<I, S>(args: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut args = args.into_iter();
        let path = args.next().ok_or(Error::Arguments)?;
        if args.next().is_some() {
            return Err(Error::Arguments);
        }
        let path = Path::new(path.as_ref());
        if !path.is_absolute() {
            return Err(Error::AbsolutePathRequired);
        }
        let metadata = fs::metadata(path).map_err(Error::Read)?;
        if !metadata.is_file() {
            return Err(Error::NotRegularFile);
        }
        if metadata.len() > MAX_FILE_BYTES as u64 {
            return Err(Error::InvalidLength);
        }
        let name = path.file_name().ok_or(Error::UnsafeName)?;
        let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).map_err(|_| Error::InvalidLength)?);
        fs::File::open(path)
            .map_err(Error::Read)?
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(Error::Read)?;
        Self::new(name.as_encoded_bytes(), bytes)
    }

    /// `basename` 是原始文件名的字节，不含目录。Windows 安全性由接收端判定。
    pub fn new(basename: &[u8], bytes: Vec<u8>) -> Result<Self, Error> {
        if bytes.len() > MAX_FILE_BYTES {
            return Err(Error::InvalidLength);
        }
        if basename.is_empty() || basename.len() > packet::NAME_BYTES {
            return Err(Error::UnsafeName);
        }
        Ok(Self {
            name: basename.to_vec(),
            digest: Sha256::digest(&bytes).into(),
            bytes,
        })
    }

    pub fn frame_count(&self) -> usize {
        packet::Layout::for_name(&self.name).frame_count(self.bytes.len())
    }

    /// 返回含留白的 `MATRIX_SIZE × MATRIX_SIZE` 逐行灰度单元；越界返回 `None`。
    pub fn frame(&self, index: usize) -> Option<Vec<u8>> {
        if index >= self.frame_count() {
            return None;
        }
        Some(matrix::encode(&packet::encode(&self.name, &self.bytes, self.digest, index)))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Update {
    /// 当前画面未识别，或损坏超出纠错能力；保留进度。
    Unreadable,
    OtherFile,
    Duplicate,
    Received,
    /// 所有片均已收齐，尚未核对整文件摘要。
    Complete,
}

#[derive(Clone, Copy, Debug)]
pub struct Progress<'a> {
    pub name: &'a str,
    pub received: usize,
    pub total: usize,
    pub bytes_per_second: Option<f64>,
    pub remaining: Option<Duration>,
}

#[derive(Default)]
pub struct Receiver {
    file: Option<PartialFile>,
}

struct PartialFile {
    name: String,
    total: usize,
    digest: [u8; 32],
    chunks: Vec<Option<Box<[u8]>>>,
    missing: usize,
    received: usize,
    first: Instant,
    first_bytes: usize,
}

impl Receiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// 识别含少量背景的完整画面、纠错并累计新片。首次有效帧的越界或不安全元数据是任务错误。
    pub fn ingest(&mut self, image: Image<'_>, now: Instant) -> Result<Update, Error> {
        let Some(bytes) = matrix::decode(image) else {
            return Ok(Update::Unreadable);
        };
        self.ingest_packet(&bytes, now)
    }

    fn ingest_packet(&mut self, bytes: &packet::Bytes, now: Instant) -> Result<Update, Error> {
        let Some(frame) = packet::decode(bytes) else {
            return Ok(Update::Unreadable);
        };
        if let Some(file) = &self.file {
            if frame.name != file.name.as_bytes() || frame.total != file.total || frame.digest != file.digest {
                return Ok(Update::OtherFile);
            }
        }
        if frame.total > MAX_FILE_BYTES {
            return Err(Error::InvalidLength);
        }
        let count = frame.layout.frame_count(frame.total);
        if frame.index >= count {
            return Ok(Update::Unreadable);
        }
        let capacity = frame.layout.capacity();
        let length = (frame.total - frame.index * capacity).min(capacity);
        let file = if let Some(file) = &mut self.file {
            file
        } else {
            let name = std::str::from_utf8(frame.name).map_err(|_| Error::UnsafeName)?;
            if !save::safe_basename(name) {
                return Err(Error::UnsafeName);
            }
            self.file.insert(PartialFile {
                name: name.to_owned(),
                total: frame.total,
                digest: frame.digest,
                chunks: vec![None; count],
                missing: count,
                received: 0,
                first: now,
                first_bytes: length,
            })
        };
        let slot = &mut file.chunks[frame.index];
        if slot.is_some() {
            return Ok(Update::Duplicate);
        }
        *slot = Some(frame.payload[..length].into());
        file.received += length;
        file.missing -= 1;
        Ok(if file.missing == 0 { Update::Complete } else { Update::Received })
    }

    /// 当前速率只统计首次识别之后新增的有效字节；不足以估算时返回 `None`。
    pub fn progress(&self, now: Instant) -> Option<Progress<'_>> {
        let file = self.file.as_ref()?;
        let elapsed = now.saturating_duration_since(file.first).as_secs_f64();
        let gained = file.received - file.first_bytes;
        let rate = (elapsed > 0.0 && gained > 0).then(|| byte_count(gained) / elapsed);
        let remaining = if file.missing == 0 {
            Some(Duration::ZERO)
        } else {
            rate.and_then(|rate| Duration::try_from_secs_f64(byte_count(file.total - file.received) / rate).ok())
        };
        Some(Progress { name: &file.name, received: file.received, total: file.total, bytes_per_second: rate, remaining })
    }

    /// 消耗接收任务，按原始顺序验证所有片的长度与 SHA-256，不复制文件数据。
    pub fn verify(self, cancellation: &Cancellation) -> Result<VerifiedFile, Error> {
        cancellation.check()?;
        let file = self.file.filter(|file| file.missing == 0).ok_or(Error::Incomplete)?;
        let mut hash = Sha256::new();
        let mut length = 0;
        for chunk in &file.chunks {
            cancellation.check()?;
            let chunk = chunk.as_ref().ok_or(Error::Incomplete)?;
            length += chunk.len();
            hash.update(chunk);
        }
        cancellation.check()?;
        if length != file.total || hash.finalize().as_slice() != file.digest {
            return Err(Error::Integrity);
        }
        Ok(VerifiedFile::new(file.name, file.chunks))
    }
}

fn byte_count(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}
