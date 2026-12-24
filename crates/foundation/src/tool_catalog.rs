//! 工具身份和后台能力的产品合同；不依赖窗口、宿主或业务包。

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Category {
    Files,
    Documents,
    Developer,
}

impl Category {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Files => "文件",
            Self::Documents => "文档",
            Self::Developer => "开发",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskOwner {
    Foreground,
    Background,
    SharedEngine,
    Mixed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClosePolicy {
    /// 关窗时按前台任务的规则处理；不停止该工具使用的后台能力。
    ForegroundOnly,
    /// 关窗不停止工作，由后台退出协调其停止边界。
    KeepRunning,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Activation {
    Resident,
    Foreground,
    Manual,
    Temporary,
}

/// 工具键也是前台的逻辑页面键。Slint 渲染层只转换这一类键。
#[derive(Clone, Copy, Debug)]
pub struct ToolDescriptor {
    pub key: Tool,
    pub sections: &'static [&'static str],
    pub id: &'static str,
    pub name: &'static str,
    pub category: Category,
    pub summary: &'static str,
    pub owner: TaskOwner,
    pub close: ClosePolicy,
}

#[derive(Clone, Copy, Debug)]
pub struct CapabilityDescriptor {
    pub key: CapabilityKey,
    pub id: &'static str,
    pub tool: Option<Tool>,
    pub name: &'static str,
    pub activation: Activation,
    pub trigger: &'static str,
    pub location: &'static str,
    pub owner: TaskOwner,
    pub close: ClosePolicy,
}

// 变体顺序与描述表位置由同一份定义展开；序号不用于界面或协议。
macro_rules! catalog {
    ($key:ident, $descriptor:ident, $table:ident; $($(#[$meta:meta])* $variant:ident { $($field:ident: $value:expr),+ $(,)? }),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum $key {
            $($(#[$meta])* $variant),+
        }

        const $table: &[$descriptor] = &[
            $($(#[$meta])* $descriptor { key: $key::$variant, $($field: $value),+ }),+
        ];

        impl $key {
            pub const fn descriptor(self) -> &'static $descriptor {
                &$table[self as usize]
            }

            pub const fn as_str(self) -> &'static str {
                self.descriptor().id
            }

            pub fn from_id(id: &str) -> Option<Self> {
                $table.iter().find(|entry| entry.id == id).map(|entry| entry.key)
            }
        }
    };
}

use Activation::{Foreground, Manual, Resident, Temporary};
use Category::{Developer, Documents, Files};
use ClosePolicy::{ForegroundOnly, KeepRunning};
use TaskOwner::{Background, Mixed, SharedEngine};

catalog! { Tool, ToolDescriptor, TOOLS;
    Extract { id: "recursive-extract", name: "递归解压", category: Files, owner: TaskOwner::Foreground, close: ForegroundOnly, sections: &["解压", "安全与性能"],
        summary: "递归解开压缩包 · 成功后删除原包 · 冲突自动改名" },
    Organizer { id: "directory-organizer", name: "目录整理", category: Files, owner: TaskOwner::Foreground, close: ForegroundOnly, sections: &["去重", "归类", "清理", "安全与性能"],
        summary: "内容去重 · 归类 · 清理（不解压）" },
    #[cfg(windows)]
    FileServer { id: "file-server", name: "文件服务器", category: Files, owner: Background, close: KeepRunning, sections: &[],
        summary: "可信网络内只读发布指定文件 · 固定下载和更新时间地址" },
    Md { id: "md-organizer", name: "MD 整理", category: Documents, owner: TaskOwner::Foreground, close: ForegroundOnly, sections: &[],
        summary: "合并 MD（标题下移一级）· 拆分 MD（UTF-8 安全 · 无损）" },
    MarkdownConverter { id: "markdown-converter", name: "转 Markdown", category: Documents, owner: Mixed, close: ForegroundOnly, sections: &[],
        summary: "文档、图片与媒体转换为 Markdown · 支持离线处理" },
    SnapOcr { id: "snap-ocr", name: "截图 OCR", category: Documents, owner: Background, close: KeepRunning, sections: &[],
        summary: "热键截图识别 · 布局保真文本 · 独立后台服务" },
    Git { id: "git-tools", name: "Git 工具", category: Developer, owner: TaskOwner::Foreground, close: ForegroundOnly, sections: &[],
        summary: "逐文件提交并推送 · 自动重试 · 冲突即停" },
    CrossClipboard { id: "cross-clipboard", name: "跨机剪贴板", category: Developer, owner: Mixed, close: ForegroundOnly, sections: &[],
        summary: "原件发送 · 接收端识图和转换文件 · 自动写入剪贴板" },
    #[cfg(windows)]
    VisualTransfer { id: "visual-transfer", name: "视觉传输", category: Developer, owner: TaskOwner::Foreground, close: ForegroundOnly, sections: &[],
        summary: "框选 Linux 发送窗口 · 仅通过授权画面接收单个文件" },
    #[cfg(windows)]
    RedZoneClipboard { id: "red-zone-clipboard", name: "红区粘贴板", category: Developer, owner: Background, close: KeepRunning, sections: &[],
        summary: "手动启停 · 上传最新复制的文字或图片 · 查看最近记录" },
    CodeAgent { id: "codeagent", name: "CodeAgent", category: Developer, owner: Mixed, close: ForegroundOnly, sections: &[],
        summary: "本机凭据自动维护 · 内网模型共享与用量统计" },
    ScheduledTasks { id: "scheduled-tasks", name: "定时任务", category: Developer, owner: Background, close: KeepRunning, sections: &[],
        summary: "按周期执行命令 · 独立后台 · 执行日志" },
    SystemPressure { id: "system-pressure", name: "系统压力记录", category: Developer, owner: Background, close: KeepRunning, sections: &[],
        summary: "每 2 秒记录 CPU、内存与物理磁盘 · 保留最近 20 分钟" },
    WeLinkForwarding { id: "welink-forwarding", name: "WeLink 黄区转发", category: Developer, owner: Background, close: KeepRunning, sections: &[],
        summary: "手动启停 · 增量转发 redomp 群消息 · 保留待发项" },
    Meeting { id: "meeting-booking", name: "会议预约", category: Developer, owner: Background, close: KeepRunning, sections: &[],
        summary: "自动匹配会议室 · 后台轮询 · 成功即停" },
    #[cfg(windows)]
    ProxyManagement { id: "proxy-management", name: "代理管理", category: Developer, owner: TaskOwner::Foreground, close: ForegroundOnly, sections: &[],
        summary: "检查系统代理、环境变量与 Git 配置是否一致 · 直接配置 · 测速" },
}

impl Tool {
    pub const fn sections(self) -> &'static [&'static str] {
        self.descriptor().sections
    }
}

catalog! { CapabilityKey, CapabilityDescriptor, CAPABILITIES;
    Screenshot { id: "screenshot", tool: Some(Tool::SnapOcr), name: "热键截图", activation: Resident,
        trigger: "登录或手动启动后台后登记热键", location: "截图 OCR", owner: Background, close: KeepRunning },
    ScreenshotCopy { id: "screenshot-copy", tool: Some(Tool::SnapOcr), name: "截图图片复制", activation: Resident,
        trigger: "后台常驻时可复制截图，不依赖识别模型", location: "截图 OCR", owner: Background, close: KeepRunning },
    SharedInference { id: "shared-inference", tool: None, name: "共享推理", activation: Temporary,
        trigger: "常驻后台或命令按需借用；命令可使用临时宿主", location: "设置 · 共享组件", owner: SharedEngine, close: KeepRunning },
    Updates { id: "updates", tool: None, name: "更新调度", activation: Resident,
        trigger: "后台常驻后按更新计划检查", location: "关于", owner: Background, close: KeepRunning },
    Tray { id: "tray", tool: None, name: "通知区托盘", activation: Resident,
        trigger: "登录或手动启动后台后登记托盘", location: "设置 · 登录启动", owner: Background, close: KeepRunning },
    FileServer { id: "file-server", tool: FILE_SERVER_TOOL, name: "文件服务器", activation: Resident,
        trigger: "登录或手动启动后台后，配置有发布项即监听", location: "文件 · 文件服务器", owner: Background, close: KeepRunning },
    ScheduledTasks { id: Tool::ScheduledTasks.as_str(), tool: Some(Tool::ScheduledTasks), name: "定时任务", activation: Foreground,
        trigger: "主窗口首屏后接入，按任务配置触发", location: "定时任务", owner: Background, close: KeepRunning },
    CrossClipboardReceive { id: "cross-clipboard-receive", tool: Some(Tool::CrossClipboard), name: "跨机接收", activation: Foreground,
        trigger: "主窗口首屏后按接收设置启动", location: "跨机剪贴板", owner: Background, close: KeepRunning },
    CodeAgentToken { id: "codeagent-token", tool: Some(Tool::CodeAgent), name: "CodeAgent 凭据维护", activation: Foreground,
        trigger: "主窗口首屏后自动启动，不依赖模型共享或定时任务", location: "CodeAgent · 凭据维护", owner: Background, close: KeepRunning },
    CodeAgentSharing { id: "codeagent-sharing", tool: Some(Tool::CodeAgent), name: "CodeAgent 本机模型共享", activation: Manual,
        trigger: "明确开启本机共享后连接中心", location: "CodeAgent · 模型共享", owner: Background, close: KeepRunning },
    CodeAgentCenter { id: "codeagent-center", tool: Some(Tool::CodeAgent), name: "CodeAgent 固定中心", activation: Foreground,
        trigger: "主窗口首屏后仅在固定中心机器上监听", location: "CodeAgent · 模型共享", owner: Background, close: KeepRunning },
    MeetingBooking { id: Tool::Meeting.as_str(), tool: Some(Tool::Meeting), name: "会议预约", activation: Manual,
        trigger: "手动开始预约，按原规则恢复已启动的预约", location: "会议预约", owner: Background, close: KeepRunning },
    SystemPressure { id: Tool::SystemPressure.as_str(), tool: Some(Tool::SystemPressure), name: "系统压力记录", activation: Manual,
        trigger: "手动启动采集", location: "系统压力记录", owner: Background, close: KeepRunning },
    WeLinkForwarding { id: Tool::WeLinkForwarding.as_str(), tool: Some(Tool::WeLinkForwarding), name: "WeLink 黄区转发", activation: Manual,
        trigger: "配置 DB Key 后手动启动转发", location: "WeLink 黄区转发", owner: Background, close: KeepRunning },
    RedZoneClipboard { id: "red-zone-clipboard", tool: RED_ZONE_TOOL, name: "红区监听", activation: Manual,
        trigger: "手动启动监听，仅发送启动后更新的剪贴板内容", location: "红区粘贴板", owner: Background, close: KeepRunning },
}

#[cfg(windows)]
const FILE_SERVER_TOOL: Option<Tool> = Some(Tool::FileServer);

#[cfg(not(windows))]
const FILE_SERVER_TOOL: Option<Tool> = None;

#[cfg(windows)]
const RED_ZONE_TOOL: Option<Tool> = Some(Tool::RedZoneClipboard);

#[cfg(not(windows))]
const RED_ZONE_TOOL: Option<Tool> = None;

pub const fn tools() -> &'static [ToolDescriptor] {
    TOOLS
}

pub const fn capabilities() -> &'static [CapabilityDescriptor] {
    CAPABILITIES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_navigation_catalog_preserves_ids_and_categories() {
        let ids = |category| {
            tools()
                .iter()
                .filter(|tool| tool.category == category)
                .map(|tool| tool.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Files), ["recursive-extract", "directory-organizer", #[cfg(windows)] "file-server"]);
        assert_eq!(ids(Documents), ["md-organizer", "markdown-converter", "snap-ocr"]);
        assert_eq!(ids(Developer), [
            "git-tools", "cross-clipboard", #[cfg(windows)] "visual-transfer",
            #[cfg(windows)] "red-zone-clipboard", "codeagent",
            "scheduled-tasks", "system-pressure", "welink-forwarding", "meeting-booking",
            #[cfg(windows)] "proxy-management",
        ]);
        assert_eq!([Files.name(), Documents.name(), Developer.name()], ["文件", "文档", "开发"]);
        assert!(tools().iter().all(|tool| Tool::from_id(tool.id) == Some(tool.key) && tool.key.as_str() == tool.id));
        assert_eq!(Tool::from_id("updates"), None);
    }

    #[test]
    fn capability_policies_distinguish_resident_foreground_manual_and_temporary_work() {
        for cap in capabilities() {
            assert_eq!(CapabilityKey::from_id(cap.id), Some(cap.key));
            assert_eq!(cap.key.as_str(), cap.id);
        }
        assert_eq!(CapabilityKey::from_id("git-tools"), None);
        let server = CapabilityKey::FileServer.descriptor();
        assert_eq!((server.tool, server.activation, server.owner, server.close),
            (Tool::from_id("file-server"), Resident, Background, KeepRunning));
        let copy = CapabilityKey::ScreenshotCopy.descriptor();
        assert_eq!((copy.tool, copy.activation), (Some(Tool::SnapOcr), Resident));
        let scheduled = CapabilityKey::ScheduledTasks.descriptor();
        assert_eq!((scheduled.activation, scheduled.close), (Foreground, KeepRunning));
        let credentials = CapabilityKey::CodeAgentToken.descriptor();
        assert_eq!((credentials.activation, credentials.close), (Foreground, KeepRunning));
        assert_eq!(CapabilityKey::SystemPressure.descriptor().activation, Manual);
        let inference = CapabilityKey::SharedInference.descriptor();
        assert_eq!((inference.tool, inference.owner, inference.activation), (None, SharedEngine, Temporary));
        assert_eq!(Tool::MarkdownConverter.descriptor().close, ForegroundOnly);
    }
}
