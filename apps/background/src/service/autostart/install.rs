//! 升级保留 Windows 启动选择；卸载已核实的本安装 Run 命令时一并清理其审批值。

use super::{
    clear_approval_at, login_command, protocol, quoted_target, read_autostart_value,
    read_system_approval, Registry, StoredAutostartValue, APPROVAL_KEY, ERROR_FILE_NOT_FOUND,
    ERROR_SUCCESS, KEY_SET_VALUE,
    LOGIN_ARGS, RUN_KEY, RUN_MAX_BYTES, SYSTEM_REGISTRY, VALUE,
};
use jchtools_foundation::app_identity::BACKGROUND_EXE;
use std::path::{Component, Path, PathBuf};

const LEGACY_EXE: &str = "snap-ocr-worker.exe";
const REVIEW_PREFIX: &str = r"Software\JchTools-Review-";

#[derive(Clone, Copy, Debug)]
pub(super) enum Mode {
    Fresh,
    Upgrade,
    CheckUninstall,
    Uninstall,
}

pub(super) struct PreviousInstall<'a> {
    pub(super) root: &'a Path,
    pub(super) dir: &'a Path,
}

pub(super) struct Request<'a> {
    pub(super) mode: Mode,
    pub(super) root: &'a Path,
    pub(super) previous: Option<PreviousInstall<'a>>,
    pub(super) run_key: &'a str,
    pub(super) approval_key: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Absent,
    Registered {
        changed: bool,
        windows_disabled: bool,
    },
    Removed,
    Owned,
    Conflict,
}

/// 安装器在持有维护交接门时，从本次交付的后台映像调用本入口。
pub fn maintenance_autostart(args: impl Iterator<Item = String>) -> i32 {
    run(args, &SYSTEM_REGISTRY, std::env::current_exe)
}

pub(super) fn run(
    mut args: impl Iterator<Item = String>,
    registry: &impl Registry,
    current_exe: impl FnOnce() -> std::io::Result<PathBuf>,
) -> i32 {
    let (Some(mode), Some(root), Some(previous), Some(attempt)) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        log_invalid_request();
        return 2;
    };
    if !valid_id(&attempt) {
        log_invalid_request();
        return 2;
    }
    let span = tracing::info_span!("install_autostart", operation_id = %attempt, request_id = %attempt, attempt = 1);
    let _entered = span.enter();
    let mode = match mode.as_str() {
        "fresh" => Mode::Fresh,
        "upgrade" => Mode::Upgrade,
        "check-uninstall" => Mode::CheckUninstall,
        "uninstall" => Mode::Uninstall,
        _ => {
            log_invalid_request();
            return 2;
        }
    };
    // 旧根由安装器在 Inno 改写卸载登记前核实并传入；不能拿新部署根推断旧启动项归属。
    let previous_root = if matches!(mode, Mode::Upgrade) {
        let Some(path) = args.next() else {
            log_invalid_request();
            return 2;
        };
        Some(path)
    } else {
        None
    };
    let previous = match (mode, previous_root.as_deref().unwrap_or(&root), previous.as_str()) {
        (Mode::Fresh, _, _) | (Mode::Upgrade, "-", "-") => None,
        (Mode::Upgrade, "-", _) | (Mode::Upgrade, _, "-") => {
            log_invalid_request();
            return 2;
        }
        (_, root, dir) => Some(PreviousInstall {
            root: Path::new(root),
            dir: Path::new(dir),
        }),
    };
    let keys = (args.next(), args.next());
    let (run_key, approval_key) = match (&keys.0, &keys.1) {
        (None, None) => (RUN_KEY, APPROVAL_KEY),
        (Some(run), Some(approval))
            if (run == RUN_KEY && approval == APPROVAL_KEY) || review_keys(run, approval) =>
        {
            (run.as_str(), approval.as_str())
        }
        _ => {
            log_invalid_request();
            return 2;
        }
    };
    if args.next().is_some() {
        log_invalid_request();
        return 2;
    }
    let started = std::time::Instant::now();
    let current = match current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            tracing::error!(event = "install_autostart_failed", stage = "image", error_code = error.raw_os_error(), elapsed_ms = crate::logging::elapsed_ms(started), "无法定位维护程序的实际映像");
            return 1;
        }
    };
    let request = Request {
        mode,
        root: Path::new(&root),
        previous,
        run_key,
        approval_key,
    };
    tracing::info!(event = "install_autostart_started", stage = "preflight", mode = ?mode,
        root = %request.root.display(), previous_root = ?request.previous.as_ref().map(|source| source.root),
        previous_dir = ?request.previous.as_ref().map(|source| source.dir), image = %current.display(),
        run_key, approval_key);
    match apply(registry, &request, &current) {
        Ok(Outcome::Conflict) => {
            tracing::warn!(event = "install_autostart_completed", stage = "ownership", outcome = "conflict_preserved", elapsed_ms = crate::logging::elapsed_ms(started), "保留非本安装的启动项");
            3
        }
        Ok(outcome) => {
            tracing::info!(event = "install_autostart_completed", stage = "verified", outcome = ?outcome, elapsed_ms = crate::logging::elapsed_ms(started));
            0
        }
        Err((stage, error)) => {
            tracing::error!(event = "install_autostart_failed", stage, error, elapsed_ms = crate::logging::elapsed_ms(started), "未能完成登录启动项维护");
            1
        }
    }
}

fn log_invalid_request() {
    tracing::error!(event = "install_autostart_failed", stage = "arguments", "安装维护参数无效");
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn review_keys(run: &str, approval: &str) -> bool {
    let Some(id) = run.strip_prefix(REVIEW_PREFIX) else {
        return false;
    };
    let id = id
        .strip_prefix('{')
        .and_then(|id| id.strip_suffix('}'))
        .unwrap_or(id);
    valid_id(id) && approval.strip_suffix(r"\StartupApproved") == Some(run)
}

fn same_path(left: &Path, right: &Path) -> bool {
    let mut right = right.components();
    left.components().all(|part| {
        right.next().is_some_and(|other| {
            part.as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(other.as_os_str().as_encoded_bytes())
        })
    }) && right.next().is_none()
}

fn absolute_without_parent(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn install_dir(dir: &Path, root: &Path) -> bool {
    if !absolute_without_parent(dir) {
        return false;
    }
    if same_path(dir, root) {
        return true;
    }
    dir.parent().is_some_and(|parent| same_path(parent, root))
        && dir
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| {
                ["JchTools-update-", "秒启工具箱-update-"]
                    .into_iter()
                    .any(|prefix| {
                        name.strip_prefix(prefix).is_some_and(|number| {
                            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                        })
                    })
            })
}

pub(super) type Failure = (&'static str, String);

pub(super) fn apply(
    registry: &impl Registry,
    request: &Request<'_>,
    current: &Path,
) -> Result<Outcome, Failure> {
    let valid_current_path = current.file_name().is_some_and(|name| {
        name.as_encoded_bytes()
            .eq_ignore_ascii_case(BACKGROUND_EXE.as_bytes())
    }) && current
        .parent()
        .is_some_and(|dir| install_dir(dir, request.root));
    if !absolute_without_parent(request.root)
        || request.root.parent().is_none()
        || !valid_current_path
        || request.previous.as_ref().is_some_and(|source| {
            !absolute_without_parent(source.root)
                || source.root.parent().is_none()
                || !install_dir(source.dir, source.root)
        })
    {
        return Err(("ownership", "程序目录与已登记的安装位置不符".into()));
    }
    let read = || read_autostart_value(registry, request.run_key);
    let approval = || read_system_approval(registry, request.approval_key);
    let before = read().map_err(|error| ("read", error))?;
    let uninstall = matches!(request.mode, Mode::CheckUninstall | Mode::Uninstall);
    let unknown = || {
        if uninstall {
            Err(("ownership", "无法核实当前登录启动项的归属".into()))
        } else {
            Ok(Outcome::Conflict)
        }
    };
    let original = match &before {
        StoredAutostartValue::Absent if matches!(request.mode, Mode::Fresh) => None,
        StoredAutostartValue::Absent => return Ok(Outcome::Absent),
        StoredAutostartValue::Corrupt => return unknown(),
        StoredAutostartValue::Command(raw) => {
            let Some((path, args)) = quoted_target(raw) else {
                return unknown();
            };
            if !absolute_without_parent(path) {
                return unknown();
            }
            let already_current = same_path(path, current);
            let owned_previous = request.previous.as_ref().is_some_and(|source| {
                path.parent().zip(path.file_name()).is_some_and(|(dir, name)| {
                    let name = name.as_encoded_bytes();
                    let legacy = name.eq_ignore_ascii_case(LEGACY_EXE.as_bytes());
                    // 旧版曾切换到同一 AppId 登记的编号目录，Run 值仍可能指向旧安装根。
                    (legacy && same_path(dir, source.root))
                        || (same_path(dir, source.dir)
                            && (legacy || name.eq_ignore_ascii_case(BACKGROUND_EXE.as_bytes())))
                })
            });
            if !already_current && !owned_previous {
                return Ok(Outcome::Conflict);
            }
            if args != LOGIN_ARGS {
                return unknown();
            }
            if matches!(request.mode, Mode::CheckUninstall) {
                return Ok(Outcome::Owned);
            }
            if already_current && !uninstall {
                let windows_disabled = approval().map_err(|error| ("approval", error))?;
                return Ok(Outcome::Registered {
                    changed: false,
                    windows_disabled,
                });
            }
            Some(raw.as_str())
        }
    };
    let desired = (!matches!(request.mode, Mode::Uninstall)).then(|| login_command(current));
    let desired = desired.as_deref();
    if desired.is_some() {
        // 在改动前先确认系统审批可读；后续 Windows 即使切换禁用状态也不干预。
        approval().map_err(|error| ("approval", error))?;
    }
    replace(registry, request.run_key, desired, "write")?;
    let verified = (|| {
        if !matches_command(&read().map_err(|error| ("readback", error))?, desired) {
            return Err(("readback", "无法核实写入后的登录启动项".into()));
        }
        if desired.is_none() {
            clear_approval_at(registry, request.approval_key).map_err(|error| ("approval_delete", error))?;
            return Ok(Outcome::Removed);
        }
        let windows_disabled = approval().map_err(|error| ("approval_readback", error))?;
        Ok(Outcome::Registered {
            changed: true,
            windows_disabled,
        })
    })();
    if let Err((stage, error)) = &verified {
        tracing::warn!(event = "install_autostart_readback_failed", stage = *stage, error = %error, "登录启动项未获核实，检查是否可还原");
        let rollback = (|| {
            let found = read()?;
            if found == before {
                return Ok("unchanged");
            }
            if !matches_command(&found, desired) {
                return Ok("external_value_preserved");
            }
            replace(registry, request.run_key, original, "rollback").map_err(|(_, error)| error)?;
            if read()? != before {
                return Err("无法核实还原后的登录启动项".to_owned());
            }
            Ok("restored")
        })();
        match rollback {
            Ok(outcome) => tracing::warn!(event = "install_autostart_rollback", stage = "rollback", outcome),
            Err(error) => tracing::error!(event = "install_autostart_rollback_failed", stage = "rollback", error),
        }
    }
    verified
}

fn matches_command(value: &StoredAutostartValue, expected: Option<&str>) -> bool {
    match value {
        StoredAutostartValue::Absent => expected.is_none(),
        StoredAutostartValue::Command(command) => expected == Some(command.as_str()),
        StoredAutostartValue::Corrupt => false,
    }
}

fn replace(
    registry: &impl Registry,
    path: &str,
    command: Option<&str>,
    stage: &'static str,
) -> Result<(), Failure> {
    let (access, status) = if let Some(command) = command {
        let wide = protocol::wide(command);
        let length = u32::try_from(wide.len().saturating_mul(2))
            .ok()
            .filter(|&bytes| bytes <= RUN_MAX_BYTES)
            .ok_or_else(|| (stage, "开机启动路径过长".to_owned()))?;
        match registry.create(path) {
            Ok(key) => ("set", registry.set(&key, &wide, length)),
            Err(status) => ("create", status),
        }
    } else {
        match registry.open(path, KEY_SET_VALUE) {
            Ok(key) => (
                "delete",
                match registry.delete(&key) {
                    ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
                    status => status,
                },
            ),
            Err(ERROR_FILE_NOT_FOUND) => ("open", ERROR_SUCCESS),
            Err(status) => ("open", status),
        }
    };
    tracing::debug!(event = "install_autostart_registry_result", stage, root = "HKCU", subkey = path, value_name = VALUE, view = "default", access, status);
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err((stage, format!("无法更新登录启动项（{access}，Windows 代码 {status}）")))
    }
}
