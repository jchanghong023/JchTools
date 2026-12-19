/// Only real, compiled-in tools are registered. New tools implement their own view/engine;
/// this registry does not execute arbitrary plugin code or create empty categories.
#[derive(Clone, Debug)]
pub struct ToolDescriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub summary: &'static str,
}
pub fn tools() -> &'static [ToolDescriptor] {
    &[
        ToolDescriptor {
            id: "recursive-extract",
            name: "递归解压",
            category: "文件",
            summary: "递归解开压缩包 · 成功后删除原包 · 冲突自动改名",
        },
        ToolDescriptor {
            id: "directory-organizer",
            name: "目录整理",
            category: "文件",
            summary: "内容去重 · 归类 · 清理（不解压）",
        },
        ToolDescriptor {
            id: "md-organizer",
            name: "MD 整理",
            category: "文档",
            summary: "合并 MD（标题下移一级）· 拆分 MD（UTF-8 安全 · 无损）",
        },
        ToolDescriptor {
            id: "markdown-converter",
            name: "转 Markdown",
            category: "文档",
            summary: "文档、图片与媒体转换为 Markdown · 支持离线处理",
        },
        ToolDescriptor {
            id: "git-tools",
            name: "Git 工具",
            category: "开发",
            summary: "逐文件提交并推送 · 自动重试 · 冲突即停",
        },
        ToolDescriptor {
            id: "cross-clipboard",
            name: "跨机剪贴板",
            category: "开发",
            summary: "原件发送 · 接收端识图和转换文件 · 自动写入剪贴板",
        },
        #[cfg(windows)]
        ToolDescriptor {
            id: "red-zone-clipboard",
            name: "红区粘贴板",
            category: "开发",
            summary: "手动启停 · 上传最新复制的文字或图片 · 查看最近记录",
        },
        ToolDescriptor {
            id: "snap-ocr",
            name: "截图 OCR",
            // O-01：类别沿用现有枚举（文件/文档/开发），「效率」类不存在，OCR 输出
            // 文本内容，归入最贴近的「文档」。
            category: "文档",
            summary: "热键截图识别 · 布局保真文本 · 独立后台服务",
        },
        ToolDescriptor {
            id: "codeagent",
            name: "CodeAgent",
            category: "开发",
            summary: "本地 Token 自动维护 · 内网模型共享与用量统计",
        },
        ToolDescriptor {
            id: "scheduled-tasks",
            name: "定时任务",
            category: "开发",
            summary: "按周期执行命令 · 独立后台 · 执行日志",
        },
        ToolDescriptor {
            id: "system-pressure",
            name: "系统压力记录",
            category: "开发",
            summary: "每 2 秒记录 CPU、内存与物理磁盘 · 保留最近 20 分钟",
        },
        ToolDescriptor {
            id: "welink-forwarding",
            name: "WeLink 黄区转发",
            category: "开发",
            summary: "手动启停 · 增量转发 redomp 群消息 · 保留待发项",
        },
        ToolDescriptor {
            id: "meeting-booking",
            name: "会议预约",
            category: "开发",
            summary: "自动匹配会议室 · 后台轮询 · 成功即停",
        },
        // 覆盖 PM-01：代理管理仅 Windows，主规格见 openspec/specs/proxy-management。
        #[cfg(windows)]
        ToolDescriptor {
            id: "proxy-management",
            name: "代理管理",
            category: "开发",
            summary: "检查系统代理、环境变量与 Git 配置是否一致 · 直接配置 · 测速",
        },
    ]
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests {
    use super::tools;

    // 覆盖 P-02
    #[test]
    fn registry_ids_unique_and_fields_nonempty() {
        let list = tools();
        assert!(!list.is_empty(), "注册表至少应包含一个真实工具");
        for (i, tool) in list.iter().enumerate() {
            assert!(!tool.id.is_empty(), "第 {i} 项 id 为空");
            assert!(!tool.name.is_empty(), "第 {i} 项 name 为空");
            assert!(!tool.category.is_empty(), "第 {i} 项 category 为空");
            assert!(!tool.summary.is_empty(), "第 {i} 项 summary 为空");
            assert_eq!(tool.id, tool.id.trim(), "id 不应含首尾空白：{:?}", tool.id);
            assert_eq!(
                tool.name,
                tool.name.trim(),
                "name 不应含首尾空白：{:?}",
                tool.name
            );
        }
        let ids: std::collections::HashSet<_> = list.iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), list.len(), "工具 id 必须全局唯一");
        // 覆盖 PM-01：Windows 共 14 个工具（含代理管理）。
        #[cfg(windows)]
        assert_eq!(list.len(), 14, "Windows 工具总数应为 14");
    }
}
