//! CS-19：后台读取、预览和提交。搜索只筛选当前快照。
use super::{
    guarded, model_of, AppWindow, CodeAgentSharing, Command, ComponentHandle, GuiResult, Rc,
    RefCell, SharedString, SharingUi, SharingView,
};
use jchtools_codeagent::sharing::allowlist::{self, Preview};
use std::path::{Path, PathBuf};

pub(super) enum Job {
    Load,
    Import,
    Add(String),
    Delete(String),
    Commit(ImportPlan, bool),
}

pub(super) enum Response {
    Rows(Vec<String>, &'static str),
    Preview(ImportPlan),
    Cancel,
}

#[derive(Clone, Copy)]
pub(super) struct ImportSummary {
    current: usize,
    incoming: usize,
    duplicates: usize,
    added: usize,
    removed: usize,
}

// 预览结果携带同一次导入的提交操作；在确认之前不触碰白名单。
pub(super) enum ImportPlan {
    Local(Preview),
    #[cfg(test)]
    Isolated(ImportSummary, Box<dyn FnOnce(bool) -> GuiResult<()> + Send>),
}

impl ImportPlan {
    fn summary(&self) -> ImportSummary {
        match self {
            Self::Local(plan) => ImportSummary {
                current: plan.current_count(),
                incoming: plan.unique_count(),
                duplicates: plan.duplicates,
                added: plan.added,
                removed: plan.removed,
            },
            #[cfg(test)]
            Self::Isolated(summary, _) => *summary,
        }
    }

    fn apply(self, replace: bool) -> GuiResult<()> {
        match self {
            Self::Local(plan) => plan.apply(replace),
            #[cfg(test)]
            Self::Isolated(_, apply) => apply(replace),
        }
    }
}

struct AllowlistOps {
    load: fn() -> GuiResult<Vec<String>>,
    require_center: fn() -> GuiResult<()>,
    workbook: fn() -> Option<PathBuf>,
    preview: fn(&Path) -> GuiResult<ImportPlan>,
    add: fn(&str) -> GuiResult<()>,
    remove: fn(&str) -> GuiResult<()>,
}

const ALLOWLIST_OPS: AllowlistOps = AllowlistOps {
    load: allowlist::load,
    require_center: allowlist::require_center,
    workbook: || {
        super::super::logged_file_dialog("导入账号白名单", None, || {
            rfd::FileDialog::new()
                .set_title("导入账号白名单")
                .add_filter("Excel 工作簿", &["xlsx"])
                .pick_file()
        })
    },
    preview: |path| allowlist::preview(path).map(ImportPlan::Local),
    add: allowlist::add,
    remove: allowlist::remove,
};

impl Job {
    pub(super) fn execute(self) -> GuiResult<Response> {
        self.execute_with(&ALLOWLIST_OPS)
    }

    fn execute_with(self, ops: &AllowlistOps) -> GuiResult<Response> {
        let note = match self {
            Self::Load => "",
            Self::Import => {
                (ops.require_center)()?;
                let Some(path) = (ops.workbook)() else {
                    return Ok(Response::Cancel);
                };
                return (ops.preview)(&path).map(Response::Preview);
            }
            Self::Add(name) => {
                (ops.add)(&name)?;
                "已添加账号"
            }
            Self::Delete(name) => {
                (ops.remove)(&name)?;
                "已删除账号"
            }
            Self::Commit(plan, replace) => {
                plan.apply(replace)?;
                "白名单已导入"
            }
        };
        match (ops.load)() {
            Ok(rows) => Ok(Response::Rows(rows, note)),
            Err(e) if !note.is_empty() => Err(format!("{note}，但刷新失败。{e}")),
            Err(e) => Err(e),
        }
    }
}

#[derive(Default)]
pub(super) struct Page {
    names: Vec<(SharedString, String)>,
    preview: Option<ImportPlan>,
    saving: Option<u64>,
}

fn note(view: &impl SharingView, text: &str, failed: bool) {
    view.set_accounts_note(text.into());
    view.set_accounts_failed(failed);
}

fn update_role(view: &impl SharingView, center: bool) {
    view.set_accounts_role(
        if center {
            "中心节点"
        } else {
            "普通节点"
        }
        .into(),
    );
}

pub(super) fn start(view: &impl SharingView, state: &mut SharingUi, job: Job) {
    if state.accounts.saving.is_some() {
        return;
    }
    if matches!(job, Job::Add(_) | Job::Delete(_) | Job::Commit(..)) {
        state.accounts.saving = Some(state.report_revision);
        view.set_accounts_saving(true);
    }
    update_role(view, (state.account_center)());
    view.set_accounts_busy(true);
    note(
        view,
        match job {
            Job::Load => "正在读取白名单…",
            Job::Import => "请选择 .xlsx 文件，读取后将显示预览。",
            _ => "正在保存白名单…",
        },
        false,
    );
    state.send(Command::Accounts(state.report_revision, job));
}

impl Page {
    fn close(&mut self, view: &impl SharingView) {
        self.preview = None;
        view.set_account_mode("".into());
        view.set_account_draft("".into());
        note(view, "", false);
    }

    pub(super) fn reset(&mut self, view: &impl SharingView) {
        self.close(view);
        self.names = Vec::new();
        view.set_accounts_busy(self.saving.is_some());
        if self.saving.is_some() {
            note(view, "正在保存白名单…", false);
        }
        view.set_account_filter("".into());
        view.set_accounts_total("".into());
        view.set_accounts(model_of(vec![]));
    }

    fn filter(&self, view: &impl SharingView, filter: &str) {
        let q = filter.trim().to_ascii_lowercase();
        view.set_accounts(model_of(
            self.names
                .iter()
                .filter(|(_, key)| key.contains(&q))
                .map(|(name, _)| name.clone())
                .collect(),
        ));
    }

    pub(super) fn accept_reply(
        &mut self,
        view: &impl SharingView,
        version: u64,
        current: u64,
        visible: bool,
        result: GuiResult<Response>,
    ) {
        let saved = self.saving == Some(version);
        if saved {
            self.saving = None;
            view.set_accounts_saving(false);
        }
        if visible && (saved || version == current) {
            self.receive(view, result);
        } else if saved {
            view.set_accounts_busy(false);
        }
    }

    fn receive(&mut self, view: &impl SharingView, result: GuiResult<Response>) {
        view.set_accounts_busy(false);
        self.close(view);
        match result {
            Err(error) => {
                if self.names.is_empty() {
                    view.set_accounts_total("".into());
                }
                note(view, &error, true);
            }
            Ok(Response::Cancel) => {}
            Ok(Response::Rows(rows, message)) => {
                self.names = rows
                    .into_iter()
                    .map(|s| (SharedString::from(s.as_str()), s.to_ascii_lowercase()))
                    .collect();
                view.set_accounts_total(self.names.len().to_string().into());
                self.filter(view, &view.get_account_filter());
                if !message.is_empty() {
                    view.set_toast(message.into());
                }
            }
            Ok(Response::Preview(plan)) => {
                present_preview(view, plan.summary());
                self.preview = Some(plan);
                view.set_account_mode("preview".into());
            }
        }
    }
}

fn present_preview(
    view: &impl SharingView,
    ImportSummary {
        current,
        incoming: n,
        duplicates,
        added,
        removed,
    }: ImportSummary,
) {
    view.set_account_summary(
        format!("当前 {current} 个  ·  文件有效账号 {n} 个  ·  文件内重复 {duplicates} 个  ·  已在名单中 {} 个", n - added).into(),
    );
    view.set_account_merge(
        format!(
            "新增 {added} 个，移除 0 个，导入后共 {} 个",
            current + added
        )
        .into(),
    );
    view.set_account_replace(format!("新增 {added} 个，移除 {removed} 个，导入后共 {n} 个").into());
}

fn ready(view: &impl SharingView, state: &SharingUi) -> bool {
    view.get_tab() == 3 && state.tab == 3 && !view.get_accounts_busy()
}

fn may_edit(
    view: &impl SharingView,
    state: &SharingUi,
    authorize: impl FnOnce() -> GuiResult<()>,
) -> bool {
    if let Err(e) = authorize() {
        update_role(view, (state.account_center)());
        note(view, &e, true);
        return false;
    }
    true
}

fn action(
    view: &impl SharingView,
    state: &mut SharingUi,
    action: &str,
    authorize: impl FnOnce() -> GuiResult<()>,
) {
    if !ready(view, state) {
        return;
    }
    let mode = view.get_account_mode();
    if action == "cancel" {
        state.accounts.close(view);
        return;
    }
    if action == "load" && mode.is_empty() {
        start(view, state, Job::Load);
        return;
    }
    if !may_edit(view, state, authorize) {
        return;
    }
    let job = match (action, mode.as_str()) {
        ("add", "") => {
            state.accounts.close(view);
            view.set_account_mode("add".into());
            return;
        }
        ("import", "") => Job::Import,
        ("review", "preview") => {
            view.set_account_mode("replace".into());
            return;
        }
        ("confirm", "add") => Job::Add(view.get_account_draft().to_string()),
        ("confirm", "delete") => Job::Delete(view.get_account_draft().to_string()),
        ("confirm", "preview" | "replace") => {
            let Some(plan) = state.accounts.preview.take() else {
                return;
            };
            Job::Commit(plan, mode == "replace")
        }
        _ => return,
    };
    start(view, state, job);
}

fn filter(view: &impl SharingView, state: &SharingUi, q: &str) {
    if ready(view, state) {
        state.accounts.filter(view, q);
    }
}

fn delete(
    view: &impl SharingView,
    state: &mut SharingUi,
    name: SharedString,
    authorize: impl FnOnce() -> GuiResult<()>,
) {
    if ready(view, state) && view.get_account_mode().is_empty() && may_edit(view, state, authorize)
    {
        state.accounts.close(view);
        view.set_account_draft(name);
        view.set_account_mode("delete".into());
    }
}

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<crate::gui::State>>) {
    bind!(
        ui,
        state,
        on_account_action,
        |view, state, command: SharedString| {
            let authorize = state.account_authorize;
            action(&view, state, &command, authorize);
        }
    );
    bind!(
        ui,
        state,
        on_filter_accounts,
        |view, state, q: SharedString| {
            filter(&view, state, &q);
        }
    );
    bind!(
        ui,
        state,
        on_delete_account,
        |view, state, name: SharedString| {
            let authorize = state.account_authorize;
            delete(&view, state, name, authorize);
        }
    );
}

#[cfg(test)]
mod tests {
    use super::super::{
        tests::{controller_model, isolated, take_commands},
        MemoryView, Model, Reply,
    };
    use super::*;

    #[test]
    fn worker_checks_import_permission_before_opening_and_distinguishes_failed_refresh() {
        let ops = AllowlistOps {
            require_center: || Err("非中心".into()),
            workbook: || panic!("非中心不得打开白名单文件选择器"),
            preview: |_| panic!("没有选择文件时不得预览"),
            add: |_| Ok(()),
            remove: |_| Err("账号已不存在".into()),
            load: || Err("账本暂不可用".into()),
        };
        assert!(matches!(Job::Import.execute_with(&ops), Err(err) if err == "非中心"));
        assert!(matches!(Job::Load.execute_with(&ops), Err(err) if err == "账本暂不可用"));
        assert!(
            matches!(Job::Add("alice".into()).execute_with(&ops), Err(err) if err == "已添加账号，但刷新失败。账本暂不可用")
        );
        let ops = AllowlistOps {
            require_center: || Ok(()),
            workbook: || None,
            load: || panic!("取消或失败后不应刷新"),
            ..ops
        };
        assert!(matches!(
            Job::Import.execute_with(&ops),
            Ok(Response::Cancel)
        ));
        assert!(
            matches!(Job::Delete("alice".into()).execute_with(&ops), Err(err) if err == "账号已不存在")
        );
        let ops = AllowlistOps {
            workbook: || Some(PathBuf::from("allowlist.xlsx")),
            preview: |_| Err("工作簿格式无效".into()),
            load: || Ok(vec!["alice".into()]),
            ..ops
        };
        assert!(matches!(Job::Import.execute_with(&ops), Err(err) if err == "工作簿格式无效"));
        assert!(
            matches!(Job::Load.execute_with(&ops), Ok(Response::Rows(rows, "")) if rows == ["alice"])
        );
    }

    fn page() -> (SharingUi, MemoryView) {
        let (mut state, view) = isolated();
        state.saved(&view, Ok(super::super::Config::default()), None, false);
        state.tab = 3;
        view.set_tab(3);
        (state, view)
    }

    #[test]
    fn load_and_filter_the_snapshot_and_keep_it_after_a_failed_refresh() {
        let (model, state) = account_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        state.borrow_mut().codeagent_sharing.account_authorize = || panic!("读取账号无需编辑权限");
        view.invoke_account_action("load".into());
        assert_eq!(view.get_accounts_role().as_str(), "普通节点");
        assert!(view.get_accounts_busy());
        assert!(matches!(
            take_commands(&state.borrow().codeagent_sharing).as_slice(),
            [Command::Accounts(0, Job::Load)]
        ));
        let receive = |result| {
            state
                .borrow_mut()
                .codeagent_sharing
                .apply(&view, Reply::Accounts(0, result))
        };
        receive(Err("暂时不可用".into()));
        assert!(view.get_accounts_total().is_empty());
        assert_eq!(view.get_accounts_note().as_str(), "暂时不可用");

        view.set_account_filter(" AlP ".into());
        receive(Ok(Response::Rows(
            vec!["Alpha1".into(), "beta".into(), "aLPha2".into()],
            "已添加账号",
        )));
        let names = || {
            view.get_accounts()
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(view.get_accounts_total().as_str(), "3");
        assert_eq!(names(), ["Alpha1", "aLPha2"]);
        assert_eq!(view.get_toast().as_str(), "已添加账号");
        view.invoke_filter_accounts("ETA".into());
        assert_eq!(names(), ["beta"]);
        receive(Err("刷新失败".into()));
        assert!(view.get_accounts_failed());
        assert_eq!(view.get_accounts_total().as_str(), "3");
        assert_eq!(names(), ["beta"]);

        view.set_tab(2);
        state.borrow_mut().codeagent_sharing.sync_tab(&view);
        assert!(names().is_empty());
        assert!(view.get_account_filter().is_empty());
        receive(Ok(Response::Rows(vec!["旧账号".into()], "")));
        assert!(names().is_empty());
    }

    #[test]
    fn mutations_require_center_and_submit_only_after_confirmation() {
        let (model, state) = account_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        view.invoke_account_action("add".into());
        assert!(view.get_account_mode().is_empty());
        assert_eq!(view.get_accounts_note().as_str(), "仅中心可编辑");
        assert!(take_commands(&state.borrow().codeagent_sharing).is_empty());

        {
            let mut state = state.borrow_mut();
            state.codeagent_sharing.account_center = || true;
            state.codeagent_sharing.account_authorize = || Ok(());
        }
        view.invoke_account_action("add".into());
        assert_eq!(view.get_account_mode().as_str(), "add");
        view.set_account_draft("A1".into());
        view.invoke_account_action("confirm".into());
        assert!(
            matches!(take_commands(&state.borrow().codeagent_sharing).as_slice(), [Command::Accounts(0, Job::Add(name))] if name == "A1")
        );
        view.invoke_delete_account("B1".into());
        assert_eq!(view.get_account_mode().as_str(), "add");
        assert_eq!(view.get_account_draft().as_str(), "A1");
        let receive = |result| {
            state
                .borrow_mut()
                .codeagent_sharing
                .apply(&view, Reply::Accounts(0, result))
        };
        receive(Ok(Response::Rows(vec!["A1".into()], "")));
        assert!(view.get_account_draft().is_empty());
        assert_eq!(view.get_accounts_role().as_str(), "中心节点");

        view.invoke_delete_account("A1".into());
        assert_eq!(view.get_account_mode().as_str(), "delete");
        view.invoke_account_action("cancel".into());
        assert!(view.get_account_draft().is_empty());
        assert!(take_commands(&state.borrow().codeagent_sharing).is_empty());
        view.invoke_delete_account("A1".into());
        view.invoke_account_action("confirm".into());
        assert!(
            matches!(take_commands(&state.borrow().codeagent_sharing).as_slice(), [Command::Accounts(0, Job::Delete(name))] if name == "A1")
        );
        receive(Ok(Response::Cancel));
        assert!(!view.get_accounts_busy());
        assert!(view.get_account_mode().is_empty());

        view.invoke_account_action("import".into());
        assert!(matches!(
            take_commands(&state.borrow().codeagent_sharing).as_slice(),
            [Command::Accounts(0, Job::Import)]
        ));
        assert_eq!(
            view.get_accounts_note().as_str(),
            "请选择 .xlsx 文件，读取后将显示预览。"
        );
    }

    fn account_model() -> (AppWindow, Rc<RefCell<crate::gui::State>>) {
        let (model, state) = controller_model();
        {
            let view = model.global::<CodeAgentSharing<'_>>();
            let mut state = state.borrow_mut();
            state
                .codeagent_sharing
                .saved(&view, Ok(super::super::Config::default()), None, false);
            state.codeagent_sharing.tab = 3;
            view.set_tab(3);
        }
        wire(&model, &state);
        (model, state)
    }

    #[test]
    fn preview_keeps_the_import_plan_until_approved_merge_or_replace() {
        let (mut state, view) = page();
        state.account_center = || true;
        let ops = AllowlistOps {
            load: || Ok(vec!["原账号".into(), "新账号".into()]),
            workbook: || Some(PathBuf::from("allowlist.xlsx")),
            require_center: || Ok(()),
            preview: |_| {
                Ok(ImportPlan::Isolated(
                    ImportSummary {
                        current: 4,
                        incoming: 5,
                        duplicates: 2,
                        added: 3,
                        removed: 2,
                    },
                    Box::new(|replace| {
                        if replace {
                            Err("名单在预览后已更改，请重新导入。".into())
                        } else {
                            Ok(())
                        }
                    }),
                ))
            },
            add: |_| panic!("导入不得逐行添加"),
            remove: |_| panic!("导入不得逐行删除"),
        };
        let complete = |view: &MemoryView, state: &mut SharingUi, ops: &AllowlistOps| {
            let Some(Command::Accounts(revision, job)) = take_commands(state).pop() else {
                panic!("应把当前导入操作交给后台");
            };
            state.apply(view, Reply::Accounts(revision, job.execute_with(ops)));
        };
        for replace in [false, true] {
            action(&view, &mut state, "import", || Ok(()));
            complete(&view, &mut state, &ops);
            assert_eq!(view.get_account_mode().as_str(), "preview");
            assert_eq!(
                view.account_summary.borrow().as_str(),
                "当前 4 个  ·  文件有效账号 5 个  ·  文件内重复 2 个  ·  已在名单中 2 个"
            );
            assert_eq!(
                view.account_merge.borrow().as_str(),
                "新增 3 个，移除 0 个，导入后共 7 个"
            );
            assert_eq!(
                view.account_replace.borrow().as_str(),
                "新增 3 个，移除 2 个，导入后共 5 个"
            );
            assert!(take_commands(&state).is_empty(), "预览不能自动提交");

            if replace {
                action(&view, &mut state, "review", || Ok(()));
                assert_eq!(view.get_account_mode().as_str(), "replace");
            }
            action(&view, &mut state, "confirm", || Ok(()));
            if replace {
                complete(
                    &view,
                    &mut state,
                    &AllowlistOps {
                        load: || panic!("提交失败后不能刷新"),
                        ..ops
                    },
                );
                assert_eq!(
                    view.accounts_note.borrow().as_str(),
                    "名单在预览后已更改，请重新导入。"
                );
                assert!(*view.accounts_failed.borrow());
            } else {
                complete(&view, &mut state, &ops);
                assert_eq!(view.toast.borrow().as_str(), "白名单已导入");
            }
            assert_eq!(view.accounts_total.borrow().as_str(), "2");
            assert_eq!(view.accounts.borrow().row_count(), 2);
            assert!(view.get_account_mode().is_empty());
            assert!(!view.get_accounts_busy());
        }

        action(&view, &mut state, "import", || Ok(()));
        complete(&view, &mut state, &ops);
        action(&view, &mut state, "cancel", || panic!("取消无需编辑权限"));
        action(&view, &mut state, "confirm", || Ok(()));
        assert!(take_commands(&state).is_empty());
        assert!(view.get_account_mode().is_empty());
    }

    #[test]
    fn accepted_save_survives_a_round_trip_to_another_tab() {
        let (mut state, view) = page();
        action(&view, &mut state, "add", || Ok(()));
        view.set_account_draft("new01".into());
        action(&view, &mut state, "confirm", || Ok(()));
        let Some(Command::Accounts(revision, Job::Add(_))) = take_commands(&state).pop() else {
            panic!("需要待完成的白名单提交");
        };
        view.set_tab(0);
        state.sync_tab(&view);
        view.set_tab(3);
        state.sync_tab(&view);
        assert!(view.get_accounts_busy());
        assert!(take_commands(&state).is_empty(), "写入未完成时不得用旧名单抢先填充");
        state.apply(&view, Reply::Accounts(revision, Ok(Response::Rows(vec!["new01".into()], "已添加账号"))));
        assert_eq!(view.accounts.borrow().row_data(0).unwrap().as_str(), "new01");
        assert!(!view.get_accounts_busy());
    }

    #[test]
    fn import_choices_follow_preview_and_account_work_not_model_readiness() {
        let (model, state) = controller_model();
        let view = model.global::<CodeAgentSharing<'_>>();
        state.borrow_mut().codeagent_sharing.saved(
            &view,
            Err("本机模型设置损坏".into()),
            None,
            false,
        );
        view.set_tab(3);
        view.set_account_mode("preview".into());
        assert!(view.get_can_choose_import());
        view.set_accounts_busy(true);
        assert!(!view.get_can_choose_import());
        view.set_accounts_busy(false);
        view.set_account_mode("replace".into());
        assert!(!view.get_can_choose_import());
    }

    #[test]
    fn account_lookup_does_not_need_model_settings() {
        let (mut state, view) = isolated();
        state.saved(&view, Err("本机模型设置损坏".into()), None, false);
        view.set_tab(3);
        state.sync_tab(&view);
        let Some(Command::Accounts(revision, Job::Load)) = take_commands(&state).pop() else {
            panic!("本机设置不可用仍应读取白名单");
        };
        state.apply(&view, Reply::Accounts(revision, Ok(Response::Rows(vec!["alpha01".into()], ""))));
        assert_eq!(view.accounts.borrow().row_data(0).unwrap().as_str(), "alpha01");
        action(&view, &mut state, "load", || panic!("刷新不需要编辑权限"));
        assert!(matches!(take_commands(&state).as_slice(), [Command::Accounts(_, Job::Load)]));
    }

    #[test]
    fn an_old_tab_or_an_open_editor_cannot_start_another_account_mutation() {
        let (mut state, view) = page();
        view.set_tab(2);
        action(&view, &mut state, "add", || panic!("离开白名单页不能编辑"));
        delete(&view, &mut state, "账户".into(), || {
            panic!("离开白名单页不能删除")
        });
        assert!(view.get_account_mode().is_empty());
        view.set_tab(3);
        action(&view, &mut state, "add", || Ok(()));
        action(&view, &mut state, "import", || Ok(()));
        assert_eq!(view.get_account_mode().as_str(), "add");
        assert!(take_commands(&state).is_empty());
        action(&view, &mut state, "cancel", || Ok(()));
        delete(&view, &mut state, "账户".into(), || {
            Err("普通节点无权限".into())
        });
        assert_eq!(view.accounts_note.borrow().as_str(), "普通节点无权限");
        assert!(view.get_account_mode().is_empty());
        assert!(view.get_account_draft().is_empty());
    }
}
