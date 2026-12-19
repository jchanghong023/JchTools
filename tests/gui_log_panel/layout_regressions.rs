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
                                ("summary".to_owned(), Value::String(tool.summary.into())),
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
                            ("summary", text(tool.summary)),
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
