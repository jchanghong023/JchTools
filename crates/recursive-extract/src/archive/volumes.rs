use super::space::{record_archive_skip, volume_scope_allowed};
use anyhow::{ensure, Context, Result};
use jchtools_file_core::{
    control::Control,
    fsutil, rules,
    task::{enqueue_archive, Job},
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn composite_stream(archive: &Path) -> bool {
    let Some(name) = archive.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let name = match name.rsplit_once('.') {
        Some((rest, digits)) if fsutil::is_numbered_volume_digits(digits) => rest,
        _ => name,
    };
    [
        ".tgz",
        ".tbz2",
        ".txz",
        ".tzst",
        ".tar.gz",
        ".tar.bz2",
        ".tar.xz",
        ".tar.zst",
        ".tar.lzma",
        ".tar.z",
    ]
    .iter()
    .any(|suffix| {
        name.get(name.len().saturating_sub(suffix.len())..)
            .is_some_and(|ending| ending.eq_ignore_ascii_case(suffix))
    })
}

pub(super) fn compressed_stream_kind(kind: &str) -> bool {
    ["gzip", "bzip2", "xz", "zstd", "lzma", "lzma86", "z"]
        .iter()
        .any(|supported| kind.eq_ignore_ascii_case(supported))
}

pub(crate) fn volume_family_key(name: &str) -> Option<String> {
    if let Some(key) = rules::archive_entry_key(name) {
        return Some(key);
    }
    let lower = name.to_ascii_lowercase();
    if let Some(stem) = rar_part_stem(&lower) {
        return rules::archive_entry_key(&format!("{stem}.part1.rar"));
    }
    if numbered_entry(&lower) {
        let (stem, _) = name.rsplit_once('.')?;
        // 构造入口交给同一白名单规则，不能把 part2.rar 当作入口包拒绝。
        return rules::archive_entry_key(&format!("{stem}.001"));
    }
    let tail = rules::old_style_tail(&lower)?;
    // partN.rar 已归入新式族，不能同时充当 partN.r00 的老式主包。
    Some(format!(
        "single:{}",
        fsutil::fold_rel(&format!("{}.{}", tail.stem, tail.main_ext))
    ))
}

pub(super) fn potential_archive_member(name: &str) -> bool {
    volume_family_key(name).is_some()
}

pub(super) fn enqueue_nested_groups(
    job: &mut Job,
    directories: BTreeMap<PathBuf, BTreeMap<String, PathBuf>>,
    depth: u32,
    quarantine_origins: &HashSet<PathBuf>,
    restricted: &HashSet<PathBuf>,
) -> Result<()> {
    use std::sync::atomic::Ordering;
    for (parent, members) in directories {
        let mut groups: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
        for (name, path) in members {
            job.context.control.checkpoint()?;
            if let Some(key) = volume_family_key(&name) {
                groups.entry(key).or_default().push((name, path));
            }
        }
        for members in groups.into_values() {
            job.context.control.checkpoint()?;
            let entry_name = members.iter().position(|(name, _)| rules::archive_name(name));
            let index = entry_name.unwrap_or(0);
            let mut paths: Vec<_> = members.into_iter().map(|(_, path)| path).collect();
            paths.swap(0, index);
            let entry = &paths[0];
            let relative = fsutil::relative_string(&job.root, entry)?;
            job.summary.archives_discovered += 1;
            job.context.control.archives_discovered.fetch_add(1, Ordering::Relaxed);
            if quarantine_origins.contains(&parent) {
                record_archive_skip(job, &relative, "", "新成员已落盘；隔离容器同名目录不继续递归解压")?;
            } else if paths.iter().any(|path| restricted.contains(path)) {
                record_archive_skip(job, &relative, "", "同组有分卷被排除；已落盘的分卷原位保留，不继续递归解压")?;
            } else if volume_scope_allowed(job, &relative, &paths)? {
                enqueue_archive(job, entry, depth)?;
            }
        }
    }
    Ok(())
}

/// 流式压缩包去掉**一层**压缩后缀后的名字；不是流式格式时返回 None。
/// 后缀集合与 X-01 白名单里的压缩流一致（`.tar.<流后缀>` 只去一层，剩下的 `.tar`
/// 由 tar 处理逻辑继续展开）。
fn stream_stem(archive: &Path) -> Option<String> {
    let name = archive.file_name()?.to_str()?.to_string();
    let lower = name.to_ascii_lowercase();
    for suffix in [
        ".tgz", ".tbz2", ".tbz", ".txz", ".tzst", ".bz2", ".gz", ".xz", ".lzma", ".zst", ".z",
    ] {
        if lower.ends_with(suffix) {
            let stem = &name[..name.len() - suffix.len()];
            if stem.is_empty() {
                return None;
            }
            // tgz/tbz/tbz2/txz/tzst 本质是 tar 容器，名字里补回 .tar
            if matches!(suffix, ".tgz" | ".tbz" | ".tbz2" | ".txz" | ".tzst")
                && !stem.to_ascii_lowercase().ends_with(".tar")
            {
                return Some(format!("{stem}.tar"));
            }
            return Some(stem.to_string());
        }
    }
    None
}
/// 流式压缩包（bzip2/xz/gzip）成员名：7-Zip 有时不输出 Path，用包名去掉**一层**压缩后缀合成。
pub(super) fn stream_member_name(archive: &Path) -> String {
    if let Some(stem) = stream_stem(archive) {
        return stem;
    }
    let name = archive
        .file_name()
        .map_or_else(|| "content".into(), |s| s.to_string_lossy().into_owned());
    match archive.file_stem() {
        Some(stem) => stem.to_string_lossy().into_owned(),
        None => name,
    }
}

/// 解析 RAR 新式分卷名：把小写文件名拆成主干与 `.partN` 的数字串。
/// 与 rules 的分卷规则对齐：ASCII 正整数，允许前导零且不受整数机器宽度限制；
/// report.partial.rar、report.part0.rar 不得当作分卷。
fn split_rar_part(name: &str) -> Option<(&str, &str)> {
    let base = name.strip_suffix(".rar")?;
    let (stem, part) = base.rsplit_once(".part")?;
    (!part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
        && part.bytes().any(|b| b != b'0'))
    .then_some((stem, part))
}
/// 将小写文件名解析为 RAR 新式分卷主干（去掉末尾 `.partN.rar` 后的部分）。
pub(super) fn rar_part_stem(name: &str) -> Option<&str> {
    split_rar_part(name).map(|(stem, _)| stem)
}
/// part rar 族的卷号数字串（`a.part01.rar` → `01`），判定与 [`rar_part_stem`] 同口径。
fn part_digits(name: &str) -> Option<&str> {
    split_rar_part(name).map(|(_, part)| part)
}

pub(super) struct ArchiveVolumes {
    pub(super) kind: String,
    pub(super) count: usize,
    pub(super) new_rar_names: bool,
}

/// 分卷命名仅描述引擎逐卷打开时使用的路径；是否多卷以及实际数量必须由引擎确认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VolumeScheme {
    Single,
    RarParts,
    Numbered,
    OldRar,
    SplitZip,
}
impl VolumeScheme {
    pub(super) fn actual_paths(
        self,
        archive: &Path,
        info: &ArchiveVolumes,
    ) -> Result<Vec<PathBuf>> {
        let kind = &info.kind;
        let count = info.count;
        if count == 1 {
            return Ok(vec![archive.to_path_buf()]);
        }
        let compatible = match self {
            Self::RarParts | Self::OldRar => {
                kind.eq_ignore_ascii_case("rar") || kind.eq_ignore_ascii_case("rar5")
            }
            Self::Numbered => kind.eq_ignore_ascii_case("split"),
            Self::SplitZip => kind.eq_ignore_ascii_case("zip"),
            Self::Single => false,
        };
        ensure!(compatible, "引擎格式与分卷命名不一致，保留源包");
        let name = archive
            .file_name()
            .and_then(|name| name.to_str())
            .context("无效分卷名称")?;
        // X-10：档案头证明卷数，但不能扩大精确命名族的删除授权。
        // RAR5 固定递增主干数字；旧版 RAR 仅在 NewVolName 置位时如此。
        let new_names = info.new_rar_names || kind.eq_ignore_ascii_case("rar5");
        ensure!(
            self != Self::OldRar || !new_names,
            "RAR 新式卷名不属于老式 .rNN 命名族，保留源包"
        );
        ensure!(
            self != Self::RarParts || new_names,
            "RAR 老式卷名不属于 part 命名族，保留源包"
        );
        ensure!(
            match self {
                Self::OldRar => count <= 101,
                Self::SplitZip => count <= 100,
                _ => true,
            },
            "实际卷数超出 X-10 精确命名族，保留源包"
        );
        let (base, _) = name.rsplit_once('.').context("无效分卷名称")?;
        let mut rar_number = if self == Self::RarParts {
            base.as_bytes()
                .iter()
                .rposition(u8::is_ascii_digit)
                .map(|last| {
                    let end = last + 1;
                    let start = base.as_bytes()[..end]
                        .iter()
                        .rposition(|byte| !byte.is_ascii_digit())
                        .map_or(0, |position| position + 1);
                    (start, end, name.as_bytes()[start..end].to_vec())
                })
        } else {
            None
        };
        let mut paths = vec![archive.to_path_buf()];
        for index in 1..count {
            let next = match self {
                Self::RarParts | Self::OldRar => {
                    if let Some((start, end, digits)) = &mut rar_number {
                        let mut carry = true;
                        for digit in digits.iter_mut().rev() {
                            if *digit == b'9' {
                                *digit = b'0';
                            } else {
                                *digit += 1;
                                carry = false;
                                break;
                            }
                        }
                        if carry {
                            digits.insert(0, b'1');
                        }
                        format!(
                            "{}{}{}",
                            &name[..*start],
                            std::str::from_utf8(digits)?,
                            &name[*end..]
                        )
                    } else {
                        format!("{base}.r{:02}", index - 1)
                    }
                }
                Self::Numbered => format!("{base}.{:03}", index + 1),
                Self::SplitZip => format!("{base}.z{index:02}"),
                Self::Single => unreachable!(),
            };
            let path = archive.with_file_name(next);
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("实际分卷不可访问：{}", path.display()))?;
            ensure!(
                metadata.file_type().is_file() && !fsutil::is_link(&metadata),
                "实际分卷不是普通文件，保留源包：{}",
                path.display()
            );
            paths.push(path);
        }
        Ok(paths)
    }
}

/// 名称是否以规范 ASCII 数字分卷后缀结尾（最少三位补零，超过三位自然增长）。
/// 主干按末点切分；`.000` 保留在族中，由预检整组拒绝非法起始卷。
pub(super) fn numbered_entry(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(stem, digits)| !stem.is_empty() && fsutil::is_numbered_volume_digits(digits))
}

/// 候选组供可逆隔离使用；成功删除前必须转换成经引擎确认的实际卷集合。
#[derive(Debug)]
pub(super) struct VolumeSet {
    pub(super) paths: Vec<PathBuf>,
    pub(super) scheme: VolumeScheme,
    /// X-10 part rar 命名歧义组（同一卷号数值存在多种补零写法，如 part1 与
    /// part01 并存）的描述；Some 时调用方必须整组按失败包处置——不猜测归属、
    /// 不解码删源。宽匹配的 paths 仍是整组卷，隔离可复用。
    pub(super) part_ambiguity: Option<String>,
}

/// X-10：该文件是老式族尾卷、且同目录没有对应主包（`主干.zip`/`主干.rar`）。
/// 只发现这些尾卷时整组按失败包处置并报告缺主包（X-10：缺入口仍是一组失败包）。
/// X-10 卷集形态预检（纯文件系统判定，不依赖 7-Zip 引擎）：命名歧义组、老式族
/// 缺主包、part rar 缺首卷、数字尾卷缺入口，任一命中即整组按失败包隔离。
/// E-05 边界：这类隔离不是解压，不得因宿主无引擎而被整体报错吞掉——预检必须
/// 先于引擎解析执行（回归：CI run 37131023474 上缺首卷组因引擎解析前置报错，
/// 未能按 X-06 隔离）。
pub(super) fn x10_volume_precheck(
    archive_rel: &str,
    archive: &Path,
    named: &VolumeSet,
) -> Result<()> {
    // X-10：同主干混用补零模式（如 part1 与 part01 并存）是命名歧义组：
    // 列出全部歧义卷，不猜测归属、不解码删源——整组按失败包走 X-06 隔离。
    if let Some(ambiguity) = &named.part_ambiguity {
        anyhow::bail!("X-10 命名歧义分卷组：{archive_rel}（{ambiguity}）");
    }
    // X-10：老式 zip/rar 族只发现尾卷、没有主包时整组按失败包处置并报告缺主包，
    // 不把尾卷交给引擎猜格式（引擎对孤立 .zNN/.rNN 的报错只会说「无法打开」，
    // 指向不了真正原因）。
    if missing_old_style_main(archive) {
        anyhow::bail!(
            "老式分卷族缺主包：{archive_rel}（只发现 .zNN/.rNN 尾卷，未找到 主干.zip/主干.rar）"
        );
    }
    // X-10：part rar 族缺首卷——当前卷是 partN（N≥2）且同目录没有对应宽度的
    // part1 入口（缺首卷组由扫描按代表入队）。整组按失败包处置并报告缺首卷，
    // 不把余卷当独立包或交给引擎猜。附录 E：a.part02+a.part03 缺 01 → 一组
    // 缺首卷失败，不当两个完整 rar 解压。
    if let Some(reason) = missing_part_rar_first(archive, named) {
        anyhow::bail!("part rar 分卷族缺首卷：{archive_rel}（{reason}）");
    }
    // X-10：.000 不是入口；它即使与 .001 或后续卷共存也使整组非法。
    // 入口扫描会将 .000 入队，后续卷检查也必须能从卷集合中发现它。
    if named.scheme == VolumeScheme::Numbered {
        if let Some(zero) = named.paths.iter().find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".000"))
        }) {
            anyhow::bail!(
                "数字尾卷族包含非法起始卷：{archive_rel}（{}）",
                zero.display()
            );
        }
    }
    // X-10：数字尾卷族缺入口——规范编号 ≥ 2 且同目录没有 .001 入口。
    // .000 已在上面作为非法起始卷单独拒绝，不得用它替代 .001。
    if let Some(stem) = missing_numbered_entry(archive) {
        anyhow::bail!("数字尾卷族缺起始卷：{archive_rel}（未找到 {stem}.001 入口卷）");
    }
    if named.scheme != VolumeScheme::Single {
        let mut numbers = Vec::with_capacity(named.paths.len());
        for path in &named.paths {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .context("分卷名称无法无损表示")?
                .to_ascii_lowercase();
            let number = match named.scheme {
                VolumeScheme::Numbered => name
                    .rsplit_once('.')
                    .context("无效数字分卷名")?
                    .1
                    .parse::<u64>()
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "X-10 分卷不全：{archive_rel}（编号超出本组可能的连续范围）"
                        )
                    })?,
                VolumeScheme::RarParts => part_digits(&name)
                    .context("无效 part 分卷名")?
                    .parse::<u64>()
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "X-10 分卷不全：{archive_rel}（编号超出本组可能的连续范围）"
                        )
                    })?,
                VolumeScheme::OldRar | VolumeScheme::SplitZip => {
                    if rules::old_style_tail(&name).is_some() {
                        let number = name[name.len() - 2..].parse::<u64>()?;
                        if named.scheme == VolumeScheme::OldRar {
                            number + 1
                        } else {
                            number
                        }
                    } else {
                        0
                    }
                }
                VolumeScheme::Single => unreachable!(),
            };
            numbers.push(number);
        }
        numbers.sort_unstable();
        let start = u64::from(matches!(
            named.scheme,
            VolumeScheme::Numbered | VolumeScheme::RarParts
        ));
        for (offset, number) in numbers.into_iter().enumerate() {
            ensure!(
                number == start + u64::try_from(offset)?,
                "X-10 分卷不全：{archive_rel}（缺起始编号或中间断号）"
            );
        }
    }
    Ok(())
}

pub(super) fn missing_old_style_main(archive: &Path) -> bool {
    let Some(name) = archive.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let Some(tail) = rules::old_style_tail(&lower) else {
        return false;
    };
    let Some(main) = tail.main_name() else {
        return true;
    };
    !fs::symlink_metadata(archive.with_file_name(main))
        .is_ok_and(|metadata| metadata.file_type().is_file())
}

/// X-10：该文件是 partN（N≥2）的分卷、且同目录没有同主干同宽度的 part1 入口。
/// 返回缺首卷的说明；不是该形态或入口在场时返回 None。任意补零写法均以卷号 1 为入口，
/// 同主干宽度冲突由卷集解析另行判为命名歧义。
fn missing_part_rar_first(archive: &Path, named: &VolumeSet) -> Option<String> {
    let name = archive.file_name().and_then(|s| s.to_str())?;
    let lower = name.to_ascii_lowercase();
    let (stem, digits) = split_rar_part(&lower)?;
    let number = digits.trim_start_matches('0');
    if number == "1" {
        return None;
    }
    // 入口按卷号数值判定（X-10「位数超过最小宽度时自然增长」）：`part1` 在场
    // 即有入口，任何写法（part1/part01/part001）都算——按当前卷的补零宽度拼
    // `part01` 会把完整无补零 10+ 卷集（…part9 + part10）误判成缺首卷。
    if named.paths.iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                part_digits(&name.to_ascii_lowercase())
                    .is_some_and(|digits| digits.trim_start_matches('0') == "1")
            })
    }) {
        return None;
    }
    Some(format!(
        "未找到 {stem} 命名族的入口卷（part1，任意补零写法）"
    ))
}

/// X-10：该文件是数字尾卷族的规范编号（≥ 2）、且同目录没有 `.001` 入口
///（也没有作为可识别非法起始入队的 `.000`）。返回主干名供错误指认。
fn missing_numbered_entry(archive: &Path) -> Option<String> {
    let name = archive.file_name().and_then(|s| s.to_str())?;
    let lower = name.to_ascii_lowercase();
    if !numbered_entry(&lower) {
        return None;
    }
    let (stem, digits) = lower.rsplit_once('.')?;
    // 已确认规范语法；除 .000/.001 外均是后续卷，不受机器整数宽度限制。
    if matches!(digits, "000" | "001") {
        return None;
    }
    if ["001", "000"].iter().any(|digits| {
        fs::symlink_metadata(archive.with_file_name(format!("{stem}.{digits}")))
            .is_ok_and(|metadata| metadata.is_file() && !fsutil::is_link(&metadata))
    }) {
        return None;
    }
    Some(stem.to_string())
}

/// RAR part 编号中显式前导零代表最小补零宽度；无前导零时返回 None。
fn part_padding_width(digits: &str) -> Option<usize> {
    let natural_width = digits.trim_start_matches('0').len().max(1);
    (digits.len() > natural_width).then_some(digits.len())
}

/// X-10：单个 part rar 候选的两处歧义状态更新——补零宽度与已见卷号写法的记录，
/// 任一冲突即写入歧义描述。判定结果与消息文本与原内联写法一致；
/// 主体自身（首卷）的无条件初始化仍留在卷集解析中。
fn note_part_candidate(
    digits: &str,
    padded_width: &mut Option<usize>,
    part_seen: &mut HashMap<String, String>,
    part_ambiguity: &mut Option<String>,
) {
    if let Some(width) = part_padding_width(digits) {
        match *padded_width {
            Some(existing) if existing != width => {
                part_ambiguity.get_or_insert_with(|| "同一主干混用不同补零位数".to_string());
            }
            None => *padded_width = Some(width),
            _ => {}
        }
    }
    let key = digits.trim_start_matches('0');
    match part_seen.get(key) {
        Some(existing) if existing != digits && part_ambiguity.is_none() => {
            *part_ambiguity = Some(format!(
                "同一卷号存在多种补零写法（{existing} 与 {digits} 并存）"
            ));
        }
        None => {
            part_seen.insert(key.to_string(), digits.to_string());
        }
        _ => {}
    }
}

type Families = HashMap<String, HashSet<PathBuf>>;

/// 本轮队列共享的目录索引。只索引名称，链接与文件类型在取出候选族时判定。
/// 发布、删除和隔离同步更新已建立的索引；不缓存中途取消或读取失败的半份目录。
#[derive(Default)]
pub(super) struct VolumeIndex {
    directories: HashMap<PathBuf, Families>,
}

// 保留 Path 的分隔符比较语义；索引只折叠键，文件操作仍用原始拼写。
fn directory_key(dir: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(name) = dir.to_str() {
        return std::borrow::Cow::Owned(PathBuf::from(fsutil::fold_rel(name)));
    }
    std::borrow::Cow::Borrowed(dir)
}

impl VolumeIndex {
    fn directory(&mut self, dir: &Path, control: &Control, planning: bool) -> Result<&Families> {
        control.checkpoint()?;
        let key = directory_key(dir);
        if !self.directories.contains_key(key.as_ref()) {
            let mut families = Families::new();
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(error) if planning && error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(self.directories.entry(key.into_owned()).or_default());
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("无法枚举分卷目录：{}", dir.display()))
                }
            };
            for entry in entries {
                control.checkpoint()?;
                let entry =
                    entry.with_context(|| format!("读取分卷目录项失败：{}", dir.display()))?;
                if let Some(key) = entry.file_name().to_str().and_then(volume_family_key) {
                    families.entry(key).or_default().insert(entry.path());
                }
            }
            tracing::debug!(event = "archive_volume_index_ready", path = %dir.display(), families = families.len(), "目录分卷索引已建立");
            return Ok(self.directories.entry(key.into_owned()).or_insert(families));
        }
        Ok(&self.directories[key.as_ref()])
    }

    pub(super) fn occupied(&mut self, dir: &Path, control: &Control) -> Result<&Families> {
        self.directory(dir, control, true)
    }

    fn indexed_parent(&mut self, path: &Path) -> Option<&mut Families> {
        self.directories.get_mut(directory_key(path.parent()?).as_ref())
    }

    pub(super) fn published(&mut self, path: &Path) {
        if let Some(families) = self.indexed_parent(path) {
            if let Some(key) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(volume_family_key)
            {
                families.entry(key).or_default().insert(path.to_owned());
            }
        }
    }

    pub(super) fn removed(&mut self, path: &Path) {
        let Some(families) = self.indexed_parent(path) else {
            return;
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let Some(key) = volume_family_key(name) else {
            return;
        };
        if let Some(paths) = families.get_mut(&key) {
            if !paths.remove(path) && cfg!(windows) {
                // 引擎确认的连续卷名可能与磁盘实际拼写大小写不同。
                let folded = fsutil::fold_rel(name);
                paths.retain(|other| {
                    other
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_none_or(|n| fsutil::fold_rel(n) != folded)
                });
            }
            if paths.is_empty() {
                families.remove(&key);
            }
        }
    }

    pub(super) fn resolve(&mut self, archive: &Path, control: &Control) -> Result<VolumeSet> {
        resolve_volumes(self, archive, control)
    }
}

/// 普通 7z/tar/gz 等无兄弟卷的格式不枚举目录。
fn resolve_volumes(
    index: &mut VolumeIndex,
    archive: &Path,
    control: &Control,
) -> Result<VolumeSet> {
    let name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .context("无效压缩包名称")?
        .to_ascii_lowercase();
    let scheme = if rar_part_stem(&name).is_some() {
        VolumeScheme::RarParts
    } else if numbered_entry(&name) {
        VolumeScheme::Numbered
    } else if let Some(tail) = rules::old_style_tail(&name) {
        if tail.main_ext == "zip" { VolumeScheme::SplitZip } else { VolumeScheme::OldRar }
    } else if name.ends_with(".rar") {
        VolumeScheme::OldRar
    } else if name.ends_with(".zip") {
        VolumeScheme::SplitZip
    } else {
        return Ok(VolumeSet {
            paths: vec![archive.to_path_buf()],
            scheme: VolumeScheme::Single,
            part_ambiguity: None,
        });
    };
    let parent = archive.parent().context("压缩包缺少目录")?;
    let key = volume_family_key(&name).context("无法识别分卷命名族")?;
    let families = index.directory(parent, control, false)?;
    let mut paths = vec![archive.to_path_buf()];
    // X-10 part rar 命名歧义检测：混用补零宽度或同一卷号有不同写法都不猜测归属。
    // 键为去前导零的十进制串，正整数卷号不受机器整数宽度限制。
    let mut part_ambiguity: Option<String> = None;
    let mut padded_width: Option<usize> = None;
    let mut part_seen: HashMap<String, String> = HashMap::new();
    if matches!(scheme, VolumeScheme::RarParts) {
        if let Some(digits) = part_digits(&name) {
            part_seen.insert(
                digits.trim_start_matches('0').to_string(),
                digits.to_string(),
            );
            padded_width = part_padding_width(digits);
        }
    }
    let entry_name = archive.file_name();
    let mut folded_entry = None;
    for path in families.get(&key).into_iter().flatten() {
        control.checkpoint()?;
        // 同一目录索引中的入口可能来自另一种目录或文件名大小写拼写。
        if path.file_name() == entry_name
            || (cfg!(windows)
                && path.file_name().and_then(|n| n.to_str()).is_some_and(|candidate| {
                    let entry = folded_entry.get_or_insert_with(|| fsutil::fold_rel(&name));
                    fsutil::fold_rel(candidate) == *entry
                }))
        {
            continue;
        }
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("读取候选分卷属性失败：{}", path.display()))?;
        if !metadata.is_file() && !fsutil::is_link(&metadata) {
            continue;
        }
        if scheme == VolumeScheme::RarParts {
            let candidate = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("无效分卷名称")?
                .to_ascii_lowercase();
            if let Some(digits) = part_digits(&candidate) {
                note_part_candidate(
                    digits,
                    &mut padded_width,
                    &mut part_seen,
                    &mut part_ambiguity,
                );
            }
        }
        paths.push(path.clone());
    }
    if part_ambiguity.is_none()
        && padded_width.is_some_and(|width| {
            part_seen.values().any(|digits| {
                let natural_width = digits.trim_start_matches('0').len().max(1);
                digits.len() != width.max(natural_width)
            })
        })
    {
        part_ambiguity = Some("同一主干混用补零模式".to_string());
    }
    // 列出全部歧义卷：整组卷清单随描述一并返回（X-10「列出全部歧义卷」）。
    let part_ambiguity = part_ambiguity.map(|reason| {
        let names = paths
            .iter()
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .collect::<Vec<_>>()
            .join("、");
        format!("{reason}；整组卷：{names}")
    });
    Ok(VolumeSet {
        paths,
        scheme,
        part_ambiguity,
    })
}
