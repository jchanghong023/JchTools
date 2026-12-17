#![allow(clippy::unwrap_used)]

use super::*;
use crate::gui::gui_tests::{with_gui, GuiTestApp};
use crate::gui::CodeAgentObserver;
use jchtools_codeagent::sharing::{Totals, UsageRow};

struct Fixture<'a> {
    app: &'a GuiTestApp,
    view: CodeAgentSharing<'a>,
    commands: mpsc::Receiver<Command>,
    replies: mpsc::Sender<Reply>,
    center: std::cell::Cell<bool>,
    _credential_commands: mpsc::Receiver<crate::gui::CodeAgentCommand>,
}

impl<'a> Fixture<'a> {
    fn open(app: &'a GuiTestApp) -> Self {
        let (out, commands) = mpsc::channel();
        let (credentials, credential_commands) = mpsc::channel();
        let (_, messages) = mpsc::channel();
        let replies = {
            let mut state = app.state.borrow_mut();
            state.codeagent_observer = Some(CodeAgentObserver {
                commands: credentials,
                messages,
            });
            state.codeagent_sharing.test_commands = Some(out);
            state.codeagent_sharing.sender.clone()
        };
        let fixture = Self {
            app,
            view: app.ui.global(),
            commands,
            replies,
            center: std::cell::Cell::new(false),
            _credential_commands: credential_commands,
        };
        app.ui.invoke_select_tool("codeagent".into());
        fixture.pump();
        assert!(matches!(fixture.commands.try_recv(), Ok(Command::Load)));
        fixture
    }

    fn pump(&self) {
        self.app
            .state
            .borrow_mut()
            .codeagent_sharing
            .pump(&self.app.ui);
    }

    fn answer(&self, reply: Reply) {
        self.replies.send(reply).unwrap();
        self.pump();
    }

    fn poll(&self, monitor: Monitor) {
        let Command::Monitor(version) = self.commands.try_recv().unwrap() else {
            panic!("应只轮询本机状态");
        };
        self.answer(Reply::Monitor(
            version,
            Ok(monitor),
            None,
            self.center.get(),
        ));
    }

    fn query(&self, expected: Query) -> (u64, Config) {
        let Command::Query(kind, version, config) = self.commands.try_recv().unwrap() else {
            panic!("应发起明确选择的查询");
        };
        assert_eq!(
            std::mem::discriminant(&kind),
            std::mem::discriminant(&expected)
        );
        (version, config)
    }
}

impl Fixture<'_> {
    fn enter(&self, tab: i32) {
        self.view.set_tab(tab);
        self.pump();
    }
    fn save(&self) -> Config {
        let Command::Save(mut config, kind) = self.commands.try_recv().unwrap() else {
            panic!("应保存选定的设置");
        };
        match kind {
            SaveKind::Models => config.validate().unwrap(),
            SaveKind::Limits | SaveKind::Selection => config.validate_preferences().unwrap(),
        }
        self.answer(Reply::Config(Ok(config.clone()), Some(kind)));
        self.poll(Monitor::default());
        config
    }
    fn ws_catalog(&self, revision: u64, config: Config) {
        {
            let sharing = &mut self.app.state.borrow_mut().codeagent_sharing;
            if !sharing.pending_monitor {
                sharing.polled = None;
            }
        }
        self.pump();
        let Command::Monitor(version) = self.commands.try_recv().unwrap() else {
            panic!("应读取本机状态");
        };
        self.answer(Reply::Monitor(
            version,
            Ok(Monitor {
                node_status: "已连接中心".into(),
                catalog_ws_revision: revision,
                ..Monitor::default()
            }),
            Some(config),
            false,
        ));
    }

    fn status(&self, monitor: Monitor) {
        let version = self.app.state.borrow().codeagent_sharing.monitor_revision;
        self.answer(Reply::Monitor(
            version,
            Ok(monitor),
            None,
            self.center.get(),
        ));
    }
}

#[test]
fn sharing_queries_selected_report_when_configuration_arrives() {
    with_gui(|app| {
        let f = Fixture::open(app);
        f.enter(2);
        f.answer(Reply::Config(Ok(Config::default()), None));
        f.query(Query::Usage);
        assert!(f.view.get_usage_busy());
    })
    .unwrap();
}

/// CS-01 / CS-09 / CS-10 / CS-14 / CS-17：浏览首页不探测，开关只使用已保存值，草稿相互独立。
#[test]
fn codeagent_sharing_roles_and_saved_settings() {
    with_gui(|app| {
        let f = Fixture::open(app);
        let config = Config::default();
        f.center.set(true);
        f.answer(Reply::Config(Ok(config.clone()), None));
        f.poll(Monitor::default());
        assert!(f.commands.try_recv().is_err());
        assert!(!f.view.get_sharing());
        assert_eq!(f.view.get_node_status(), "未开启");
        assert_eq!(f.view.get_base_url(), "http://10.242.201.214:8317/v1");
        f.view.set_capacity("4".into());
        f.view.set_limit("9000000000".into());
        f.view.invoke_toggle_sharing();
        let Command::Share(shared) = f.commands.try_recv().unwrap() else {
            panic!("应仅更新共享状态");
        };
        assert!(shared.sharing);
        assert_eq!(shared.capacity, 3);
        assert_eq!(shared.daily_limit, None);
        f.answer(Reply::Shared(Ok(shared)));
        f.poll(Monitor {
            node_status: "已连接中心".into(),
            active: 1,
            today: 1890,
            ..Monitor::default()
        });
        assert!(f.view.get_sharing());
        assert_eq!(f.view.get_active(), "1");
        assert_eq!(f.view.get_today(), "1,890");
        let occupied = "当前 IP 已有共享节点在线，24～30 秒后自动重连";
        f.status(Monitor {
            node_status: occupied.into(),
            ..Monitor::default()
        });
        assert_eq!(f.view.get_node_status(), "自动重连");
        assert_eq!(f.view.get_node_note(), occupied);
        assert!(!f.view.get_connected());
        assert_eq!(f.view.get_capacity(), "4");
        assert_eq!(f.view.get_slots_local(), "3");
        f.status(Monitor {
            node_status: "冷却剩余 5 秒".into(),
            ..Monitor::default()
        });
        assert_eq!(f.view.get_node_status(), "冷却剩余 5 秒");
        assert!(f.view.get_node_note().is_empty());
        f.status(Monitor {
            refreshing: true,
            ..Monitor::default()
        });
        assert_eq!(f.view.get_node_status(), "刷新中");
        f.view.set_new_model(" compatible-id ".into());
        f.view.invoke_add_model();
        let saved = f.save();
        assert_eq!(saved.models, [config.model.as_str(), "compatible-id"]);
        assert_eq!(saved.capacity, 3);
        f.view.invoke_edit_selected(1);
        f.view.set_edit_model("待提交".into());
        f.view.invoke_save_limits();
        let Command::Save(saved, kind) = f.commands.try_recv().unwrap() else {
            panic!("应只提交限制");
        };
        assert_eq!(saved.daily_limit, Some(9_000_000_000));
        assert_eq!(saved.models[1], "compatible-id");
        f.answer(Reply::Config(Err("配置无效".into()), Some(kind)));
        f.poll(Monitor::default());
        assert_eq!(f.view.get_slots_local(), "3");
        assert_eq!(f.view.get_model(), config.model.as_str());
        assert_eq!(f.view.get_edit_model(), "待提交");
        assert_eq!(f.view.get_limit(), "9000000000");
        f.view.invoke_save_limits();
        assert_eq!(f.save().capacity, 4);
        assert_eq!(f.view.get_edit_model(), "待提交");
        f.view.invoke_edit_selected(-1);
        assert_eq!(f.view.get_edit_index(), -1);
        f.status(Monitor {
            today: 8_999_999_998,
            ..Monitor::default()
        });
        assert_eq!(f.view.get_remaining(), "剩余 2 Token");
        f.status(Monitor {
            today: 9_000_000_001,
            node_status: occupied.into(),
            ..Monitor::default()
        });
        assert_eq!(f.view.get_remaining(), "剩余 0 Token");
        assert_eq!(f.view.get_node_status(), "今日已达限");
        assert_eq!(f.view.get_node_note(), occupied);
        let version = app.state.borrow().codeagent_sharing.monitor_revision;
        f.answer(Reply::Monitor(version, Err("状态过期".into()), None, true));
        assert_eq!(f.view.get_active(), "—");
        f.view.invoke_toggle_sharing();
        let Command::Share(stopped) = f.commands.try_recv().unwrap() else {
            panic!("状态过期仍可停止共享");
        };
        assert!(!stopped.sharing);
        f.answer(Reply::Shared(Ok(stopped)));
        f.poll(Monitor::default());
        f.view.invoke_set_default(1);
        assert_eq!(f.save().model, "compatible-id");
        assert_eq!(f.view.get_model(), config.model);
        f.view.invoke_choose_model(1);
        f.save();
        f.view.invoke_edit_selected(1);
        f.view.set_edit_model("renamed".into());
        f.view.invoke_rename_model();
        let saved = f.save();
        assert_eq!(saved.model, "renamed");
        assert_eq!(f.view.get_model(), "renamed");
        f.view.invoke_remove_model(1);
        assert_eq!(f.save().model, config.model);
        f.view.invoke_remove_model(0);
        assert!(f.view.get_failed());
        assert!(f.commands.try_recv().is_err());
        f.view.set_new_model("added".into());
        f.view.invoke_add_model();
        f.save();
        f.view.invoke_restore_models();
        let restored = f.save();
        assert_eq!(restored.models, config.models);
        assert_eq!(restored.daily_limit, Some(9_000_000_000));
    })
    .unwrap();
}

/// CS-14 / CS-18：普通电脑的目录不允许运行中心编辑命令，无快照时可读中心但不能测试本机。
#[test]
fn ordinary_node_cannot_edit_or_probe_without_a_catalog() {
    with_gui(|app| {
        let f = Fixture::open(app);
        f.answer(Reply::Config(
            Ok(Config {
                models: Vec::new(),
                model: String::new(),
                selected_model: String::new(),
                ..Config::default()
            }),
            None,
        ));
        f.poll(Monitor::default());
        f.enter(5);
        f.view.set_new_model("fictional-model".into());
        f.view.invoke_add_model();
        f.view.invoke_restore_models();
        f.enter(0);
        f.view.invoke_test_local();
        assert!(
            f.commands.try_recv().is_err(),
            "普通电脑不能写目录或在无模型时发送探测"
        );
        f.view.invoke_test_center();
        let (_, config) = f.query(Query::Center);
        assert!(config.models.is_empty() && config.selected_model.is_empty());
        f.enter(5);
        f.view.set_capacity("4".into());
        f.view.invoke_save_limits();
        assert_eq!(f.save().capacity, 4, "普通电脑无快照时仍可保存本机设置");
    })
    .unwrap();
}

/// CS-14：更改默认项不覆盖仍有效的个人选择，中心尚未监听也可维护本机目录。
#[test]
fn center_default_edit_preserves_personal_selection() {
    with_gui(|app| {
        let f = Fixture::open(app);
        let mut config = Config::default();
        config
            .models
            .extend(["work-model".into(), "next-default".into()]);
        config.selected_model = "work-model".into();
        f.center.set(true);
        f.answer(Reply::Config(Ok(config), None));
        f.poll(Monitor {
            center_status: "无法监听共享中心".into(),
            ..Monitor::default()
        });
        f.enter(5);
        f.view.invoke_set_default(2);
        assert_eq!(f.save().model, "next-default");
        assert_eq!(f.view.get_model(), "work-model");
    })
    .unwrap();
}

#[test]
fn center_sync_keeps_catalog_when_no_nodes_or_when_refresh_fails() {
    with_gui(|app| {
        let f = Fixture::open(app);
        let mut synced = Config::default();
        synced.models.push("fictional-model".into());
        f.answer(Reply::Config(
            Ok(Config {
                models: Vec::new(),
                model: String::new(),
                selected_model: String::new(),
                ..Config::default()
            }),
            None,
        ));
        f.poll(Monitor::default());
        f.view.invoke_test_center();
        let (version, _) = f.query(Query::Center);
        f.answer(Reply::Center(
            version,
            Err("中心可达，暂无可用节点".into()),
            Some(synced.clone()),
        ));
        f.poll(Monitor::default());
        assert_eq!(f.view.get_model(), synced.model);
        assert!(!f.view.get_catalog_stale());
        assert!(f.view.get_center_test_failed());
        f.view.invoke_choose_model(1);
        let chosen = f.save();
        assert_eq!(chosen.selected_model, "fictional-model");

        f.view.invoke_test_center();
        let (version, _) = f.query(Query::Center);
        f.answer(Reply::Center(version, Err("中心不可达".into()), None));
        f.poll(Monitor::default());
        assert_eq!(f.view.get_model(), chosen.selected_model);
        assert!(f.view.get_catalog_stale());

        f.view.invoke_test_center();
        let (version, _) = f.query(Query::Center);
        synced.models.pop();
        f.answer(Reply::Center(
            version,
            Ok("一个可用节点".into()),
            Some(synced.clone()),
        ));
        f.poll(Monitor {
            catalog_changed: true,
            ..Monitor::default()
        });
        assert_eq!(f.view.get_model(), synced.model);
        assert!(f.view.get_catalog_changed());
        assert!(!f.view.get_catalog_stale());
    })
    .unwrap();
}

#[test]
fn codeagent_ws_catalog_recovers_after_center_probe_failure() {
    with_gui(|app| {
        let f = Fixture::open(app);
        let mut config = Config {
            sharing: true,
            ..Config::default()
        };
        f.answer(Reply::Config(Ok(config.clone()), None));
        f.poll(Monitor::default());
        f.view.invoke_test_center();
        let (probe, _) = f.query(Query::Center);
        f.answer(Reply::Center(probe, Err("中心查询失败".into()), None));
        assert!(f.view.get_catalog_stale());

        config.models.push("fresh-ws-model".into());
        f.ws_catalog(1, config.clone());
        assert_eq!(f.view.get_models().row_data(1).unwrap(), "fresh-ws-model");
        assert!(
            !f.view.get_catalog_stale(),
            "新目录到达后不应仍提示显示旧目录"
        );

        f.view.invoke_test_center();
        let (probe, _) = f.query(Query::Center);
        f.ws_catalog(2, config.clone());
        f.answer(Reply::Center(probe, Err("较早的中心查询失败".into()), None));
        assert_eq!(f.view.get_center_test(), "较早的中心查询失败");
        assert!(
            !f.view.get_catalog_stale(),
            "重连后即使目录内容相同，较早的查询也不能将其标为过期"
        );
        f.poll(Monitor {
            catalog_ws_revision: 2,
            ..Monitor::default()
        });

        f.view.invoke_test_center();
        let (probe, older) = f.query(Query::Center);
        config.models.push("newer-ws-model".into());
        f.ws_catalog(3, config);
        assert_eq!(f.view.get_models().row_data(2).unwrap(), "newer-ws-model");
        f.answer(Reply::Center(probe, Ok("查询完成".into()), Some(older)));
        assert_eq!(
            f.view.get_models().row_data(2).unwrap(),
            "newer-ws-model",
            "迟到的健康回包不能覆盖更新的目录"
        );
    })
    .unwrap();
}

fn usage_row(id: &str, ip: &str, total: u64) -> UsageRow {
    UsageRow {
        id: id.into(),
        ip: ip.into(),
        login: String::new(),
        tokens: Totals {
            input: total,
            output: 0,
            total,
        },
    }
}

/// CS-12 / CS-13 / CS-15 / CS-18：旧模型回包失效，范围和分页复用本次查询的完整快照。
#[test]
fn codeagent_sharing_ignores_old_queries_and_reuses_usage_snapshot() {
    with_gui(|app| {
        let f = Fixture::open(app);
        let mut old = Config::default();
        old.models.push("other".into());
        f.answer(Reply::Config(Ok(old.clone()), None));
        f.poll(Monitor::default());
        f.enter(2);
        let (old_usage, _) = f.query(Query::Usage);
        f.enter(0);
        f.view.invoke_test_center();
        let (old_probe, _) = f.query(Query::Center);
        f.view.invoke_test_local();
        let (old_local, _) = f.query(Query::Local);
        f.view.invoke_test_local();
        assert!(f.commands.try_recv().is_err());
        f.view.invoke_choose_model(1);
        let selected = f.save();
        assert_eq!(selected.model, old.model);
        assert_eq!(selected.selected_model, "other");
        f.answer(Reply::Usage(
            old_usage,
            Ok(Snapshot {
                at: "旧快照".into(),
                ..Snapshot::default()
            }),
        ));
        f.answer(Reply::Center(old_probe, Ok("旧模型成功".into()), None));
        f.answer(Reply::Local(old_local, Err("旧本机测试失败".into())));
        assert!(
            f.view.get_usage_at().is_empty()
                && f.view.get_center_test().is_empty()
                && f.view.get_local_test().is_empty()
        );
        f.view.invoke_test_center();
        let (version, config) = f.query(Query::Center);
        assert_eq!(config.model, old.model);
        assert_eq!(config.selected_model, "other");
        f.answer(Reply::Center(
            version,
            Err("暂无可用节点".into()),
            Some(config),
        ));
        f.poll(Monitor::default());
        assert!(f.view.get_center_test_failed());
        f.view.invoke_test_local();
        let (version, config) = f.query(Query::Local);
        assert_eq!(config.model, old.model);
        assert_eq!(config.selected_model, "other");
        f.answer(Reply::Local(version, Ok("本机可用".into())));
        f.poll(Monitor::default());
        assert_eq!(f.view.get_local_test(), "本机可用");
        f.enter(2);
        let (version, _) = f.query(Query::Usage);
        let mut snapshot = Snapshot {
            at: "新中心快照".into(),
            since: "起始日期".into(),
            ..Snapshot::default()
        };
        snapshot.ranges[2].employees = (1..=6)
            .map(|id| usage_row(&format!("{id:08}"), "", id * 10))
            .collect();
        snapshot.ranges[2].nodes = vec![
            usage_row("node-a", "10.0.0.1", 70),
            usage_row("node-b", "10.0.0.1", 140),
        ];
        snapshot.ranges[2].missing = 1;
        snapshot.ranges[1].nodes = vec![usage_row("node-a", "10.0.0.1", 20)];
        f.answer(Reply::Usage(version, Ok(snapshot)));
        f.view.invoke_select_range(2);
        assert_eq!(f.view.get_usage_rows().row_count(), 5);
        assert_eq!(f.view.get_usage_total(), "210");
        assert_eq!(
            f.view.get_usage_rows().row_data(0).unwrap().name,
            "00000006"
        );
        f.view.invoke_page_usage(1);
        f.view.invoke_select_range(2);
        f.view.invoke_view_usage(false);
        assert_eq!(
            f.view.get_usage_rows().row_data(0).unwrap().name,
            "00000001"
        );
        assert_eq!(f.view.get_usage_total(), "210");
        assert!(f.view.get_usage_info().contains("统计可能不完整"));
        f.view.invoke_view_usage(true);
        assert_eq!(f.view.get_usage_total(), "210");
        let rows = f.view.get_usage_rows();
        assert_eq!(rows.row_data(0).unwrap().id.as_str(), "node-b");
        assert_eq!(rows.row_data(1).unwrap().id.as_str(), "node-a");
        f.view.invoke_select_range(1);
        assert_eq!(
            f.view.get_usage_rows().row_data(0).unwrap().total.as_str(),
            "20"
        );
        assert!(f.view.get_usage_at().contains("新中心快照"));
        assert!(
            f.view.get_usage_info().is_empty(),
            "完整范围不保留上一范围的警告"
        );
        assert!(f.commands.try_recv().is_err());
        f.view.invoke_refresh_usage();
        let (refresh, _) = f.query(Query::Usage);
        f.answer(Reply::Usage(refresh, Err("中心离线".into())));
        assert!(f.view.get_usage_status().contains("上次成功数据"));
        assert_eq!(
            f.view.get_usage_rows().row_data(0).unwrap().id.as_str(),
            "node-a"
        );
        f.view.invoke_select_range(0);
        assert_eq!(f.view.get_usage_rows().row_count(), 0);
        assert!(f.view.get_usage_failed());
    })
    .unwrap();
}

/// CS-14：普通电脑只有在查看监控时请求中心。过期数据不能继续显示为在线。
#[test]
fn codeagent_monitor_stops_remote_queries_and_reuses_local_snapshot() {
    with_gui(|app| {
        let f = Fixture::open(app);
        f.answer(Reply::Config(Ok(Config::default()), None));
        f.poll(Monitor::default());
        f.enter(1);
        let (version, _) = f.query(Query::Nodes);
        f.enter(0);
        f.answer(Reply::Nodes(version, Ok(("过期".into(), vec![]))));
        assert!(f.view.get_summary().is_empty());
        assert!(f.commands.try_recv().is_err());
        f.enter(1);
        let (version, _) = f.query(Query::Nodes);
        f.answer(Reply::Nodes(version, Err("中心离线".into())));
        assert!(f.view.get_nodes_failed());
        f.view.invoke_refresh_nodes();
        let (version, _) = f.query(Query::Nodes);
        f.answer(Reply::Nodes(version, Ok(("在线 0".into(), vec![]))));
        assert_eq!(f.view.get_online(), "0");
        assert!(!f.view.get_nodes_failed());
        f.view.invoke_select_node_range(2);
        assert_eq!(f.view.get_range(), 0);
        f.enter(0);
        f.status(Monitor {
            center: true,
            summary: "在线 0".into(),
            ..Monitor::default()
        });
        assert!(f.view.get_center_running());
        f.enter(1);
        assert_eq!(f.view.get_online(), "0");
        assert!(f.commands.try_recv().is_err());
        f.status(Monitor {
            center_status: "监听失败".into(),
            ..Monitor::default()
        });
        assert_eq!(f.view.get_nodes_status(), "监听失败");
        assert!(!f.view.get_center_running());
        f.status(Monitor::default());
        f.view.invoke_refresh_nodes();
        let (stale, _) = f.query(Query::Nodes);
        f.status(Monitor {
            center: true,
            summary: "本机中心".into(),
            ..Monitor::default()
        });
        assert!(!f.view.get_nodes_busy());
        f.answer(Reply::Nodes(stale, Err("迟到的远端错误".into())));
        assert_eq!(f.view.get_summary(), "本机中心");
        assert!(!f.view.get_nodes_failed());
    })
    .unwrap();
}

/// CS-19：只在进入和刷新时查询，搜索不联网，切走再回来忽略过期结果。
#[test]
fn account_list_filters_locally_and_discards_late_results() {
    with_gui(|app| {
        let f = Fixture::open(app);
        f.answer(Reply::Config(Ok(Config::default()), None));
        f.poll(Monitor::default());
        f.enter(3);
        let Command::Accounts(version, accounts::Job::Load) = f.commands.try_recv().unwrap() else {
            panic!("未读取白名单")
        };
        f.answer(Reply::Accounts(
            version,
            Ok(accounts::Response::Rows(
                vec!["Example_A".into(), "demo_b".into()],
                "",
            )),
        ));
        assert_eq!(f.view.get_accounts_total(), "2");
        f.view.invoke_filter_accounts("PLE_a".into());
        assert_eq!(f.view.get_accounts().row_count(), 1);
        assert_eq!(f.view.get_accounts().row_data(0).unwrap(), "Example_A");
        f.view.invoke_filter_accounts("".into());
        assert_eq!(f.view.get_accounts().row_count(), 2);
        assert!(f.commands.try_recv().is_err());
        f.enter(0);
        f.answer(Reply::Accounts(version, Err("迟到响应".into())));
        assert_eq!(f.view.get_accounts().row_count(), 0);
        assert!(f.view.get_accounts_note().is_empty());
    })
    .unwrap();
}

/// CS-20/U-09：确认关闭时即停止补发，不等待其他任务退出。
#[test]
fn closing_stops_trial_before_other_tasks_finish() {
    with_gui(|app| {
        let f = Fixture::open(app);
        f.answer(Reply::Config(Ok(Config::default()), None));
        f.poll(Monitor::default());
        f.enter(6);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        crate::gui::gui_tests::with_settings_fixture(|_| {
            std::env::set_var(
                "JCHTOOLS_TEST_SHARING_PORT",
                listener.local_addr().unwrap().port().to_string(),
            );
            f.view.set_trial_account("example_user".into());
            f.view.invoke_start_trial();
            assert!(f.view.get_trial_active());
            app.ui.set_busy(true);
            app.ui.invoke_confirmed(3);
            assert!(app.state.borrow().close_after);
            assert!(app.ui.get_busy());
            assert!(crate::gui::gui_tests::pump_until(app, || !f
                .view
                .get_trial_active()));
            f.view.invoke_start_trial();
            assert!(!f.view.get_trial_active());
        });
    })
    .unwrap();
}

/// CS-20：进入页签、输入参数及无效启动不触发请求，保留上一轮结果。
#[test]
fn model_test_idle_and_validation_preserve_results() {
    with_gui(|app| {
        let f = Fixture::open(app);
        f.answer(Reply::Config(Ok(Config::default()), None));
        f.poll(Monitor::default());
        f.enter(6);
        assert!(app.state.borrow().codeagent_sharing.trial.is_none());
        assert_eq!(f.view.get_trial_parallel(), "1");
        f.view.set_trial_total("7".into());
        f.view.set_trial_lines(model_of(vec!["上一轮".into()]));
        f.view.set_trial_parallel("33".into());
        f.view.set_trial_account("example_user".into());
        f.view.invoke_start_trial();
        assert!(f.view.get_trial_error().contains("32"));
        f.view.set_trial_parallel("3".into());
        f.view.set_trial_account("".into());
        f.view.invoke_start_trial();
        assert!(f.view.get_trial_error().contains("账号"));
        assert!(!f.view.get_trial_active());
        assert_eq!(f.view.get_trial_total(), "7");
        assert_eq!(f.view.get_trial_lines().row_data(0).unwrap(), "上一轮");
        assert!(f.commands.try_recv().is_err());
    })
    .unwrap();
}

/// CS-20：本机中心持续返回片段时，结束前就能分辨思考和正文，但不能提前算成功。
#[test]
fn model_test_local_center_shows_stream_before_completion() {
    use crate::gui::gui_tests::{pump_until, with_settings_fixture};
    use std::io::Write;

    with_gui(|app| {
        let f = Fixture::open(app);
        f.answer(Reply::Config(Ok(Config::default()), None));
        f.poll(Monitor::default());
        f.enter(6);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        with_settings_fixture(|_| {
            std::env::set_var(
                "JCHTOOLS_TEST_SHARING_PORT",
                listener.local_addr().unwrap().port().to_string(),
            );
            f.view.set_trial_account("example_user".into());
            f.view.invoke_start_trial();
            let peer = std::cell::Cell::new(None);
            assert!(pump_until(app, || {
                let Ok((socket, _)) = listener.accept() else {
                    return false;
                };
                peer.set(Some(socket));
                true
            }));
            let mut peer = peer.into_inner().unwrap();
            peer.set_nonblocking(false).unwrap();
            peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .unwrap();
            for (field, label) in [("reasoning_content", "思考"), ("content", "正文")] {
                write!(
                    peer,
                    "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"{field}\":\"secret\"}}}}]}}\n\n"
                )
                .unwrap();
                let until = Instant::now() + Duration::from_secs(3);
                assert!(pump_until(app, || {
                    f.view.get_trial_progress().contains(label) || Instant::now() >= until
                }));
                let progress = f.view.get_trial_progress();
                assert!(progress.contains(label), "{progress}");
                assert!(!progress.contains("secret"));
                assert_eq!(f.view.get_trial_thinking(), "secret");
                assert_eq!(
                    f.view.get_trial_answer(),
                    if field == "content" { "secret" } else { "" }
                );
                assert_eq!(f.view.get_trial_ok(), "0");
                assert_eq!(f.view.get_trial_lines().row_count(), 0);
            }
            peer.write_all(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n").unwrap();
            assert!(pump_until(app, || f.view.get_trial_ok() == "1"));
            assert!(f.view.get_trial_lines().row_data(0).unwrap().contains("成功"));
            f.view.invoke_stop_trial();
            assert!(pump_until(app, || !f.view.get_trial_active()));
        });
    })
    .unwrap();
}

/// CS-20：停止按钮可结束正在等待 Retry-After 的一轮，并保留这次失败。
#[test]
fn model_test_stop_button_interrupts_backoff() {
    use crate::gui::gui_tests::{pump_until, with_settings_fixture};
    use std::cell::Cell;
    use std::io::Write;
    use std::net::TcpListener;

    with_gui(|app| {
        let f = Fixture::open(app);
        f.answer(Reply::Config(Ok(Config::default()), None));
        f.poll(Monitor::default());
        f.enter(6);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();

        with_settings_fixture(|_| {
            std::env::set_var(
                "JCHTOOLS_TEST_SHARING_PORT",
                listener.local_addr().unwrap().port().to_string(),
            );
            f.view.set_trial_account("example_user".into());
            f.view.set_trial_lines(model_of(vec!["上一轮".into()]));
            f.view.invoke_start_trial();
            assert!(f.view.get_trial_active());
            assert_eq!(f.view.get_trial_lines().row_count(), 0);

            let accepted = Cell::new(None);
            assert!(pump_until(app, || match listener.accept() {
                Ok((peer, _)) => {
                    accepted.set(Some(peer));
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
                Err(e) => panic!("无法接受本机测试请求：{e}"),
            }));
            let mut peer = accepted.into_inner().unwrap();
            peer.set_nonblocking(false).unwrap();
            peer.set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            peer.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\n\r\n")
                .unwrap();
            assert!(pump_until(app, || f.view.get_trial_failed() == "1"));
            assert!(f.view.get_trial_active());
            let failure = f.view.get_trial_lines().row_data(0).unwrap();
            assert!(failure.contains("HTTP 429"));

            f.view.invoke_start_trial();
            assert_eq!(f.view.get_trial_lines().row_data(0).unwrap(), failure);
            f.view.invoke_stop_trial();
            assert!(f.view.get_trial_stopping());
            assert!(pump_until(app, || !f.view.get_trial_active()));
            assert!(!f.view.get_trial_stopping());
            assert_eq!(f.view.get_trial_total(), "1");
            assert_eq!(f.view.get_trial_failed(), "1");
            assert_eq!(f.view.get_trial_lines().row_data(0).unwrap(), failure);
        });
    })
    .unwrap();
}
