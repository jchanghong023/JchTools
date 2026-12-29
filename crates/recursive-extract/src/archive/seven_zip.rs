use super::boundaries::{excluded_destination, DestinationParents, GitBoundaries};
#[cfg(not(windows))]
use super::boundaries::{has_hidden_component, inside_git_subtree};
use super::names::{staged_files, DecodedFileName, Listing};
use super::observe::{observe_archive, StopExtraction};
use super::placement::{
    mapped_entry_rel, merge_extracted, plan_directory_renames, plan_volume_renames, MergeOutcome,
};
use super::queue::delete_successful_source;
use super::space::{
    check_expansion_space, check_reserve, skip_git_root, validate_staging, volume_bytes,
    volume_scope_allowed,
};
use super::staging::Staging;
use super::volumes::{
    composite_stream, compressed_stream_kind, enqueue_nested_groups, potential_archive_member,
    VolumeIndex, VolumeScheme, VolumeSet,
};
use anyhow::{bail, ensure, Context, Result};
use jchtools_file_core::{
    fsutil, rules,
    task::{Job, QUARANTINE_DIR_NAME},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

mod protocol;

#[cfg(test)]
pub(super) use protocol::{
    check_decode_reserve, DecodeObserver, FakeArchive, FakeEngine, ListingParser,
    VolumeHeaderParser,
};

pub struct SevenZip {
    pub(super) executable: PathBuf,
    /// 仅测试构建注入的进程内假引擎：离线 UT 以它替代外部 7-Zip 子进程，
    /// 生产构建不存在此字段，引擎选择与调用路径不变。
    #[cfg(test)]
    pub(super) fake: Option<std::sync::Arc<protocol::FakeEngine>>,
}
impl SevenZip {
    pub fn from_bundle() -> Result<Self> {
        // 随包目录与内嵌引擎统一走 resolve_executable：随包路径与 AGENTS §3.1 一致
        // 仅警告放行（LGPL 允许替换外部 7-Zip 引擎），内嵌释放路径保留硬校验。
        // 不再对随包路径做硬哈希 bail——那会拒绝用户自备/替换的引擎，与 LGPL 冲突。
        let executable = jchtools_file_core::engine_bundle::resolve_executable()?;
        tracing::debug!(event = "seven_zip_engine_selected", executable = %executable.display(), "已选择归档引擎");
        Ok(Self {
            executable,
            #[cfg(test)]
            fake: None,
        })
    }
    /// Explicit test/development injection, never inferred from the system PATH.
    pub fn with_executable(executable: &Path) -> Result<Self> {
        Ok(Self {
            executable: fs::canonicalize(executable).context("指定的测试解压引擎不存在")?,
            #[cfg(test)]
            fake: None,
        })
    }
    /// 测试构建专用：以进程内假引擎替代外部子进程，不读写真实引擎路径。
    #[cfg(test)]
    pub(super) fn with_fake(fake: std::sync::Arc<protocol::FakeEngine>) -> Self {
        Self {
            executable: PathBuf::new(),
            fake: Some(fake),
        }
    }
    fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        if let Some(directory) = self.executable.parent() {
            command.current_dir(directory);
        }
        command
    }

    #[cfg(test)]
    pub(super) fn extract_one(&self, job: &mut Job, archive_rel: &str, depth: u32) -> Result<bool> {
        use super::volumes::x10_volume_precheck;
        let archive = fsutil::safe_join(&job.root, archive_rel)?;
        let mut index = VolumeIndex::default();
        let named = index.resolve(&archive, &job.context.control)?;
        if !volume_scope_allowed(job, archive_rel, &named.paths)? {
            return Ok(false);
        }
        x10_volume_precheck(archive_rel, &archive, &named)?;
        self.extract_prechecked(job, archive_rel, depth, &archive, named, &mut index)
    }

    pub(super) fn extract_prechecked(
        &self,
        job: &mut Job,
        archive_rel: &str,
        depth: u32,
        archive: &Path,
        named: VolumeSet,
        index: &mut VolumeIndex,
    ) -> Result<bool> {
        let control = job.context.control.clone();
        observe_archive("extract_one", &control, |boundary_stage| {
            *boundary_stage = "input_volumes";
            job.context.status(format!("检查压缩包：{archive_rel}"));
            let Some(decoded) =
                self.decode_archive_stage(job, archive, archive_rel, boundary_stage, named)?
            else {
                return Ok(false);
            };
            let DecodedArchiveStage {
                volumes,
                stage,
                decoded,
                decoded_names,
                git_subtrees,
                ..
            } = decoded;
            // 解码校验已经完成。目标规划、正式合入或已落盘嵌套包的登记中断都不是坏包；
            // 不再发布后续成员、隔离或删除该源包，也不继续处理队列。
            let publication: Result<bool> = (|| {
                *boundary_stage = "destination_plan";
                let exclusions = rules::build_exclusions(&job.config.exclusions)?;
                let mut git = GitBoundaries::default();
                let mut parents = DestinationParents::with_exclusions(exclusions);
                let base = archive.parent().context("压缩包缺少父目录")?;
                let dir_renames = plan_directory_renames(
                    &job.context.control,
                    &stage.content,
                    base,
                    &job.root,
                    &mut parents,
                    &mut git,
                    &git_subtrees,
                )?;
                let volume_plan = plan_volume_renames(
                    job,
                    &stage.content,
                    base,
                    &dir_renames,
                    &decoded_names,
                    &parents,
                    &mut git,
                    index,
                )?;
                *boundary_stage = "member_output";
                let mut merge = MergeContext {
                    base,
                    decoded_names,
                    dir_renames,
                    volume_plan,
                    restricted: HashSet::new(),
                    git,
                    parents,
                    #[cfg(not(windows))]
                    git_subtrees,
                    nested_members: BTreeMap::new(),
                    quarantine_origins: HashSet::new(),
                    complete: true,
                    stage,
                };
                merge_file_members(job, &mut merge, archive_rel, index)?;
                create_empty_directories(job, &mut merge, archive_rel, index)?;
                job.context.control.check_cancelled()?;
                *boundary_stage = "nested_queue";
                enqueue_nested_groups(job, merge.nested_members, depth + 1, &merge.quarantine_origins, &merge.restricted)
                    .context("已落盘的嵌套包登记失败")?;
                Ok(merge.complete)
            })();
            let complete = match publication {
                Ok(complete) => complete,
                Err(error) if job.context.control.is_cancelled() => return Err(error),
                Err(error) => {
                    job.summary.archives_failed += 1;
                    return Err(error.context(StopExtraction(format!(
                        "解压结果处理未完成（{archive_rel}）；已落盘的结果与源包原位保留，停止整次解压"
                    ))));
                }
            };
            // X-05：只有整包解码与校验成功、全部成员（含空目录）完整落盘后，才永久删除
            // 原包及其实际分卷；失败、部分解开或取消都不启动删除，也不删除仅同主干的文件。
            if complete {
                *boundary_stage = "source_delete";
                delete_successful_source(job, archive_rel, &volumes)?;
                for volume in &volumes {
                    index.removed(volume);
                }
            }
            // 「解压成功」包数由调用方按 complete 口径累加：未完全解开的包要计入失败
            // 并移入「解压失败」（X-06），不得在解压层无条件先记一次成功。
            tracing::debug!(
                event = "archive_extract_result",
                complete,
                volume_count = volumes.len(),
                decoded_bytes = decoded,
                "归档解压结果"
            );
            Ok(complete)
        })
    }

    /// extract_one 的解码前半段：卷集解析、空间校验、暂存创建、引擎解码与复合流
    /// 展开，产出合入前的全部中间状态。返回 None 表示整组按「跳过」处置
    /// （实际卷组越界 / 根含 .git），调用方直接以 Ok(false) 返回。
    fn decode_archive_stage(
        &self,
        job: &mut Job,
        archive: &Path,
        archive_rel: &str,
        boundary_stage: &mut &'static str,
        named: VolumeSet,
    ) -> Result<Option<DecodedArchiveStage>> {
        // 删除与展开比例只能使用引擎证实的实际连续分卷。
        let volumes = if named.paths.len() > 1
            || matches!(named.scheme, VolumeScheme::RarParts | VolumeScheme::OldRar)
        {
            let info = self.archive_volume_count(archive, job)?;
            named.scheme.actual_paths(archive, &info)?
        } else {
            named.paths
        };
        ensure!(
            volume_scope_allowed(job, archive_rel, &volumes)?,
            "实际分卷超出处理范围，整组原位保留"
        );
        // X-08：展开比例的分母是实际卷集合合计，不是主体单卷大小。
        let packed = volume_bytes(&volumes)?;
        *boundary_stage = "member_listing";
        let Listing {
            total,
            sizes_complete,
            git_subtrees,
        } = self.list(archive, job)?;
        let composite = composite_stream(archive);
        if !composite && skip_git_root(job, archive_rel, &git_subtrees)? {
            return Ok(None);
        }
        *boundary_stage = "expansion_space";
        let declared = (sizes_complete && !gzip_size_is_inexact(archive)).then_some(total);
        check_expansion_space(job, declared, packed, 0)?;
        *boundary_stage = "staging_create";
        let stage = Staging::new(&job.root, &job.context)?;
        *boundary_stage = "decode";
        let decoded_names = self.decode_into(job, archive, &stage.content, archive_rel)?;
        // -ba 列项可能透过复合流直接列出 tar 成员，首步解码却只生成中间 tar。
        // 中间物只在本次所有权暂存树内存在，不按最终清单总量校验、不正式落盘入队。
        *boundary_stage = "staging_validation";
        let decoded = validate_staging(
            job,
            &stage.content,
            declared.filter(|_| !composite),
            packed,
            0,
        )?;
        let mut stage_result = DecodedArchiveStage {
            volumes,
            packed,
            stage,
            decoded,
            decoded_names,
            git_subtrees,
        };
        if composite
            && !self.expand_composite_stream(
                job,
                archive_rel,
                matches!(named.scheme, VolumeScheme::Numbered),
                &mut stage_result,
                boundary_stage,
            )?
        {
            return Ok(None);
        }
        Ok(Some(stage_result))
    }

    /// 复合流展开：对解码出的单一内部容器反复「识别格式 → 再解码」，直到得到完整
    /// tar；数字卷可能先重组压缩流，允许这一额外内部步骤，复合包仍只计一层。
    /// 返回 false 表示整组按「跳过」处置（tar 根含 .git），调用方直接以 Ok(false) 返回。
    fn expand_composite_stream(
        &self,
        job: &mut Job,
        archive_rel: &str,
        numbered: bool,
        result: &mut DecodedArchiveStage,
        boundary_stage: &mut &'static str,
    ) -> Result<bool> {
        *boundary_stage = "composite_container";
        let mut opened_tar = false;
        for layer in 0..=u8::from(numbered) {
            let mut member = None;
            for entry in walkdir::WalkDir::new(&result.stage.content)
                .follow_links(false)
                .min_depth(1)
            {
                job.context.control.checkpoint()?;
                let entry = entry?;
                if entry.file_type().is_file() {
                    ensure!(member.is_none(), "复合压缩流解码结果不是单一内部容器");
                    member = Some(entry.into_path());
                }
            }
            let member = member.context("复合压缩流缺少内部 tar 容器")?;
            let format = self.archive_volume_count(&member, job)?.kind;
            let tar = format.eq_ignore_ascii_case("tar");
            ensure!(
                tar || (numbered && layer == 0 && compressed_stream_kind(&format)),
                "复合压缩流未生成合法 tar 容器"
            );
            let listing = self.list(&member, job)?;
            if tar && skip_git_root(job, archive_rel, &listing.git_subtrees)? {
                return Ok(false);
            }
            check_expansion_space(
                job,
                (listing.sizes_complete && !format.eq_ignore_ascii_case("gzip")).then_some(listing.total),
                result.packed,
                result.decoded,
            )?;
            let mut next = Staging::new(&job.root, &job.context)?;
            result.decoded_names = self.decode_into(job, &member, &next.content, archive_rel)?;
            result.decoded = validate_staging(
                job,
                &next.content,
                (tar && listing.sizes_complete).then_some(listing.total),
                result.packed,
                result.decoded,
            )?;
            // 共用容器的清理权随最终工作区转移；失败时仍由原工作区负责。
            // 不在解码前转移，避免失败退出时新工作区先清理、旧工作区仍占用容器。
            if result.stage.remove_container
                && result.stage.directory.parent() == next.directory.parent()
            {
                next.remove_container = true;
                result.stage.remove_container = false;
            }
            result.stage = next;
            if tar {
                result.git_subtrees = listing.git_subtrees;
                opened_tar = true;
                break;
            }
        }
        ensure!(opened_tar, "复合压缩流缺少完整 tar 解码结果");
        Ok(true)
    }
}

// gzip 清单的 ISIZE 只有 32 位，引擎校验后的实际大小才可用于精确比例检查。
fn gzip_size_is_inexact(archive: &Path) -> bool {
    let Some(name) = archive.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let name = match name.rsplit_once('.') {
        Some((base, digits)) if fsutil::is_numbered_volume_digits(digits) => base,
        _ => name,
    };
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("gz") || ext.eq_ignore_ascii_case("tgz"))
}

/// 解码后复核引擎自动改名成员的暂存落点确为普通文件，避免把引擎输出
/// 与实际落盘不一致的成员合入正式位置。
pub(super) fn verify_renamed_members(
    output: &Path,
    renamed: &HashMap<String, DecodedFileName>,
    control: &jchtools_file_core::control::Control,
) -> Result<()> {
    for name in renamed.values() {
        control.checkpoint()?;
        let path = output.join(fsutil::safe_relative(&name.staged)?);
        ensure!(
            fs::symlink_metadata(path)
                .is_ok_and(|metadata| metadata.is_file() && !fsutil::is_link(&metadata)),
            "解码成员改名与引擎输出不一致，未合入任何成员"
        );
    }
    Ok(())
}

/// decode_archive_stage 的聚合结果：合入编排所需的解码产物与校验状态。
struct DecodedArchiveStage {
    volumes: Vec<PathBuf>,
    packed: u64,
    stage: Staging,
    decoded: u64,
    decoded_names: HashMap<String, DecodedFileName>,
    git_subtrees: HashSet<String>,
}

/// 合入期共享状态（原 extract_one 立即执行闭包捕获的上下文）：文件成员合入与
/// 空目录创建两个阶段顺序共用。stage 一并放入：空目录阶段要读 stage.content，
/// 并按容器名匹配改写 stage.remove_container。
struct MergeContext<'a> {
    base: &'a Path,
    decoded_names: HashMap<String, DecodedFileName>,
    dir_renames: HashMap<String, String>,
    volume_plan: super::placement::VolumePlan,
    restricted: HashSet<PathBuf>,
    git: GitBoundaries,
    parents: DestinationParents,
    #[cfg(not(windows))]
    git_subtrees: HashSet<String>,
    nested_members: BTreeMap<PathBuf, BTreeMap<String, PathBuf>>,
    quarantine_origins: HashSet<PathBuf>,
    complete: bool,
    stage: Staging,
}
/// 文件成员合入：逐成员校验、边界过滤、落盘改名并登记嵌套压缩包。
/// 任一成员出错即上抛，调用方以 ? 短路——保证「文件成员合入失败则不创建空目录」。
fn merge_file_members(
    job: &mut Job,
    merge: &mut MergeContext<'_>,
    archive_rel: &str,
    index: &mut VolumeIndex,
) -> Result<()> {
    let MergeContext {
        base,
        decoded_names,
        dir_renames,
        volume_plan,
        restricted,
        git,
        parents,
        #[cfg(not(windows))]
        git_subtrees,
        nested_members,
        quarantine_origins,
        complete,
        stage,
    } = merge;
    // 取消检查用的 Control 按 crate 内既有模式克隆（Arc 共享同一底层状态）：
    // 迭代器只持有克隆件的共享借用，循环体内对 job 的整体可变借用（记账与日志）
    // 才能与其共存；checkpoint 行为与直接经 job.context.control 调用一致。
    let control = job.context.control.clone();
    for entry in staged_files(&stage.content, decoded_names, &control) {
        let (entry, relative) = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if fsutil::is_link(&meta) {
            bail!("解压结果出现链接，已停止合入");
        }
        if !meta.is_file() {
            bail!("解压结果含非普通文件");
        }
        let decoded_name = decoded_names.get(&fsutil::fold_rel(&relative));
        let original = decoded_name.map_or(relative.as_str(), |name| name.original.as_str());
        let mut destination = base.join(fsutil::safe_relative(original)?);
        // X-04：祖先目录因被既有文件占用而整体改名时，成员落盘路径跟随映射。
        if let Some(mapped) = mapped_entry_rel(dir_renames, original) {
            destination = base.join(fsutil::safe_relative(&mapped)?);
        }
        if let Some(target) = volume_plan.renames.get(&relative) {
            destination.clone_from(target);
        }
        let destination_rel = fsutil::relative_string(&job.root, &destination)?;
        let parent = destination.parent().context("目标缺少父目录")?;
        // 占名项可以是隐藏文件、Git 目录或链接；只检查实际父链，
        // 最终占名项本身交给不覆盖改名。系统边界必须先于任何目标探测。
        if git.system_blocked(&job.root, &destination)?
            || parents.excluded(&destination_rel)
            || excluded_destination(&job.root, parent, &job.config, git)?
        {
            record_member_skip(
                job,
                complete,
                archive_rel,
                &destination_rel,
                "目标命中排除/隐藏/系统文件或 Git 目录树设置；原包保留",
                meta.len(),
            )?;
            continue;
        }
        // 非 Windows 上点开头路径组件等价隐藏目录/文件：未开启 include_hidden 时不落盘，
        // 否则会成为扫描不可见的影子内容（engine 扫描按组件剪枝，去重/归类/清理都看不到）。
        #[cfg(not(windows))]
        if !job.config.include_hidden && has_hidden_component(&destination_rel) && !inside_git_subtree(git_subtrees, original) {
            record_member_skip(
                job,
                complete,
                archive_rel,
                &destination_rel,
                "路径含点开头（隐藏）组件，未开启包含隐藏文件；原包保留",
                meta.len(),
            )?;
            continue;
        }
        let (final_path, renamed) =
            match merge_extracted(&job.root, entry.path(), &destination, parents)? {
                MergeOutcome::Placed(path) => (path, false),
                MergeOutcome::Renamed(path) => (path, true),
            };
        job.summary.extracted += 1;
        let final_rel = fsutil::relative_string(&job.root, &final_path)?;
        // 全部成员（含目录）发布后再按实际卷集检查范围：用原始隐藏/系统属性，不修改属性。
        if let Some(name) = final_path.file_name().and_then(|name| name.to_str()) {
            if potential_archive_member(name) {
                index.published(&final_path);
                if volume_plan.restricted.contains(&relative) {
                    restricted.insert(final_path.clone());
                }
                let parent = final_path.parent().context("成员缺少父目录")?.to_path_buf();
                if original.split('/').any(|component| component.eq_ignore_ascii_case(QUARANTINE_DIR_NAME)) {
                    quarantine_origins.insert(parent.clone());
                }
                let name = name.to_ascii_lowercase();
                nested_members.entry(parent).or_default().insert(name, final_path);
            }
        }
        if renamed {
            job.log(
                "解压",
                archive_rel,
                &final_rel,
                "成功",
                "目标已存在：既有文件保持不动，新成员按 H-07 改名落盘（保留扩展名）",
                meta.len(),
            )?;
        } else {
            job.log(
                "解压",
                archive_rel,
                &final_rel,
                "成功",
                "解压并同卷移动",
                meta.len(),
            )?;
        }
    }
    Ok(())
}

/// 空目录创建：文件成员全部合入后，为暂存树中的目录条目补建落盘目录。
/// 任一目录出错即停止合入；已落盘的成员、已创建的目录与原包原位保留。
fn create_empty_directories(
    job: &mut Job,
    merge: &mut MergeContext<'_>,
    archive_rel: &str,
    index: &mut VolumeIndex,
) -> Result<()> {
    let MergeContext {
        base,
        dir_renames,
        git,
        parents,
        #[cfg(not(windows))]
        git_subtrees,
        complete,
        stage,
        ..
    } = merge;
    // Preserve empty archive directories too. Do not merge them before checking for file/dir collisions.
    for entry in walkdir::WalkDir::new(&stage.content)
        .follow_links(false)
        .min_depth(1)
    {
        // 取消在目录操作的安全边界生效：已落盘的成员保留，后续空目录不再创建。
        job.context.control.checkpoint()?;
        let entry = entry?;
        if entry.file_type().is_dir() {
            let rel = fsutil::relative_string(&stage.content, entry.path())?;
            // X-04：目录自身或祖先被改名时，空目录条目落在新名字下（规划阶段已选好）。
            let dest_rel = mapped_entry_rel(dir_renames, &rel).unwrap_or_else(|| rel.clone());
            let dest = base.join(fsutil::safe_relative(&dest_rel)?);
            let root_rel = fsutil::relative_string(&job.root, &dest)?;
            let parent = dest.parent().context("目标缺少父目录")?;
            if git.system_blocked(&job.root, &dest)?
                || parents.excluded(&root_rel)
                || excluded_destination(&job.root, parent, &job.config, git)?
            {
                record_member_skip(
                    job,
                    complete,
                    archive_rel,
                    &root_rel,
                    "目标命中排除/隐藏/系统文件或 Git 目录树设置；原包保留",
                    0,
                )?;
                continue;
            }
            // 非 Windows 上点开头目录组件等价隐藏目录：不创建，否则目录连同其中的
            // 成员都会成为扫描不可见的影子内容（excluded_destination 对尚不存在的
            // 目标判不出"隐藏"，必须按名称判定）。
            #[cfg(not(windows))]
            if !job.config.include_hidden && has_hidden_component(&root_rel) && !inside_git_subtree(git_subtrees, &rel) {
                record_member_skip(
                    job,
                    complete,
                    archive_rel,
                    &root_rel,
                    "路径含点开头（隐藏）组件，未开启包含隐藏文件；原包保留",
                    0,
                )?;
                continue;
            }
            parents.validate(&job.root, parent)?;
            if !dest.try_exists()? {
                if let Err(error) = parents.ensure(&job.root, &dest) {
                    // 最终名被悬空链接等占用（try_exists 跟随链接判为不存在，但名字已被占）：
                    // 与文件成员的应急改名同口径降级为跳过，不让整包解压失败。
                    if fs::symlink_metadata(&dest).is_ok() {
                        record_member_skip(
                            job,
                            complete,
                            archive_rel,
                            &root_rel,
                            &format!("空目录名被既有文件/链接占用且无法创建：{error}；原包保留"),
                            0,
                        )?;
                        continue;
                    }
                    return Err(error).with_context(|| format!("无法创建目录 {}", dest.display()));
                }
            } else if !dest.is_dir() {
                record_member_skip(
                    job,
                    complete,
                    archive_rel,
                    &root_rel,
                    "空目录名与目标处已有文件冲突；原包保留",
                    0,
                )?;
                continue;
            }
            // 文件与空目录共用同一缓存；既有目录也要首次检查链接身份。
            parents.validate(&job.root, &dest)?;
            index.published(&dest);
            // 容器名也是合法普通成员名：一旦作为正式目录合入，即使为空也不能清理。
            // 暂存容器直属所选根，名称仅含 ASCII；比较沿用 Windows 的大小写语义。
            if stage.remove_container
                && stage
                    .directory
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        root_rel == name || (cfg!(windows) && root_rel.eq_ignore_ascii_case(name))
                    })
            {
                stage.remove_container = false;
            }
        }
    }
    Ok(())
}

/// 成员/空目录跳过的同构记账：置否 complete、累加 skipped 计数并写跳过日志。
/// 日志的 phase/source/result 固定为「解压」/ archive_rel /「跳过」，目标相对名、
/// 跳过文案与 size 由调用方提供；三步顺序与原内联写法一致。
fn record_member_skip(
    job: &mut Job,
    complete: &mut bool,
    archive_rel: &str,
    dest_rel: &str,
    reason: &str,
    size: u64,
) -> Result<()> {
    *complete = false;
    job.summary.skipped += 1;
    job.log("解压", archive_rel, dest_rel, "跳过", reason, size)
}
