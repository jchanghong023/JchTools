use super::{count, ClipBridge, Input, Item, LIMIT};
use jchtools_cross_clipboard::clipboard_png;
use jchtools_ui::ClipPart;
use slint::{ModelRc, SharedString, VecModel};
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
    pub(super) fn prepare(
        self,
        paste: impl FnOnce() -> Result<Self, String>,
    ) -> Result<Vec<Item>, String> {
        let input = if matches!(self, Self::Paste) {
            paste()?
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

pub(in crate::gui) trait DraftView {
    fn get_editing(&self) -> i32;
    fn get_draft(&self) -> SharedString;
    fn set_editing(&self, index: i32);
    fn set_draft(&self, text: SharedString);
    fn set_parts(&self, rows: Vec<ClipPart>);
}

impl DraftView for ClipBridge<'_> {
    fn get_editing(&self) -> i32 {
        self.get_editing()
    }
    fn get_draft(&self) -> SharedString {
        self.get_draft()
    }
    fn set_editing(&self, index: i32) {
        self.set_editing(index);
    }
    fn set_draft(&self, text: SharedString) {
        self.set_draft(text);
    }
    fn set_parts(&self, rows: Vec<ClipPart>) {
        self.set_parts(ModelRc::new(VecModel::from(rows)));
    }
}

#[derive(Default)]
pub(super) struct Draft {
    parts: Vec<Arc<Item>>,
    bytes: usize,
}

impl Draft {
    pub(super) fn availability(
        &self,
        v: &impl DraftView,
        configured: bool,
        preparing: bool,
        sending: bool,
    ) -> (usize, bool) {
        let editing = self
            .parts
            .get(v.get_editing() as usize)
            .map_or(0, |s| s.len());
        let draft = v.get_draft();
        let saved = self.bytes - editing;
        let bytes = saved + draft.len();
        let can_send = configured
            && !preparing
            && !sending
            && bytes <= LIMIT
            && (saved != 0 || !draft.trim().is_empty());
        (bytes, can_send)
    }

    pub(super) fn set_text(&mut self, v: &impl DraftView, text: String, caret: i32) -> i32 {
        if text.len() > EDIT_LIMIT {
            self.large_text(v, text);
            0
        } else {
            v.set_draft(text.as_str().into());
            caret
        }
    }

    pub(super) fn complete_paste(
        &mut self,
        v: &impl DraftView,
        mut items: Vec<Item>,
        selection: impl FnOnce() -> (i32, i32),
    ) -> Option<String> {
        let [Item::Text(text)] = items.as_mut_slice() else {
            self.append(v, items);
            return None;
        };
        let text = std::mem::take(text);
        if text.len() <= EDIT_LIMIT {
            return Some(text);
        }
        let draft = v.get_draft();
        let text = if draft.is_empty() {
            text
        } else {
            let (start, end) = selection();
            super::replace(&draft, &text, start, end).0
        };
        self.large_text(v, text);
        None
    }

    fn refresh(&mut self, v: &impl DraftView) {
        self.bytes = self.parts.iter().map(|s| s.len()).sum();
        v.set_parts(self.parts.iter().map(|item| row(item)).collect());
    }

    fn save_editor(&mut self, v: &impl DraftView) {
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

    pub(super) fn edit(&mut self, v: &impl DraftView, index: i32) {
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

    fn large_text(&mut self, v: &impl DraftView, text: String) {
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

    pub(super) fn append(&mut self, v: &impl DraftView, items: Vec<Item>) {
        self.save_editor(v);
        self.parts.extend(items.into_iter().map(Arc::new));
        self.refresh(v);
    }

    pub(super) fn remove(&mut self, v: &impl DraftView, index: i32) {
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

    pub(super) fn clear(&mut self, v: &impl DraftView) {
        self.parts.clear();
        v.set_draft(Default::default());
        v.set_editing(-1);
        self.refresh(v);
    }

    pub(super) fn snapshot(&self, v: &impl DraftView) -> Vec<Arc<Item>> {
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
