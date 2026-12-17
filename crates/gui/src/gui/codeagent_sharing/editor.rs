use super::{
    guarded, model_of, set_status, AppWindow, CodeAgentSharing, Command, ComponentHandle, Config,
    Model, ModelRc, Monitor, Rc, RefCell, SharedString, SharingUi,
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

fn close_editor(view: &CodeAgentSharing<'_>) {
    view.set_edit_index(-1);
    view.set_edit_model(SharedString::default());
}

pub(super) fn present(view: &CodeAgentSharing<'_>, config: &Config, kind: Option<SaveKind>) {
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

pub(super) fn present_catalog(view: &CodeAgentSharing<'_>, config: &Config) {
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

pub(super) fn present_role(view: &CodeAgentSharing<'_>, center: bool) {
    if view.get_is_center() != center {
        view.set_is_center(center);
        if !center {
            close_editor(view);
            view.set_new_model(SharedString::default());
        }
    }
}

pub(super) fn present_states(
    view: &CodeAgentSharing<'_>,
    config: &Config,
    monitor: Option<&Monitor>,
) {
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

fn editable(view: &CodeAgentSharing<'_>) -> bool {
    view.get_ready() && !view.get_busy()
}

fn update(
    view: &CodeAgentSharing<'_>,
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

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<super::super::State>>) {
    bind!(ui, state, on_save_limits, |view, sharing| {
        update(&view, sharing, SaveKind::Limits, |config| {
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
        });
    });
    bind!(ui, state, on_edit_selected, |view, sharing, index| {
        if !editable(&view) || !view.get_is_center() {
            return;
        }
        if index == -1 {
            close_editor(&view);
        } else if let Some(name) = sharing
            .config
            .as_ref()
            .and_then(|config| row(config, index))
        {
            view.set_edit_model(name.into());
            view.set_edit_index(index);
        }
    });
    bind!(ui, state, on_add_model, |view, sharing| {
        update(&view, sharing, SaveKind::Models, |config| {
            config.models.push(view.get_new_model().trim().into());
            Ok(())
        });
    });
    bind!(ui, state, on_rename_model, |view, sharing| {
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
        if !editable(&view) || !view.get_is_center() {
            return;
        }
        if name == old {
            close_editor(&view);
            return;
        }
        update(&view, sharing, SaveKind::Models, |config| {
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
    });
    bind!(ui, state, on_remove_model, |view, sharing, index| {
        update(&view, sharing, SaveKind::Models, |config| {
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
        });
    });
    bind!(ui, state, on_set_default, |view, sharing, index| {
        update(&view, sharing, SaveKind::Models, |config| {
            let name = row(config, index).ok_or("请选择默认模型。")?;
            config.model = name.into();
            Ok(())
        });
    });
    bind!(ui, state, on_restore_models, |view, sharing| {
        update(&view, sharing, SaveKind::Models, |config| {
            let defaults = Config::default();
            config.models = defaults.models;
            config.model = defaults.model;
            if !config.models.contains(&config.selected_model) {
                config.selected_model.clone_from(&config.model);
            }
            Ok(())
        });
    });
    bind!(ui, state, on_choose_model, |view, sharing, index| {
        let Some(config) = sharing.config.as_ref() else {
            return;
        };
        let saved = model_index(config, selected(config));
        // 下拉框先写回选中行，再通知选择；保存成功前仍显示已生效的模型。
        view.set_selected_index(saved);
        if index == saved {
            return;
        }
        update(&view, sharing, SaveKind::Selection, |config| {
            config.selected_model = row(config, index).ok_or("请选择要接入的模型。")?.into();
            Ok(())
        });
    });
}
