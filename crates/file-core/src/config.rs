use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeleteMode {
    Keep,
    Permanent,
}
/// 各类功能的删除方式覆盖（S-02：只在「保留」与「永久删除」之间选择，无回收站选项；
/// 默认 Global 表示跟随「全局默认删除方式」）。各清理类别各自独立覆盖，互不影响。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeleteChoice {
    Global,
    Keep,
    Permanent,
}
impl DeleteChoice {
    pub fn resolve(self, global: DeleteMode) -> DeleteMode {
        match self {
            Self::Global => global,
            Self::Keep => DeleteMode::Keep,
            Self::Permanent => DeleteMode::Permanent,
        }
    }
}
/// C-03 保留者策略：只有最新（mtime 降序）/最旧（mtime 升序）/最短名称三种；
/// 不提供最大/最小（内容相同的文件大小相同，R-02）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeepPolicy {
    Newest,
    Oldest,
    ShortestName,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub recursive: bool,
    pub include_hidden: bool,
    pub include_system: bool,
    pub exclusions: String,
    pub max_depth: u32,
    /// 单包条目数上限（X-08）。默认 100 万；不允许 0 关闭。
    pub max_entries: u64,
    /// 最大展开比例（X-08）：解码输出累计逻辑字节 ÷ 输入卷集合总字节，默认 10000，0 关闭。
    pub max_ratio: u64,
    /// 磁盘预留字节数（X-08）：可用空间 − 预计新增占用 ≥ 预留；0 不取消磁盘写入失败处理。
    pub reserve_bytes: u64,
    pub dedup_same_name: bool,
    pub dedup_copy_names: bool,
    pub dedup_other_names: bool,
    pub keep_duplicate: KeepPolicy,
    /// C-06 大文件单独归类：命中文件优先进入「大文件」大类（大文件/文件名一级结构）。
    pub large_files: bool,
    /// C-06 大文件阈值（字节），≥ 阈值命中；≥1。
    pub large_threshold_bytes: u64,
    pub clean_junk: bool,
    /// 系统附属文件清理的删除方式（C-08：涉及删除的清理项各自独立覆盖，默认跟随全局）。
    pub junk_delete: DeleteChoice,
    pub clean_temp: bool,
    /// 临时与备份文件清理的删除方式（C-08 独立覆盖）。
    pub temp_delete: DeleteChoice,
    pub clean_zero: bool,
    /// 零字节文件清理的删除方式（C-08 独立覆盖）。
    pub zero_delete: DeleteChoice,
    /// C-08 副本后缀清理：末尾 `(N)` 转为 `_N`，`- Copy` / `副本` 标记移除。
    pub clean_copy_name: bool,
    /// C-08 NFC 与连续空白规范化（同一开关同时启停两项）。
    pub normalize_names: bool,
    /// 影子键：与 fix_extension 同值（规则面板一行驱动；保留是为 static_check 的
    /// config_schema 互锁 hidden 集合，引擎读取一律以 fix_extension 为准）。
    pub detect_type: bool,
    /// C-08 按内容签名修正错误扩展名（默认关；判定边界见附录 B）。
    pub fix_extension: bool,
    pub global_delete: DeleteMode,
    pub hash_workers: usize,
    pub theme: String,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            recursive: true,
            include_hidden: true,
            include_system: true,
            // S-04：默认覆盖所选目录内的全部资料（含隐藏与系统属性），不因普通目录名自动漏处理；
            // 排除规则默认留空，只有用户显式填写才缩小范围（Git 排除不受本项与开关影响）。
            exclusions: String::new(),
            max_depth: 16,
            max_entries: 1_000_000,
            max_ratio: 10_000,
            reserve_bytes: 1024 * 1024 * 1024,
            dedup_same_name: true,
            dedup_copy_names: true,
            dedup_other_names: false,
            keep_duplicate: KeepPolicy::Newest,
            large_files: false,
            large_threshold_bytes: 1024 * 1024 * 1024,
            clean_junk: true,
            junk_delete: DeleteChoice::Global,
            clean_temp: false,
            temp_delete: DeleteChoice::Global,
            clean_zero: false,
            zero_delete: DeleteChoice::Global,
            clean_copy_name: true,
            normalize_names: true,
            detect_type: false,
            fix_extension: false,
            global_delete: DeleteMode::Permanent,
            hash_workers: 6,
            theme: "light".into(),
        }
    }
}
impl Config {
    fn validate_shared(&self) -> Result<()> {
        crate::rules::build_exclusions(&self.exclusions)?;
        Ok(())
    }

    /// R-02 / 附录 D：只校验目录整理使用的规则及当前启用的附属输入。
    pub fn validate_organizer(&self) -> Result<()> {
        self.validate_shared()?;
        if !(1..=16).contains(&self.hash_workers) {
            bail!("Hash 工作线程必须在 1～16 之间");
        }
        if self.large_files
            && (self.large_threshold_bytes == 0
                || i64::try_from(self.large_threshold_bytes).is_err())
        {
            bail!("大文件阈值必须至少 1 字节且不超出 64 位范围");
        }
        Ok(())
    }

    /// R-03 / R-04：整理计划一致性只比较目录整理实际使用的规则。
    /// 解压专属防护参数（`max_depth` / `max_entries` / `max_ratio` / `reserve_bytes`）
    /// 与纯外观的 `theme` 不改变整理计划，既不进就绪快照，也不参与就绪比较。
    pub const ORGANIZER_PLAN_IGNORED_KEYS: &[&str] = &[
        "theme",
        "max_depth",
        "max_entries",
        "max_ratio",
        "reserve_bytes",
    ];

    /// 从配置 JSON 中移除与整理计划无关的键：快照落地与就绪比较共用同一口径，
    /// 避免两侧口径分叉（旧格式快照同样可被归一化后比较）。
    pub fn strip_organizer_plan_ignored(value: &mut serde_json::Value) {
        if let Some(object) = value.as_object_mut() {
            for key in Self::ORGANIZER_PLAN_IGNORED_KEYS {
                object.remove(*key);
            }
        }
    }

    /// 目录整理计划一致性快照：只保留整理实际使用的配置（R-03 / R-04）。
    pub fn organizer_plan_json(&self) -> Option<serde_json::Value> {
        let mut value = serde_json::to_value(self).ok()?;
        Self::strip_organizer_plan_ignored(&mut value);
        Some(value)
    }

    /// R-02 / 附录 D：只校验递归解压使用的规则及共享扫描输入。
    pub fn validate_extract(&self) -> Result<()> {
        self.validate_shared()?;
        if !(1..=64).contains(&self.max_depth) {
            bail!("嵌套层数必须在 1～64 之间");
        }
        if self.max_entries == 0 || self.max_entries > 1_000_000_000 {
            bail!("压缩包条目上限必须在 1～1000000000 之间（不允许 0）");
        }
        if self.max_ratio > 1_000_000_000 {
            bail!("最大展开比例必须在 0～1000000000 之间（0 为关闭）");
        }
        i64::try_from(self.reserve_bytes).context("磁盘预留超出范围")?;
        Ok(())
    }
    /// 规则仅会话内生效（R-01：不落盘、不导入导出）；配置只随任务库序列化保存，
    /// 不再提供独立的配置文件读写（P-06 移除 CLI 后无任何产品侧调用方）。
    /// 历史版本已删除的设置键：旧配置与旧任务库仍带着它们，反序列化前剥除，
    /// 否则 deny_unknown_fields 会把旧数据整体判成非法配置。
    /// verify_bytes（删除前逐字节复核）已随 S-03 整体移除；same_name_* / conflict_scope
    /// 是已按 C-02 禁止移除的同名版本取舍开关；extract 键随两工具拆分移除（X-01）。
    /// 2026-09 本轮移除：classify / output_dir / preserve_structure / custom_categories /
    /// merge_directories / flatten_single_child / duplicate_action / duplicate_delete /
    /// max_unpacked_gib / max_file_gib（X-08 不再设单包/单文件体积上限）与
    /// large_threshold_gib / reserve_gib（容量项统一改为字节；旧 GiB 值不换算，
    /// 按默认值重新开始，R-04 规则变化后必须重新分析）。
    /// 注意：nested_archives / archive_delete / extract_conflict / conflict_delete /
    /// clean_empty_dirs 是 H-07/X-04/X-05/R-02 的显式切割，历史上就不在兼容剥除清单。
    const REMOVED_FIELDS: &[&str] = &[
        "hash_algorithm",
        "verify_bytes",
        "recycle_fallback",
        "same_name_same_size",
        "same_size_keep",
        "same_name_different_size",
        "different_size_keep",
        "conflict_scope_directory",
        "extract",
        "classify",
        "output_dir",
        "preserve_structure",
        "custom_categories",
        "merge_directories",
        "flatten_single_child",
        "duplicate_action",
        "duplicate_delete",
        "max_unpacked_gib",
        "max_file_gib",
        "large_threshold_gib",
        "reserve_gib",
    ];
    /// 旧任务库可能保存着已移除的「回收站」取值。S-02 之后删除方式只在「保留」与
    /// 「永久删除」之间选择，历史值按「永久删除」读取，否则旧任务库会因枚举缺项
    /// 整体判成非法配置而无法打开。
    const DELETE_MODE_KEYS: &[&str] =
        &["global_delete", "junk_delete", "temp_delete", "zero_delete"];
    pub fn from_json_text(text: &str) -> Result<Self> {
        // 某些编辑器会写出带 UTF-8 BOM 的文件；serde_json 不接受，解析前剥掉。
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        let mut value: serde_json::Value = serde_json::from_str(text)?;
        if let Some(map) = value.as_object_mut() {
            for key in Self::REMOVED_FIELDS {
                map.remove(*key);
            }
            for key in Self::DELETE_MODE_KEYS {
                if map.get(*key).and_then(|v| v.as_str()) == Some("recycle") {
                    map.insert(
                        (*key).to_string(),
                        serde_json::Value::String("permanent".into()),
                    );
                }
            }
        }
        let mut config: Self = serde_json::from_value(value)?;
        // 影子键与 fix_extension 恒同值（面板一个开关驱动两字段）。
        config.detect_type = config.fix_extension;
        Ok(config)
    }
    pub fn set_json(&mut self, key: &str, value: serde_json::Value) -> Result<()> {
        let mut data = serde_json::to_value(&*self)?;
        let map = data.as_object_mut().context("配置不是对象")?;
        if !map.contains_key(key) {
            bail!("未知设置：{key}");
        }
        map.insert(key.to_string(), value);
        *self = serde_json::from_value(data)?;
        self.detect_type = self.fix_extension;
        Ok(())
    }
    /// 二次确认框的破坏性说明（S-02：删除一律为永久删除、不可由本软件恢复，任务确认时
    /// 必须明确告知）。按 C-08 逐项如实描述：关闭的清理类别显示「不清理」，删除方式按
    /// 各自覆盖解析；空目录清理不可关闭（H-05/C-07），固定永久删除；C-04 副本处置随
    /// 全局文件删除方式；C-14 Git 项目整体归类是固定移动（不改写项目内部）。
    pub fn destructive_warning(&self) -> String {
        fn label(mode: DeleteMode) -> &'static str {
            match mode {
                DeleteMode::Keep => "保留",
                DeleteMode::Permanent => "永久删除",
            }
        }
        fn category(enabled: bool, choice: DeleteChoice, global: DeleteMode) -> &'static str {
            if !enabled {
                return "不清理";
            }
            label(choice.resolve(global))
        }
        format!(
            "重复副本：{}；系统附属文件：{}；临时与备份文件：{}；零字节文件：{}；空目录：永久删除（不可关闭）；Git 项目：整体移入「Git项目集合」（固定行为）。\n删除一律为永久删除，不经回收站、不可由本软件恢复；用户取消不会触发任何删除。没有自动回滚；请确认目录和规则。",
            category(
                self.dedup_same_name || self.dedup_copy_names || self.dedup_other_names,
                DeleteChoice::Global,
                self.global_delete,
            ),
            category(self.clean_junk, self.junk_delete, self.global_delete),
            category(self.clean_temp, self.temp_delete, self.global_delete),
            category(self.clean_zero, self.zero_delete, self.global_delete),
        )
    }
}

pub fn state_dir() -> Result<PathBuf> {
    // 任务库、哈希缓存与应用配置共用状态定位。
    jchtools_foundation::app_paths::state_dir().map_err(anyhow::Error::msg)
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
    use super::{Config, DeleteChoice, DeleteMode};

    #[test]
    fn validation_is_scoped_to_the_active_tool() {
        let extract_only_invalid = Config {
            hash_workers: 0,
            large_threshold_bytes: 0,
            ..Config::default()
        };
        assert!(extract_only_invalid.validate_extract().is_ok());
        assert!(extract_only_invalid.validate_organizer().is_err());

        let organizer_only_invalid = Config {
            max_depth: 0,
            ..Config::default()
        };
        assert!(organizer_only_invalid.validate_organizer().is_ok());
        assert!(organizer_only_invalid.validate_extract().is_err());
    }

    #[test]
    fn organizer_validates_large_threshold_only_when_enabled() {
        let disabled = Config {
            large_threshold_bytes: 0,
            ..Config::default()
        };
        assert!(disabled.validate_organizer().is_ok());

        let enabled = Config {
            large_files: true,
            large_threshold_bytes: 0,
            ..Config::default()
        };
        assert!(enabled.validate_organizer().is_err());
    }

    #[test]
    fn both_tools_validate_shared_exclusions() {
        let config = Config {
            exclusions: "../outside".into(),
            ..Config::default()
        };
        assert!(config.validate_organizer().is_err());
        assert!(config.validate_extract().is_err());
    }

    // 覆盖 S-02/S-03
    #[test]
    fn config_roundtrip_and_legacy_theme_values() {
        let cfg = Config::default();
        cfg.validate_organizer().unwrap();
        cfg.validate_extract().unwrap();
        let text = serde_json::to_string(&cfg).unwrap();
        let back = Config::from_json_text(&text).unwrap();
        assert_eq!(
            serde_json::to_value(&cfg).unwrap(),
            serde_json::to_value(&back).unwrap()
        );
        // 无主题字段的旧配置采用浅色；已有选择原样保留；BOM 前缀可读。
        assert_eq!(Config::from_json_text("{}").unwrap().theme, "light");
        assert_eq!(
            Config::from_json_text("\u{feff}{}").unwrap().theme,
            "light"
        );
        for mode in ["light", "dark", "system"] {
            let old = serde_json::json!({ "theme": mode });
            assert_eq!(
                Config::from_json_text(&old.to_string()).unwrap().theme,
                mode
            );
        }
    }

    #[test]
    fn unknown_configuration_keys_are_rejected() {
        assert!(Config::from_json_text(r#"{"delete_everything":true}"#).is_err());
        let mut cfg = Config::default();
        assert!(cfg.set_json("delete_everything", serde_json::json!(true)).is_err());
    }

    // S-03/C-02：旧任务库携带已移除键仍能读取。
    #[test]
    fn legacy_config_with_removed_fields_still_loads() {
        let mut value = serde_json::to_value(Config::default()).unwrap();
        for (key, v) in [
            ("hash_algorithm", serde_json::json!("md5")),
            ("verify_bytes", serde_json::json!(false)),
            ("same_name_same_size", serde_json::json!(true)),
            ("same_size_keep", serde_json::json!("oldest")),
            ("same_name_different_size", serde_json::json!(true)),
            ("different_size_keep", serde_json::json!("oldest")),
            ("conflict_scope_directory", serde_json::json!(false)),
            ("classify", serde_json::json!(true)),
            ("output_dir", serde_json::json!("x")),
            ("max_unpacked_gib", serde_json::json!(1)),
        ] {
            value.as_object_mut().unwrap().insert(key.into(), v);
        }
        Config::from_json_text(&value.to_string()).unwrap();
    }

    // 覆盖 S-02
    #[test]
    fn legacy_recycle_values_load_as_permanent() {
        let mut value = serde_json::to_value(Config::default()).unwrap();
        for key in ["global_delete", "junk_delete", "temp_delete", "zero_delete"] {
            value[key] = serde_json::json!("recycle");
        }
        let cfg = Config::from_json_text(&value.to_string()).unwrap();
        assert_eq!(cfg.global_delete, DeleteMode::Permanent);
        assert_eq!(cfg.junk_delete.resolve(cfg.global_delete), DeleteMode::Permanent);
        assert_eq!(cfg.temp_delete.resolve(cfg.global_delete), DeleteMode::Permanent);
        assert_eq!(cfg.zero_delete.resolve(cfg.global_delete), DeleteMode::Permanent);
        // 显式 Keep 不受回收值映射影响。
        let kept = Config::from_json_text(r#"{"global_delete":"keep"}"#).unwrap();
        assert_eq!(kept.global_delete, DeleteMode::Keep);
        assert_eq!(
            DeleteChoice::Global.resolve(DeleteMode::Keep),
            DeleteMode::Keep
        );
        assert_eq!(
            DeleteChoice::Permanent.resolve(DeleteMode::Keep),
            DeleteMode::Permanent
        );
    }

    // 覆盖 R-03 / R-04：解压专属防护参数与主题不进入整理计划快照，
    // 整理规则与两工具共享的扫描范围仍保留。
    #[test]
    fn organizer_plan_json_keeps_only_organizer_relevant_rules() {
        let extract_only = Config {
            max_depth: 3,
            max_entries: 7,
            max_ratio: 0,
            reserve_bytes: 1,
            theme: "dark".into(),
            ..Config::default()
        };
        assert_eq!(
            extract_only.organizer_plan_json(),
            Config::default().organizer_plan_json(),
            "解压专属参数与主题不改变整理计划快照"
        );

        let organizer_changed = Config {
            dedup_copy_names: false,
            keep_duplicate: super::KeepPolicy::ShortestName,
            large_files: true,
            clean_temp: true,
            normalize_names: false,
            hash_workers: 1,
            recursive: false,
            ..Config::default()
        };
        let value = organizer_changed.organizer_plan_json().unwrap();
        let object = value.as_object().unwrap();
        for key in [
            "dedup_copy_names",
            "keep_duplicate",
            "large_files",
            "clean_temp",
            "normalize_names",
            "hash_workers",
            "recursive",
            "include_hidden",
            "exclusions",
        ] {
            assert!(object.contains_key(key), "整理规则 {key} 必须参与计划比较");
        }
        assert_ne!(
            organizer_changed.organizer_plan_json(),
            Config::default().organizer_plan_json()
        );
    }

    // 覆盖 R-03
    #[test]
    fn coupled_bounds_are_scoped_per_tool() {
        let mut c = Config::default();
        c.fix_extension = true;
        c.detect_type = true;
        assert!(c.validate_organizer().is_ok());
        assert!(c.validate_extract().is_ok());
        // 影子键恒同值：fix_extension 为主，detect_type 每次写入后都被同步覆盖。
        c.set_json("fix_extension", serde_json::json!(false)).unwrap();
        assert!(!c.detect_type && !c.fix_extension);
        c.set_json("detect_type", serde_json::json!(true)).unwrap();
        assert!(
            !c.detect_type && !c.fix_extension,
            "单独写影子键不得与主开关分叉"
        );
        c.set_json("fix_extension", serde_json::json!(true)).unwrap();
        assert!(c.detect_type && c.fix_extension);
        let synced =
            Config::from_json_text(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(synced.detect_type, synced.fix_extension);

        for workers in [0usize, 17] {
            let mut bad = Config::default();
            bad.hash_workers = workers;
            assert!(bad.validate_organizer().is_err(), "hash_workers={workers}");
            assert!(bad.validate_extract().is_ok(), "整理线程数不属于解压配置");
        }
        let mut c = Config::default();
        c.max_depth = 0;
        assert!(c.validate_extract().is_err());
        c.max_depth = 65;
        assert!(c.validate_extract().is_err());
        c.max_depth = 64;
        assert!(c.validate_extract().is_ok());
        c.max_entries = 0;
        assert!(c.validate_extract().is_err());
        c.max_entries = 1_000_000_001;
        assert!(c.validate_extract().is_err());
        c.max_entries = 1;
        c.max_ratio = 1_000_000_001;
        assert!(c.validate_extract().is_err());
        c.max_ratio = 0;
        assert!(c.validate_extract().is_ok(), "比例 0 表示关闭校验");
        c.reserve_bytes = u64::MAX;
        assert!(c.validate_extract().is_err());
        assert!(c.validate_organizer().is_ok(), "磁盘预留不属于整理配置");
        let mut large = Config {
            large_files: true,
            large_threshold_bytes: u64::MAX,
            ..Config::default()
        };
        assert!(large.validate_organizer().is_err());
        large.large_threshold_bytes = 1;
        assert!(large.validate_organizer().is_ok());
    }

    #[test]
    fn duplicate_warning_requires_at_least_one_matching_rule() {
        let mut cfg = Config {
            dedup_same_name: false,
            dedup_copy_names: false,
            dedup_other_names: false,
            global_delete: DeleteMode::Permanent,
            ..Config::default()
        };
        let text = cfg.destructive_warning();
        assert!(text.contains("重复副本：不清理"), "{text}");
        assert!(!text.contains("重复副本：永久删除"), "{text}");
        assert!(text.contains("空目录：永久删除"), "{text}");
        for (same, copy, other) in [(true, false, false), (false, true, false), (false, false, true)] {
            cfg.dedup_same_name = same;
            cfg.dedup_copy_names = copy;
            cfg.dedup_other_names = other;
            assert!(cfg.destructive_warning().contains("重复副本：永久删除"));
        }
    }

    #[test]
    fn destructive_warning_reports_each_category_choice() {
        let cfg = Config::default();
        let text = cfg.destructive_warning();
        assert!(text.contains("重复副本：永久删除"), "{text}");
        assert!(text.contains("系统附属文件：永久删除"), "{text}");
        assert!(text.contains("不可由本软件恢复"), "{text}");
        let mut off = Config {
            clean_junk: false,
            junk_delete: DeleteChoice::Keep,
            ..Config::default()
        };
        assert!(off.destructive_warning().contains("系统附属文件：不清理"));
        off.clean_junk = true;
        assert!(off.destructive_warning().contains("系统附属文件：保留"));
        let kept_global = Config {
            global_delete: DeleteMode::Keep,
            ..Config::default()
        };
        assert!(kept_global.destructive_warning().contains("重复副本：保留"));
        assert!(kept_global.destructive_warning().contains("空目录：永久删除"));
    }
}
