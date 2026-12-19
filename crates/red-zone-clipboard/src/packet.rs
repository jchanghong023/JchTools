use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder, ImageError};
use jchtools_foundation::logging::elapsed_ms;
use jchtools_welink_forwarding::greene_trans::CLIPBOARD_ZIP;
use tempfile::TempDir;
use zip::{result::ZipError, write::SimpleFileOptions, CompressionMethod, ZipWriter};

use super::{source::Payload, ContentKind};

const MAX_BYTES: u64 = 128 * 1024 * 1024;
const OVERSIZE: &str = "剪贴板内容超过 128 MiB，未打包";
const INVALID_IMAGE: &str = "剪贴板图片无效，未打包";
const COMPONENT: &str = "red_zone_clipboard_packet";
const PEER: &str = "本地专用暂存目录";
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

pub(super) struct Packet {
    _directory: PackageDirectory,
    path: PathBuf,
    pub(super) kind: ContentKind,
    pub(super) bytes: u64,
}

impl Packet {
    pub(super) fn pack(payload: Payload, root: &Path) -> Result<Self, String> {
        Self::pack_with_limit(payload, root, MAX_BYTES)
    }

    fn pack_with_limit(payload: Payload, root: &Path, limit: u64) -> Result<Self, String> {
        let request_id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let kind = match &payload {
            Payload::Text(_) => ContentKind::Text,
            Payload::Image(_) => ContentKind::Image,
        };
        let kind_name = match kind {
            ContentKind::Text => "text",
            ContentKind::Image => "image",
        };
        tracing::info!(
            request_id,
            component = COMPONENT,
            peer = PEER,
            direction = "out",
            stage = "pack",
            kind = kind_name,
            limit,
            "clipboard_packet_request"
        );
        let result = write_packet(payload, kind, root, limit, request_id);
        let elapsed_ms = elapsed_ms(started);
        match result {
            Ok(packet) => {
                tracing::info!(
                    request_id,
                    component = COMPONENT,
                    peer = PEER,
                    stage = "pack",
                    outcome = "ready",
                    kind = kind_name,
                    bytes = packet.bytes,
                    elapsed_ms,
                    "clipboard_packet_result"
                );
                Ok(packet)
            }
            Err(error) => {
                tracing::warn!(
                    request_id,
                    component = COMPONENT,
                    peer = PEER,
                    stage = error.stage,
                    outcome = "not_packed",
                    kind = kind_name,
                    reason = error.reason,
                    os_error = error.code,
                    elapsed_ms,
                    "clipboard_packet_result"
                );
                Err(error.reason.into())
            }
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

struct PackageDirectory {
    dir: Option<TempDir>,
    request_id: u64,
}

impl Drop for PackageDirectory {
    fn drop(&mut self) {
        let request_id = self.request_id;
        tracing::info!(
            request_id,
            component = COMPONENT,
            peer = PEER,
            direction = "out",
            stage = "cleanup",
            "clipboard_packet_request"
        );
        if let Some(dir) = self.dir.take() {
            match dir.close() {
                Ok(()) => tracing::info!(
                    request_id,
                    component = COMPONENT,
                    peer = PEER,
                    stage = "cleanup",
                    outcome = "removed",
                    "clipboard_packet_result"
                ),
                Err(err) => tracing::error!(
                    request_id,
                    component = COMPONENT,
                    peer = PEER,
                    stage = "cleanup",
                    outcome = "failed",
                    os_error = err.raw_os_error(),
                    "clipboard_packet_result"
                ),
            }
        }
    }
}

struct PackError {
    stage: &'static str,
    reason: &'static str,
    code: Option<i32>,
}

impl PackError {
    fn new(stage: &'static str, reason: &'static str) -> Self {
        Self {
            stage,
            reason,
            code: None,
        }
    }

    fn io(stage: &'static str, reason: &'static str, err: &io::Error) -> Self {
        Self {
            stage,
            reason,
            code: err.raw_os_error(),
        }
    }

    fn zip(stage: &'static str, reason: &'static str, err: ZipError) -> Self {
        match err {
            ZipError::Io(err) => Self::io(stage, reason, &err),
            _ => Self::new(stage, reason),
        }
    }
}

fn write_packet(
    payload: Payload,
    kind: ContentKind,
    root: &Path,
    limit: u64,
    request_id: u64,
) -> Result<Packet, PackError> {
    let (member, compression) = match &payload {
        Payload::Text(text) => {
            if text.len() as u64 > limit {
                return Err(PackError::new("size_limit", OVERSIZE));
            }
            ("clipboard.md", CompressionMethod::Deflated)
        }
        Payload::Image(_) => ("clipboard.png", CompressionMethod::Stored),
    };
    let directory = tempfile::Builder::new()
        .prefix("clipboard-")
        .tempdir_in(root)
        .map_err(|err| PackError::io("tempdir", "无法创建剪贴板暂存目录", &err))?;
    let path = directory.path().join(CLIPBOARD_ZIP);
    let directory = PackageDirectory {
        dir: Some(directory),
        request_id,
    };
    let file = File::create_new(&path)
        .map_err(|err| PackError::io("create_zip", "无法创建剪贴板 ZIP", &err))?;
    let mut zip = ZipWriter::new(file);
    zip.start_file(
        member,
        SimpleFileOptions::default().compression_method(compression),
    )
    .map_err(|err| PackError::zip("zip_member", "无法创建剪贴板 ZIP 成员", err))?;
    let bytes = match payload {
        Payload::Text(text) => {
            zip.write_all(text.as_bytes())
                .map_err(|err| PackError::io("zip_text", "无法写入剪贴板文字包", &err))?;
            text.len() as u64
        }
        Payload::Image(image) => {
            let (width, height) = u32::try_from(image.width)
                .ok()
                .zip(u32::try_from(image.height).ok())
                .filter(|&(width, height)| width != 0 && height != 0)
                .filter(|_| {
                    image
                        .width
                        .checked_mul(image.height)
                        .and_then(|area| area.checked_mul(4))
                        == Some(image.bytes.len())
                })
                .ok_or_else(|| PackError::new("image_dimensions", INVALID_IMAGE))?;
            // Write encoded PNG bytes directly into the ZIP member so there's
            // no second full-size buffer or uncompressed image on disk.
            let mut png = LimitedWriter {
                inner: &mut zip,
                limit,
                bytes: 0,
                exceeded: false,
                io_failed: None,
            };
            let result = PngEncoder::new(&mut png).write_image(
                &image.bytes,
                width,
                height,
                ExtendedColorType::Rgba8,
            );
            if png.exceeded {
                return Err(PackError::new("size_limit", OVERSIZE));
            }
            result.map_err(|err| match err {
                ImageError::IoError(err) => {
                    PackError::io("write_png", "无法写入剪贴板图片包", &err)
                }
                _ => PackError::new("encode_png", "无法编码剪贴板图片"),
            })?;
            // The PNG library also writes the final chunk from its writer's
            // Drop, which cannot return the I/O error to the image encoder.
            if let Some(error) = png.io_failed {
                return Err(PackError::io("write_png", "无法写入剪贴板图片包", &error));
            }
            png.bytes
        }
    };
    zip.finish()
        .map_err(|err| PackError::zip("finish_zip", "无法完成剪贴板 ZIP", err))?;
    Ok(Packet {
        _directory: directory,
        path,
        kind,
        bytes,
    })
}

struct LimitedWriter<W> {
    inner: W,
    limit: u64,
    bytes: u64,
    exceeded: bool,
    io_failed: Option<io::Error>,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.limit - self.bytes {
            self.exceeded = true;
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, OVERSIZE));
        }
        match self.inner.write(buf) {
            Ok(written) => {
                self.bytes += written as u64;
                Ok(written)
            }
            Err(err) => {
                if err.kind() != io::ErrorKind::Interrupted {
                    self.io_failed = Some(
                        err.raw_os_error()
                            .map_or_else(|| err.kind().into(), io::Error::from_raw_os_error),
                    );
                }
                Err(err)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests;
