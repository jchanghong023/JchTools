# Proposal

## Why

秒启工具箱目前没有应用内更新入口，CNB 的调试包和正式包还会覆盖同一快照。用户需要在不拖慢启动、不打断工作的前提下获取正式版，并自行决定何时安装。

## What Changes

- 在「关于」页检查正式版、查看下载进度、重试或安装已下载的更新。检查和下载只用 CNB Maven，不回退到 GitHub。
- 按本地时间每天 17:15 静默检查并下载，错过时启动 5 分钟后补查，每天最多自动检查一次。下载校验成功后才发 Windows 通知，只有用户点击安装才启动升级。
- **BREAKING** 新安装默认随当前用户登录静默启动，沿用现有托盘和后台，不弹主窗口。设置和托盘都可关闭，升级不擅自恢复用户已关闭的自启项。
- **BREAKING** `python scripts/publish-cnb.py --release` 按实际版本发布不可覆盖的正式包，不再覆盖调试快照；无参数继续覆盖 Debug 快照。调试包不进入更新候选。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `application-contract`：规定应用更新的联网例外、启动与定时行为、通知和安装边界，以及 CNB 双通道发布。
- `screenshot-ocr`：调整现有托盘和登录启动项的职责、默认值与升级行为。
- `shared-inference`：统一后台生命周期与登录启动语义，不把更新依赖于模型就绪。

## Impact

涉及关于页、设置、Windows 托盘与通知、现有后台进程、安装器、用户级更新缓存和 `scripts/publish-cnb.py`。继续使用现有 Windows 安装版，不改其他工具的联网权限、已有 GitHub 发布流程或用户数据。需独立验收安装升级、启动性能和 CNB 发布，方案本身不触发发布。
