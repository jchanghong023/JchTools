//! 设置页的只读后台观察：仅可见时查询，同一时间最多一个控制请求。
use super::{AppWindow, ComponentHandle, RefCell};
use jchtools_foundation::{
    background_runtime::{
        query_status, wait_status_change, CapabilityStatus, HostMode, LoginStatus, Status,
        StatusSnapshot, StatusVersion,
    },
    tool_catalog::{capabilities, Activation, CapabilityDescriptor, CapabilityKey},
};
use jchtools_ui::{BackgroundGroup, BackgroundRow, BackgroundView};
use slint::{ModelRc, VecModel};
use std::sync::mpsc;

// None 是本次条件查询无变化，不是失联。
type Reply = Result<Option<StatusSnapshot>, String>;

#[derive(Debug, PartialEq, Eq)]
enum Display {
    Loading,
    Snapshot(StatusSnapshot),
    Unavailable(String),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Connection {
    #[default]
    Loading,
    Confirmed,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Snapshot,
    Changes(StatusVersion),
}

impl Request {
    fn read(
        &self,
        snapshot: impl FnOnce() -> Result<StatusSnapshot, String>,
        changes: impl FnOnce(&StatusVersion) -> Reply,
    ) -> Reply {
        match self {
            Self::Snapshot => snapshot().map(Some),
            Self::Changes(previous) => changes(previous),
        }
    }
}

#[derive(Default)]
struct Observation {
    visible: bool,
    visit: u64,
    in_flight: Option<u64>,
    connection: Connection,
    latest: Option<StatusVersion>,
    retired_generations: Vec<String>,
}

impl Observation {
    fn poll(
        &mut self,
        visible: bool,
        refresh: bool,
        receiver: &mpsc::Receiver<Reply>,
        mut present: impl FnMut(&Display),
    ) -> Option<Request> {
        if let Some(display) = self.visibility(visible) {
            present(&display);
        }
        if let Some(display) = receiver.try_recv().ok().and_then(|reply| self.finish(reply)) {
            present(&display);
        }
        if refresh {
            return self.begin();
        }
        None
    }

    fn visibility(&mut self, visible: bool) -> Option<Display> {
        if self.visible == visible {
            return None;
        }
        self.visible = visible;
        self.visit += 1;
        self.connection = Connection::Loading;
        visible.then_some(Display::Loading)
    }

    fn begin(&mut self) -> Option<Request> {
        if !self.visible || self.in_flight.is_some() {
            return None;
        }
        self.in_flight = Some(self.visit);
        Some(match (&self.latest, self.connection) {
            (Some(version), Connection::Confirmed) => Request::Changes(version.clone()),
            _ => Request::Snapshot,
        })
    }

    fn finish(&mut self, reply: Reply) -> Option<Display> {
        if self.in_flight.take() != Some(self.visit) || !self.visible {
            return None;
        }
        let snapshot = match reply {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return None,
            Err(_) if self.connection == Connection::Unavailable => return None,
            Err(reason) => {
                let reason = jchtools_foundation::logging::safe_error(&reason);
                self.connection = Connection::Unavailable;
                return Some(Display::Unavailable(reason));
            }
        };
        let version = &snapshot.version;
        if self.retired_generations.contains(&version.generation) {
            return None;
        }
        if let Some(latest) = &self.latest {
            if latest.generation != version.generation {
                self.retired_generations.push(latest.generation.clone());
            } else if latest.revision > version.revision
                || (latest.revision == version.revision && self.connection == Connection::Confirmed)
            {
                return None;
            }
        }
        self.latest = Some(version.clone());
        self.connection = Connection::Confirmed;
        Some(Display::Snapshot(snapshot))
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let weak = ui.as_weak();
    let (replies, receiver) = mpsc::channel();
    let state = RefCell::new(Observation::default());
    ui.on_background_observe(move |refresh| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let visible = ui.get_background_observing()
            && ui.window().is_visible()
            && !ui.window().is_minimized();
        if let Some(request) = state.borrow_mut().poll(visible, refresh, &receiver, |display| {
            ui.set_background_view(display.view());
        }) {
            let replies = replies.clone();
            let weak = weak.clone();
            std::thread::spawn(move || {
                let reply = request.read(query_status, wait_status_change);
                deliver(reply, &replies, || {
                    let _ = weak.upgrade_in_event_loop(|ui| ui.invoke_background_observe(false));
                });
            });
        }
    });
}

fn deliver(reply: Reply, replies: &mpsc::Sender<Reply>, wake: impl FnOnce()) {
    if replies.send(reply).is_ok() {
        wake();
    }
}

const GROUPS: [(Activation, &str); 4] = [
    (Activation::Resident, "登录或手动常驻"),
    (Activation::Temporary, "按需推理与命令临时模式"),
    (Activation::Foreground, "主窗口首屏后按条件接入"),
    (Activation::Manual, "在工具中按需启动"),
];

impl Display {
    fn view(&self) -> BackgroundView {
        let (headline, guidance, attention, snapshot) = match self {
            Self::Loading => {
                return BackgroundView {
                    headline: "正在读取后台状态…".into(),
                    login_label: "正在确认登录启动状态…".into(),
                    ..BackgroundView::default()
                };
            }
            Self::Unavailable(reason) => {
                return BackgroundView {
                    headline: "无法确认后台状态".into(),
                    guidance: format!(
                        "{reason}。请关闭主窗口后重新打开工具箱。如果旧版托盘仍在运行，请先从其菜单退出；仍无法连接时，请使用安装包修复。"
                    ).into(),
                    attention: true,
                    login_label: "无法确认登录启动状态".into(),
                    groups: groups(None),
                    ..BackgroundView::default()
                };
            }
            Self::Snapshot(snapshot) => {
                let (mode, guidance, attention) = match snapshot.mode {
                    HostMode::Temporary => (
                        "命令临时后台",
                        "当前后台只为命令提供按需推理，不代表常驻能力已启用。",
                        false,
                    ),
                    HostMode::Login => ("登录启动的常驻后台", "", false),
                    HostMode::Manual => ("手动启动的常驻后台", "", false),
                    HostMode::Retiring => (
                        "后台正在收尾",
                        "请等待本次收尾结束；如需继续使用，请重新打开工具箱。",
                        true,
                    ),
                };
                (mode, guidance, attention, snapshot)
            }
        };
        let (login_label, login_guidance, login_attention) = match snapshot.login {
            LoginStatus::Enabled => ("登录启动已启用", "仅启动后台，不打开主窗口。", false),
            LoginStatus::Disabled => ("登录启动未启用", "手动打开工具箱时仍可使用后台。", false),
            LoginStatus::WindowsDisabled => (
                "登录启动已被 Windows 禁用",
                "如需恢复，请在 Windows「设置 → 应用 → 启动」中启用工具箱。",
                true,
            ),
            LoginStatus::Unknown => ("无法确认登录启动状态", "", true),
        };
        BackgroundView {
            headline: headline.into(),
            guidance: guidance.into(),
            attention,
            login_label: login_label.into(),
            login_guidance: login_guidance.into(),
            login_attention,
            highlights: highlights(snapshot),
            groups: groups(Some(snapshot)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HighlightPriority {
    Failed,
    Unconfirmed,
    Working,
    Transitioning,
    Sustained,
}

fn highlights(snapshot: &StatusSnapshot) -> ModelRc<BackgroundRow> {
    let mut selected = capabilities()
        .iter()
        .filter_map(|item| {
            let status = status_for(snapshot, item.key)?;
            let (priority, label) = match status.status {
                Status::Failed => (HighlightPriority::Failed, None),
                Status::Unknown => (HighlightPriority::Unconfirmed, None),
                Status::Working => (HighlightPriority::Working, None),
                Status::Starting | Status::Stopping => (HighlightPriority::Transitioning, None),
                // 只把确认为常驻且已接入的能力当作持续影响，不把普通就绪或配置已启用算作运行。
                Status::Ready if snapshot.mode.resident() => {
                    let label = match item.key {
                        CapabilityKey::FileServer | CapabilityKey::CodeAgentCenter
                        | CapabilityKey::RedZoneClipboard => "监听中",
                        CapabilityKey::CrossClipboardReceive => "等待接收",
                        CapabilityKey::CodeAgentSharing => "共享已接入",
                        CapabilityKey::WeLinkForwarding if status.reason.is_some() => "等待重试",
                        CapabilityKey::WeLinkForwarding => "监听待转发",
                        _ => return None,
                    };
                    (HighlightPriority::Sustained, Some(label))
                }
                Status::Disabled | Status::Pending | Status::Ready => return None,
            };
            Some((priority, item, status, label))
        })
        .collect::<Vec<_>>();
    // 同一优先级保留能力目录顺序，不受后台快照顺序影响。
    selected.sort_by_key(|(priority, ..)| *priority);
    ModelRc::new(VecModel::from(
        selected
            .into_iter()
            .map(|(_, item, status, label)| {
                capability_row(item, Some(status), true, item.location.into(), label)
            })
            .collect::<Vec<_>>(),
    ))
}

fn status_for(snapshot: &StatusSnapshot, key: CapabilityKey) -> Option<&CapabilityStatus> {
    snapshot.capabilities.iter().find(|status| status.capability == key)
}

fn groups(snapshot: Option<&StatusSnapshot>) -> ModelRc<BackgroundGroup> {
    let groups = GROUPS
        .iter()
        .map(|&(activation, title)| {
            let rows = capabilities()
                .iter()
                .filter(|item| item.activation == activation)
                .map(|item| {
                    capability_row(
                        item,
                        snapshot.and_then(|snapshot| status_for(snapshot, item.key)),
                        snapshot.is_some(),
                        format!("{} · 位置：{}", item.trigger, item.location).into(),
                        None,
                    )
                })
                .collect::<Vec<_>>();
            BackgroundGroup {
                title: title.into(),
                rows: ModelRc::new(VecModel::from(rows)),
            }
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(groups))
}

fn capability_row(
    item: &CapabilityDescriptor,
    status: Option<&CapabilityStatus>,
    confirmed: bool,
    context: slint::SharedString,
    highlight_label: Option<&str>,
) -> BackgroundRow {
    let phase = status.map_or(Status::Unknown, |status| status.status);
    let label = highlight_label.unwrap_or(match (item.key, phase) {
        #[cfg(windows)]
        (CapabilityKey::FileServer, Status::Disabled) => "未配置",
        #[cfg(windows)]
        (CapabilityKey::FileServer, Status::Ready) => "监听中",
        (_, Status::Disabled) => "未启用",
        (_, Status::Pending) => "待触发",
        (_, Status::Starting) => "启动中",
        (_, Status::Ready) => "就绪 / 等待",
        (_, Status::Working) => "执行中",
        (_, Status::Stopping) => "收尾中",
        (_, Status::Failed) => "异常",
        (_, Status::Unknown) => "无法确认",
    });
    let reason = status.and_then(|status| status.reason.as_deref());
    let detail = match (item.key, phase, reason) {
        (CapabilityKey::SharedInference, Status::Failed | Status::Disabled, reason) => {
            let guidance = if phase == Status::Failed {
                "请在「截图识别」检查 / 修复组件，或重试模型加载；组件缺失或仍无法加载时，请使用安装包修复或重装。"
            } else {
                "请在「截图识别」检查 / 修复组件，或重试模型加载。"
            };
            match reason {
                Some(reason) => format!("{reason}。{guidance}").into(),
                None => guidance.into(),
            }
        }
        (_, _, Some(reason)) => reason.into(),
        (_, Status::Failed, None) => "请前往对应位置查看详情并重试。".into(),
        (_, Status::Unknown, None) if confirmed => "后台没有提供可核实的状态。".into(),
        _ => slint::SharedString::default(),
    };
    BackgroundRow {
        name: item.name.into(),
        context,
        status: label.into(),
        detail,
        failed: phase == Status::Failed,
        uncertain: confirmed && phase == Status::Unknown,
        tone: match phase {
            Status::Ready => 1,
            Status::Starting | Status::Working | Status::Stopping => 2,
            Status::Failed => 4,
            Status::Unknown if confirmed => 3,
            Status::Pending | Status::Disabled | Status::Unknown => 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    fn snapshot(generation: &str, revision: u64) -> StatusSnapshot {
        StatusSnapshot {
            version: StatusVersion {
                generation: generation.into(),
                revision,
            },
            mode: HostMode::Manual,
            login: LoginStatus::Enabled,
            capabilities: Vec::new(),
        }
    }

    fn row(view: &BackgroundView, key: CapabilityKey) -> BackgroundRow {
        let name = capabilities()
            .iter()
            .find(|item| item.key == key)
            .unwrap()
            .name;
        view.groups
            .iter()
            .find_map(|group| group.rows.iter().find(|row| row.name == name))
            .unwrap()
    }

    #[test]
    fn asynchronous_results_preserve_visibility_and_confirm_recovery_before_resuming_changes() {
        let mut observation = Observation::default();
        let (sender, receiver) = mpsc::channel();
        let mut tick = |visible, refresh| {
            let mut headlines = Vec::new();
            let request = observation.poll(visible, refresh, &receiver, |display| {
                headlines.push(display.view().headline.to_string());
            });
            (request, headlines)
        };

        let no_change = || (None, Vec::new());
        assert_eq!(tick(false, true), no_change());
        let (request, titles) = tick(true, true);
        assert_eq!(titles, ["正在读取后台状态…"]);
        assert_eq!(tick(true, true), no_change()); // 未收到答复前，不继续轮询。
        assert_eq!(tick(false, true), no_change());
        let cached = snapshot("host", 7);
        deliver(
            request.unwrap().read(
                || Ok(cached.clone()),
                |_| panic!("首次读取不能依赖旧版本"),
            ),
            &sender,
            || assert_eq!(tick(false, false), no_change()),
        );

        let (retry, titles) = tick(true, true);
        assert_eq!(titles, ["正在读取后台状态…"]);
        let mut displayed = None;
        deliver(
            retry.unwrap().read(
                || Ok(cached.clone()),
                |_| panic!("重新进入必须完整读取"),
            ),
            &sender,
            || displayed = Some(tick(true, false)),
        );
        assert_eq!(
            displayed.take(),
            Some((None, vec!["手动启动的常驻后台".to_owned()]))
        );
        let conditional = tick(true, true).0.unwrap();
        let lost = conditional.read(
            || panic!("未失联前只能条件查询"),
            |version| {
                assert_eq!(version, &cached.version);
                Err("host not responding".into())
            },
        );
        deliver(lost, &sender, || displayed = Some(tick(true, false)));
        assert_eq!(
            displayed.take(),
            Some((None, vec!["无法确认后台状态".to_owned()]))
        );
        assert!(Display::Unavailable("等待本地控制响应超时".into())
            .view()
            .guidance
            .contains("等待本地控制响应超时"));
        let recovery = tick(true, true).0.unwrap();
        deliver(
            recovery.read(
                || Ok(cached.clone()),
                |_| panic!("失联后需要完整确认，即使版本没变"),
            ),
            &sender,
            || displayed = Some(tick(true, false)),
        );
        assert_eq!(
            displayed.take(),
            Some((None, vec!["手动启动的常驻后台".to_owned()]))
        );

        let conditional = tick(true, true).0.unwrap();
        deliver(
            conditional.read(|| panic!("恢复后应继续按版本查询"), |_| Ok(None)),
            &sender,
            || assert_eq!(tick(true, false), no_change()),
        );
        let conditional = tick(true, true).0.unwrap();
        drop(receiver);
        deliver(
            conditional.read(|| panic!("恢复后应继续按版本查询"), |_| Ok(None)),
            &sender,
            || panic!("窗口已关闭，不能再唤醒事件循环"),
        );
    }

    #[test]
    fn reentering_waits_for_new_snapshot_without_accepting_old_visit() {
        let mut observation = Observation::default();
        assert_eq!(observation.begin(), None);
        assert_eq!(observation.visibility(true), Some(Display::Loading));
        assert_eq!(observation.begin(), Some(Request::Snapshot));
        assert_eq!(observation.visibility(false), None);
        assert_eq!(observation.begin(), None);
        assert_eq!(observation.visibility(true), Some(Display::Loading));
        assert_eq!(observation.begin(), None); // 不并发占用同一控制端点
        assert_eq!(observation.finish(Ok(Some(snapshot("old", 20)))), None);
        assert_eq!(observation.begin(), Some(Request::Snapshot));
        let fresh = snapshot("new", 0);
        assert_eq!(
            observation.finish(Ok(Some(fresh.clone()))),
            Some(Display::Snapshot(fresh))
        );
    }

    #[test]
    fn restart_accepts_small_revision_but_late_responses_cannot_restore_old_generation() {
        let mut observation = Observation::default();
        assert_eq!(observation.visibility(true), Some(Display::Loading));
        assert_eq!(observation.visibility(true), None);
        assert_eq!(observation.begin(), Some(Request::Snapshot));
        let first = snapshot("first", 11);
        assert_eq!(
            observation.finish(Ok(Some(first.clone()))),
            Some(Display::Snapshot(first.clone()))
        );
        assert_eq!(observation.begin(), Some(Request::Changes(first.version.clone())));
        assert_eq!(observation.finish(Ok(Some(snapshot("first", 10)))), None);
        assert_eq!(observation.begin(), Some(Request::Changes(first.version)));
        assert_eq!(observation.finish(Ok(None)), None);
        assert!(observation.begin().is_some());
        let restarted = snapshot("second", 1);
        assert_eq!(
            observation.finish(Ok(Some(restarted.clone()))),
            Some(Display::Snapshot(restarted.clone()))
        );
        assert_eq!(observation.begin(), Some(Request::Changes(restarted.version.clone())));
        assert_eq!(observation.finish(Ok(Some(snapshot("first", 12)))), None);
        assert_eq!(observation.begin(), Some(Request::Changes(restarted.version)));
        assert_eq!(observation.finish(Ok(Some(snapshot("second", 1)))), None);
    }

    #[test]
    fn connection_loss_clears_facts_and_recovers_even_without_a_revision_change() {
        let mut current = snapshot("same", 7);
        current.capabilities.push(CapabilityStatus {
            capability: CapabilityKey::CrossClipboardReceive,
            status: Status::Ready,
            reason: None,
        });
        let mut observation = Observation::default();
        assert_eq!(observation.visibility(true), Some(Display::Loading));
        assert_eq!(observation.begin(), Some(Request::Snapshot));
        let live = observation.finish(Ok(Some(current.clone()))).unwrap().view();
        assert_eq!(live.highlights.row_data(0).unwrap().status, "等待接收");
        assert_eq!(observation.begin(), Some(Request::Changes(current.version.clone())));
        let Some(lost) = observation.finish(Err("pipe closed".into())) else {
            panic!("失联后应立即清除旧事实");
        };
        let lost = lost.view();
        assert_eq!(lost.headline, "无法确认后台状态");
        assert!(lost.guidance.contains("重新打开工具箱"));
        assert_eq!(lost.login_label, "无法确认登录启动状态");
        assert_eq!(lost.highlights.row_count(), 0);
        assert_eq!(row(&lost, CapabilityKey::ScreenshotCopy).status, "无法确认");
        assert_eq!(row(&lost, CapabilityKey::CrossClipboardReceive).status, "无法确认");
        assert_eq!(observation.begin(), Some(Request::Snapshot));
        assert_eq!(observation.finish(Err("still closed".into())), None);
        assert_eq!(observation.begin(), Some(Request::Snapshot));
        let recovered = observation.finish(Ok(Some(current))).unwrap().view();
        assert_eq!(recovered.headline, "手动启动的常驻后台");
        assert_eq!(recovered.login_label, "登录启动已启用");
        assert_eq!(recovered.highlights.row_data(0).unwrap().status, "等待接收");
        assert_eq!(observation.visibility(false), None);
        let reentered = observation.visibility(true).unwrap().view();
        assert_eq!(reentered.highlights.row_count(), 0);
    }

    #[test]
    fn highlights_prioritize_exceptions_then_active_work_and_sustained_impact() {
        use CapabilityKey::*;

        let mut current = snapshot("host", 1);
        current.capabilities = [
            (RedZoneClipboard, Status::Ready, None),
            (WeLinkForwarding, Status::Ready, Some("等待下次上传重试")),
            (SystemPressure, Status::Working, None),
            (MeetingBooking, Status::Stopping, None),
            (CodeAgentCenter, Status::Ready, None),
            (CodeAgentSharing, Status::Working, None),
            (CodeAgentToken, Status::Unknown, Some("其他会话持有")),
            (CrossClipboardReceive, Status::Ready, None),
            (ScheduledTasks, Status::Pending, None),
            (FileServer, Status::Ready, Some("正在监听端口 47863")),
            (Updates, Status::Ready, None),
            (SharedInference, Status::Failed, Some("模型加载失败")),
            (ScreenshotCopy, Status::Ready, None),
            (Screenshot, Status::Failed, None),
        ]
        .into_iter()
        .map(|(capability, status, reason)| CapabilityStatus {
            capability,
            status,
            reason: reason.map(str::to_owned),
        })
        .collect();
        let view = Display::Snapshot(current).view();
        let shown = view.highlights.iter().map(|row| (row.name, row.status)).collect::<Vec<_>>();
        let expected = [
            ("热键截图", "异常"),
            ("共享推理", "异常"),
            ("CodeAgent 凭据维护", "无法确认"),
            ("CodeAgent 本机模型共享", "执行中"),
            ("系统压力记录", "执行中"),
            ("会议预约", "收尾中"),
            ("文件服务器", "监听中"),
            ("跨机接收", "等待接收"),
            ("CodeAgent 固定中心", "监听中"),
            ("WeLink 黄区转发", "等待重试"),
            ("红区监听", "监听中"),
        ]
        .map(|(name, status)| (slint::SharedString::from(name), slint::SharedString::from(status)));
        assert_eq!(shown, expected);
        let listener = view.highlights.iter().find(|row| row.name == "文件服务器").unwrap();
        assert_eq!(listener.detail, "正在监听端口 47863");
        assert_eq!(row(&view, ScheduledTasks).status, "待触发");
        assert_eq!(row(&view, CrossClipboardReceive).status, "就绪 / 等待");
    }

    #[test]
    fn highlights_remove_listening_when_it_is_not_currently_confirmed() {
        let mut observation = Observation::default();
        observation.visibility(true);
        let mut current = snapshot("host", 1);
        current.capabilities.push(CapabilityStatus {
            capability: CapabilityKey::FileServer,
            status: Status::Ready,
            reason: Some("监听端口 47863".into()),
        });
        assert_eq!(observation.begin(), Some(Request::Snapshot));
        let live = observation.finish(Ok(Some(current.clone()))).unwrap().view();
        assert_eq!(live.highlights.row_data(0).unwrap().status, "监听中");

        current.version.revision += 1;
        current.capabilities[0].status = Status::Disabled;
        current.capabilities[0].reason = None;
        observation.begin().unwrap();
        let disabled = observation.finish(Ok(Some(current.clone()))).unwrap().view();
        assert_eq!(disabled.highlights.row_count(), 0);
        assert!(!row(&disabled, CapabilityKey::FileServer).detail.contains("47863"));

        current.capabilities[0].status = Status::Ready;
        current.mode = HostMode::Retiring;
        let retiring = Display::Snapshot(current).view();
        assert_eq!(retiring.highlights.row_count(), 0);
    }

    #[test]
    fn model_failure_does_not_mask_copy_or_updates_and_login_reports_windows_override() {
        let mut current = snapshot("host", 3);
        current.mode = HostMode::Login;
        current.login = LoginStatus::WindowsDisabled;
        current.capabilities = [
            (CapabilityKey::SharedInference, Status::Failed, Some("模型未就绪")),
            (CapabilityKey::ScreenshotCopy, Status::Ready, None),
            (CapabilityKey::Updates, Status::Working, None),
            (CapabilityKey::CodeAgentToken, Status::Disabled, None),
            (CapabilityKey::ScheduledTasks, Status::Pending, None),
            (CapabilityKey::MeetingBooking, Status::Starting, None),
            (CapabilityKey::SystemPressure, Status::Stopping, None),
        ]
        .into_iter()
        .map(|(capability, status, reason)| CapabilityStatus {
            capability,
            status,
            reason: reason.map(str::to_owned),
        })
        .collect();
        let view = Display::Snapshot(current).view();
        assert_eq!(view.headline, "登录启动的常驻后台");
        assert_eq!(view.login_label, "登录启动已被 Windows 禁用");
        assert!(view.login_guidance.contains("设置 → 应用 → 启动"));
        assert!(view.groups.iter().any(|group| {
            group.title.contains("命令临时模式")
                && group.rows.iter().any(|row| row.name == "共享推理")
        }));
        let model = row(&view, CapabilityKey::SharedInference);
        assert!(model.failed);
        assert!(model.detail.contains("模型未就绪"));
        assert!(model.detail.contains("重试模型加载"));
        assert_eq!(row(&view, CapabilityKey::ScreenshotCopy).status, "就绪 / 等待");
        assert_eq!(row(&view, CapabilityKey::Updates).status, "执行中");
        assert_eq!(row(&view, CapabilityKey::CodeAgentToken).status, "未启用");
        assert_eq!(row(&view, CapabilityKey::ScheduledTasks).status, "待触发");
        assert_eq!(row(&view, CapabilityKey::MeetingBooking).status, "启动中");
        assert_eq!(row(&view, CapabilityKey::SystemPressure).status, "收尾中");
        assert_eq!(row(&view, CapabilityKey::CrossClipboardReceive).status, "无法确认");
        assert_eq!(
            [model.tone, row(&view, CapabilityKey::ScreenshotCopy).tone, row(&view, CapabilityKey::Updates).tone,
                row(&view, CapabilityKey::CodeAgentToken).tone, row(&view, CapabilityKey::ScheduledTasks).tone,
                row(&view, CapabilityKey::MeetingBooking).tone, row(&view, CapabilityKey::SystemPressure).tone,
                row(&view, CapabilityKey::CrossClipboardReceive).tone],
            [4, 1, 2, 0, 0, 2, 2, 3]
        );
    }

    #[cfg(windows)]
    #[test]
    fn file_server_settings_show_actual_port_and_do_not_keep_ready_after_connection_loss() {
        let port = "实际监听端口 47863";
        let conflict = "端口 50000 被占用；仍在监听 47863，请修改端口。";
        for (status, reason, label, failed) in [
            (Status::Disabled, None, "未配置", false),
            (Status::Ready, Some(port), "监听中", false),
            (Status::Failed, Some(conflict), "异常", true),
        ] {
            let mut current = snapshot("resident", 1);
            current.capabilities.push(CapabilityStatus {
                capability: CapabilityKey::FileServer,
                status,
                reason: reason.map(str::to_owned),
            });
            let row = row(&Display::Snapshot(current).view(), CapabilityKey::FileServer);
            assert_eq!(row.status, label);
            assert_eq!(row.failed, failed);
            if let Some(reason) = reason {
                assert_eq!(row.detail, reason);
            }
        }
        let unavailable = row(&Display::Unavailable("未找到后台".into()).view(), CapabilityKey::FileServer);
        assert_eq!(unavailable.status, "无法确认");
        assert!(!unavailable.detail.contains("47863"));
    }

    fn current_inference_failure_requires_repair_guidance() {
        let mut current = snapshot("host", 1);
        current.capabilities.push(CapabilityStatus {
            capability: CapabilityKey::SharedInference,
            status: Status::Failed,
            reason: Some("模型无法加载".into()),
        });
        let detail = row(&Display::Snapshot(current).view(), CapabilityKey::SharedInference).detail;
        assert!(detail.contains("模型无法加载") && detail.contains("安装包修复或重装"));
    }

    #[test]
    fn temporary_and_retiring_modes_explain_why_resident_work_is_unavailable() {
        let mut current = snapshot("host", 0);
        current.mode = HostMode::Temporary;
        current.login = LoginStatus::Disabled;
        let temporary = Display::Snapshot(current.clone()).view();
        assert!(temporary.guidance.contains("只为命令"));
        assert_eq!(temporary.login_label, "登录启动未启用");
        current.mode = HostMode::Retiring;
        current.login = LoginStatus::Unknown;
        current.capabilities.push(CapabilityStatus {
            capability: CapabilityKey::Screenshot,
            status: Status::Failed,
            reason: None,
        });
        current.capabilities.push(CapabilityStatus {
            capability: CapabilityKey::SharedInference,
            status: Status::Disabled,
            reason: None,
        });
        current.capabilities.push(CapabilityStatus {
            capability: CapabilityKey::ScreenshotCopy,
            status: Status::Failed,
            reason: Some("图片复制快捷键未注册".into()),
        });
        let retiring = Display::Snapshot(current).view();
        assert!(retiring.attention);
        assert!(retiring.guidance.contains("等待本次收尾结束"));
        assert_eq!(retiring.login_label, "无法确认登录启动状态");
        assert!(row(&retiring, CapabilityKey::Screenshot).detail.contains("查看详情"));
        let inference = row(&retiring, CapabilityKey::SharedInference);
        assert_eq!(inference.status, "未启用");
        assert!(inference.detail.contains("检查 / 修复组件"));
        current_inference_failure_requires_repair_guidance();
        assert_eq!(
            row(&retiring, CapabilityKey::ScreenshotCopy).detail,
            "图片复制快捷键未注册"
        );
        let loading = Display::Loading.view();
        assert!(loading.headline.contains("正在读取"));
        assert_eq!(loading.groups.row_count(), 0);
    }
}
