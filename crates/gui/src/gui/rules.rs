//! 规则面板行构建与联动：RuleSpec 解析、行可见性、容量解析与变更应用（自 gui.rs 拆分）。
use super::ui_pump::PumpView;
use super::{
    apply_theme, default_tools, invalidate, refresh_scope_notice, rule_validation_error, Config,
    DeleteChoice, ModelRc, Rc, RefCell, Result, RuleRow, SharedString, State, Tier, Tool, VecModel,
};
use jchtools_file_core::config::DeleteMode;
use serde::Deserialize;
use slint::Model;

#[derive(Deserialize)]
pub(super) struct RuleSpec {
    pub(super) section: String,
    pub(super) key: String,
    pub(super) title: String,
    pub(super) hint: String,
    pub(super) kind: String,
    pub(super) choices: Vec<Vec<String>>,
    #[serde(default)]
    tier: Tier,
    #[serde(default = "default_tools")]
    pub(super) tools: Vec<String>,
    /// 附录 D：容量项可用 B/KiB/MiB/GiB/TiB 单位输入；None 表示普通整数。
    #[serde(default)]
    pub(super) unit: Option<String>,
}

/// 只读规则在第一次实际显示或编辑时解析，切换工具不复制规则表。
pub(super) fn specs() -> Result<&'static [RuleSpec]> {
    static RULES: std::sync::LazyLock<serde_json::Result<Vec<RuleSpec>>> =
        std::sync::LazyLock::new(|| {
            serde_json::from_str(include_str!("../../../../resources/rules.json"))
        });
    RULES
        .as_deref()
        .map_err(|error| anyhow::anyhow!("无法读取内置规则：{error}"))
}

/// 选项可带第三项作为该选项的说明；否则回落到规则默认 hint。
/// 用于「选中项改变后，下面那行注释文字跟着变」。
pub(super) fn hint_for(spec: &RuleSpec, value: &serde_json::Value) -> String {
    if spec.kind == "choice" {
        if let Some(pos) = spec
            .choices
            .iter()
            .position(|c| Some(c[0].as_str()) == value.as_str())
        {
            if let Some(hint) = spec.choices[pos].get(2) {
                return hint.clone();
            }
        }
    }
    spec.hint.clone()
}

fn rule_row(spec: &RuleSpec, data: &serde_json::Value) -> RuleRow {
    let value = &data[&spec.key];
    let checked = value.as_bool().unwrap_or(false);
    RuleRow {
        key: spec.key.clone().into(),
        title: spec.title.clone().into(),
        hint: hint_for(spec, value).into(),
        kind: if spec.kind == "bool" {
            0
        } else if spec.kind == "choice" {
            1
        } else {
            2
        },
        checked,
        index: i32::try_from(
            spec.choices
                .iter()
                .position(|c| Some(c[0].as_str()) == value.as_str())
                .unwrap_or(0),
        )
        .unwrap_or(0),
        options: Rc::new(VecModel::from(
            spec.choices
                .iter()
                .map(|c| SharedString::from(c[1].as_str()))
                .collect::<Vec<_>>(),
        ))
        .into(),
        value: value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
            .into(),
    }
}

/// 解析规则数字输入。附录 D：计数/比例项只接受非负十进制整数；容量项（capacity）
/// 额外接受可选的 B/KiB/MiB/GiB/TiB 单位（不区分大小写），换算后必须为整数字节，
/// 否则按非法输入处理（保留输入并阻止开始，不自动截断）。全程整数运算，不做浮点换算。
pub(super) fn parse_capacity(value: &str, capacity: bool) -> Result<u64, ()> {
    if !capacity {
        return value.parse::<u64>().map_err(|_| ());
    }
    let text = value.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let multiplier: u64 = match unit.trim().to_lowercase().as_str() {
        "" | "b" => 1,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "tib" => 1 << 40,
        _ => return Err(()),
    };
    let (int_part, frac_part) = match number.split_once('.') {
        Some((whole, frac)) => (whole, frac),
        None => (number, ""),
    };
    let digits_ok = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    if !digits_ok(int_part) || !digits_ok(frac_part) {
        return Err(());
    }
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(());
    }
    let whole: u64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().map_err(|_| ())?
    };
    let total = whole.checked_mul(multiplier).ok_or(())?;
    // 从最低小数位向前做十进制乘法；每一位的余数都须为 0，最终才是整数字节。
    // carry 始终小于 multiplier，避免合法 MiB/GiB/TiB 小数的分子或 10^位数溢出。
    let mut fractional_bytes = 0u64;
    for digit in frac_part.bytes().rev() {
        let scaled = u64::from(digit - b'0') * multiplier + fractional_bytes;
        if !scaled.is_multiple_of(10) {
            return Err(());
        }
        fractional_bytes = scaled / 10;
    }
    total.checked_add(fractional_bytes).ok_or(())
}

/// 规则行是否显示：高级层默认隐藏；联动项在依赖未开启且自身仍是默认值时不显示。
/// 已经改过值的行必须保留可见，否则依赖关掉后用户既看不到该行、也无法把它改回去。
pub(super) fn rule_visible(spec: &RuleSpec, config: &Config, show_advanced: bool) -> bool {
    if !show_advanced && spec.tier == Tier::Advanced {
        return false;
    }
    match spec.key.as_str() {
        "large_threshold_bytes" => {
            config.large_files || config.large_threshold_bytes != 1024 * 1024 * 1024
        }
        // C-08：各清理类别的删除方式只在对应清理开启时才有意义；已经改过值的行保留可见，
        // 否则类别关掉后用户既看不到该行、也无法把它改回默认。
        "junk_delete" => config.clean_junk || config.junk_delete != DeleteChoice::Global,
        "temp_delete" => config.clean_temp || config.temp_delete != DeleteChoice::Global,
        "zero_delete" => config.clean_zero || config.zero_delete != DeleteChoice::Global,
        _ => true,
    }
}

fn visible_rows(state: &State) -> Result<Vec<RuleRow>> {
    let tool = match state.tool {
        // X-03～X-05：解压基础页只有固定处置说明，没有可编辑行。
        Tool::Extract if state.section == "解压" && !state.show_advanced => return Ok(Vec::new()),
        Tool::Extract => "extract",
        Tool::Organizer => "organizer",
        _ => return Ok(Vec::new()),
    };
    let data = serde_json::to_value(&state.config)?;
    Ok(specs()?
        .iter()
        .filter(|s| {
            s.section == state.section
                && s.tools.iter().any(|t| t == tool)
                && rule_visible(s, &state.config, state.show_advanced)
        })
        .map(|spec| {
            let mut row = rule_row(spec, &data);
            if let Some(draft) = state.invalid_rule_inputs.get(&spec.key) {
                row.value = draft.as_str().into();
            }
            row
        })
        .collect())
}

fn rule_rows(state: &State) -> Result<ModelRc<RuleRow>> {
    Ok(Rc::new(VecModel::from(visible_rows(state)?)).into())
}

pub(super) fn refresh(ui: &impl PumpView, state: &State) {
    if state.tool == Tool::Organizer {
        ui.set_organizer_permanent_delete(state.config.global_delete == DeleteMode::Permanent);
    }
    match rule_rows(state) {
        Ok(rows) => ui.set_rules(rows),
        Err(error) => super::show_error(ui, error),
    }
    apply_theme(ui, state);
}

/// 只改单行显示，避免整表重建打断 ComboBox/CheckBox（用户点选后文字停在旧值的根因）。
pub(super) fn patch_rule_row(ui: &impl PumpView, key: &str, mutate: impl FnOnce(&mut RuleRow)) {
    patch_rule_model(&ui.get_rules(), key, mutate);
}

fn patch_rule_model(rules: &ModelRc<RuleRow>, key: &str, mutate: impl FnOnce(&mut RuleRow)) {
    let Some(model) = rules.as_any().downcast_ref::<VecModel<RuleRow>>() else {
        return;
    };
    for i in 0..model.row_count() {
        if let Some(mut row) = model.row_data(i) {
            if row.key.as_str() == key {
                mutate(&mut row);
                model.set_row_data(i, row);
                return;
            }
        }
    }
}

/// 只插入/删除可见性变化的行，不重建整表：整表重建会销毁 ListView 里的控件，
/// 在回调中执行会让刚点过的 ComboBox 文字停在旧值（见 on_rule_bool 上的原注释）。
pub(super) fn sync_rules(ui: &impl PumpView, state: &State) {
    let Ok(desired) = visible_rows(state) else {
        return;
    };
    sync_rule_model(&ui.get_rules(), desired);
}

fn sync_rule_model(rules: &ModelRc<RuleRow>, desired: Vec<RuleRow>) {
    let Some(model) = rules.as_any().downcast_ref::<VecModel<RuleRow>>() else {
        return;
    };
    let mut index = 0usize;
    for row in desired {
        loop {
            match model.row_data(index) {
                None => {
                    model.push(row);
                    break;
                }
                Some(current) if current.key == row.key => break,
                Some(_) => {
                    if model
                        .row_data(index + 1)
                        .is_some_and(|next| next.key == row.key)
                    {
                        model.remove(index);
                        continue;
                    }
                    model.insert(index, row);
                    break;
                }
            }
        }
        index += 1;
    }
    while model.row_count() > index {
        model.remove(index);
    }
}

pub(super) fn validate_tool_config(config: &Config, tool: Tool) -> Result<()> {
    match tool {
        Tool::Organizer => config.validate_organizer(),
        Tool::Extract => config.validate_extract(),
        _ => Ok(()),
    }
}

fn commit_rule(state: &mut State, key: &str, value: &serde_json::Value) -> Result<Option<String>> {
    // Config 同步维护合并开关的影子键 detect_type。
    state.config.set_json(key, value.clone())?;
    // 立即反馈配置错误，包括已经保留的非法数字草稿，不等用户点击开始。
    let error = rule_validation_error(state, state.tool);
    state.extract_generation += 1;
    Ok(error)
}

pub(super) fn changed(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    key: &str,
    value: &serde_json::Value,
) -> bool {
    let mut state = state.borrow_mut();
    match commit_rule(&mut state, key, value) {
        Ok(error) => {
            ui.set_error_text(error.unwrap_or_default().into());
            if ui.get_confirm_kind() == 1 {
                ui.set_confirm_kind(0);
                ui.set_confirm_pending(false);
            }
            refresh_scope_notice(ui, &state.config);
            invalidate(ui, &state);
            true
        }
        Err(error) => {
            ui.set_error_text(format!("{error:#}").into());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reopening_rules_preserves_invalid_draft_and_rebuilds_correct_row_types() {
        let mut state = super::super::run::initial_state();
        let rows = visible_rows(&state).unwrap();
        let toggle = rows
            .iter()
            .find(|row| row.key == "dedup_same_name")
            .unwrap();
        assert_eq!(toggle.kind, 0);
        assert!(toggle.checked);
        let choice = rows.iter().find(|row| row.key == "keep_duplicate").unwrap();
        assert_eq!(choice.kind, 1);
        assert_eq!(choice.value.as_str(), "newest");
        assert!(choice
            .options
            .row_data(0)
            .unwrap()
            .as_str()
            .contains("最新"));
        assert!(choice.hint.as_str().contains("最新"));
        state.tool = Tool::Extract;
        state.section = "解压".into();
        assert!(visible_rows(&state).unwrap().is_empty());
        state.show_advanced = true;
        state
            .invalid_rule_inputs
            .insert("reserve_bytes".into(), "1XB".into());
        let extract = visible_rows(&state).unwrap();
        let reserve = extract
            .iter()
            .find(|row| row.key == "reserve_bytes")
            .unwrap();
        assert_eq!(reserve.kind, 2);
        assert_eq!(reserve.value.as_str(), "1XB");
        assert!(!extract.iter().any(|row| row.key == "dedup_same_name"));
        state.tool = Tool::Git;
        assert!(visible_rows(&state).unwrap().is_empty());
    }

    #[test]
    fn toggling_cleanups_adds_and_removes_dependents_without_replacing_edited_rows() {
        let mut state = super::super::run::initial_state();
        state.section = "清理".into();
        // 删除方式属于高级选项；开启高级模式后才验证清理开关的联动。
        state.show_advanced = true;
        let model = Rc::new(VecModel::from(visible_rows(&state).unwrap()));
        let rules: ModelRc<_> = model.clone().into();
        let keys = || {
            model
                .iter()
                .map(|row| row.key.to_string())
                .collect::<Vec<_>>()
        };
        assert!(!keys()
            .iter()
            .any(|key| key == "temp_delete" || key == "zero_delete"));
        commit_rule(&mut state, "clean_temp", &json!(true)).unwrap();
        patch_rule_model(&rules, "clean_temp", |row| row.checked = true);
        sync_rule_model(&rules, visible_rows(&state).unwrap());
        assert!(keys()
            .windows(2)
            .any(|pair| pair == ["clean_temp", "temp_delete"]));
        assert!(
            model
                .iter()
                .find(|row| row.key == "clean_temp")
                .unwrap()
                .checked
        );

        commit_rule(&mut state, "clean_zero", &json!(true)).unwrap();
        sync_rule_model(&rules, visible_rows(&state).unwrap());
        commit_rule(&mut state, "zero_delete", &json!("keep")).unwrap();
        patch_rule_model(&rules, "zero_delete", |row| row.index = 1);
        commit_rule(&mut state, "clean_zero", &json!(false)).unwrap();
        commit_rule(&mut state, "clean_temp", &json!(false)).unwrap();
        patch_rule_model(&rules, "clean_temp", |row| row.checked = false);
        sync_rule_model(&rules, visible_rows(&state).unwrap());
        assert!(!keys().iter().any(|key| key == "temp_delete"));
        let zero = model.iter().find(|row| row.key == "zero_delete").unwrap();
        assert_eq!(zero.index, 1);
        assert!(
            !model
                .iter()
                .find(|row| row.key == "clean_temp")
                .unwrap()
                .checked
        );
    }

    #[test]
    fn edit_rejects_unknown_field_and_invalidates_extract_confirmation_on_commit() {
        let mut state = super::super::run::initial_state();
        state.extract_generation = 9;
        assert!(commit_rule(&mut state, "not-a-setting", &json!(true)).is_err());
        assert_eq!(state.extract_generation, 9);
        assert!(commit_rule(&mut state, "fix_extension", &json!(true))
            .unwrap()
            .is_none());
        assert!(state.config.fix_extension && state.config.detect_type);
        assert_eq!(state.extract_generation, 10);

        state.tool = Tool::Extract;
        let error = commit_rule(&mut state, "max_depth", &json!(0))
            .unwrap()
            .unwrap();
        assert!(error.contains("嵌套层数"));
        state
            .invalid_rule_inputs
            .insert("reserve_bytes".into(), "!".into());
        let error = commit_rule(&mut state, "max_depth", &json!(1))
            .unwrap()
            .unwrap();
        assert!(error.contains("KiB"));
        assert!(!error.contains("嵌套层数"));
        assert!(validate_tool_config(&state.config, Tool::Md).is_ok());
    }

    #[test]
    fn capacity_parser_checks_units_precisely_up_to_u64_boundary() {
        assert_eq!(parse_capacity("0.5GiB", true), Ok(1 << 29));
        assert_eq!(
            parse_capacity(".0000000000009094947017729282379150390625TiB", true),
            Ok(1)
        );
        assert_eq!(
            parse_capacity("18014398509481983.9990234375 KiB", true),
            Ok(u64::MAX)
        );
        assert_eq!(parse_capacity("18014398509481984 KiB", true), Err(()));
        assert_eq!(parse_capacity("18446744073709551616", true), Err(()));
        assert_eq!(parse_capacity("1.2.3 GiB", true), Err(()));
    }
}
