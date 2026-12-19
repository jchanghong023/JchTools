use super::{
    guarded, model_of, set_status, AppWindow, CodeAgentSharing, Command, ComponentHandle, Config,
    Model, ModelRc, Monitor, Rc, RefCell, SharedString, SharingUi, SharingView,
};

#[derive(Clone, Copy)]
pub(super) enum SaveKind {
    Limits,
    Models,
    Selection,
}

fn selected(config: &Config) -> &str {
    if config.selected_model.is_empty() {
        &config.model
    } else {
        &config.selected_model
    }
}

fn model_index(config: &Config, name: &str) -> i32 {
    config
        .models
        .iter()
        .position(|model| model == name)
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
}

fn close_editor(view: &impl SharingView) {
    view.set_edit_index(-1);
    view.set_edit_model(SharedString::default());
}

pub(super) fn present(view: &impl SharingView, config: &Config, kind: Option<SaveKind>) {
    if matches!(kind, None | Some(SaveKind::Limits)) {
        view.set_capacity(config.capacity.to_string().into());
        view.set_limit(
            config
                .daily_limit
                .map(|n| n.to_string())
                .unwrap_or_default()
                .into(),
        );
    }
    if kind.is_none() {
        close_editor(view);
        view.set_new_model(SharedString::default());
    }
    // 只有新增成功才清空新增草稿，改名和保存限额不能丢掉草稿。
    if matches!(kind, Some(SaveKind::Models))
        && config.models.len() > view.get_models().row_count()
        && config
            .models
            .last()
            .is_some_and(|name| name == view.get_new_model().trim())
    {
        view.set_new_model(SharedString::default());
    }
    present_catalog(view, config);
}

pub(super) fn present_catalog(view: &impl SharingView, config: &Config) {
    let old_rows = view.get_models();
    if old_rows.row_count() != config.models.len()
        || old_rows
            .iter()
            .zip(&config.models)
            .any(|(shown, saved)| shown.as_str() != saved.as_str())
    {
        if let Ok(index) = usize::try_from(view.get_edit_index()) {
            let new_index = old_rows
                .row_data(index)
                .map_or(-1, |name| model_index(config, name.as_str()));
            if new_index < 0 {
                close_editor(view);
            } else {
                view.set_edit_index(new_index);
            }
        }
        view.set_models(model_of(
            config
                .models
                .iter()
                .map(|name| name.as_str().into())
                .collect(),
        ));
    }
    view.set_default_index(model_index(config, &config.model));
    let selection = selected(config);
    view.set_selected_index(model_index(config, selection));
    view.set_model(selection.into());
}

pub(super) fn present_role(view: &impl SharingView, center: bool) {
    if view.get_is_center() != center {
        view.set_is_center(center);
        if !center {
            close_editor(view);
            view.set_new_model(SharedString::default());
        }
    }
}

pub(super) fn present_states(view: &impl SharingView, config: &Config, monitor: Option<&Monitor>) {
    let states = view.get_model_states();
    let state = |name: &str| match monitor {
        Some(m) => m.model_states.get(name).map_or("待验证", String::as_str),
        None => "状态未知",
    };
    if !config.sharing {
        if states.row_count() != 0 {
            view.set_model_states(ModelRc::default());
        }
    } else if states.row_count() != config.models.len()
        || states
            .iter()
            .zip(&config.models)
            .any(|(old, name)| old.as_str() != state(name))
    {
        view.set_model_states(model_of(
            config
                .models
                .iter()
                .map(|name| state(name).into())
                .collect(),
        ));
    }
}

fn editable(view: &impl SharingView) -> bool {
    view.get_ready() && !view.get_busy()
}

fn update(
    view: &impl SharingView,
    sharing: &mut SharingUi,
    kind: SaveKind,
    change: impl FnOnce(&mut Config) -> Result<(), &'static str>,
) {
    if !editable(view) || (matches!(kind, SaveKind::Models) && !view.get_is_center()) {
        return;
    }
    let Some(mut config) = sharing.config.clone() else {
        return;
    };
    match change(&mut config) {
        Ok(()) => sharing.begin_update(view, Command::Save(config, kind), "正在保存…"),
        Err(error) => set_status(view, error, true),
    }
}

fn row(config: &Config, index: i32) -> Option<&str> {
    usize::try_from(index)
        .ok()
        .and_then(|index| config.models.get(index))
        .map(String::as_str)
}

enum Edit {
    SaveLimits,
    Select(i32),
    Add,
    Rename,
    Remove(i32),
    Default(i32),
    Restore,
    Choose(i32),
}

fn edit(view: &impl SharingView, sharing: &mut SharingUi, action: Edit) {
    match action {
        Edit::SaveLimits => update(view, sharing, SaveKind::Limits, |config| {
            config.capacity = view
                .get_capacity()
                .trim()
                .parse()
                .map_err(|_| "最大共享并发数须为 1 到 64 的整数。")?;
            let limit = view.get_limit();
            let limit = limit.trim();
            config.daily_limit = if limit.is_empty() {
                None
            } else {
                Some(
                    limit
                        .parse()
                        .map_err(|_| "每日共享 Token 上限须为正整数，不限请留空。")?,
                )
            };
            Ok(())
        }),
        Edit::Select(index) => {
            if !editable(view) || !view.get_is_center() {
                return;
            }
            if index == -1 {
                close_editor(view);
            } else if let Some(name) = sharing
                .config
                .as_ref()
                .and_then(|config| row(config, index))
            {
                view.set_edit_model(name.into());
                view.set_edit_index(index);
            }
        }
        Edit::Add => update(view, sharing, SaveKind::Models, |config| {
            config.models.push(view.get_new_model().trim().into());
            Ok(())
        }),
        Edit::Rename => {
            let Ok(index) = usize::try_from(view.get_edit_index()) else {
                return;
            };
            let draft = view.get_edit_model();
            let name = draft.trim();
            let Some(old) = sharing
                .config
                .as_ref()
                .and_then(|config| config.models.get(index))
            else {
                return;
            };
            if !editable(view) || !view.get_is_center() {
                return;
            }
            if name == old {
                close_editor(view);
                return;
            }
            update(view, sharing, SaveKind::Models, |config| {
                let old = &config.models[index];
                let selected_removed = selected(config) == old;
                if config.model == *old {
                    config.model = name.into();
                }
                config.models[index] = name.into();
                if selected_removed {
                    config.selected_model.clone_from(&config.model);
                }
                Ok(())
            });
        }
        Edit::Remove(index) => update(view, sharing, SaveKind::Models, |config| {
            let index = usize::try_from(index).map_err(|_| "请选择要删除的模型。")?;
            let old = config
                .models
                .get(index)
                .ok_or("请选择要删除的模型。")?
                .as_str();
            if config.models.len() == 1 {
                return Err("至少保留一个模型。");
            }
            let selected_removed = selected(config) == old;
            let default_removed = config.model == old;
            config.models.remove(index);
            if default_removed {
                config.model.clone_from(&config.models[0]);
            }
            if selected_removed {
                config.selected_model.clone_from(&config.model);
            }
            Ok(())
        }),
        Edit::Default(index) => update(view, sharing, SaveKind::Models, |config| {
            let name = row(config, index).ok_or("请选择默认模型。")?;
            config.model = name.into();
            Ok(())
        }),
        Edit::Restore => update(view, sharing, SaveKind::Models, |config| {
            let defaults = Config::default();
            config.models = defaults.models;
            config.model = defaults.model;
            if !config.models.contains(&config.selected_model) {
                config.selected_model.clone_from(&config.model);
            }
            Ok(())
        }),
        Edit::Choose(index) => {
            let Some(config) = sharing.config.as_ref() else {
                return;
            };
            let saved = model_index(config, selected(config));
            // 下拉框先写回选中行，再通知选择；保存成功前仍显示已生效的模型。
            view.set_selected_index(saved);
            if index == saved {
                return;
            }
            update(view, sharing, SaveKind::Selection, |config| {
                config.selected_model = row(config, index).ok_or("请选择要接入的模型。")?.into();
                Ok(())
            });
        }
    }
}

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<super::super::State>>) {
    bind!(ui, state, on_save_limits, |view, sharing| {
        edit(&view, sharing, Edit::SaveLimits);
    });
    bind!(ui, state, on_edit_selected, |view, sharing, index| {
        edit(&view, sharing, Edit::Select(index));
    });
    bind!(ui, state, on_add_model, |view, sharing| {
        edit(&view, sharing, Edit::Add);
    });
    bind!(ui, state, on_rename_model, |view, sharing| {
        edit(&view, sharing, Edit::Rename);
    });
    bind!(ui, state, on_remove_model, |view, sharing, index| {
        edit(&view, sharing, Edit::Remove(index));
    });
    bind!(ui, state, on_set_default, |view, sharing, index| {
        edit(&view, sharing, Edit::Default(index));
    });
    bind!(ui, state, on_restore_models, |view, sharing| {
        edit(&view, sharing, Edit::Restore);
    });
    bind!(ui, state, on_choose_model, |view, sharing, index| {
        edit(&view, sharing, Edit::Choose(index));
    });
}

#[cfg(test)]
mod tests {
    use super::super::tests::{controller_model, isolated, take_commands};
    use super::*;

    fn session(center: bool) -> (AppWindow, Rc<RefCell<crate::gui::State>>) {
        let (model, state) = controller_model();
        {
            let view = model.global::<CodeAgentSharing<'_>>();
            state
                .borrow_mut()
                .codeagent_sharing
                .saved(&view, Ok(config()), None, false);
            present_role(&view, center);
        }
        wire(&model, &state);
        (model, state)
    }

    fn saved_config(state: &Rc<RefCell<crate::gui::State>>) -> (Config, SaveKind) {
        match take_commands(&state.borrow().codeagent_sharing).pop() {
            Some(Command::Save(config, kind)) => (config, kind),
            _ => panic!("应提交设置更新"),
        }
    }

    #[test]
    fn edits_keep_drafts_on_unrelated_saves_and_catalog_reorders() {
        let (model, state) = session(true);
        let view = model.global::<CodeAgentSharing<'_>>();
        view.invoke_edit_selected(1);
        assert_eq!(view.get_edit_model().as_str(), "m2");
        view.set_edit_model("未保存的名称".into());
        view.set_new_model(" m3 ".into());
        view.set_capacity(" 12 ".into());
        view.set_limit(" 4000 ".into());
        view.invoke_save_limits();
        let (mut changed, kind) = saved_config(&state);
        assert!(matches!(kind, SaveKind::Limits));
        assert_eq!((changed.capacity, changed.daily_limit), (12, Some(4_000)));
        changed.models.swap(0, 1);
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(changed.clone()), Some(kind), false);
        assert_eq!(view.get_edit_index(), 0);
        assert_eq!(view.get_edit_model().as_str(), "未保存的名称");
        assert_eq!(view.get_new_model().as_str(), " m3 ");

        view.invoke_add_model();
        let (with_new, kind) = saved_config(&state);
        assert_eq!(with_new.models, ["m2", "m1", "m3"]);
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(with_new), Some(kind), false);
        assert!(view.get_new_model().is_empty());
        changed.models.retain(|m| m != "m2");
        present_catalog(&view, &changed);
        assert_eq!(view.get_edit_index(), -1);
        assert!(view.get_edit_model().is_empty());

        view.set_new_model("未提交".into());
        view.invoke_edit_selected(0);
        present_role(&view, false);
        assert!(view.get_new_model().is_empty());
        assert!(view.get_edit_model().is_empty());
    }

    #[test]
    fn node_can_choose_model_but_only_center_can_edit_catalog() {
        let (model, state) = session(false);
        let view = model.global::<CodeAgentSharing<'_>>();
        view.invoke_set_default(1);
        view.invoke_edit_selected(1);
        assert!(take_commands(&state.borrow().codeagent_sharing).is_empty());
        assert_eq!(view.get_edit_index(), -1);
        view.invoke_choose_model(0);
        assert!(take_commands(&state.borrow().codeagent_sharing).is_empty());
        view.invoke_choose_model(-1);
        assert_eq!(view.get_status().as_str(), "请选择要接入的模型。");
        view.invoke_choose_model(1);
        assert_eq!(view.get_selected_index(), 0);
        let (selected, kind) = saved_config(&state);
        assert!(matches!(kind, SaveKind::Selection));
        assert_eq!(selected.selected_model, "m2");
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(selected), Some(kind), false);
        assert_eq!(view.get_selected_index(), 1);
        assert_eq!(view.get_model().as_str(), "m2");
    }

    #[test]
    fn catalog_mutations_preserve_default_and_selection_rules() {
        let (model, state) = session(true);
        let view = model.global::<CodeAgentSharing<'_>>();
        view.invoke_rename_model();
        view.invoke_edit_selected(0);
        view.invoke_rename_model();
        assert_eq!(view.get_edit_index(), -1);
        assert!(take_commands(&state.borrow().codeagent_sharing).is_empty());
        view.invoke_edit_selected(0);
        view.set_edit_model(" renamed ".into());
        view.invoke_rename_model();
        let (renamed, kind) = saved_config(&state);
        assert_eq!(renamed.models, ["renamed", "m2"]);
        assert_eq!(renamed.model, "renamed");
        assert_eq!(renamed.selected_model, "renamed");
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(renamed), Some(kind), false);

        view.invoke_remove_model(-1);
        view.invoke_remove_model(9);
        assert_eq!(view.get_status().as_str(), "请选择要删除的模型。");
        view.invoke_set_default(9);
        assert_eq!(view.get_status().as_str(), "请选择默认模型。");
        view.invoke_set_default(1);
        let (new_default, kind) = saved_config(&state);
        assert_eq!(new_default.model, "m2");
        assert_eq!(new_default.selected_model, "renamed");
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(new_default), Some(kind), false);
        view.invoke_remove_model(0);
        let (reduced, kind) = saved_config(&state);
        assert_eq!(reduced.models, ["m2"]);
        assert_eq!(reduced.selected_model, "m2");
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(reduced), Some(kind), false);
        view.invoke_remove_model(0);
        assert_eq!(view.get_status().as_str(), "至少保留一个模型。");
        view.invoke_restore_models();
        let (restored, _) = saved_config(&state);
        let defaults = Config::default();
        assert_eq!(restored.models, defaults.models);
        assert_eq!(restored.selected_model, defaults.model);
    }

    #[test]
    fn deleting_default_chooses_remaining_model_without_moving_the_selected_model() {
        let (model, state) = session(true);
        let view = model.global::<CodeAgentSharing<'_>>();
        let initial = Config {
            models: vec!["m1".into(), "m2".into(), "m3".into()],
            model: "m1".into(),
            selected_model: "m3".into(),
            ..Config::default()
        };
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(initial), None, false);
        view.invoke_edit_selected(2);
        view.set_edit_model("m3-new".into());
        view.set_busy(true);
        view.invoke_rename_model();
        assert!(take_commands(&state.borrow().codeagent_sharing).is_empty());
        assert_eq!(view.get_edit_model().as_str(), "m3-new");
        view.set_busy(false);
        view.invoke_edit_selected(-1);
        assert!(view.get_edit_model().is_empty());

        view.invoke_remove_model(0);
        let (changed, kind) = saved_config(&state);
        assert_eq!(changed.model, "m2");
        assert_eq!(changed.selected_model, "m3");
        state
            .borrow_mut()
            .codeagent_sharing
            .saved(&view, Ok(changed), Some(kind), false);
        assert_eq!(view.get_default_index(), 0);
        assert_eq!(view.get_selected_index(), 1);
    }

    #[test]
    fn sharing_limit_parser_does_not_replace_state_on_invalid_drafts() {
        let (model, state) = session(false);
        let view = model.global::<CodeAgentSharing<'_>>();
        view.set_capacity("无效".into());
        view.invoke_save_limits();
        assert!(view.get_status().contains("并发数"));
        view.set_capacity("4".into());
        view.set_limit("-1".into());
        view.invoke_save_limits();
        assert!(view.get_status().contains("Token 上限"));
        assert!(take_commands(&state.borrow().codeagent_sharing).is_empty());
        view.set_limit(" ".into());
        view.invoke_save_limits();
        let (unlimited, _) = saved_config(&state);
        assert_eq!(unlimited.capacity, 4);
        assert_eq!(unlimited.daily_limit, None);
    }

    #[test]
    fn model_states_follow_catalog_order_and_clear_when_sharing_stops() {
        let (_, view) = isolated();
        let mut c = config();
        c.sharing = true;
        present_states(&view, &c, None);
        assert_eq!(
            view.get_model_states()
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
            ["状态未知", "状态未知"]
        );
        let monitor = Monitor {
            model_states: [("m2".into(), "就绪".into())].into(),
            ..Monitor::default()
        };
        present_states(&view, &c, Some(&monitor));
        present_states(&view, &c, Some(&monitor));
        assert_eq!(
            view.get_model_states()
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
            ["待验证", "就绪"]
        );
        c.sharing = false;
        present_states(&view, &c, Some(&monitor));
        assert_eq!(view.get_model_states().row_count(), 0);
    }

    fn config() -> Config {
        Config {
            models: vec!["m1".into(), "m2".into()],
            model: "m1".into(),
            selected_model: String::new(),
            ..Config::default()
        }
    }

    #[test]
    fn selected_falls_back_to_model_until_selection_saved() {
        let mut config = config();
        assert_eq!(selected(&config), "m1");
        config.selected_model = "m2".into();
        assert_eq!(selected(&config), "m2");
    }

    #[test]
    fn model_index_and_row_bounds() {
        let config = config();
        assert_eq!(model_index(&config, "m1"), 0);
        assert_eq!(model_index(&config, "m2"), 1);
        assert_eq!(model_index(&config, "missing"), -1);
        assert_eq!(row(&config, 0), Some("m1"));
        assert_eq!(row(&config, 1), Some("m2"));
        assert_eq!(row(&config, 2), None);
        assert_eq!(row(&config, -1), None);
    }
}
