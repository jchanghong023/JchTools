use super::{item_error, routes, Config};
use jchtools_foundation::{app_paths, logging};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};
use tempfile::{Builder, NamedTempFile};

const FILE_NAME: &str = "file-server.json";
const FORMAT_VERSION: u32 = 1;
const STAGE_PREFIX: &str = "file-server-stage-";
const STAGE_SUFFIX: &str = ".json";
const STAGE_ID_LEN: usize = 16;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record<T> {
    version: u32,
    config: T,
}

pub(super) fn load() -> Result<Config, String> {
    load_at(&app_paths::state_dir()?)
}

pub(super) fn stage(config: &Config) -> Result<String, String> {
    stage_at(&app_paths::state_dir()?, config)
}

pub(super) fn discard_stage(id: &str) -> Result<(), String> {
    discard_stage_at(&app_paths::state_dir()?, id)
}

pub(crate) fn staged(id: &str) -> Result<Config, String> {
    staged_at(&app_paths::state_dir()?, id)
}

pub(crate) fn persist(config: &Config) -> Result<(), String> {
    persist_at(&app_paths::state_dir()?, config)
}

pub(crate) fn lock_path() -> Result<PathBuf, String> {
    lock_path_at(&app_paths::state_dir()?)
}

fn lock_path_at(directory: &Path) -> Result<PathBuf, String> {
    let path = directory.join("file-server.lock");
    interaction("prepare_lock", &path, None, None, || {
        fs::create_dir_all(directory).map_err(|error| format!("无法准备文件服务器状态目录：{error}"))
    })?;
    Ok(path)
}

fn load_at(directory: &Path) -> Result<Config, String> {
    let path = directory.join(FILE_NAME);
    interaction("load", &path, None, None, || {
        let file = match open_record(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                tracing::info!(event = "file_server_config_defaulted", "未找到保存文件，使用初始配置");
                return Ok(Config::default());
            }
            Err(error) => return Err(recovery_message(&path, &error)),
        };
        let config = parse(file).and_then(|config| {
            // 动态文件状态不属于持久配置；各请求独立验证实际目标。
            routes(&config)?;
            for (index, item) in config.items.iter().enumerate() {
                crate::files::validate_path(&item.file).map_err(|error| item_error(index, error))?;
            }
            Ok(config)
        }).map_err(|error| recovery_message(&path, &error))?;
        log_config(&config);
        Ok(config)
    })
}

fn recovery_message(path: &Path, error: &impl std::fmt::Display) -> String {
    format!(
        "无法读取配置（{error}）。请从托盘退出工具箱，将「{}」改名备份，再重新打开并填写发布项；如已有有效备份，可在重开前恢复。不会自动覆盖原文件。",
        path.display()
    )
}

fn persist_at(directory: &Path, config: &Config) -> Result<(), String> {
    let path = directory.join(FILE_NAME);
    interaction("persist", &path, None, Some(config.revision), || {
        atomic_replace(&path, |file| write_record(file, config))
            .map_err(|error| format!("无法保存文件服务器配置：{error}"))?;
        log_config(config);
        Ok(())
    })
}

fn atomic_replace(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let root = path.parent().expect("配置路径包含状态目录");
    fs::create_dir_all(root)?;
    let mut candidate = NamedTempFile::new_in(root)?;
    write(candidate.as_file_mut())?;
    candidate.as_file().sync_all()?;
    candidate.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn stage_at(directory: &Path, config: &Config) -> Result<String, String> {
    interaction("stage", directory, None, Some(config.revision), || {
        let create = || -> io::Result<String> {
            fs::create_dir_all(directory)?;
            let mut file = Builder::new()
                .prefix(STAGE_PREFIX)
                .suffix(STAGE_SUFFIX)
                .rand_bytes(STAGE_ID_LEN)
                .tempfile_in(directory)?;
            write_record(file.as_file_mut(), config)?;
            let (_, path) = file.keep().map_err(|error| error.error)?;
            let name = path.file_name().and_then(|name| name.to_str()).expect("暂存文件名由应用生成");
            let id = &name[STAGE_PREFIX.len()..name.len() - STAGE_SUFFIX.len()];
            tracing::info!(event = "file_server_config_staged", stage_id = id, path = %path.display(), "草稿已暂存");
            Ok(id.to_owned())
        };
        let id = create().map_err(|error| format!("无法暂存文件服务器配置：{error}"))?;
        log_config(config);
        Ok(id)
    })
}

fn stage_path(directory: &Path, id: &str) -> Result<PathBuf, String> {
    if id.len() != STAGE_ID_LEN || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        tracing::warn!(event = "file_server_stage_id_rejected", "拒绝无效的文件服务器暂存标识");
        return Err("文件服务器暂存标识无效".into());
    }
    Ok(directory.join(format!("{STAGE_PREFIX}{id}{STAGE_SUFFIX}")))
}

fn discard_stage_at(directory: &Path, id: &str) -> Result<(), String> {
    let path = stage_path(directory, id)?;
    interaction("discard", &path, Some(id), None, || {
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // 后台可能已读取并删除暂存，再拒绝应用配置。
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("无法移除未提交的暂存配置：{error}")),
        }
    })
}

fn staged_at(directory: &Path, id: &str) -> Result<Config, String> {
    let path = stage_path(directory, id)?;
    interaction("consume", &path, Some(id), None, || {
        let file = open_record(&path).map_err(|error| format!("无法读取暂存配置：{error}"))?;
        let result = parse(file);
        // 即使内容损坏，同一标识也只供一次提交使用。
        fs::remove_file(&path).map_err(|error| format!("无法移除已读取的暂存配置：{error}"))?;
        let config = result?;
        log_config(&config);
        Ok(config)
    })
}

fn open_record(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    use {
        std::os::windows::fs::{MetadataExt, OpenOptionsExt},
        windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT},
    };
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "配置不是普通文件"));
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "配置不能是重解析点"));
    }
    tracing::info!(event = "file_server_config_file_opened", bytes = meta.len(), "已打开配置文件");
    Ok(file)
}

fn parse(file: File) -> Result<Config, String> {
    let record: Record<Config> = serde_json::from_reader(BufReader::new(file)).map_err(|error| {
        if let Some(kind) = error.io_error_kind() {
            format!("读取文件服务器配置失败：{kind:?}")
        } else {
            format!("文件服务器配置损坏（{:?}，第 {} 行第 {} 列）", error.classify(), error.line(), error.column())
        }
    })?;
    if record.version != FORMAT_VERSION {
        return Err(format!("不支持的文件服务器配置版本 {}", record.version));
    }
    Ok(record.config)
}

fn write_record(file: &mut File, config: &Config) -> io::Result<()> {
    let mut output = BufWriter::new(file);
    serde_json::to_writer(&mut output, &Record { version: FORMAT_VERSION, config })?;
    output.flush()
}

fn log_config(config: &Config) {
    tracing::info!(event = "file_server_config_record", revision = config.revision, port = config.port, items = config.items.len(), "文件服务器配置记录已处理");
}

fn interaction<T>(
    action: &'static str,
    path: &Path,
    stage_id: Option<&str>,
    revision: Option<u64>,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let id = logging::new_operation_id();
    let _scope = tracing::info_span!("file_server_config_storage", operation_id = %id, request_id = %id, attempt = 1, action, path = %path.display(), stage_id, revision, format_version = FORMAT_VERSION).entered();
    tracing::info!(event = "file_server_config_storage_requested", "处理文件服务器配置文件");
    let started = std::time::Instant::now();
    let result = run();
    let elapsed_ms = logging::elapsed_ms(started);
    match &result {
        Ok(_) => tracing::info!(event = "file_server_config_storage_finished", elapsed_ms, "文件服务器配置文件处理完成"),
        Err(error) => tracing::warn!(event = "file_server_config_storage_failed", elapsed_ms, %error, "文件服务器配置文件处理失败"),
    }
    result
}

#[cfg(test)]
mod tests;
