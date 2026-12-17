use super::{convert, count, ClipBridge, Input, Item, LIMIT};
use jchtools_ui::ClipPart;
use slint::{ModelRc, VecModel};
use std::{fs::File, io::Read, path::Path, sync::Arc};

pub(super) const EDIT_LIMIT: usize = 10 * 1024;

impl Item {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Image(b) | Self::File(_, b) => b.len(),
        }
    }

    pub(super) fn valid_name(name: &str) -> bool {
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        !name.is_empty()
            && name.len() <= 1024
            && !name.ends_with([' ', '.'])
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control)
            && !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !["COM", "LPT"].iter().any(|p| {
                stem.strip_prefix(p)
                    .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))
            })
    }

    fn file(path: &Path, remaining: usize) -> Result<Self, String> {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("文件名无效")?;
        if !Self::valid_name(name) {
            return Err(format!("{name}：文件名无效"));
        }
        let failed = |_| format!("{name}：无法读取文件");
        let meta = path.symlink_metadata().map_err(failed)?;
        if !meta.is_file() {
            return Err(format!("{name}：请选普通文件"));
        }
        let oversized = || format!("{name}：原件合计超过 1 MB，请缩减后再添加");
        if meta.len() > remaining as u64 {
            return Err(oversized());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        File::open(path)
            .map_err(failed)?
            .take(remaining as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(failed)?;
        if bytes.len() > remaining {
            return Err(oversized());
        }
        Ok(Self::File(name.to_owned(), bytes))
    }

    fn row(&self) -> ClipPart {
        let (kind, preview, editable) = match self {
            Self::Text(text) => (
                "文字",
                text.chars()
                    .take(60)
                    .collect::<String>()
                    .replace(['\r', '\n', '\t'], " "),
                text.len() <= EDIT_LIMIT,
            ),
            Self::File(name, _) => ("文件", name.clone(), false),
            Self::Image(_) => ("图片", "剪贴板图片 · PNG".to_owned(), false),
        };
        ClipPart {
            kind: kind.into(),
            preview: preview.into(),
            editable,
            size: format!("{} B", self.len()).into(),
        }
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
            Self::Image(image) => Ok(vec![Item::Image(convert::clipboard_png(&image)?)]),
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
            self.parts.iter().map(|s| s.row()).collect::<Vec<_>>(),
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
