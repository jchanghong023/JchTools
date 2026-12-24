//! 唯一的产品目录到 Slint 页面与侧栏行的转换。
use jchtools_foundation::tool_catalog::{tools, Category, Tool, ToolDescriptor};
use jchtools_ui::{PageKey, ToolCategory, ToolRow};

pub(crate) const fn page_key(tool: Tool) -> PageKey {
    match tool {
        Tool::Organizer => PageKey::Organizer,
        #[cfg(windows)]
        Tool::FileServer => PageKey::FileServer,
        Tool::Extract => PageKey::Extract,
        Tool::Md => PageKey::Md,
        Tool::Git => PageKey::Git,
        Tool::MarkdownConverter => PageKey::MarkdownConverter,
        Tool::SnapOcr => PageKey::SnapOcr,
        Tool::CodeAgent => PageKey::CodeAgent,
        Tool::ScheduledTasks => PageKey::ScheduledTasks,
        Tool::SystemPressure => PageKey::SystemPressure,
        Tool::Meeting => PageKey::Meeting,
        Tool::CrossClipboard => PageKey::CrossClipboard,
        #[cfg(windows)]
        Tool::VisualTransfer => PageKey::VisualTransfer,
        Tool::WeLinkForwarding => PageKey::WeLinkForwarding,
        #[cfg(windows)]
        Tool::RedZoneClipboard => PageKey::RedZoneClipboard,
        #[cfg(windows)]
        Tool::ProxyManagement => PageKey::ProxyManagement,
    }
}

pub(crate) fn page_tool(page: PageKey) -> Option<Tool> {
    tools().iter().find(|tool| page_key(tool.key) == page).map(|tool| tool.key)
}

pub(crate) fn row(tool: &ToolDescriptor) -> ToolRow {
    ToolRow {
        page: page_key(tool.key),
        name: tool.name.into(),
        category: match tool.category {
            Category::Files => ToolCategory::Files,
            Category::Documents => ToolCategory::Documents,
            Category::Developer => ToolCategory::Developer,
        },
        category_name: tool.category.name().into(),
    }
}
