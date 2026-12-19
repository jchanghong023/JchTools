use super::{count, ClipBridge, Input, Item, LIMIT};
use jchtools_cross_clipboard::clipboard_png;
use jchtools_ui::ClipPart;
use slint::{ModelRc, VecModel};
use std::sync::Arc;

pub(super) const EDIT_LIMIT: usize = 10 * 1024;

fn row(item: &Item) -> ClipPart {
    let (kind, preview, editable) = match item {
        Item::Text(text) => (
            "文字",
            text.chars()
                .take(60)
                .collect::<String>()
                .replace(['\r', '\n', '\t'], " "),
            text.len() <= EDIT_LIMIT,
        ),
        Item::File(name, _) => ("文件", name.clone(), false),
        Item::Image(_) => ("图片", "剪贴板图片 · PNG".to_owned(), false),
    };
    ClipPart {
        kind: kind.into(),
        preview: preview.into(),
        editable,
        size: format!("{} B", item.len()).into(),
    }
}

impl Input {
    pub(super) fn prepare(self) -> Result<Vec<Item>, String> {
        let input = if matches!(self, Self::Paste) {
            Self::paste()?
        } else {
            self
        };
        match input {
            Self::Paste => unreachable!(),
            Self::Text(s) => Ok(vec![Item::Text(s)]),
            Self::Image(image) => Ok(vec![Item::Image(clipboard_png(&image)?)]),
            Self::Files(paths) => {
                let mut left = LIMIT;
                paths
                    .iter()
                    .map(|path| {
                        let item = Item::file(path, left)?;
                        left -= item.len();
                        Ok(item)
                    })
                    .collect()
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Draft {
    parts: Vec<Arc<Item>>,
    bytes: usize,
}

impl Draft {
    pub(super) fn bytes(&self, v: &ClipBridge<'_>) -> usize {
        let editing = self
            .parts
            .get(v.get_editing() as usize)
            .map_or(0, |s| s.len());
        self.bytes - editing + v.get_draft().len()
    }

    fn refresh(&mut self, v: &ClipBridge<'_>) {
        self.bytes = self.parts.iter().map(|s| s.len()).sum();
        v.set_parts(ModelRc::new(VecModel::from(
            self.parts.iter().map(|item| row(item)).collect::<Vec<_>>(),
        )));
    }

    fn save_editor(&mut self, v: &ClipBridge<'_>) {
        let i = v.get_editing() as usize;
        let text = v.get_draft();
        if text.is_empty() {
            if i < self.parts.len() {
                self.parts.remove(i);
            }
        } else {
            let item = Arc::new(Item::Text(text.to_string()));
            if let Some(slot) = self.parts.get_mut(i) {
                *slot = item;
            } else {
                self.parts.push(item);
            }
        }
        v.set_editing(-1);
        v.set_draft(Default::default());
    }

    pub(super) fn edit(&mut self, v: &ClipBridge<'_>, index: i32) {
        let next = self.parts.get(index as usize).cloned();
        let finish = index == v.get_editing();
        self.save_editor(v);
        if let Some(next) = next.filter(|_| !finish) {
            if let Item::Text(s) = &*next {
                if s.len() <= EDIT_LIMIT {
                    if let Some(i) = self.parts.iter().position(|s| Arc::ptr_eq(s, &next)) {
                        v.set_editing(count(i));
                        v.set_draft(s.as_str().into());
                    }
                }
            }
        }
        self.refresh(v);
    }

    pub(super) fn large_text(&mut self, v: &ClipBridge<'_>, text: String) {
        let item = Arc::new(Item::Text(text));
        if let Some(slot) = self.parts.get_mut(v.get_editing() as usize) {
            *slot = item;
        } else {
            self.parts.push(item);
        }
        v.set_editing(-1);
        v.set_draft(Default::default());
        self.refresh(v);
    }

    pub(super) fn append(&mut self, v: &ClipBridge<'_>, items: Vec<Item>) {
        self.save_editor(v);
        self.parts.extend(items.into_iter().map(Arc::new));
        self.refresh(v);
    }

    pub(super) fn remove(&mut self, v: &ClipBridge<'_>, index: i32) {
        if index as usize >= self.parts.len() {
            return;
        }
        self.parts.remove(index as usize);
        if index == v.get_editing() {
            v.set_editing(-1);
            v.set_draft(Default::default());
        } else if index < v.get_editing() {
            v.set_editing(v.get_editing() - 1);
        }
        self.refresh(v);
    }

    pub(super) fn clear(&mut self, v: &ClipBridge<'_>) {
        self.parts.clear();
        v.set_draft(Default::default());
        v.set_editing(-1);
        self.refresh(v);
    }

    pub(super) fn snapshot(&self, v: &ClipBridge<'_>) -> Vec<Arc<Item>> {
        let mut items = self.parts.clone();
        let text = v.get_draft();
        let i = v.get_editing() as usize;
        if i < items.len() {
            items.remove(i);
        }
        if !text.is_empty() {
            items.insert(i.min(items.len()), Arc::new(Item::Text(text.to_string())));
        }
        items
    }
}
