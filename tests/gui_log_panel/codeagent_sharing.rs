use super::*;

fn text(value: &str) -> Value {
    Value::String(value.into())
}
fn set(view: &View, name: &str, value: impl Into<Value>) {
    view.ui
        .set_global_property("CodeAgentSharing", name, value.into())
        .unwrap();
}
fn list(rows: Vec<Value>) -> Value {
    Value::Model(slint::ModelRc::new(slint::VecModel::from(rows)))
}
fn row<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Struct(
        fields
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn select(view: &mut View, label: &str) -> LogicalPosition {
    let target = ElementHandle::find_by_accessible_label(&view.ui, label)
        .find(|e| {
            matches!(
                e.accessible_role(),
                Some(
                    i_slint_backend_testing::AccessibleRole::Tab
                        | i_slint_backend_testing::AccessibleRole::Combobox
                )
            )
        })
        .unwrap_or_else(|| panic!("找不到 {label}"));
    let pos = target.absolute_position();
    let size = target.size();
    assert!(
        size.width > 0.0
            && size.height > 0.0
            && pos.y >= 40.0
            && f64::from(pos.x + size.width) <= f64::from(view.pixels.width())
            && f64::from(pos.y + size.height) <= f64::from(view.pixels.height()),
        "{label} 不在可见区：{pos:?} {size:?}"
    );
    view.click_at(LogicalPosition::new(
        pos.x + size.width / 2.0,
        pos.y + size.height / 2.0,
    ));
    pos
}

/// CS-01、CS-11～CS-15、CA：实际 Slint 渲染和指针事件。表内为隔离样例，不请求中心或接管桌面。
#[test]
fn codeagent_sharing_layout_and_clipboard() {
    with_review_remediation_view(|view| {
        view.set("screen", 8.0);
        view.set(
            "tool-count",
            f64::from(u32::try_from(jchtools_gui::registry::tools().len()).unwrap()),
        );
        view.set("active-tool-id", text("codeagent"));
        view.set(
            "tools",
            list(
                jchtools_gui::registry::tools()
                    .iter()
                    .map(|tool| {
                        row([
                            ("name", text(tool.name)),
                            ("id", text(tool.id)),
                            ("category", text(tool.category)),
                        ])
                    })
                    .collect(),
            ),
        );
        view.set("codeagent-running", true);
        view.set("codeagent-interval", text("120"));
        set(view, "schedule-ready", true);
        view.set("codeagent-result", text("Token 未变化，无需写入"));
        view.set("codeagent-last-check", text("2026-12-14 10:21:30"));
        let address = "http://10.242.201.214:8317/v1";
        let model = "deepseek-v4.1-flash-1017";
        set(view, "ready", true);
        set(view, "is-center", true);
        set(view, "selected-index", 0.0);
        set(view, "default-index", 0.0);
        set(view, "credential-checked", true);
        for (name, value) in [
            ("base-url", address),
            ("model", model),
            ("node-status", "未开启"),
            ("active", "0"),
            ("slots-local", "2"),
            ("today", "0"),
            ("capacity", "2"),
            ("today-note", "开启后开始统计"),
            ("daily-limit", "不限额"),
            ("remaining", "不限制每日共享量"),
            ("online", "4"),
            ("available", "2"),
            ("used", "3"),
            ("slots", "8"),
            ("nodes-at", "10:21:30"),
            ("usage-total", "5,000"),
            ("usage-input", "4,000"),
            ("usage-output", "1,000"),
            ("usage-count", "5"),
            ("usage-page", "1 / 1"),
            ("usage-at", "2026-12-14 10:21:30"),
            (
                "summary",
                "在线 4｜可用 2｜请求 10｜分发 10｜上游尝试 10｜原机重试 0｜换机 0｜成功 10",
            ),
            ("registry-status", "无需更新"),
        ] {
            set(view, name, text(value));
        }
        set(
            view,
            "models",
            list(vec![text(model), text("other-compatible-model")]),
        );
        set(
            view,
            "nodes",
            list(
                [
                    ("10.242.201.101", "正常", true, 1),
                    ("10.242.201.102", "满载", false, 2),
                    ("10.242.201.103", "空闲", true, 0),
                    ("10.242.201.104", "待升级", false, 0),
                ]
                .into_iter()
                .enumerate()
                .map(|(i, (ip, state, ready, active))| {
                    row([
                        ("id", text(&format!("node-{}", 101 + i))),
                        ("ip", text(ip)),
                        ("login", text("demo_user")),
                        ("state", text(state)),
                        ("load", text(&format!("{active}/2"))),
                        ("heartbeat", text("最近心跳：3 秒前")),
                        (
                            "detail",
                            text(if state == "待升级" {
                                "旧版共享节点，升级并验证模型后才能接单"
                            } else {
                                "最近失败：—"
                            }),
                        ),
                        ("success", text("98.2%")),
                        ("first", text("0.7 s")),
                        ("speed", text("43 t/s")),
                        ("ratio", Value::Number(f64::from(active) / 2.0)),
                        ("ready", Value::Bool(ready)),
                    ])
                })
                .collect(),
            ),
        );
        set(
            view,
            "usage-rows",
            list(
                (1..=5)
                    .map(|i| {
                        row([
                            ("name", text(&format!("{i:08}"))),
                            ("id", text("")),
                            ("login", text("")),
                            ("input", text("800")),
                            ("output", text("200")),
                            ("total", text("1,000")),
                        ])
                    })
                    .collect(),
            ),
        );
        for (width, height, size) in [(960, 620, "minimum"), (1120, 720, "standard")] {
            view.window.set_size(PhysicalSize::new(width, height));
            view.pixels = SharedPixelBuffer::new(width, height);
            for (theme, mode) in [(1.0, "light"), (2.0, "dark")] {
                let suffix = format!("{size}-{mode}");
                view.set("theme", theme);
                view.render();
                let origin = select(view, "模型共享");
                view.render();
                for label in [
                    "还原地址",
                    "启用中心",
                    "启动中心",
                    "API Key",
                    "保存高级设置",
                ] {
                    assert!(!view.has_button(label));
                }
                assert!(
                    view.has_button("测试本机 CodeAgent")
                        && view.has_button("开启共享")
                        && view.has_button("测试连通性")
                );
                view.screenshot(&format!("codeagent-sharing-{suffix}"));
                assert!(view.has_button("尚未检测"));
                assert!(!view.has_button("中心运行中"));
                set(view, "center-running", true);
                set(view, "center-test", text("2 个可用节点 · 23 ms"));
                view.render();
                assert!(view.has_button("服务正常"));
                view.screenshot(&format!("codeagent-connected-{suffix}"));
                assert!(view.has_button("中心运行中"));
                set(view, "center-running", false);
                set(view, "center-test", text(""));
                view.render();
                assert!(
                    !view.has_button("验证模型和处理他人请求都可能消耗本机额度。"),
                    "共享说明不应常驻首页"
                );
                let copy_y = view.button("复制 URL").absolute_position().y;
                let reference_y = if width == 960 { 200.0 } else { 218.0 };
                assert!(
                    (copy_y - reference_y).abs() <= 3.0,
                    "接入行偏离原型：{copy_y}"
                );
                view.click("复制 URL");
                assert_eq!(view.state.clipboard.borrow().as_deref(), Some(address));
                view.click("复制模型");
                assert_eq!(view.state.clipboard.borrow().as_deref(), Some(model));
                view.screenshot(&format!("codeagent-copied-{suffix}"));
                assert!(view.has_button("已复制到剪贴板"));
                view.state.time_ms.set(view.state.time_ms.get() + 2000);
                view.render();
                assert!(!view.has_button("已复制到剪贴板"));
                let combo = ElementHandle::find_by_accessible_label(&view.ui, "模型名称")
                    .find(|e| {
                        e.accessible_role()
                            == Some(i_slint_backend_testing::AccessibleRole::Combobox)
                    })
                    .unwrap();
                assert!(combo.size().width > 360.0, "模型选择框应填满接入行");
                let mut previous = origin;
                for (title, file) in [
                    ("模型测试", "trial"),
                    ("节点监控", "nodes"),
                    ("用量统计", "usage"),
                    ("白名单", "allowlist"),
                    ("凭据维护", "credentials"),
                    ("高级设置", "settings"),
                ] {
                    let position = select(view, title);
                    assert!(position.x > previous.x && (position.y - origin.y).abs() < 1.0);
                    previous = position;
                    assert!(!view.has_button("复制 URL"));
                    if file == "settings" {
                        set(view, "models", list(vec![text(model)]));
                        view.render();
                        view.screenshot(&format!("codeagent-default-{suffix}"));
                        set(
                            view,
                            "models",
                            list(vec![text(model), text("other-compatible-model")]),
                        );
                        view.render();
                    }
                    view.screenshot(&format!("codeagent-{file}-{suffix}"));
                    match file {
                        "trial" => {
                            assert!(view.has_button("开始"));
                            assert!(view.has_button("停止"));
                            assert!(!view.has_button("导入 Excel"));
                        }
                        "nodes" => {
                            assert!(!view.has_button("在线 4｜可用 2｜请求 10｜分发 10｜上游尝试 10｜原机重试 0｜换机 0｜成功 10"));
                            view.click("10.242.201.101 · 登录用户 demo_user · 正常，展开节点详情");
                            assert!(view.has_button(
                                "10.242.201.101 · 登录用户 demo_user · 正常，收起节点详情"
                            ));
                            view.screenshot(&format!("codeagent-expanded-{suffix}"));
                            view.click("10.242.201.101 · 登录用户 demo_user · 正常，收起节点详情");
                            view.click(
                                "10.242.201.104 · 登录用户 demo_user · 待升级，展开节点详情",
                            );
                            assert!(view.has_button(
                                "10.242.201.104 · 登录用户 demo_user · 待升级，收起节点详情"
                            ));
                            view.screenshot(&format!("codeagent-legacy-{suffix}"));
                        }
                        "usage" => {
                            for name in ["按账号消耗", "按节点贡献", "刷新", "上一页", "下一页"]
                            {
                                assert!(view.has_button(name), "缺少 {name}");
                            }
                        }
                        "allowlist" => {
                            for name in ["刷新", "手动添加", "导入 Excel"] {
                                assert!(view.has_button(name), "缺少 {name}");
                            }
                        }
                        "credentials" => {
                            assert!(view.has_button("凭据有效"));
                            assert_eq!(view.button("保存").accessible_enabled(), Some(true));
                            set(view, "schedule-ready", false);
                            view.render();
                            assert_eq!(view.button("保存").accessible_enabled(), Some(false));
                            set(view, "schedule-ready", true);
                            set(view, "auto-sync", false);
                            view.render();
                            assert!(view.has_button("已暂停"));
                            assert!(view.has_button("凭据有效"));
                            view.screenshot(&format!("codeagent-paused-{suffix}"));
                            set(view, "auto-sync", true);
                            view.render();
                            for name in
                                ["自动同步凭证", "立即同步凭证", "保存", "测试本机 CodeAgent"]
                            {
                                assert!(view.has_button(name), "缺少 {name}");
                            }
                        }
                        _ => {
                            assert!(!view.has_button("还原地址"));
                            let field = |label| {
                                ElementHandle::find_by_accessible_label(&view.ui, label)
                                    .next()
                                    .unwrap_or_else(|| panic!("找不到 {label}"))
                            };
                            let capacity = field("最大共享并发数");
                            let daily = field("每日共享 Token 上限");
                            assert!(
                                (capacity.absolute_position().y - daily.absolute_position().y)
                                    .abs()
                                    < 1.0
                            );
                            assert!(
                                daily.absolute_position().x
                                    >= capacity.absolute_position().x + capacity.size().width
                            );
                            assert!(
                                view.button("保存限制").absolute_position().y
                                    - daily.absolute_position().y
                                    < 64.0
                            );
                            for name in ["保存限制", "恢复默认列表", "修改", "设为默认", "添加"]
                            {
                                assert!(view.has_button(name), "缺少 {name}");
                            }
                        }
                    }
                }
            }
        }
        select(view, "模型共享");
        set(view, "center-test-failed", true);
        set(
            view,
            "center-test",
            text("中心可达，模型已配置，暂无可用节点（28 ms）"),
        );
        set(view, "sharing", true);
        set(view, "node-status", text("冷却剩余 23 秒"));
        set(view, "today-note", text("今日贡献"));
        view.render();
        assert!(view.has_button("停止共享"));
        view.screenshot("codeagent-cooldown");
        select(view, "模型名称");
        view.key(Key::DownArrow);
        view.key(Key::Return);
        assert_eq!(
            view.ui
                .get_global_property("CodeAgentSharing", "selected-index")
                .unwrap(),
            Value::Number(1.0)
        );
    });
}

/// CS-01 / CS-14 / CS-18：尚未同步的普通电脑不会显示可复制或可测试的模型。
#[test]
fn codeagent_unsynced_and_read_only_catalog() {
    with_review_remediation_view(|view| {
        view.set("screen", 8.0);
        view.set("active-tool-id", text("codeagent"));
        set(view, "ready", true);
        for (width, height, size) in [(960, 620, "minimum"), (1120, 720, "standard")] {
            view.window.set_size(PhysicalSize::new(width, height));
            view.pixels = SharedPixelBuffer::new(width, height);
            for (theme, mode) in [(1.0, "light"), (2.0, "dark")] {
                let suffix = format!("{size}-{mode}");
                view.set("theme", theme);
                set(view, "models", list(vec![]));
                set(view, "model", text(""));
                view.render();
                select(view, "模型共享");
                assert!(view.has_button("尚未同步，请点击「测试连通性」获取模型目录。"));
                assert_eq!(view.button("复制模型").accessible_enabled(), Some(false));
                assert_eq!(
                    view.button("测试本机 CodeAgent").accessible_enabled(),
                    Some(false)
                );
                assert_eq!(view.button("测试连通性").accessible_enabled(), Some(true));
                view.screenshot(&format!("codeagent-unsynced-{suffix}"));

                set(
                    view,
                    "models",
                    list(vec![text("fictional-model"), text("work-model")]),
                );
                set(view, "model", text("fictional-model"));
                set(view, "selected-index", 0.0);
                set(view, "default-index", 0.0);
                set(view, "sharing", true);
                set(
                    view,
                    "model-states",
                    list(vec![text("上游拒绝（403）"), text("待验证")]),
                );
                view.render();
                assert!(view.has_button("当前模型 · 上游拒绝（403）"));
                assert_eq!(
                    view.button("测试本机 CodeAgent").accessible_enabled(),
                    Some(true)
                );
                view.screenshot(&format!("codeagent-model-denied-{suffix}"));
                set(
                    view,
                    "model-states",
                    list(vec![text("可用"), text("待验证")]),
                );
                set(view, "local-test", text("本机 CodeAgent 可用（24 ms）"));
                set(view, "catalog-changed", true);
                view.render();
                assert!(view.has_button("当前模型 · 可用"));
                assert!(view.has_button("先前选择的模型已移除，已改用中心默认项。"));
                view.screenshot(&format!("codeagent-model-recovered-{suffix}"));
                select(view, "高级设置");
                assert!(view.has_button("模型目录"));
                for label in ["恢复默认列表", "添加", "修改", "删除", "设为默认"] {
                    assert!(!view.has_button(label), "普通电脑不应看到 {label}");
                }
                assert_eq!(view.button("保存限制").accessible_enabled(), Some(true));
                view.screenshot(&format!("codeagent-read-only-{suffix}"));
                set(view, "sharing", false);
                set(view, "local-test", text(""));
                set(view, "catalog-changed", false);
            }
        }
    });
}

/// CS-19：全量覆盖先进入复核，取消和最终确认经过不同的真实控件。
#[test]
fn codeagent_allowlist_replace_requires_second_confirmation() {
    with_review_remediation_view(|view| {
        let actions = Rc::new(RefCell::new(Vec::new()));
        let emitted = actions.clone();
        view.ui
            .set_global_callback("CodeAgentSharing", "account-action", move |args| {
                emitted.borrow_mut().push(args[0].clone());
                Value::Void
            })
            .unwrap();
        view.set("screen", 8.0);
        view.set("active-tool-id", text("codeagent"));
        set(view, "ready", true);
        view.render();
        select(view, "白名单");

        for (button, action) in [("取消", "cancel"), ("确认覆盖", "confirm")] {
            // 注入后台预览，不打开系统文件选择器。
            view.click("导入 Excel");
            assert_eq!(actions.take(), [text("import")]);
            set(view, "account-mode", text("preview"));
            set(
                view,
                "account-replace",
                text("新增 1 个，移除 1 个，导入后共 1 个"),
            );
            view.render();
            assert!(!view.has_button("确认覆盖"));
            view.click("全量覆盖");
            assert!(actions.borrow().is_empty(), "选择覆盖不能提交白名单");
            view.click("确认导入");
            assert_eq!(actions.take(), [text("review")]);

            // 宿主确认进入复核状态，才应提供最后一次确认。
            set(view, "account-mode", text("replace"));
            view.render();
            assert!(!view.has_button("确认导入"));
            view.click(button);
            assert_eq!(actions.take(), [text(action)]);
            set(view, "account-mode", text(""));
            view.render();
            assert!(!view.has_button("确认覆盖"));
        }
    });
}
