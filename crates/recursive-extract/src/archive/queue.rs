use super::observe::{observe_archive, stops_extraction, SourceCleanupFailure, StopExtraction};
use super::placement::quarantine;
use super::seven_zip::SevenZip;
use super::space::{check_reserve, record_archive_skip, volume_scope_allowed};
use super::volumes::{x10_volume_precheck, VolumeIndex, VolumeSet};
use anyhow::{ensure, Result};
use jchtools_file_core::{config::DeleteMode, fsutil, task::Job};
use rusqlite::OptionalExtension;
use std::{fs, path::PathBuf, sync::atomic::Ordering};

/// X-05：完整解开的原包与其实际分卷按永久删除处置（`volumes` 已在解压前按命名口径
/// 与档案级佐证门校验：主体 + 精确命名兄弟卷 + 已证实的宽命名兄弟卷）。
/// 复用 [`Job::delete_path`] 的既有语义（审计日志、删除计数、files 行失活），删除方式
/// 固定为永久删除，不受目录整理的全局删除方式影响。
/// 每个卷删除前检查取消：取消后不再启动后续删除（已落盘结果与未删除的卷保留）。
/// 删除失败即如实上抛为任务级中止（不是包损坏）：解压结果已落盘，未删除的卷保留在
/// 原位置，不做隔离、不虚计成功、也不回滚已删除的卷（X-05 不承诺多卷删除事务性）。
pub(super) fn delete_successful_source(
    job: &mut Job,
    archive_rel: &str,
    volumes: &[PathBuf],
) -> Result<()> {
    ensure!(
        volume_scope_allowed(job, archive_rel, volumes)?,
        "实际卷组含范围外项，禁止删源"
    );
    for (index, volume) in volumes.iter().enumerate() {
        // 取消在文件操作的安全边界生效：取消后不再启动任何删除。
        if let Err(error) = job.context.control.checkpoint() {
            return Err(record_cancelled_cleanup(job, archive_rel, volumes, index, None, error));
        }
        let expected = fsutil::snapshot(volume).ok();
        let reason = if index == 0 {
            "已完全解压落盘：按 X-05 永久删除原包"
        } else {
            "已完全解压落盘：按 X-05 随主体一并永久删除分卷"
        };
        tracing::debug!(event = "archive_source_delete_started", path = %volume.display(), volume_index = index, volume_count = volumes.len(), mode = "permanent", "开始删除已解压源卷");
        if let Err(error) = job.delete_path(
            volume,
            expected.as_ref(),
            DeleteMode::Permanent,
            reason,
            true,
        ) {
            // 删除后的记录也可能失败；复核当前卷自身的状态，不读取卷数据。
            let state = match fs::symlink_metadata(volume) {
                Ok(_) => "原位保留",
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => "已删除",
                Err(_) => "无法确认是否仍在",
            };
            if job.context.control.is_cancelled() {
                return Err(record_cancelled_cleanup(job, archive_rel, volumes, index, Some(state), error));
            }
            let locations = cleanup_locations(volumes, index, Some(state));
            let stop = SourceCleanupFailure(format!(
                "解压已完全落盘，但源包清理失败：{error:#}；不隔离、不回滚、不继续处理后续包。\n{locations}"
            ));
            tracing::error!(event = "archive_source_delete_failed", path = %volume.display(), state, error_code = error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).and_then(std::io::Error::raw_os_error), "源卷删除或记录失败，停止处理后续卷");
            return Err(stop.into());
        }
        tracing::debug!(event = "archive_source_delete_completed", path = %volume.display(), "已删除并记录源卷");
    }
    Ok(())
}

fn cleanup_locations(volumes: &[PathBuf], index: usize, current: Option<&str>) -> String {
    use std::fmt::Write as _;
    let mut locations = String::new();
    for (i, volume) in volumes.iter().enumerate() {
        let state = if i < index {
            "已删除"
        } else if i == index {
            current.unwrap_or("未尝试删除（保留原位）")
        } else {
            "未尝试删除（保留原位）"
        };
        let _ = writeln!(locations, "{state}：{}", volume.display());
    }
    locations
}

fn record_cancelled_cleanup(
    job: &mut Job, archive: &str, volumes: &[PathBuf], index: usize,
    current: Option<&str>, error: anyhow::Error,
) -> anyhow::Error {
    let locations = cleanup_locations(volumes, index, current);
    let detail = format!("用户取消源包清理；解压结果已经落盘，不隔离、不回滚。\n{locations}");
    let _ = job.log("删除", archive, "", "清理已取消", &detail, 0);
    error.context(detail)
}

/// 归档行状态落库（pending→running→done/failed）：五处 UPDATE 收进同一 helper，
/// state 只取调用方传入的固定字面量。
fn set_archive_state(job: &mut Job, id: i64, state: &'static str) -> Result<()> {
    job.db.conn.execute(
        &format!("UPDATE archives SET state='{state}' WHERE id=?1"),
        [id],
    )?;
    Ok(())
}

/// 解压结果的三分支处置（DB 状态 → 取消检查 → 隔离 → 计数，顺序原样保留）：
/// Ok(true) 计成功并记「已完全解开」；Ok(false) 计失败并隔离原包；Err 先标 failed，
/// 取消错误直接上抛；任务级中止（空间不足、发布中断或删源失败）以 Err 返回，交主循环用
/// ? 传播——与原内联 return 一致，同样跳过尾部结果日志与 completed 计数。
fn settle_archive_result(
    job: &mut Job,
    id: i64,
    relative: &str,
    result: Result<bool>,
    index: &mut VolumeIndex,
) -> Result<()> {
    match result {
        Ok(true) => {
            set_archive_state(job, id, "done")?;
            // X-05/X-07：完全解开的包（含全部分卷）已在 extract_one 尾部永久删除，
            // 删除失败会以任务级中止上抛、走不到这里；同次任务里该包已标 done，
            // 不会再入队（X-07/H-04）。
            job.summary.archives_ok += 1;
            job.log(
                "解压",
                relative,
                "",
                "成功",
                "已完全解开；原包与分卷按 X-05 永久删除",
                0,
            )?;
        }
        Ok(false) => {
            set_archive_state(job, id, "done")?;
            job.summary.archives_failed += 1;
            job.log(
                "解压",
                relative,
                "",
                "未完全解开",
                "有成员被跳过或未落盘（排除规则/Git 目录树/目标冲突无法落位）；原包保留",
                0,
            )?;
            // X-06：隔离自身失败（容器被占用、无法分配目标名或某卷移动失败）时，
            // 该失败包原地保留并记录隔离失败原因与未移动源项位置，其余包可继续。
            settle_isolation(job, relative, "未能完全解开：有成员被跳过或无法在处理范围内完整落盘", index)?;
        }
        Err(error) => {
            // 归档行先标 failed，避免永久停在 running。
            set_archive_state(job, id, "failed")?;
            // 用户主动取消：上抛取消错误，不隔离、不累加失败计数、不写失败日志
            // （与 apply_with 的取消口径一致）。单出口，避免双写 failed/误计失败。
            if job.context.control.is_cancelled() {
                return Err(error);
            }
            // X-06/X-08：空间不足、发布中断与删源失败不是包损坏；源项原位保留，
            // 不隔离本包、不继续处理后续包。
            if stops_extraction(&error) {
                job.summary.errors += 1;
                tracing::error!(
                    event = "archive_item_disposition",
                    decision = "preserve_source_stop_batch",
                    quarantined = false,
                    source = %relative,
                    reason = %jchtools_foundation::logging::safe_error(&format!("{error:#}")),
                    "保留源包并停止整次解压"
                );
                let (phase, result) = if error.is::<SourceCleanupFailure>() {
                    ("删除", "失败")
                } else {
                    ("解压", "中止")
                };
                let _ = job.log(phase, relative, "", result, &format!("{error:#}"), 0);
                return Err(error);
            }
            job.summary.archives_failed += 1;
            job.summary.errors += 1;
            job.log("解压", relative, "", "失败", &format!("{error:#}"), 0)?;
            // X-06：解压出错（损坏/加密/不支持/触上限）的原包移入「解压失败」。
            // 隔离自身失败时记录隔离失败原因与原包位置，不中止其余包的处理。
            settle_isolation(job, relative, &format!("解压失败：{error:#}"), index)?;
        }
    }
    Ok(())
}

fn settle_isolation(
    job: &mut Job,
    relative: &str,
    reason: &str,
    index: &mut VolumeIndex,
) -> Result<()> {
    if let Err(error) = quarantine(job, relative, reason, index) {
        job.summary.errors += 1;
        let disk_stopped = stops_extraction(&error);
        tracing::error!(
            event = "archive_item_disposition",
            decision = if disk_stopped { "disk_full_stop_batch" } else { "continue_batch" },
            quarantined = false,
            "未完成源包隔离"
        );
        let detail = format!("隔离未完成；已经移动和原位保留的源项见卷集明细：{error:#}");
        job.log("解压", relative, "", "隔离失败", &detail, 0)?;
        if disk_stopped {
            return Err(error.context("隔离时磁盘已满；保留未移动源项并停止整次解压"));
        }
    } else {
        tracing::info!(event = "archive_item_disposition", decision = "continue_batch", quarantined = true, "失败源包已隔离");
    }
    job.context.control.check_cancelled()
}

/// 范围受限和卷无法打开按跳过处理；枚举或检查本身失败不是包损坏。
fn preflight_volumes(
    job: &mut Job,
    relative: &str,
    path: &std::path::Path,
    index: &mut VolumeIndex,
) -> Result<Option<VolumeSet>> {
    let named = index.resolve(path, &job.context.control)?;
    if !volume_scope_allowed(job, relative, &named.paths)? {
        return Ok(None);
    }
    for volume in &named.paths {
        job.context.control.checkpoint()?;
        if let Err(error) = fs::File::open(volume) {
            let volume = fsutil::relative_string(&job.root, volume)?;
            record_archive_skip(
                job,
                relative,
                &volume,
                &format!("无法读取压缩包或分卷：{error}；整组原位保留"),
            )?;
            return Ok(None);
        }
    }
    Ok(Some(named))
}

#[cfg_attr(
    feature = "perf-tracing",
    tracing::instrument(target = "perf", name = "extract_batch", skip_all)
)]
pub fn extract_queued(job: &mut Job, resolve_engine: impl Fn() -> Result<SevenZip>) -> Result<()> {
    let control = job.context.control.clone();
    observe_archive("extract_queue", &control, |boundary_stage| {
        *boundary_stage = "queue_database"; // 引擎懒解析（E-05/X-06 边界）：缺首卷/缺入口/歧义组/缺主包的整组隔离是
                                            // 纯文件系统判定，不需要 7-Zip 引擎，先于引擎解析执行——无引擎宿主上这些
                                            // 组仍按 X-06 隔离（回归 CI run 37131023474：引擎解析前置曾把缺首卷组整体
                                            // 报错）。首个通过预检的真实解压包出现时才解析引擎；解析失败按 E-05 明确
                                            // 报错并终止任务，不得把这些包静默跳过或全部隔离。
        let mut engine: Option<SevenZip> = None;
        let mut index = VolumeIndex::default();
        loop {
            *boundary_stage = "queue_database";
            job.context.control.checkpoint()?;
            let next: Option<(i64, String, u32)> = job
        .db
        .conn
        .query_row(
            "SELECT id,rel,depth FROM archives WHERE state='pending' ORDER BY depth,id LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
            let Some((id, relative, depth)) = next else {
                break;
            };
            let item_span = tracing::info_span!("archive_item", archive_id = id, depth,
        source = %jchtools_foundation::logging::safe_error(&relative));
            let _item_entered = item_span.enter();
            let item_started = std::time::Instant::now();
            tracing::debug!(event = "archive_item_started", "压缩包处理开始");
            // P-08：不复核扫描后的外部变化；仍保留操作固有的路径/链接安全边界。
            let path = fsutil::safe_join(&job.root, &relative)?;
            set_archive_state(job, id, "running")?;
            *boundary_stage = "target_reserve";
            if let Err(error) = check_reserve(job, None) {
                return settle_archive_result(job, id, &relative, Err(error), &mut index);
            }
            *boundary_stage = "volume_precheck";
            let named = match preflight_volumes(job, &relative, &path, &mut index) {
                Ok(Some(named)) => named,
                Ok(None) => {
                    set_archive_state(job, id, "done")?;
                    continue;
                }
                Err(error) => {
                    let reason = format!("分卷检查失败：{relative}（{error}）；源包原位保留");
                    let error = error.context(StopExtraction(reason));
                    return settle_archive_result(job, id, &relative, Err(error), &mut index);
                }
            };
            let result = if depth >= job.config.max_depth {
                *boundary_stage = "nesting_depth_limit";
                Err(anyhow::anyhow!("达到最大嵌套层数（X-08 防护上限）"))
            } else if let Err(reason) = x10_volume_precheck(&relative, &path, &named) {
                *boundary_stage = "volume_precheck";
                Err(reason)
            } else {
                let active = match engine.as_ref() {
                    Some(active) => active,
                    None => {
                        *boundary_stage = "engine_resolution";
                        match observe_archive("engine_resolution", &control, |stage| {
                            *stage = "engine_assets";
                            resolve_engine()
                        }) {
                            Ok(resolved) => engine.insert(resolved),
                            Err(error) => {
                                let reason = format!("无法定位 7-Zip 引擎：{error}；源包原位保留");
                                return settle_archive_result(
                                    job, id, &relative, Err(error.context(StopExtraction(reason))), &mut index,
                                );
                            }
                        }
                    }
                };
                *boundary_stage = "extract_one";
                active.extract_prechecked(job, &relative, depth, &path, named, &mut index)
            };
            match &result {
                Ok(complete) => tracing::debug!(
                    event = "archive_item_decoded",
                    complete,
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(item_started),
                    "压缩包解压阶段结束"
                ),
                Err(_) if job.context.control.is_cancelled() => tracing::info!(
                    event = "archive_item_cancelled",
                    elapsed_ms = jchtools_foundation::logging::elapsed_ms(item_started),
                    "压缩包处理已取消"
                ),
                Err(error) => {
                    let io = error
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<std::io::Error>());
                    let category = if stops_extraction(error) {
                        "extraction_stop"
                    } else if io.is_some() {
                        "io"
                    } else {
                        *boundary_stage
                    };
                    tracing::error!(
                        event = "archive_item_failed",
                        stage = *boundary_stage,
                        error_type = category,
                        error_kind = ?io.map(std::io::Error::kind),
                        error_code = io.and_then(std::io::Error::raw_os_error),
                        elapsed_ms = jchtools_foundation::logging::elapsed_ms(item_started),
                        "压缩包处理失败"
                    );
                }
            }
            *boundary_stage = "settle_or_quarantine";
            settle_archive_result(job, id, &relative, result, &mut index)?;
            tracing::debug!(
                event = "archive_item_completed",
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(item_started),
                total_ok = job.summary.archives_ok,
                total_failed = job.summary.archives_failed,
                errors = job.summary.errors,
                "压缩包处理及处置结束"
            );
            // U-03：解压页的实时计数按「已处理的包」统计（成败都算处理过）；与目录整理的
            // 计划项计数互不影响（两工具各自持有独立 Control）。
            job.context
                .control
                .completed
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    })
}
