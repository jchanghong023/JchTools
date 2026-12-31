//! 7-Zip 进程协议子模块：运行引擎子进程并解析其 stdout。
//!
//! 承接 `SevenZip` 的三个进程交互方法，由上层 `seven_zip.rs` 的 `extract_one` 管线调用：
//! - `list`：`l -slt` 成员清单解析、条目限额与危险条目校验，返回 `Listing`；
//! - `archive_volume_count`：最外层卷头格式与实际分卷数，返回 `ArchiveVolumes`；
//! - `decode_into`：`x` 解码执行、引擎空间报错解析与进度回传。
//!
//! 三个方法的输出解析都收进与子进程无关的解析器（`ListingParser` /
//! `VolumeHeaderParser` / `DecodeObserver`）：生产代码把进程输出逐行喂给解析器，
//! 离线 UT 直接喂同样的行序列，不需要启动外部引擎。

use super::super::boundaries::git_boundary_prefix;
use super::super::names::{DecodedFileName, DecoderNames, Listing};
use super::super::observe::{member_rejected, observe_archive, stops_extraction, StopExtraction};
#[cfg(windows)]
use super::super::space::{engine_space_error_line, engine_space_messages};
use super::super::volumes::{stream_member_name, ArchiveVolumes};
use super::SevenZip;
use anyhow::{bail, ensure, Context, Result};
use jchtools_file_core::{
    control::{Control, TaskCancelled},
    fsutil, process,
    task::Job,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    process::Command,
};

/// flush 开头的块合成：Path 缺失时按块内元数据判断是否用包名合成流式成员名。
/// 返回 None 表示空块或纯无关块，flush 直接跳过（后一分支按原语义清空 fields）。
fn resolve_member_raw(archive: &Path, fields: &mut BTreeMap<String, String>) -> Option<String> {
    if let Some(raw) = fields.remove("Path") {
        return Some(raw);
    }
    // 流式格式（bzip2/xz）可能没有 Path；若块内仍有成员元数据则用包名合成。
    if fields.is_empty() {
        return None;
    }
    let has_meta = fields.contains_key("Size")
        || fields.contains_key("Packed Size")
        || fields.contains_key("Folder")
        || fields.contains_key("Encrypted")
        || fields.contains_key("Attributes");
    if !has_meta {
        fields.clear();
        return None;
    }
    Some(stream_member_name(archive))
}

/// 危险条目顺序校验中仅依赖成员元数据的四类：系统目录、加密、链接/备用数据流、
/// Unix 符号链接。各 member_rejected 调用与 bail 文案原样保留；entry_limit 与
/// invalid_member_path 依赖计数状态与 safe_relative 的路径转换，留在 flush。
/// fields 只读不改动。
fn reject_unsafe_member(fields: &BTreeMap<String, String>, raw: &str) -> Result<()> {
    if raw.split('/').any(|s| {
        s.eq_ignore_ascii_case("$RECYCLE.BIN")
            || s.eq_ignore_ascii_case("System Volume Information")
    }) {
        member_rejected("protected_member_path", raw);
        bail!("拒绝压缩包中的系统目录条目：{raw}");
    }
    if fields.get("Encrypted").is_some_and(|s| s == "+") {
        member_rejected("encrypted_archive", raw);
        bail!("加密压缩包需要人工处理；没有把密码写入进程命令行");
    }
    for field in ["Symbolic Link", "Hard Link", "Reparse", "Alternate Stream"] {
        if fields.get(field).is_some_and(|s| !s.is_empty() && s != "-") {
            member_rejected("link_or_alternate_stream", raw);
            bail!("拒绝带链接、reparse 或备用数据流的压缩包：{raw}");
        }
    }
    let attr = fields.get("Attributes").cloned().unwrap_or_default();
    if attr.split_whitespace().any(|s| s.starts_with('l')) {
        member_rejected("unix_symlink", raw);
        bail!("拒绝 Unix 符号链接条目：{raw}");
    }
    Ok(())
}

/// `l -slt` 输出的逐行解析器：空行结束一个成员块并触发校验汇总。
pub(in crate::archive) struct ListingParser {
    archive: PathBuf,
    fields: BTreeMap<String, String>,
    total: u64,
    count: u64,
    max_entries: u64,
    sizes_complete: bool,
    git_subtrees: HashSet<String>,
}

impl ListingParser {
    pub(in crate::archive) fn new(archive: PathBuf, max_entries: u64) -> Self {
        Self {
            archive,
            fields: BTreeMap::new(),
            total: 0,
            count: 0,
            max_entries,
            sizes_complete: true,
            git_subtrees: HashSet::new(),
        }
    }

    pub(in crate::archive) fn feed(&mut self, err: bool, line: &str) -> Result<()> {
        if err {
            return Ok(());
        }
        if line.trim().is_empty() {
            return self.flush();
        }
        if let Some((key, value)) = line.split_once(" = ") {
            if self.fields.len() >= 100 {
                tracing::error!(
                    event = "archive_protocol_failed",
                    stage = "member_metadata",
                    error_type = "protocol",
                    error_code = "metadata_field_limit",
                    "归档成员元数据字段过多"
                );
                bail!("压缩包元数据异常");
            }
            if self
                .fields
                .insert(key.to_string(), value.to_string())
                .is_some()
            {
                tracing::error!(
                    event = "archive_protocol_failed",
                    stage = "member_metadata",
                    error_type = "protocol",
                    error_code = "duplicate_metadata_field",
                    "归档成员元数据存在重复字段"
                );
                bail!("压缩包元数据有重复字段，无法安全解析");
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let Some(raw) = resolve_member_raw(&self.archive, &mut self.fields) else {
            return Ok(());
        };
        // X-08：根目录本身无需落盘，但仍是归档列出的条目，重复根条目同样计数。
        self.count = self.count.checked_add(1).context("条目计数溢出")?;
        if self.count > self.max_entries {
            member_rejected("entry_limit", &raw);
            bail!("压缩包条目数量超过用户设置的上限");
        }
        if raw == "." || raw == "./" {
            self.fields.clear();
            return Ok(());
        }
        let relative = fsutil::safe_relative(&raw).inspect_err(|_| {
            member_rejected("invalid_member_path", &raw);
        })?;
        let raw = fsutil::path_string(&relative)?.replace('\\', "/");
        reject_unsafe_member(&self.fields, &raw)?;
        // H-06：成员路径里出现 .git 组件时，登记「直接含该 .git 的目录」为整树
        // 排除边界。边界必须在合入前从完整条目清单确定：该目录及全部后代整树
        // 排除，包括 .git 的兄弟条目——只看落盘结果会把兄弟条目先写进用户目录，
        // 而一旦 .git 落盘，该目录在后续扫描里就是永久排除区。
        if let Some(prefix) = git_boundary_prefix(&raw) {
            self.git_subtrees.insert(prefix);
        }
        let attr = self.fields.get("Attributes").cloned().unwrap_or_default();
        let directory = self.fields.get("Folder").is_some_and(|s| s == "+")
            || attr.starts_with('D')
            || attr.starts_with('d');
        let size = match self.fields.get("Size") {
            // 目录条目一律按 0 计入总量：部分引擎会给目录填非 0 Size，导致合入后 expanded!=total 必败。
            _ if directory => 0,
            Some(s) if !s.is_empty() => s.parse::<u64>().context("压缩包条目大小无效")?,
            _ => {
                // 流式单文件包可能不声明展开大小：记为不完整，合入阶段跳过精确大小校验。
                self.sizes_complete = false;
                0
            }
        };
        self.total = self.total.checked_add(size).context("解压总大小溢出")?;
        // X-08：单包与单文件展开体积不另设固定上限（允许 TB 级资料），
        // 仍受条目数、展开比例、空间和文件系统能力约束。
        // 条目信息只在此处做限额/危险校验，不再整包入库：archive_members 表此前
        // 只写不读（上限百万条目的纯写放大），已随表一起删除。
        self.fields.clear();
        Ok(())
    }

    pub(in crate::archive) fn finish(mut self) -> Result<Listing> {
        self.flush()?;
        Ok(Listing {
            total: self.total,
            sizes_complete: self.sizes_complete,
            git_subtrees: self.git_subtrees,
        })
    }
}

// List.cpp 的多行值以独占一行的 { 和 } 包围，但正文里的 } 不转义。
// 只按 ZIP 尾记录确定正文行数，不从尾记录推断实际打开的卷数。
fn zip_comment_lines(archive: &Path, tail: u64) -> Result<usize> {
    use std::io::{Read, Seek, SeekFrom};

    const END_SIZE: usize = 22;
    let mut file = std::fs::File::open(archive).context("无法打开 ZIP 核对注释边界")?;
    let end = file
        .metadata()?
        .len()
        .checked_sub(tail)
        .context("ZIP 尾部长度无效")?;
    let len = end.min((END_SIZE + u16::MAX as usize) as u64);
    file.seek(SeekFrom::Start(end - len))?;
    let mut bytes = vec![0; len as usize];
    file.read_exact(&mut bytes).context("读取 ZIP 注释边界失败")?;
    let mut starts = bytes.windows(END_SIZE).enumerate().filter_map(|(pos, record)| {
        let start = pos + END_SIZE;
        (record.starts_with(b"PK\x05\x06")
            && usize::from(u16::from_le_bytes([record[20], record[21]])) == bytes.len() - start)
            .then_some(start)
    });
    let start = starts.next().context("无法确认 ZIP 注释边界，保留源包")?;
    ensure!(starts.next().is_none(), "ZIP 注释边界有歧义，保留源包");
    // ZipHandler 的 BytesToString 在首个 NUL 处截断；List.cpp 不为末尾 LF 补空行。
    let comment = bytes[start..].split(|&b| b == 0).next().unwrap_or_default();
    let breaks = comment.iter().filter(|&&b| b == b'\n').count();
    ensure!(breaks > 0, "ZIP 多行注释与引擎输出不一致，保留源包");
    Ok(breaks + usize::from(!comment.ends_with(b"\n")))
}

/// 最外层档案头（`l -slt` 无 `-ba`）的逐行解析器：只认首个头块。
pub(in crate::archive) struct VolumeHeaderParser<'a> {
    archive: &'a Path,
    tail: u64,
    zip_comment_pending: bool,
    comment_lines: Option<usize>,
    in_header: bool,
    header_seen: bool,
    kind: String,
    count: Option<usize>,
    multipart: bool,
    new_rar_names: bool,
}

impl<'a> VolumeHeaderParser<'a> {
    pub(in crate::archive) fn new(archive: &'a Path) -> Self {
        Self {
            archive,
            tail: 0,
            zip_comment_pending: false,
            comment_lines: None,
            in_header: false,
            header_seen: false,
            kind: String::new(),
            count: None,
            multipart: false,
            new_rar_names: false,
        }
    }

    pub(in crate::archive) fn feed(&mut self, err: bool, line: &str) -> Result<()> {
        if err {
            return Ok(());
        }
        if let Some(remaining) = self.comment_lines {
            if remaining == 0 {
                ensure!(line == "}", "ZIP 注释结束位置不符，保留源包");
                self.comment_lines = None;
            } else {
                self.comment_lines = Some(remaining - 1);
            }
            return Ok(());
        }
        if std::mem::take(&mut self.zip_comment_pending) && line == "{" {
            let lines = zip_comment_lines(self.archive, self.tail).inspect_err(|error| {
                tracing::warn!(event = "zip_comment_boundary_failed", archive = %self.archive.display(), error = %error, "无法核对 ZIP 全局注释边界");
            })?;
            tracing::debug!(event = "zip_comment_boundary", archive = %self.archive.display(), lines, "已核对 ZIP 全局注释行数");
            self.comment_lines = Some(lines);
            return Ok(());
        }
        let line = line.trim_end();
        if line == "--" && !self.header_seen {
            self.header_seen = true;
            self.in_header = true;
            return Ok(());
        }
        // ZIP 的卷属性在全局注释之后。单行值不会跨行；空值后跟 { 才是多行。
        if self.in_header && self.kind.eq_ignore_ascii_case("zip") && line.starts_with("Comment =") {
            self.zip_comment_pending = line == "Comment =";
            return Ok(());
        }
        if line.starts_with("----") || line.starts_with("Comment =") || line == "{" {
            self.in_header = false;
        }
        if !self.in_header {
            return Ok(());
        }
        if let Some((key, value)) = line.split_once(" = ") {
            match key {
                "Type" => value.clone_into(&mut self.kind),
                "Tail Size" if self.kind.eq_ignore_ascii_case("zip") => {
                    self.tail = value.parse().context("ZIP 尾部长度无效")?;
                }
                "Volumes" => {
                    let value = value.parse::<usize>().context("引擎分卷数量无效")?;
                    ensure!(value > 0, "引擎分卷数量不能为零");
                    self.count = Some(value);
                }
                "Characteristics" => {
                    self.new_rar_names = value.split_whitespace().any(|flag| flag == "NewVolName");
                }
                "Volume Index" => self.multipart = true,
                "Multivolume" => self.multipart |= value == "+",
                _ => {}
            }
        }
        Ok(())
    }

    pub(in crate::archive) fn finish(self) -> Result<ArchiveVolumes> {
        ensure!(self.comment_lines.is_none(), "ZIP 注释未完整结束，保留源包");
        ensure!(
            !self.multipart || self.count.is_some(),
            "引擎未提供可信的实际分卷数量，保留源包"
        );
        Ok(ArchiveVolumes {
            kind: self.kind,
            count: self.count.unwrap_or(1),
            new_rar_names: self.new_rar_names,
        })
    }
}

/// `x` 解码输出的逐行观察器：成员名登记、失败分类与进度回传。
pub(in crate::archive) struct DecodeObserver {
    names: DecoderNames,
    engine_failure: Option<&'static str>,
    #[cfg(windows)]
    space_messages: [(i32, String); 2],
    #[cfg(windows)]
    system_error: bool,
}

impl DecodeObserver {
    pub(in crate::archive) fn new() -> Self {
        Self {
            names: DecoderNames::default(),
            engine_failure: None,
            #[cfg(windows)]
            space_messages: engine_space_messages(),
            #[cfg(windows)]
            system_error: false,
        }
    }

    pub(in crate::archive) fn feed(
        &mut self,
        err: bool,
        line: &str,
        job: &Job,
        label: &str,
    ) -> Result<()> {
        if err && self.engine_failure.is_none() {
            let line = line.trim().strip_prefix("ERROR: ").unwrap_or(line.trim());
            self.engine_failure = if line.starts_with("Unsupported Method") {
                Some("unsupported_method")
            } else if line.starts_with("Wrong password")
                || line.starts_with("Data Error in encrypted file")
            {
                Some("encrypted_or_wrong_password")
            } else if line.starts_with("CRC Failed") || line.starts_with("Data Error") {
                Some("integrity_error")
            } else if line.starts_with("Can not open the file as archive") {
                Some("invalid_or_unsupported_archive")
            } else if line.starts_with("Unexpected end of archive") {
                Some("truncated_archive")
            } else {
                None
            };
        }
        #[cfg(windows)]
        if err {
            if let Some(error) =
                engine_space_error_line(&mut self.system_error, &self.space_messages, line)
            {
                return Err(error).context("7-Zip 报告目标写入空间不足；保留源包并停止本次任务");
            }
        }
        if !err {
            if let Some(member) = line.strip_prefix("- ") {
                return self.names.record(member);
            }
        }
        if line.contains('%') {
            job.context
                .status(format!("正在解压 {label} · {}", line.trim()));
        }
        Ok(())
    }

    pub(in crate::archive) fn engine_failure(&self) -> Option<&'static str> {
        self.engine_failure
    }

    pub(in crate::archive) fn into_renamed(self) -> HashMap<String, DecodedFileName> {
        self.names.renamed
    }
}

/// 解码期间的周期性空间检查（进程回调与假引擎共用同一口径）。
pub(in crate::archive) fn check_decode_reserve(job: &Job) -> Result<()> {
    super::check_reserve(job, None)
}

impl SevenZip {
    fn run_protocol(
        &self,
        command: &mut Command,
        control: &Control,
        line: impl FnMut(bool, &str) -> Result<()>,
        tick: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        #[cfg(test)]
        let result = if let Some(fake) = &self.fake {
            fake.run(command, control, line, tick)
        } else {
            process::run(command, control, line, tick)
        };
        #[cfg(not(test))]
        let result = process::run(command, control, line, tick);
        result.map_err(|error| {
            if error.is::<process::SpawnFailure>() {
                error.context(StopExtraction("无法启动随包 7-Zip；已保留原包并停止整次解压".to_owned()))
            } else {
                error
            }
        })
    }

    /// 列出压缩包条目：声明总大小、大小元数据是否完整、以及 H-06 的 Git 边界子树。
    /// 7-Zip 对 bzip2/xz 等流式格式可能不输出成员 Path，甚至不输出 Size；此时不能把条目静默丢掉，
    /// 否则 total=0 会在合入阶段误报「实际解压量超过压缩包声明」。
    /// 展开比例与空间预检由调用方执行（分母是实际卷集合合计，见 extract_one）。
    pub(in crate::archive) fn list(&self, archive: &Path, job: &mut Job) -> Result<Listing> {
        let control = job.context.control.clone();
        observe_archive("list_members", &control, |boundary_stage| {
            *boundary_stage = "member_listing_protocol";
            let result: Result<Listing> = (|| {
                tracing::debug!(event = "seven_zip_request", action = "list_members", archive = %archive.display(), options = "l -slt -ba -sccUTF-8 -p- --", "请求列出归档条目");
                let mut command = self.command();
                command
                    .args(["l", "-slt", "-ba", "-sccUTF-8", "-p-", "--"])
                    .arg(archive);
                let mut parser = ListingParser::new(archive.to_path_buf(), job.config.max_entries);
                let ctl = job.context.control.clone();
                // 条目校验只读不落库（archive_members 已删除），无需事务壳。
                let run_result = self.run_protocol(
                    &mut command,
                    &ctl,
                    |err, line| parser.feed(err, line),
                    || Ok(()),
                );
                run_result.and_then(|()| parser.finish())
            })();
            if let Ok(listing) = &result {
                tracing::debug!(
                    event = "archive_listing_result",
                    declared_bytes = listing.total,
                    sizes_complete = listing.sizes_complete,
                    git_subtrees = listing.git_subtrees.len(),
                    "归档成员清单结果"
                );
            }
            result
        })
    }
    /// 只读取最外层档案头中的格式与实际卷数。注释和后续内层档案头不具有删除授权。
    pub(super) fn archive_volume_count(
        &self,
        archive: &Path,
        job: &mut Job,
    ) -> Result<ArchiveVolumes> {
        let control = job.context.control.clone();
        observe_archive("volume_count", &control, |boundary_stage| {
            *boundary_stage = "volume_header_protocol";
            let result: Result<ArchiveVolumes> = (|| {
                tracing::debug!(event = "seven_zip_request", action = "volume_count", archive = %archive.display(), options = "l -slt -sccUTF-8 -p- --", "请求读取归档卷信息");
                let mut command = self.command();
                command
                    .args(["l", "-slt", "-sccUTF-8", "-p-", "--"])
                    .arg(archive);
                let mut parser = VolumeHeaderParser::new(archive);
                let ctl = job.context.control.clone();
                let run_result = self.run_protocol(
                    &mut command,
                    &ctl,
                    |err, line| parser.feed(err, line),
                    || Ok(()),
                );
                run_result.with_context(|| "无法确认压缩包实际分卷")?;
                parser.finish()
            })();
            if let Ok(info) = &result {
                tracing::debug!(
                    event = "archive_volume_result",
                    count = info.count,
                    "归档实际分卷数量"
                );
            }
            result
        })
    }
    pub(super) fn decode_into(
        &self,
        job: &Job,
        archive: &Path,
        output: &Path,
        label: &str,
    ) -> Result<HashMap<String, DecodedFileName>> {
        let control = job.context.control.clone();
        observe_archive("decode", &control, |boundary_stage| {
            *boundary_stage = "decoder_process_and_space";
            tracing::debug!(event = "seven_zip_request", action = "extract", archive = %archive.display(), output = %output.display(), options = "x -aou -y -bb1 -bsp2 -bso1 -bse2 -sccUTF-8 -p- -mmt=2 --", "请求解压归档");
            let mut command = self.command();
            command
                .args([
                    "x",
                    "-aou",
                    "-y",
                    "-bb1",
                    "-bsp2",
                    "-bso1",
                    "-bse2",
                    "-sccUTF-8",
                    "-p-",
                    "-mmt=2",
                ])
                .arg(format!("-o{}", fsutil::path_string(output)?))
                .arg("--")
                .arg(archive);
            let mut observer = DecodeObserver::new();
            self.run_protocol(
                &mut command,
                &job.context.control,
                |err, line| observer.feed(err, line, job, label),
                || check_decode_reserve(job),
            )
            .map_err(|error| {
                if error.is::<TaskCancelled>() || stops_extraction(&error) {
                    return error;
                }
                if let Some(reason) = observer.engine_failure() {
                    tracing::error!(event = "seven_zip_decode_failed", stage = "extract", reason, archive = %archive.display(), "7-Zip 报告归档解码失败");
                }
                error.context("解压失败（可能已损坏、加密或格式不受支持）")
            })?;
            // 最后一次写入可能落在周期性检查之间；仍在暂存、未合入也未删源。
            check_decode_reserve(job)?;
            super::verify_renamed_members(output, &observer.names.renamed, &job.context.control)?;
            Ok(observer.into_renamed())
        })
    }
}

/// 单个压缩包的假引擎脚本：清单行、卷头行、解码输出行与暂存落盘文件。
#[cfg(test)]
#[derive(Clone, Default)]
pub(in crate::archive) struct FakeArchive {
    /// `l -slt` 输出行（无需行尾空行，finish 时冲刷末块）。
    pub(in crate::archive) listing: Vec<String>,
    /// 档案头输出行。
    pub(in crate::archive) header: Vec<String>,
    /// 解码写入暂存区的文件：相对路径（`/` 分隔）与内容；以 `/` 结尾表示目录。
    pub(in crate::archive) files: Vec<(String, Vec<u8>)>,
    /// 解码输出的附加行 `(is_stderr, line)`，在成员公告之前喂入观察器。
    pub(in crate::archive) lines: Vec<(bool, String)>,
    /// 解码完成后返回失败（与真实进程非零退出同一处置口径）。
    pub(in crate::archive) fail_decode: bool,
    /// 模拟解码期间收到用户取消。
    pub(in crate::archive) cancel_decode: bool,
    /// 不自动为 `files` 生成 `- 成员` 公告行（重复成员等场景自备 `lines`）。
    pub(in crate::archive) quiet: bool,
}

/// 进程内假引擎注册表（按压缩包文件名匹配），并记录调用以便断言
/// 「解码只执行一次」「预检失败不启动引擎」之类边界。
#[cfg(test)]
pub(in crate::archive) struct FakeEngine {
    archives: std::sync::Mutex<HashMap<String, FakeArchive>>,
    calls: std::sync::Mutex<Vec<String>>,
}

#[cfg(test)]
impl Default for FakeEngine {
    fn default() -> Self {
        Self {
            archives: std::sync::Mutex::new(HashMap::new()),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[cfg(test)]
impl FakeEngine {
    pub(in crate::archive) fn register(&self, archive_name: &str, spec: FakeArchive) {
        self.archives
            .lock()
            .unwrap()
            .insert(archive_name.to_string(), spec);
    }

    pub(in crate::archive) fn call_count(&self, action: &str, archive_name: &str) -> usize {
        let needle = format!("{action}:{archive_name}");
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| **call == needle)
            .count()
    }

    fn record(&self, action: &str, archive: &Path) {
        let name = archive
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.calls.lock().unwrap().push(format!("{action}:{name}"));
    }

    fn archive(&self, archive: &Path) -> FakeArchive {
        let name = archive
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.archives
            .lock()
            .unwrap()
            .get(&name)
            .cloned()
            .unwrap_or_default()
    }

    fn run(
        &self,
        command: &Command,
        control: &Control,
        mut line: impl FnMut(bool, &str) -> Result<()>,
        mut tick: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let args: Vec<_> = command.get_args().collect();
        let (archive, args) = args.split_last().unwrap();
        let (verb, args) = args.split_first().unwrap();
        let archive = Path::new(archive);
        let spec = self.archive(archive);
        control.checkpoint()?;
        if *verb == "l" {
            let output = if args.contains(&std::ffi::OsStr::new("-ba")) {
                self.record("list", archive);
                &spec.listing
            } else {
                self.record("volume_count", archive);
                &spec.header
            };
            return output.iter().try_for_each(|text| line(false, text));
        }
        assert_eq!(*verb, "x");
        self.record("decode", archive);
        let output = args
            .iter()
            .find_map(|arg| arg.to_str()?.strip_prefix("-o"))
            .map(Path::new)
            .unwrap();
        tick()?;
        for (err, text) in &spec.lines {
            line(*err, text)?;
        }
        if !spec.quiet {
            for (rel, _) in &spec.files {
                line(false, &format!("- {rel}"))?;
            }
        }
        for (rel, bytes) in &spec.files {
            let staged = output.join(fsutil::safe_relative(rel.trim_end_matches('/'))?);
            if rel.ends_with('/') {
                std::fs::create_dir_all(&staged)?;
            } else {
                std::fs::create_dir_all(staged.parent().unwrap())?;
                std::fs::write(&staged, bytes)?;
            }
        }
        if spec.cancel_decode {
            control.cancel();
            control.checkpoint()?;
        }
        ensure!(!spec.fail_decode, "7-Zip 退出码 2");
        Ok(())
    }
}
