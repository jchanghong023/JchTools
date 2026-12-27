//! 只在有待推送的已核验提交或未解决的本工具合并时保留一条本地续办凭据。
//! 凭据不是提交历史：续办仍须与 Git 实际 HEAD、upstream 和合并暂存区相符。
use anyhow::{bail, Context as _, Result};
use std::{fs, io::Read as _, path::Path};

use jchtools_file_core::control::Control;

use super::command::GitRunner;

pub(super) const STATE_FILE: &str = "jchtools-publish-v1";
const LIMIT: usize = 10 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct Pending {
    pub(super) head: String,
    pub(super) remote: String,
    pub(super) branch: String,
    pub(super) path: String,
    pub(super) conflict: Option<Conflict>,
}

#[derive(Debug)]
pub(super) struct Conflict {
    pub(super) incoming: String,
    pub(super) generation: String,
    pub(super) paths: Vec<String>,
    pub(super) staged: String,
}

impl Pending {
    pub(super) fn matches_target(&self, remote: &str, branch: &str) -> bool {
        self.remote == remote && self.branch == branch
    }

    pub(super) fn load(git: &dyn GitRunner, root: &Path) -> Result<Option<Self>> {
        let path = git.recovery_file(root)?;
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("无法读取 Git 续办凭据"),
        };
        let mut data = String::new();
        file.take((LIMIT + 1) as u64).read_to_string(&mut data).context("无法读取 Git 续办凭据")?;
        if data.len() > LIMIT {
            bail!("Git 续办凭据超出大小上限");
        }
        Self::decode(&data).map(Some)
    }

    fn decode(data: &str) -> Result<Self> {
        let (meta, staged) = data.split_once("\0\0").context("Git 续办凭据不完整")?;
        let mut fields = meta.split('\0');
        fn field(fields: &mut std::str::Split<'_, char>) -> Result<String> {
            fields.next().filter(|field| !field.is_empty()).map(str::to_owned).context("Git 续办凭据字段缺失")
        }
        let head = field(&mut fields)?;
        let remote = field(&mut fields)?;
        let branch = field(&mut fields)?;
        let path = field(&mut fields)?;
        let kind = field(&mut fields)?;
        let conflict = match kind.as_str() {
            "push" if fields.next().is_none() && staged.is_empty() => None,
            "merge" => {
                let incoming = field(&mut fields)?;
                let generation = field(&mut fields)?;
                let paths: Vec<String> = fields.map(str::to_owned).collect();
                if paths.is_empty() {
                    bail!("Git 合并续办凭据缺少冲突文件");
                }
                Some(Conflict { incoming, generation, paths, staged: staged.to_owned() })
            }
            _ => bail!("无法识别 Git 续办凭据"),
        };
        Ok(Self { head, remote, branch, path, conflict })
    }

    pub(super) fn save(&self, git: &dyn GitRunner, root: &Path) -> Result<()> {
        use std::fmt::Write as _;
        let mut data = format!("{}\0{}\0{}\0{}\0", self.head, self.remote, self.branch, self.path);
        if let Some(conflict) = &self.conflict {
            let _ = write!(data, "merge\0{}\0{}", conflict.incoming, conflict.generation);
            for path in &conflict.paths {
                data.push('\0');
                data.push_str(path);
            }
            data.push_str("\0\0");
            data.push_str(&conflict.staged);
        } else {
            data.push_str("push\0\0");
        }
        if data.len() > LIMIT {
            bail!("Git 续办凭据超出大小上限");
        }
        let path = git.recovery_file(root)?;
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, data).and_then(|()| fs::rename(&temporary, &path)).context("无法保存 Git 续办凭据")
    }

    pub(super) fn clear(git: &dyn GitRunner, root: &Path) {
        let result = git.recovery_file(root).and_then(|path| match fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result.context("无法清理 Git 续办凭据"),
        });
        if result.is_err() {
            tracing::warn!(event = "git_recovery_cleanup_failed", "推送已确认，但无法清理本地续办凭据");
        }
    }
}

pub(super) fn merge_generation(git: &dyn GitRunner, root: &Path) -> Result<String> {
    let state = git.recovery_file(root)?;
    let metadata = fs::metadata(state.with_file_name("MERGE_HEAD")).context("无法核对合并现场")?;
    let timestamp = metadata.modified()?.duration_since(std::time::UNIX_EPOCH)?;
    Ok(timestamp.as_nanos().to_string())
}

pub(super) fn head_id(git: &dyn GitRunner, root: &Path, control: &Control) -> Result<String> {
    control.check_cancelled()?;
    let head = git.run_ok(root, &["rev-parse", "HEAD"])?;
    control.check_cancelled()?;
    let head = head.trim_end();
    if head.is_empty() {
        bail!("无法核对本地 HEAD");
    }
    Ok(head.to_owned())
}

pub(super) fn staged_diff(git: &dyn GitRunner, root: &Path, control: &Control) -> Result<String> {
    control.check_cancelled()?;
    let diff = git.run_ok(root, &["diff", "--cached", "--raw", "--no-abbrev", "--no-renames", "-z", "HEAD", "--"])?;
    control.check_cancelled()?;
    Ok(diff)
}

/// 比较非冲突路径的模式与 blob，不仅检查文件名，也不以两侧树差异冒充合并结果。
pub(super) fn staging_matches(original: &str, staged: &str, conflicts: &[String]) -> Result<bool> {
    fn fixed<'a>(diff: &'a str, conflicts: &[String]) -> Result<Vec<(&'a str, &'a str)>> {
        let mut fields = diff.split_terminator('\0');
        let mut entries = Vec::new();
        while let Some(header) = fields.next() {
            let path = fields.next().filter(|path| !path.is_empty()).context("无法核对合并暂存记录")?;
            if !header.starts_with(':') {
                bail!("无法核对合并暂存记录");
            }
            if !conflicts.iter().any(|conflict| conflict == path) {
                entries.push((path, header));
            }
        }
        Ok(entries)
    }
    Ok(fixed(original, conflicts)? == fixed(staged, conflicts)?)
}
