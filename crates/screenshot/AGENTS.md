# AGENTS.md · snap-ocr-core（O 分区规格参照物）

本文件只承载本子树（`crates/screenshot/`）专属信息；全局纪律与需求权威分工见仓库根 [AGENTS.md](../../AGENTS.md)，规格条目本体见 [openspec/specs/screenshot-ocr/spec.md](../../openspec/specs/screenshot-ocr/spec.md)（O-23～O-28 与附录 B）。本文件不复制需求条目。

## 职责与状态

截图 OCR 纯逻辑规格参照：按 O-23～O-28 及附录 B 的已批准确定性定义维护瓦片、几何、接缝合并、同行探入式碎片合并、去重、方向策略与文本布局。冻结 TextSnap（Python）仅为历史来源；已批准的 Xberg 行为差异以当前规格为准，不以逐字照搬旧实现覆盖新规则。纯 lib、无 bin、零外部依赖（East Asian Width / 组合类表内嵌 `src/ucd_tables.rs`）、`publish = false`。

**当前是规格参照物，不是被依赖的库**：工作区内没有其他包依赖本包。用户的截图识别由[统一后台](../../apps/background/AGENTS.md)调用共享 Xberg 引擎完成。本包只用确定性构造输入验证规格，不能把单测或旧报告当成真实引擎的识别效果验收。

## 命令

本包不是工作区默认成员。从仓库根目录运行全包离线单元测试 `python scripts/ut.py`，独立静态检查用 `python scripts/static_check.py`。单独构建和检查本包：

```powershell
cargo build --manifest-path crates/screenshot/Cargo.toml --lib
cargo clippy --manifest-path crates/screenshot/Cargo.toml --lib -- -D warnings
```

测试均为 crate 内单元测试（含 `src/pipeline/tests.rs` 等外置测试模块，无独立集成测试 `tests/` 目录），不需要模型即可运行。

## 改动与删除前置

- 不得往本 crate 加推理实现：`pipeline` 模块的识别与图像后端是 trait 注入，O-23 推理本体在 Xberg 侧。
- 删除前须确认 O-23～O-28 的规格约束已有其他执法点承接。无 path 依赖不等于可跳过规格承接；删除时同步根 `Cargo.toml` workspace、`scripts/ut_impl/workspace.py` 的包清单、独立静态检查清单、根 AGENTS.md 登记和相关文档引用。
- 本 crate 自带与主包同口径的独立 lint 硬门禁（`[lints]` 内 `warnings`、clippy pedantic、`unwrap_used` / `expect_used` / `todo` 等全 deny；workspace lints 不自动继承到成员），编辑须维持零告警。
