//! CS-19：后台读取、预览和提交。搜索只筛选当前快照。
use super::{
    guarded, model_of, AppWindow, CodeAgentSharing, Command, ComponentHandle, GuiResult, Rc,
    RefCell, SharedString, SharingUi,
};
use jchtools_codeagent::sharing::allowlist::{self, Preview};

pub(super) enum Job {
    Load,
    Import,
    Add(String),
    Delete(String),
    Commit(Preview, bool),
}

pub(super) enum Response {
    Rows(Vec<String>, &'static str),
    Preview(Preview),
    Cancel,
}

impl Job {
    pub(super) fn execute(self) -> GuiResult<Response> {
        let note = match self {
            Self::Load => "",
            Self::Import => {
                allowlist::require_center()?;
                let Some(path) =
                    super::super::logged_file_dialog("导入账号白名单", None, || {
                        rfd::FileDialog::new()
                            .set_title("导入账号白名单")
                            .add_filter("Excel 工作簿", &["xlsx"])
                            .pick_file()
                    })
                else {
                    return Ok(Response::Cancel);
                };
                return allowlist::preview(&path).map(Response::Preview);
            }
            Self::Add(name) => {
                allowlist::add(&name)?;
                "已添加账号"
            }
            Self::Delete(name) => {
                allowlist::remove(&name)?;
                "已删除账号"
            }
            Self::Commit(plan, replace) => {
                plan.apply(replace)?;
                "白名单已导入"
            }
        };
        match allowlist::load() {
            Ok(rows) => Ok(Response::Rows(rows, note)),
            Err(e) if !note.is_empty() => Err(format!("{note}，但刷新失败。{e}")),
            Err(e) => Err(e),
        }
    }
}

#[derive(Default)]
pub(super) struct Page {
    names: Vec<(SharedString, String)>,
    preview: Option<Preview>,
}

type View<'a> = CodeAgentSharing<'a>;

fn note(view: &View<'_>, text: &str, failed: bool) {
    view.set_accounts_note(text.into());
    view.set_accounts_failed(failed);
}

fn update_role(view: &View<'_>) {
    view.set_accounts_role(
        if allowlist::is_center() {
            "中心节点"
        } else {
            "普通节点"
        }
        .into(),
    );
}

pub(super) fn start(view: &View<'_>, state: &SharingUi, job: Job) {
    update_role(view);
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
    fn close(&mut self, view: &View<'_>) {
        self.preview = None;
        view.set_account_mode("".into());
        view.set_account_draft("".into());
        note(view, "", false);
    }

    pub(super) fn reset(&mut self, view: &View<'_>) {
        self.close(view);
        self.names = Vec::new();
        view.set_accounts_busy(false);
        view.set_account_filter("".into());
        view.set_accounts_total("".into());
        view.set_accounts(model_of(vec![]));
    }

    fn filter(&self, view: &View<'_>, filter: &str) {
        let q = filter.trim().to_ascii_lowercase();
        view.set_accounts(model_of(
            self.names
                .iter()
                .filter(|(_, key)| key.contains(&q))
                .map(|(name, _)| name.clone())
                .collect(),
        ));
    }

    pub(super) fn receive(&mut self, view: &View<'_>, result: GuiResult<Response>) {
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
                let n = plan.unique_count();
                let current = plan.current_count();
                let added = plan.added;
                let removed = plan.removed;
                view.set_account_summary(format!("当前 {current} 个  ·  文件有效账号 {n} 个  ·  文件内重复 {} 个  ·  已在名单中 {} 个",plan.duplicates,n-added).into());
                view.set_account_merge(
                    format!(
                        "新增 {added} 个，移除 0 个，导入后共 {} 个",
                        current + added
                    )
                    .into(),
                );
                view.set_account_replace(
                    format!("新增 {added} 个，移除 {removed} 个，导入后共 {n} 个").into(),
                );
                self.preview = Some(plan);
                view.set_account_mode("preview".into());
            }
        }
    }
}

fn ready(view: &View<'_>, state: &SharingUi) -> bool {
    view.get_tab() == 3 && state.tab == 3 && view.get_ready() && !view.get_accounts_busy()
}

fn may_edit(view: &View<'_>) -> bool {
    if let Err(e) = allowlist::require_center() {
        update_role(view);
        note(view, &e, true);
        return false;
    }
    true
}

fn action(view: &View<'_>, state: &mut SharingUi, action: &str) {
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
    if !may_edit(view) {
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

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<crate::gui::State>>) {
    bind!(
        ui,
        state,
        on_account_action,
        |view, state, command: SharedString| {
            action(&view, state, &command);
        }
    );
    bind!(
        ui,
        state,
        on_filter_accounts,
        |view, state, q: SharedString| {
            if ready(&view, state) {
                state.accounts.filter(&view, &q);
            }
        }
    );
    bind!(
        ui,
        state,
        on_delete_account,
        |view, state, name: SharedString| {
            if ready(&view, state) && view.get_account_mode().is_empty() && may_edit(&view) {
                state.accounts.close(&view);
                view.set_account_draft(name);
                view.set_account_mode("delete".into());
            }
        }
    );
}
