//! `result_window` 纯逻辑回归：字体幂等注册、热键归一化、窗体几何、
//! 主题判定与层级次序。Slint 渲染/桌面激活场景已删除。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{
    fontique, normalize_shift_key, present_prompt_native, register_fonts_with,
    result_window_geometry, scaled_extent, theme_is_dark, zorder_stages, ResultWindowError,
    EMBEDDED_FONT,
};
use std::sync::OnceLock;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE,
};

#[test]
fn failed_font_registration_can_be_retried_but_success_survives_model_reload() {
    let registered = OnceLock::new();
    let mut fonts = fontique::Collection::new(fontique::CollectionOptions {
        system_fonts: false,
        shared: true,
    });
    let family = "Noto Sans Mono CJK SC";
    let unavailable = register_fonts_with(
        &registered,
        EMBEDDED_FONT,
        || Err("平台未启动".into()),
        || fonts.clone(),
    );
    assert!(matches!(
        unavailable,
        Err(ResultWindowError::FontUnavailable(reason)) if reason == "窗口后端不可用：平台未启动"
    ));
    assert!(fonts.family_by_name(family).is_none());

    let invalid = register_fonts_with(&registered, b"not a font", || Ok(()), || fonts.clone());
    assert!(matches!(
        invalid,
        Err(ResultWindowError::FontUnavailable(reason)) if reason == "字体文件损坏"
    ));
    register_fonts_with(&registered, EMBEDDED_FONT, || Ok(()), || fonts.clone()).unwrap();
    let registered_family = fonts.family_id(family).expect("结果窗内置等宽字体未注册");
    register_fonts_with(&registered, b"not a font", || Ok(()), || fonts.clone()).unwrap();
    assert_eq!(fonts.family_id(family), Some(registered_family));
}

// 覆盖 O-14（E-4 回归）：US 布局 Shift+符号反向映射表全量核对——
// 上下两行各 10/11 对，Shift 按下时符号必须还原为未修饰的原键，
// 否则录制 Ctrl+Shift+7 之类组合会被 parse_hotkey 判为「主键不支持」。
#[test]
fn shift_symbols_map_back_to_base_keys() {
    let shifted = [
        ("!", "1"),
        ("@", "2"),
        ("#", "3"),
        ("$", "4"),
        ("%", "5"),
        ("^", "6"),
        ("&", "7"),
        ("*", "8"),
        ("(", "9"),
        (")", "0"),
        ("~", "`"),
        ("_", "-"),
        ("+", "="),
        ("{", "["),
        ("}", "]"),
        ("|", "\\"),
        (":", ";"),
        ("\"", "'"),
        ("<", ","),
        (">", "."),
        ("?", "/"),
    ];
    assert_eq!(shifted.len(), 21, "映射表应为 21 对（数字行 10 + 其余 11）");
    for (symbol, base) in shifted {
        assert_eq!(
            normalize_shift_key(true, symbol),
            base,
            "Shift+{symbol} 应还原为 {base}"
        );
    }
}

// 覆盖 O-14（E-4 回归）：映射只在「Shift 按下且命中符号表」时生效——
// Shift+字母是已大写字母不映射；无 Shift 的符号、数字与命名键原样返回。
#[test]
fn non_shifted_or_letter_keys_pass_through() {
    assert_eq!(normalize_shift_key(true, "A"), "A", "Shift+字母不映射");
    assert_eq!(normalize_shift_key(true, "N"), "N");
    assert_eq!(normalize_shift_key(true, "F5"), "F5", "功能键不映射");
    assert_eq!(
        normalize_shift_key(true, "Backspace"),
        "Backspace",
        "命名键不映射"
    );
    assert_eq!(
        normalize_shift_key(false, "&"),
        "&",
        "无 Shift 的符号不映射"
    );
    assert_eq!(normalize_shift_key(false, "7"), "7");
    assert_eq!(normalize_shift_key(false, "Backspace"), "Backspace");
    assert_eq!(normalize_shift_key(true, ""), "", "空串原样返回");
}

#[test]
fn scaled_extent_takes_eighty_percent_clamped_to_work_area() {
    assert_eq!(scaled_extent(1920), 1536);
    assert_eq!(scaled_extent(1080), 864);
    assert_eq!(scaled_extent(100), 80);
    assert_eq!(scaled_extent(1), 1);
    assert_eq!(scaled_extent(0), 1);
    assert_eq!(scaled_extent(-5), 1);
}

#[test]
fn result_window_geometry_centers_eighty_percent_in_work_area() {
    let (position, size) = result_window_geometry((10, 20, 1920, 1080)).unwrap();
    assert_eq!(size, slint::PhysicalSize::new(1536, 864));
    assert_eq!(position, slint::PhysicalPosition::new(202, 128));
}

#[test]
fn result_window_geometry_rejects_non_positive_work_area() {
    for area in [(10, 20, 0, 0), (10, 20, 1920, -5), (10, 20, -1920, 1080)] {
        let outcome = result_window_geometry(area);
        assert!(
            matches!(outcome, Err(ResultWindowError::CreateFailed(_))),
            "非正工作区 {area:?} 必须拒绝，不得钳成 1×1"
        );
    }
}

#[test]
fn theme_is_dark_only_for_successful_zero_registry_value() {
    assert!(theme_is_dark(0, 0));
    assert!(!theme_is_dark(0, 1));
    assert!(!theme_is_dark(2, 0));
    assert!(!theme_is_dark(2, 1));
}

#[test]
fn zorder_stages_raise_then_unpin_only_when_activation_denied() {
    assert_eq!(
        zorder_stages(false),
        vec![(HWND_TOPMOST, "raise"), (HWND_NOTOPMOST, "unpin")]
    );
    assert_eq!(zorder_stages(true), vec![(HWND_NOTOPMOST, "unpin")]);
}

#[test]
fn prompt_presentation_only_raises_without_activating_or_taking_focus() {
    #[derive(Debug, PartialEq, Eq)]
    enum Action {
        Show(i32),
        Order(usize, u32),
    }
    let actions = std::cell::RefCell::new(Vec::new());
    present_prompt_native(
        std::ptr::dangling_mut(),
        |_, command| {
            actions.borrow_mut().push(Action::Show(command));
            0
        },
        |_, order, x, y, width, height, flags| {
            assert_eq!((x, y, width, height), (0, 0, 0, 0));
            actions.borrow_mut().push(Action::Order(order as usize, flags));
            1
        },
        || panic!("成功时不读取错误码"),
    );
    assert_eq!(
        actions.borrow().as_slice(),
        [
            Action::Show(SW_SHOWNOACTIVATE),
            Action::Order(HWND_TOPMOST as usize, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE),
            Action::Order(HWND_NOTOPMOST as usize, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE),
        ]
    );

    let ((), events) = super::test_events::capture(|| {
        present_prompt_native(
            std::ptr::dangling_mut(),
            |_, command| {
                assert_eq!(command, SW_SHOWNOACTIVATE);
                0
            },
            |_, order, _, _, _, _, _| i32::from(order != HWND_TOPMOST),
            || 5,
        );
    });
    assert!(events.iter().any(|event| {
        event.level() == tracing::Level::WARN
            && event.field("event") == Some("update_prompt_raise_failed")
            && event.field("stage") == Some("raise")
            && event.field("error") == Some("5")
    }));
}

#[test]
fn result_window_error_display_includes_reason() {
    assert!(ResultWindowError::FontUnavailable("字体文件损坏".into())
        .to_string()
        .contains("字体文件损坏"));
    assert!(ResultWindowError::CreateFailed("boom".into())
        .to_string()
        .contains("boom"));
}
