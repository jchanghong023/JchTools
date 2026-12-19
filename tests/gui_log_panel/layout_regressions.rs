use super::*;

/// WF-01 / WF-07：缺少密钥可进入设置，真实渲染下启停仍可见但不会触发。
#[test]
fn welink_unconfigured_page_keeps_setup_visible_and_start_disabled() {
    with_review_remediation_view(|view| {
        let tools = jchtools_gui::registry::tools();
        let tool = tools
            .iter()
            .find(|tool| tool.id == "welink-forwarding")
            .unwrap();
        assert_eq!(tool.category, "开发");
        view.set("tool-count", f64::from(u32::try_from(tools.len()).unwrap()));
        view.set("active-tool-id", Value::String(tool.id.into()));
        view.set(
            "tools",
            Value::Model(slint::ModelRc::new(slint::VecModel::from(
                tools
                    .iter()
                    .map(|tool| {
                        Value::Struct(
                            [
                                ("name".to_owned(), Value::String(tool.name.into())),
                                ("id".to_owned(), Value::String(tool.id.into())),
                                ("category".to_owned(), Value::String(tool.category.into())),
                            ]
                            .into_iter()
                            .collect(),
                        )
                    })
                    .collect::<Vec<_>>(),
            ))),
        );
        view.set("screen", 13);
        view.set(
            "welink-key",
            Value::Struct(
                [
                    ("known", Value::Bool(true)),
                    ("configured", Value::Bool(false)),
                    ("error", Value::String("".into())),
                ]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
            ),
        );
        view.set(
            "welink-view",
            Value::Struct(
                [
                    ("status", Value::String("未运行".into())),
                    ("error", Value::String("".into())),
                    ("running", Value::Bool(false)),
                    ("startable", Value::Bool(true)),
                    ("stoppable", Value::Bool(false)),
                    ("key-locked", Value::Bool(false)),
                    ("group-name", Value::String("".into())),
                    ("pending-count", Value::String("3".into())),
                    ("pid", Value::String("".into())),
                    ("last-message", Value::String("".into())),
                    ("last-upload", Value::String("".into())),
                ]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
            ),
        );
        let starts = Rc::new(Cell::new(0));
        let starts_seen = Rc::clone(&starts);
        view.ui
            .set_callback("welink-start", move |_| {
                starts_seen.set(starts_seen.get() + 1);
                Value::Void
            })
            .unwrap();
        for (width, height) in [(960, 620), (1120, 720)] {
            view.window.set_size(PhysicalSize::new(width, height));
            view.pixels = SharedPixelBuffer::new(width, height);
            view.render();
            assert!(
                ElementHandle::find_by_accessible_label(&view.ui, "未配置 DB Key")
                    .any(|element| element.size().height > 0.0)
            );
            for label in ["启动转发", "停止转发", "前往设置"] {
                let button = view.button(label);
                let point = button.absolute_position();
                let size = button.size();
                assert!(point.x > 0.0 && point.y > 0.0);
                assert!(f64::from(point.x + size.width) <= f64::from(width));
                assert!(f64::from(point.y + size.height) <= f64::from(height));
            }
            view.screenshot(&format!("welink-unconfigured-{width}x{height}"));
            let start = view.button("启动转发");
            let point = start.absolute_position();
            let size = start.size();
            view.click_at(LogicalPosition::new(
                point.x + size.width / 2.0,
                point.y + size.height / 2.0,
            ));
            assert_eq!(starts.get(), 0);
        }
    });
}

/// RCB-01 / RCB-06：使用产品导航条与实际启动、停止按钮，覆盖空态和十条历史记录。
#[cfg(windows)]
#[test]
fn red_clipboard_renders_controls_and_recent_uploads_at_supported_sizes() {
    with_review_remediation_view(|view| {
        fn text(text: &str) -> Value {
            Value::String(text.into())
        }
        fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
            Value::Struct(
                fields
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value))
                    .collect(),
            )
        }
        fn model(values: Vec<Value>) -> Value {
            Value::Model(slint::ModelRc::new(slint::VecModel::from(values)))
        }
        fn service(label: &str, active: bool) -> Value {
            object([
                ("status", text(label)),
                ("active", Value::Bool(active)),
                ("startable", Value::Bool(!active)),
                ("stoppable", Value::Bool(active)),
            ])
        }
        fn assert_visible(view: &View, label: &str, width: u32, height: u32) {
            assert!(
                ElementHandle::find_by_accessible_label(&view.ui, label).any(|element| {
                    let point = element.absolute_position();
                    let size = element.size();
                    size.width > 0.0
                        && size.height > 0.0
                        && point.x >= 0.0
                        && point.y >= 46.0
                        && f64::from(point.x + size.width) <= f64::from(width)
                        && f64::from(point.y + size.height) <= f64::from(height)
                }),
                "{label} 在 {width}×{height} 下必须完整可见"
            );
        }

        let tools = jchtools_gui::registry::tools();
        let tool = tools
            .iter()
            .find(|tool| tool.id == "red-zone-clipboard")
            .unwrap();
        assert_eq!(tool.category, "开发");
        view.set("tool-count", f64::from(u32::try_from(tools.len()).unwrap()));
        view.set(
            "tools",
            model(
                tools
                    .iter()
                    .map(|tool| {
                        object([
                            ("name", text(tool.name)),
                            ("id", text(tool.id)),
                            ("category", text(tool.category)),
                        ])
                    })
                    .collect(),
            ),
        );
        let selected = Rc::new(Cell::new(false));
        let selection = Rc::clone(&selected);
        view.ui
            .set_callback("select-tool", move |args| {
                assert_eq!(args, &[text("red-zone-clipboard")]);
                selection.set(true);
                Value::Void
            })
            .unwrap();
        view.render();
        view.click(tool.name);
        assert!(selected.get());
        view.set("active-tool-id", text(tool.id));
        view.set("screen", 14);

        let starts = Rc::new(Cell::new(0));
        let stops = Rc::new(Cell::new(0));
        for (callback, count) in [
            ("red-clipboard-start", Rc::clone(&starts)),
            ("red-clipboard-stop", Rc::clone(&stops)),
        ] {
            view.ui
                .set_callback(callback, move |_| {
                    count.set(count.get() + 1);
                    Value::Void
                })
                .unwrap();
        }

        for (run, (width, height)) in [(960, 620), (1120, 720)].into_iter().enumerate() {
            view.window.set_size(PhysicalSize::new(width, height));
            view.pixels = SharedPixelBuffer::new(width, height);
            view.set("red-clipboard-view", service("未启动", false));
            view.set("red-clipboard-records", model(Vec::new()));
            view.render();
            for label in ["启动", "停止", "未启动", "最近上传记录", "暂无上传记录"]
            {
                assert_visible(view, label, width, height);
            }
            view.screenshot(&format!("red-clipboard-empty-{width}x{height}"));
            view.click("停止");
            assert_eq!(stops.get(), run);
            view.click("启动");
            assert_eq!(starts.get(), run + 1);

            view.set("red-clipboard-view", service("正在上传", true));
            view.set(
                "red-clipboard-records",
                model(
                    (1..=10)
                        .rev()
                        .map(|number| {
                            let (result, reason) = match number {
                                10 => ("上传中", ""),
                                9 => ("上传失败", "通道拒绝覆盖同名文件"),
                                _ => ("上传成功", ""),
                            };
                            object([
                                ("time", text(&format!("2026-12-19 09:32:{number:02}"))),
                                ("kind", text(if number % 2 == 0 { "图片" } else { "文字" })),
                                ("size", text("10240 B")),
                                ("outcome", text(result)),
                                ("reason", text(reason)),
                            ])
                        })
                        .collect(),
                ),
            );
            view.render();
            for label in [
                "启动",
                "停止",
                "正在上传",
                "上传中",
                "上传失败",
                "上传成功",
                "通道拒绝覆盖同名文件",
                "图片",
                "文字",
                "10240 B",
            ] {
                assert_visible(view, label, width, height);
            }
            for number in 1..=10 {
                assert_visible(
                    view,
                    &format!("2026-12-19 09:32:{number:02}"),
                    width,
                    height,
                );
            }
            view.screenshot(&format!("red-clipboard-records-{width}x{height}"));
            view.click("启动");
            assert_eq!(starts.get(), run + 1);
            view.set("update-handoff", true);
            view.render();
            view.click("停止");
            assert_eq!(stops.get(), run);
            view.set("update-handoff", false);
            view.render();
            view.click("停止");
            assert_eq!(stops.get(), run + 1);
        }
    });
}

/// P-01：关于页显示与本次主程序构建一致的完整版本。
#[test]
fn about_shows_application_version() {
    with_review_remediation_view(|view| {
        view.set("screen", 1);
        view.set(
            "app-version",
            Value::String(jchtools_foundation::APP_VERSION.into()),
        );
        view.render();
        let label = concat!("版本 ", env!("CARGO_PKG_VERSION"));
        assert!(
            ElementHandle::find_by_accessible_label(&view.ui, label).any(|element| element
                .size()
                .width
                > 0.0
                && element.size().height > 0.0)
        );
        view.screenshot("about-version");
    });
}

/// P-04：系统为深色时首帧仍是浅色；切换系统明暗只影响跟随模式。
#[test]
fn appearance_follows_windows_only_when_selected() {
    with_review_remediation_view(|view| {
        view.set("screen", 1);
        view.set("system-dark", true);
        view.render();
        let light = view.pixels.as_bytes().first_chunk::<3>().copied().unwrap();
        assert!(light.iter().all(|&channel| channel > 220));
        view.set("theme", 0);
        view.render();
        let dark = view.pixels.as_bytes().first_chunk::<3>().copied().unwrap();
        assert!(dark.iter().all(|&channel| channel < 60));
        view.set("system-dark", false);
        view.render();
        assert_eq!(&view.pixels.as_bytes()[..3], light);
        view.set("theme", 2);
        view.render();
        assert_eq!(&view.pixels.as_bytes()[..3], dark);
        view.set("theme", 1);
        view.set("system-dark", true);
        view.render();
        assert_eq!(&view.pixels.as_bytes()[..3], light);
    });
}

/// U-05/U-10：空失败列表的介绍贴近卡片顶部，空余空间留在介绍与分页之间。
#[test]
fn extract_empty_failure_list_keeps_intro_adjacent_and_pagination_visible() {
    with_review_remediation_view(|view| {
        view.set("screen", 2);
        view.set("panel", 2);
        view.set("busy", false);
        view.set("fail-total", 0);
        view.set("fail-prev-enabled", false);
        view.set("fail-next-enabled", false);
        for (width, height) in [(960, 620), (1120, 720)] {
            view.window.set_size(PhysicalSize::new(width, height));
            view.pixels = SharedPixelBuffer::new(width, height);
            for (theme, theme_name) in [(1, "light"), (2, "dark")] {
                view.set("theme", theme);
                for (ready, state) in [(false, "unassociated"), (true, "empty")] {
                    view.set("fail-ready", ready);
                    view.render();
                    let context = format!("extract-failures-{state}-{width}x{height}-{theme_name}");
                    view.screenshot(&context);
                    // 文本只用于定位现有标题，不将提示措辞变成产品要求。
                    let title_label = "本次解压失败项（共 0 项）";
                    let title = ElementHandle::find_by_accessible_label(&view.ui, title_label)
                        .find(|element| element.size().width > 0.0 && element.size().height > 0.0)
                        .expect("空失败列表应保留真实标题");
                    let card = ElementHandle::find_by_element_type_name(&view.ui, "Surface")
                        .find(|element| {
                            element
                                .query_descendants()
                                .match_predicate(move |child| {
                                    child.accessible_label().as_deref() == Some(title_label)
                                })
                                .find_first()
                                .is_some()
                        })
                        .expect("失败列表标题应位于真实卡片中");
                    let previous = view.button("上一页");
                    let next = view.button("下一页");
                    let pagination_top = previous
                        .absolute_position()
                        .y
                        .min(next.absolute_position().y);
                    let title_position = title.absolute_position();
                    let title_size = title.size();
                    let hint = card
                        .query_descendants()
                        .match_inherits("Text")
                        .find_all()
                        .into_iter()
                        .filter(|element| {
                            let position = element.absolute_position();
                            (position.x - title_position.x).abs() <= 1.0
                                && position.y > title_position.y + 0.5
                                && position.y < pagination_top
                                && element.size().width > 0.0
                                && element.size().height > 0.0
                        })
                        .min_by(|first, second| {
                            first
                                .absolute_position()
                                .y
                                .total_cmp(&second.absolute_position().y)
                        })
                        .expect("空失败列表应在标题下保留真实状态提示");
                    let card_position = card.absolute_position();
                    let card_size = card.size();
                    let hint_position = hint.absolute_position();
                    let hint_size = hint.size();
                    let title_top_gap = title_position.y - card_position.y;
                    let hint_gap = hint_position.y - (title_position.y + title_size.height);
                    assert!(
                        title_top_gap >= 0.0
                            && title_top_gap <= 24.0
                            && title_size.height <= 30.0,
                        "{context}：标题应贴近卡片顶部且不得拉伸成空白块；卡片 {card_position:?}/{card_size:?}，标题 {title_position:?}/{title_size:?}"
                    );
                    assert!(
                        hint_gap >= -0.5 && hint_gap <= 16.0 && hint_size.height <= 40.0,
                        "{context}：空态提示应紧接标题，不得被卡片剩余空间垂直拉散；标题 {title_position:?}/{title_size:?}，提示 {hint_position:?}/{hint_size:?}，间距 {hint_gap}"
                    );
                    let window_width = f32::from(u16::try_from(width).unwrap());
                    let window_height = f32::from(u16::try_from(height).unwrap());
                    for button in [previous, next] {
                        let position = button.absolute_position();
                        let size = button.size();
                        let bottom = position.y + size.height;
                        let card_bottom_gap = card_position.y + card_size.height - bottom;
                        assert!(
                            position.x >= card_position.x
                                && position.x + size.width
                                    <= card_position.x + card_size.width + 0.5
                                && position.x + size.width <= window_width + 0.5
                                && position.y >= window_height / 2.0
                                && position.y >= hint_position.y + hint_size.height
                                && bottom <= window_height + 0.5
                                && card_bottom_gap >= -0.5
                                && card_bottom_gap <= 24.0,
                            "{context}：分页按钮应完整留在窗口下部、卡片底部，不能跟随介绍上浮或被裁掉；按钮 {position:?}/{size:?}，卡片底部间距 {card_bottom_gap}"
                        );
                    }
                }
            }
        }
    });
}

fn show_registry_tools(view: &View, filter: Option<&str>) {
    let tools = jchtools_gui::registry::tools();
    view.set("tool-count", f64::from(u32::try_from(tools.len()).unwrap()));
    view.set(
        "tools",
        Value::Model(slint::ModelRc::new(slint::VecModel::from(
            tools
                .iter()
                .filter(|tool| filter.is_none_or(|category| tool.category == category))
                .map(|tool| {
                    Value::Struct(
                        [
                            ("id", tool.id),
                            ("name", tool.name),
                            ("category", tool.category),
                        ]
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), Value::String(value.into())))
                        .collect(),
                    )
                })
                .collect::<Vec<_>>(),
        ))),
    );
}

/// U-05：两档窗口的完整首屏不能因为页面布局变化而裁掉入口操作。
#[test]
fn every_page_keeps_its_first_action_inside_the_window() {
    with_review_remediation_view(|view| {
        show_registry_tools(view, None);

        for (width, height, theme) in [(960, 620, 2), (1120, 720, 1)] {
            view.window.set_size(PhysicalSize::new(width, height));
            view.pixels = SharedPixelBuffer::new(width, height);
            view.set("theme", theme);
            for (screen, id, anchor) in [
                (0, "directory-organizer", "开始分析"),
                (1, "about", "检查更新"),
                (2, "recursive-extract", "开始解压"),
                (3, "md-organizer", "开始合并"),
                (4, "git-tools", "开始"),
                (5, "markdown-converter", "开始转换"),
                (6, "snap-ocr", "保存快捷键"),
                (7, "settings", "保存启动设置"),
                (8, "codeagent", "测试连通性"),
                (9, "scheduled-tasks", "新增任务"),
                (10, "system-pressure", "开始记录"),
                (11, "meeting-booking", "账号设置"),
                (12, "cross-clipboard", "测试连接"),
                (13, "welink-forwarding", "启动转发"),
                (14, "red-zone-clipboard", "启动"),
                (15, "proxy-management", "刷新"),
            ] {
                let active = if screen == 1 || screen == 7 { "" } else { id };
                view.set("active-tool-id", Value::String(active.into()));
                view.set("screen", screen);
                view.render();
                let context = format!("workspace-{id}-{width}x{height}");
                view.screenshot(&context);
                let button = view.button(anchor);
                let point = button.absolute_position();
                let size = button.size();
                assert!(
                    point.x >= 216.0
                        && point.y >= 46.0
                        && f64::from(point.x + size.width) <= f64::from(width)
                        && f64::from(point.y + size.height) <= f64::from(height),
                    "{context}：首屏操作「{anchor}」不能超出工作区：{point:?} {size:?}"
                );
            }
        }
    });
}

/// U-14：实际软件帧呈现选中和已知进度的中间态，布局和实际数据不等待动画。
#[test]
fn shared_motion_interpolates_pixels_without_delaying_state() {
    with_review_remediation_view(|view| {
        view.render();
        let nav = view.button("设置");
        let nav_position = nav.absolute_position();
        let before = view.pixels_in(&nav);
        view.set("screen", 7);
        view.render_after(0);
        assert!(view.has_button("保存启动设置"));
        view.render_after(45);
        let mid = view.pixels_in(&nav);
        view.screenshot("motion-navigation-45ms");
        view.render_after(180);
        let settled = view.pixels_in(&nav);
        view.screenshot("motion-navigation-settled");
        assert!(before != mid && mid != settled, "选中反馈应有中间帧");
        assert_eq!(nav.absolute_position(), nav_position);
        view.render_after(180);
        assert!(settled == view.pixels_in(&nav), "选中反馈结束后应保持静止");

        view.set("screen", 0);
        view.set("busy", true);
        view.set("progress", 0.2);
        view.render();
        let progress = |view: &View, label: &str| {
            ElementHandle::find_by_accessible_label(&view.ui, label)
                .next()
                .expect("进度应立即反映实际数据")
        };
        let before = view.pixels_in(&progress(view, "进度 20%"));
        view.set("progress", 0.8);
        view.render_after(0);
        let bar = progress(view, "进度 80%");
        view.render_after(45);
        let mid = view.pixels_in(&bar);
        view.screenshot("motion-progress-45ms");
        view.render_after(180);
        let settled = view.pixels_in(&bar);
        view.screenshot("motion-progress-settled");
        assert!(before != mid && mid != settled, "已知进度填充应有中间帧");
        let leading = 4 * 3;
        let center = bar.size().width as usize / 2 * 3;
        assert_eq!(
            &before[leading..leading + 3],
            &settled[center..center + 3],
            "已知进度应从左缘填充，80% 时覆盖中点"
        );
        assert_ne!(
            &before[center..center + 3],
            &settled[center..center + 3],
            "20% 时不应填充中点"
        );
        view.render_after(180);
        assert!(settled == view.pixels_in(&bar), "进度不变时应保持静止");
    });
}

/// P-02 / U-05：默认窗口按类显示全部工具；最小窗口滚动工具不挤掉设置和关于。
#[test]
fn sidebar_groups_visible_tools_and_keeps_footer_fixed() {
    with_review_remediation_view(|view| {
        let tools = jchtools_gui::registry::tools();
        let labels = |view: &View, label: &str| {
            ElementHandle::find_by_accessible_label(&view.ui, label).count()
        };
        show_registry_tools(view, None);
        view.render();
        for category in ["文件", "文档", "开发"] {
            assert_eq!(labels(view, category), 1, "每个非空分类只应显示一次");
        }
        let settings_y = view.button("设置").absolute_position().y;
        for tool in tools {
            let item = view.button(tool.name);
            assert!(item.absolute_position().y + item.size().height < settings_y);
        }
        view.screenshot("organizer-sidebar-light");
        view.set("screen", 7);
        view.set("active-tool-id", Value::String("".into()));
        view.set("snap-connected", true);
        view.set("snap-ready", true);
        view.set("snap-autostart", true);
        view.set("snap-autostart-draft", true);
        view.set(
            "snap-service-status",
            Value::String("后台服务已连接".into()),
        );
        view.render();
        view.screenshot("windows-settings-light");

        view.window.set_size(PhysicalSize::new(960, 620));
        view.pixels = SharedPixelBuffer::new(960, 620);
        view.set("theme", 2);
        view.set("screen", 2);
        view.set("active-tool-id", Value::String("recursive-extract".into()));
        view.set("status", Value::String("目录已就绪".into()));
        view.set("metrics", Value::String("尚未解压".into()));
        view.set("directory", Value::String("D:\\Downloads".into()));
        view.render();
        view.screenshot("extract-sidebar-dark-960x620");
        let footer_before = ["设置", "关于"].map(|name| view.button(name).absolute_position());
        view.ui
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(100.0, 260.0),
                delta_x: 0.0,
                delta_y: -400.0,
            });
        view.render();
        let last = view.button(tools.last().unwrap().name);
        assert!(last.absolute_position().y + last.size().height < footer_before[0].y);
        assert_eq!(
            footer_before,
            ["设置", "关于"].map(|name| view.button(name).absolute_position())
        );

        show_registry_tools(view, Some("文档"));
        view.render();
        assert_eq!(labels(view, "文件"), 0);
        assert_eq!(labels(view, "开发"), 0);
        assert_eq!(labels(view, "文档"), 1);
        assert!(view.has_button("截图 OCR"));

        show_registry_tools(view, Some("无匹配分类"));
        view.render();
        assert_eq!(labels(view, "未找到匹配的工具"), 1);
        assert_eq!(labels(view, "文档"), 0);
        assert!(view.has_button("设置"));

        show_registry_tools(view, None);
        view.set("screen", 7);
        view.set("active-tool-id", Value::String("".into()));
        view.render();
        view.screenshot("windows-settings-dark-960x620");
    });
}

/// U-05：默认窗口完整露出九条规则，长目录和状态不挤压操作栏。
#[test]
fn default_file_workspace_keeps_nine_rules_and_full_action() {
    with_review_remediation_view(|view| {
        view.set(
            "rules",
            Value::Model(slint::ModelRc::new(slint::VecModel::from(
                (1..=9)
                    .map(|number| {
                        Value::Struct(
                            [
                                (
                                    "key".to_owned(),
                                    Value::String(format!("rule-{number}").into()),
                                ),
                                (
                                    "title".to_owned(),
                                    Value::String(format!("规则 {number}").into()),
                                ),
                                ("hint".to_owned(), Value::String("可调整的处理规则".into())),
                                ("kind".to_owned(), Value::Number(0.0)),
                            ]
                            .into_iter()
                            .collect(),
                        )
                    })
                    .collect::<Vec<_>>(),
            ))),
        );
        let long_path = format!("D:\\{}", "很长的文件夹名\\".repeat(50));
        view.set("directory", Value::String(long_path.clone().into()));
        view.set(
            "status",
            Value::String(format!("将要处理：{long_path}").into()),
        );
        for (screen, action, callback) in [
            (0, "开始分析", "request-start"),
            (2, "开始解压", "request-extract-start"),
        ] {
            view.set("screen", screen);
            let called = Rc::new(Cell::new(false));
            let seen = Rc::clone(&called);
            view.ui
                .set_callback(callback, move |_| {
                    seen.set(true);
                    Value::Void
                })
                .unwrap();
            view.render();
            let list = ElementHandle::find_by_element_type_name(&view.ui, "ListView")
                .next()
                .unwrap();
            let last = ElementHandle::find_by_accessible_label(&view.ui, "规则 9")
                .next()
                .expect("最后一条规则应在首屏");
            let row_height = 44.0;
            assert!(
                list.size().height >= 9.0 * row_height,
                "规则列表高度不足：{:?}",
                list.size()
            );
            let button = view.button(action);
            let position = button.absolute_position();
            let size = button.size();
            assert!(last.absolute_position().y + last.size().height < position.y);
            assert!(position.x + size.width <= 1120.0 && position.y + size.height <= 720.0);
            view.click(action);
            assert!(called.get());
        }
    });
}

// 覆盖 U-05：规则行的启用勾选框必须保持键控自然宽度并右缘对齐成列。
// 修复前 Check 组件未声明 horizontal-stretch: 0，被 HorizontalLayout 连同
// 提示文字长度一起拉伸，同一列勾选框的横向位置随每行说明长度漂移。
#[test]
fn gui_findings_rule_check_column_keeps_natural_width_and_right_edge() {
    with_review_remediation_view(|view| {
        let rule = |key: &str, title: &str, hint: &str, checked: bool| {
            Value::Struct(
                [
                    ("key", Value::String(key.into())),
                    ("title", Value::String(title.into())),
                    ("hint", Value::String(hint.into())),
                    ("kind", Value::Number(0.0)),
                    ("checked", Value::Bool(checked)),
                    ("index", Value::Number(0.0)),
                    (
                        "options",
                        Value::Model(slint::ModelRc::new(slint::VecModel::from(
                            Vec::<Value>::new(),
                        ))),
                    ),
                    ("value", Value::String(String::new().into())),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            )
        };
        // 三行说明长度差异显著：修复前勾选框宽度分别为 225 / 167 / 197.5px。
        view.set(
            "rules",
            Value::Model(slint::ModelRc::new(slint::VecModel::from(vec![
                rule("k1", "同名去重", "短说明", true),
                rule(
                    "k2",
                    "副本同名去重",
                    "名称仅差副本标记（如 [1]、「- Copy」「（副本）」）的同尺寸文件也视为重要候选参与内容去重。",
                    true,
                ),
                rule(
                    "k3",
                    "不同名去重",
                    "默认关闭。开启后同尺寸文件均成为候选，不再受名称限制；仍只按整文件哈希判定。",
                    false,
                ),
            ]))),
        );
        view.set("screen", 0);
        view.set("panel", 0);
        view.render();
        let checks: Vec<_> = ElementHandle::find_by_accessible_label(&view.ui, "启用")
            .filter(|element| {
                element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Checkbox)
            })
            .filter(|element| element.size().width > 0.0)
            .collect();
        assert_eq!(
            checks.len(),
            3,
            "三条 kind=0 规则应各呈现一个启用勾选框：{:?}",
            checks
                .iter()
                .map(|e| (e.id(), e.size()))
                .collect::<Vec<_>>()
        );
        let widths: Vec<_> = checks.iter().map(|e| e.size().width).collect();
        let rights: Vec<_> = checks
            .iter()
            .map(|e| e.absolute_position().x + e.size().width)
            .collect();
        for pair in widths.windows(2) {
            assert!(
                (pair[0] - pair[1]).abs() <= 0.5,
                "启用勾选框不得随提示文字长度被布局拉伸：宽度 {widths:?}"
            );
        }
        for pair in rights.windows(2) {
            assert!(
                (pair[0] - pair[1]).abs() <= 0.5,
                "启用勾选框必须右缘对齐成列：右缘 {rights:?}"
            );
        }
    });
}

// 覆盖 U-05：键帽样式的热键展示必须保持键帽自然宽度，不得被布局拉成输入框。
#[test]
fn gui_findings_hotkey_keycap_keeps_natural_width() {
    with_review_remediation_view(|view| {
        view.set("screen", 6);
        view.render();
        // Kbd 内的键帽文字（24px 行高）与「新热键」草稿文字（非 24px 行高）同名，
        // 以行高区分后断言键帽文字未被拉伸成整行宽。
        let caps: Vec<_> = ElementHandle::find_by_accessible_label(&view.ui, "Ctrl+Alt+O")
            .filter(|element| (element.size().height - 24.0).abs() <= 0.5)
            .collect();
        assert_eq!(
            caps.len(),
            1,
            "当前生效热键应呈现一个键帽文字：{:?}",
            caps.iter().map(|e| (e.id(), e.size())).collect::<Vec<_>>()
        );
        let width = caps[0].size().width;
        assert!(
            width < 200.0,
            "热键键帽必须保持自然宽度，不得被布局横向拉伸：{width}px"
        );
    });
}
