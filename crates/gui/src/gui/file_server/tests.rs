use super::*;
use std::cell::Cell;

const IP: &str = "192.168.1.20";
const OTHER_IP: &str = "192.168.1.21";
const FILE: &str = r"D:\Reports\report.pdf";
const PATH: &str = "/文件/report one.pdf";

fn configured() -> Config {
    Config {
        revision: 4,
        items: vec![Item { ip: IP.into(), path: PATH.into(), file: FILE.into() }],
        ..Config::default()
    }
}

fn observe(
    state: &mut PageState,
    load: impl FnOnce() -> Reply<Config>,
    ips: Reply<Vec<String>>,
    available: impl Fn(&str) -> Reply<bool>,
    status: Reply<String>,
) {
    let query = state.query().expect("visible page should start a query");
    let generation = query.generation;
    let snapshot = query.read(load, || ips, available, || status);
    state.accept(generation, Ok(snapshot));
}

fn visit(saved: Config) -> PageState {
    let mut state = PageState::default();
    state.visibility(true);
    observe(&mut state, || Ok(saved), Ok(vec![IP.into(), OTHER_IP.into()]), |_| Ok(true), Ok("监听中，端口 47863".into()));
    state
}

fn submit(
    config: Config,
    stage: impl FnOnce(&Config) -> Reply<String>,
    apply: impl FnOnce(&str) -> Result<(), ControlRequestError>,
    load: impl FnOnce() -> Reply<Config>,
) -> Reply<SaveReply> {
    super::submit(config, stage, apply, |_| panic!("不应丢弃可能已送达的暂存"), load)
}

fn commit(mut draft: Config) -> Config {
    draft.revision += 1;
    draft
}

#[test]
fn center_update_package_reuses_save_without_rewriting_the_shared_port() {
    const INSTALLER: &str = r"D:\Updates\alternate-name.EXE";
    const REPLACEMENT: &str = r"D:\Updates\new-package.exe";
    let mut saved = configured();
    saved.port = UPDATE_PORT + 1;
    let mut state = PageState::default();
    state.visibility(true);
    observe(&mut state, || Ok(saved.clone()), Ok(vec![CENTER_IP.into(), IP.into()]), |_| Ok(true), Ok("监听中".into()));
    assert!(state.view().center);
    assert!(state.view().toolbox.index < 0);
    assert!(state.view().toolbox.text.contains("请选择本地 EXE"));
    assert!(state.view().update_warning.contains(&UPDATE_PORT.to_string()));
    assert_eq!(state.saved.as_ref(), Some(&saved));

    state.set_update(UPDATE_PATH, Some(INSTALLER.into()));
    assert_eq!(state.view().toolbox.text, INSTALLER);
    assert_eq!(state.ordinary_rows().map(|(_, item)| item.path.as_str()).collect::<Vec<_>>(), [PATH]);
    assert!(state.begin_save().is_none());
    assert_eq!(state.view().port.as_str(), (UPDATE_PORT + 1).to_string());
    assert!(state.view().issue.contains("请手动修改统一端口"));

    state.edit(0, FileServerField::Port, UPDATE_PORT.to_string());
    let submission = state.begin_save().unwrap();
    assert_eq!(submission.items[1], Item { ip: CENTER_IP.into(), path: UPDATE_PATH.into(), file: INSTALLER.into() });
    let committed = commit(submission.clone());
    state.finish_save(submit(submission, |_| Ok("id".into()), |_| Ok(()), || Ok(committed.clone())));
    observe(&mut state, || unreachable!(), Ok(vec![CENTER_IP.into(), IP.into()]), |file| Ok(file != INSTALLER), Ok("监听中".into()));
    assert_eq!(state.view().toolbox.text, INSTALLER);
    assert!(state.view().toolbox.file_status.contains("文件不存在"));

    state.set_update(UPDATE_PATH, Some(REPLACEMENT.into()));
    assert_eq!(state.view().toolbox.text, REPLACEMENT);
    assert_eq!(state.ordinary_rows().count(), 1);
    state.set_update(PRESETS[1], Some(r"D:\Downloads\omp.exe".into()));
    let both = state.begin_save().unwrap();
    assert_eq!(both.urls(2).unwrap(), (
        "http://10.242.201.214:47863/omp.exe".into(),
        "http://10.242.201.214:47863/omp.exe/updated-at".into(),
    ));
    state.finish_save(submit(both.clone(), |_| Ok("id".into()), |_| Ok(()), || Ok(commit(both))));
    state.set_update(UPDATE_PATH, None);
    assert_eq!(state.view().omp.text, r"D:\Downloads\omp.exe");
    state.set_update(PRESETS[1], None);
    assert!(state.view().toolbox.text.contains("保存后停止发布"));
    let revoked = state.begin_save().unwrap();
    assert_eq!(revoked.items, saved.items);
    assert_eq!(state.saved.as_ref().unwrap().items.len(), 3);
}

#[test]
fn noncenter_keeps_the_same_path_available_as_an_ordinary_publication() {
    let mut saved = configured();
    saved.port = UPDATE_PORT + 1;
    saved.items[0].path = UPDATE_PATH.into();
    let mut state = visit(saved.clone());
    assert!(!state.view().center);
    state.set_update(UPDATE_PATH, None);
    assert_eq!(state.ordinary_rows().count(), 1);
    assert_eq!(state.begin_save().unwrap(), saved);
}

#[test]
fn a_new_center_ip_does_not_reclassify_an_ordinary_conflicting_publication() {
    const OMP: &str = "/omp.exe";
    const PACKAGE: &str = r"D:\packages\omp.exe";
    for path in [OMP, "/%6fmp.exe", "/omp.exe/updated-at"] {
        let mut saved = configured();
        saved.port = UPDATE_PORT + 1;
        saved.items[0].path = path.into();
        let mut state = PageState::default();
        state.visibility(true);
        observe(&mut state, || Ok(saved.clone()), Ok(vec![CENTER_IP.into(), IP.into()]), |_| Ok(true), Ok("监听中".into()));
        assert_eq!(state.ordinary_rows().count(), 1);
        assert!(state.view().omp.index < 0);
        assert!(state.view().omp.text.contains("冲突"));
        state.set_update(OMP, Some(PACKAGE.into()));
        assert!(state.view().issue.contains("普通发布"));
        assert_eq!(state.begin_save().unwrap(), saved);
    }
}

#[test]
fn two_copy_operations_use_saved_values_and_the_local_ip_selection() {
    let saved = configured();
    let mut state = visit(saved.clone());
    let mut clipboard = Vec::new();
    for updated in [false, true] {
        state.copy(0, updated, |text| {
            clipboard.push(text);
            Ok(())
        }).unwrap();
    }
    assert_eq!(clipboard, [
        "http://192.168.1.20:47863/%E6%96%87%E4%BB%B6/report%20one.pdf",
        "http://192.168.1.20:47863/%E6%96%87%E4%BB%B6/report%20one.pdf/updated-at",
    ]);
    state.edit(0, FileServerField::Port, "50500".into());
    state.edit(0, FileServerField::Path, "/replacement".into());
    state.edit(0, FileServerField::Ip, OTHER_IP.into());
    assert!(state.view().configuration.contains("编辑值尚未保存"));
    assert!(state.copy(0, false, |_| panic!("不能复制未保存的地址")).is_err());

    let changed = state.begin_save().unwrap();
    state.finish_save(submit(changed.clone(), |_| Ok("id".into()), |_| Ok(()), || Ok(commit(changed))));
    state.copy(0, false, |text| {
        assert_eq!(text, "http://192.168.1.21:50500/replacement");
        Err("剪贴板被占用".into())
    }).expect_err("clipboard error must reach the page");
    assert!(state.view().configuration.is_empty());

    state.copy_action(0, true, |_| Err("剪贴板被占用".into()));
    assert!(state.view().issue.contains("剪贴板被占用"));
    assert!(state.view().notice.is_empty());
    state.copy_action(0, true, |text| {
        assert_eq!(text, "http://192.168.1.21:50500/replacement/updated-at");
        Ok(())
    });
    assert!(state.view().issue.is_empty());
    assert!(state.view().notice.contains("已复制更新时间查询地址"));
}

#[test]
fn stale_ipv4_is_not_silently_replaced_and_reselection_changes_only_copy_address() {
    let saved = configured();
    let mut state = visit(saved.clone());
    observe(&mut state, || unreachable!(), Ok(vec![OTHER_IP.into()]), |_| Ok(true), Ok("监听中，端口 47863".into()));
    let item = &state.draft.as_ref().unwrap().items[0];
    let row = state.draft_row(item, 0);
    assert_eq!(row.ip_index, 0);
    assert!(row.ip_warning.contains("192.168.1.20 已不属于本机"));
    assert_eq!(item.ip, IP);
    assert!(!state.copyable(&saved.items[0]));
    assert!(state.copy(0, false, |_| panic!("must not copy stale IP")).is_err());

    state.edit(0, FileServerField::Ip, OTHER_IP.into());
    let changed = state.begin_save().unwrap();
    assert_eq!(changed.items[0].path, PATH);
    assert_eq!(changed.items[0].file, FILE);
    state.finish_save(submit(changed.clone(), |_| Ok("id".into()), |_| Ok(()), || Ok(commit(changed))));
    assert!(state.copyable(&state.saved.as_ref().unwrap().items[0]));
    observe(&mut state, || unreachable!(), Err("网卡读取失败".into()), |_| Ok(true), Ok("监听中，端口 47863".into()));
    assert!(state.view().network.contains("网卡读取失败"));
    assert!(state.copy(0, false, |_| panic!("must wait for IP confirmation")).is_err());
}

#[test]
fn rejected_switch_keeps_saved_port_and_shows_actual_port_and_guidance() {
    let saved = configured();
    let mut state = visit(saved.clone());
    state.edit(0, FileServerField::Port, "50000".into());
    let draft = state.begin_save().unwrap();
    let old = state.query();
    assert!(old.is_none(), "do not issue status requests while applying");
    let error = "端口 50000 被占用，仍在监听 47863，请修改端口。";
    let staged = Cell::new(Some("id"));
    state.finish_save(super::submit(
        draft,
        |_| Ok("id".into()),
        |_| Err(ControlRequestError::Rejected(error.into())),
        |id| {
            assert_eq!(staged.take(), Some(id));
            Ok(())
        },
        || Ok(saved.clone()),
    ));
    assert!(staged.get().is_none());
    assert!(state.view().can_save, "a negative reply is a definitive result");
    observe(&mut state, || unreachable!(), Ok(vec![IP.into()]), |_| Ok(true), Ok(error.into()));
    let view = state.view();
    assert_eq!(view.port, "50000");
    assert!(view.issue.contains(error));
    assert!(view.status.contains("仍在监听 47863"));
    assert_eq!(state.saved.as_ref().unwrap().port, 47863);
    assert!(view.can_save);
    assert!(view.can_discard);
    state.discard();
    assert_eq!(state.view().port, "47863");
    assert!(state.view().issue.is_empty());
}

#[test]
fn signed_saved_port_is_an_invalid_edit_until_restored() {
    let mut state = visit(configured());
    state.edit(0, FileServerField::Port, "+47863".into());
    assert!(!state.view().can_copy);
    assert!(state.view().can_discard);
    assert!(state.begin_save().is_none());
    assert!(state.view().issue.contains("1 至 65535"));
    state.discard();
    assert_eq!(state.view().port, "47863");
    assert!(state.view().can_copy);
}

#[test]
fn port_input_and_ordered_row_changes_do_not_mutate_saved_configuration() {
    let mut state = visit(Config::default());
    assert_eq!(state.view().port, "47863");
    assert!(!state.view().can_save);
    state.change_rows(None);
    state.edit(0, FileServerField::Path, PATH.into());
    state.edit(0, FileServerField::File, FILE.into());
    state.edit(0, FileServerField::Ip, IP.into());
    state.change_rows(None);
    state.edit(1, FileServerField::Path, "/next".into());
    state.change_rows(Some(0));
    for port in ["0", "65536", "1.2", "+1", "-1", "", " 1"] {
        state.edit(0, FileServerField::Port, port.into());
        assert!(state.begin_save().is_none());
        assert!(state.view().issue.contains("1 至 65535"));
    }
    state.edit(0, FileServerField::Port, "1".into());
    assert_eq!(state.draft.as_ref().unwrap().candidate().unwrap().port, 1);
    state.edit(0, FileServerField::Port, "65535".into());
    let candidate = state.begin_save().unwrap();
    assert_eq!(candidate.port, 65535);
    assert_eq!(candidate.items.len(), 1);
    assert_eq!(candidate.items[0].path, "/next");
    assert!(state.saved.as_ref().unwrap().items.is_empty());
    state.finish_save(submit(candidate, |_| Err("暂存失败".into()), |_| unreachable!(), || unreachable!()));
    assert!(state.view().issue.contains("暂存失败"));
}

#[test]
fn lost_receipt_is_resolved_after_status_and_never_reapplies() {
    let saved = configured();
    let mut state = visit(saved.clone());
    state.edit(0, FileServerField::Port, "50000".into());
    let candidate = state.begin_save().unwrap();
    let committed = commit(candidate.clone());
    let applies = Cell::new(0);
    let reply = submit(candidate, |_| Ok("revision-id".into()), |id| {
        assert_eq!(id, "revision-id");
        applies.set(applies.get() + 1);
        Err(ControlRequestError::Indeterminate("未收到响应".into()))
    }, || Ok(saved.clone()));
    state.finish_save(reply);
    assert!(state.view().configuration.contains("正在确认已保存修订"));
    observe(&mut state, || Ok(saved), Ok(vec![IP.into()]), |_| Ok(true), Err("失联".into()));
    assert!(state.view().status.contains("后台失联"));
    assert!(!state.view().editable);

    let status_seen = Cell::new(false);
    let query = state.query().unwrap();
    let generation = query.generation;
    let snapshot = query.read(|| {
        assert!(status_seen.get(), "the revision read must follow a fresh reply");
        Ok(committed)
    }, || Ok(vec![IP.into()]), |_| Ok(true), || {
        status_seen.set(true);
        Ok("监听中，端口 50000".into())
    });
    state.accept(generation, Ok(snapshot));
    assert!(state.view().notice.contains("重新读取并确认"));
    assert!(state.view().status.contains("50000"));
    assert!(state.copyable(&state.saved.as_ref().unwrap().items[0]));
    assert_eq!(applies.get(), 1);
}

#[test]
fn revision_changes_and_read_failure_do_not_mark_edited_drafts_as_saved() {
    let saved = configured();
    let mut state = visit(saved.clone());
    state.edit(0, FileServerField::Path, "/my-new-route".into());
    let candidate = state.begin_save().unwrap();
    state.finish_save(super::submit(
        candidate,
        |_| Ok("id".into()),
        |_| Err(ControlRequestError::Rejected("配置修订已过期".into())),
        |_| Err("无法移除暂存配置".into()),
        || Err("配置暂不可读".into()),
    ));
    assert!(state.view().configuration.contains("配置暂不可读"));
    assert!(!state.view().editable);
    assert!(!state.copyable(&saved.items[0]));

    let mut external = saved;
    external.revision += 1;
    external.items[0].path = "/external-route".into();
    observe(&mut state, || Ok(external), Ok(vec![IP.into()]), |_| Ok(true), Ok("监听中，端口 47863".into()));
    assert!(state.view().configuration.contains("后台配置已变更"));
    assert!(state.view().issue.contains("配置修订已过期"));
    assert!(state.view().issue.contains("无法移除暂存配置"));
    assert_eq!(state.draft.as_ref().unwrap().items[0].path, "/my-new-route");
    assert!(!state.view().can_save);
    state.discard();
    assert_eq!(state.draft.as_ref().unwrap().items[0].path, "/external-route");
    assert!(state.view().can_save);
}

#[test]
fn observable_file_disappears_and_recovers_without_saving() {
    let mut state = visit(configured());
    let probes = Cell::new(0);
    observe(&mut state, || unreachable!(), Ok(Vec::new()), |path| {
        assert_eq!(path, FILE);
        probes.set(probes.get() + 1);
        Ok(false)
    }, Ok("监听中，端口 47863".into()));
    assert_eq!(probes.get(), 1, "shared saved and draft paths need only one probe");
    assert!(state.file_status(FILE).contains("文件不存在"));
    assert!(state.view().network.contains("没有可选择"));
    observe(&mut state, || unreachable!(), Ok(vec![IP.into()]), |_| Err("暂时不可读".into()), Ok("监听中，端口 47863".into()));
    assert!(state.file_status(FILE).contains("暂时不可读"));
    observe(&mut state, || unreachable!(), Ok(vec![IP.into()]), |_| Ok(true), Ok("监听中，端口 47863".into()));
    assert!(state.file_status(FILE).is_empty());
    assert_eq!(state.saved.as_ref().unwrap(), &configured());
}

#[test]
fn hidden_or_pre_save_queries_cannot_restore_ready_status() {
    let mut state = visit(configured());
    let old = state.query().unwrap();
    assert!(state.query().is_none(), "only one observation in flight");
    state.visibility(false);
    assert!(state.query().is_none(), "hidden page does not query");
    state.visibility(true);
    let generation = old.generation;
    state.accept(generation, Ok(old.read(|| unreachable!(), || Ok(vec![IP.into()]), |_| Ok(true), || Ok("旧监听状态".into()))));
    assert!(!state.view().status.contains("旧监听状态"));

    let pre_save = state.query().unwrap();
    state.change_rows(Some(0));
    let draft = state.begin_save().unwrap();
    assert!(draft.items.is_empty());
    state.finish_save(submit(draft.clone(), |_| Ok("id".into()), |_| Ok(()), || Ok(commit(draft))));
    let generation = pre_save.generation;
    state.accept(generation, Ok(pre_save.read(|| unreachable!(), || Ok(vec![IP.into()]), |_| Ok(true), || Ok("旧监听状态".into()))));
    assert!(!state.view().status.contains("旧监听状态"));
    observe(&mut state, || unreachable!(), Ok(vec![IP.into()]), |_| Ok(true), Err("窗口后台已退出".into()));
    assert!(state.view().status.contains("无法确认实际监听端口"));
    assert!(state.saved.as_ref().unwrap().items.is_empty());
    assert!(!state.view().can_save);
}

#[test]
fn unsent_revocation_discards_staging_and_can_be_retried_or_discarded() {
    let saved = configured();
    let mut state = visit(saved.clone());
    state.change_rows(Some(0));
    let draft = state.begin_save().unwrap();
    assert!(state.view().pending);
    assert!(draft.items.is_empty());
    let discarded = Cell::new(false);
    state.finish_save(super::submit(
        draft,
        |_| Ok("unsent-id".into()),
        |_| Err(ControlRequestError::NotSent("无法连接后台".into())),
        |id| {
            assert_eq!(id, "unsent-id");
            discarded.set(true);
            Ok(())
        },
        || panic!("确定未送达，不读取修订来猜测结果"),
    ));
    assert!(discarded.get());
    let view = state.view();
    assert!(!view.pending);
    assert!(view.issue.contains("未提交") && view.issue.contains("无法连接后台"));
    assert!(view.can_save && view.can_discard && view.editable);
    assert!(state.draft.as_ref().unwrap().items.is_empty());
    assert_eq!(state.saved, Some(saved.clone()));
    state.discard();
    assert_eq!(state.draft.as_ref().unwrap().items, saved.items);
}

#[test]
fn malformed_saved_file_disables_edits_until_a_valid_read() {
    let mut state = PageState::default();
    state.visibility(true);
    observe(&mut state, || Err("配置文件损坏，请从托盘退出并改名备份。".into()), Ok(Vec::new()), |_| unreachable!(), Ok("未监听".into()));
    assert!(!state.view().editable);
    assert!(state.view().configuration.contains("配置文件损坏"));
    assert!(state.view().configuration.contains("改名备份"));
    state.change_rows(None);
    state.edit(0, FileServerField::Port, "123".into());
    assert!(state.begin_save().is_none());
    observe(&mut state, || Ok(Config::default()), Ok(vec![IP.into()]), |_| unreachable!(), Ok("未配置".into()));
    assert!(state.view().editable);
    assert_eq!(state.view().port, "47863");
}
