# Proposal

## Why

按进程、日期及 1 MiB 分段会频繁产生新文件。环境变量读取等日常明细与关键结果混在一起，难以快速找到失败原因。

## What Changes

- **BREAKING** 所有来源、进程共用一个诊断模块，同一落点只写 debug.log、info.log、warn.log、error.log，按实际级别互斥写入。
- 每行以时间、具体服务名、级别开头，不再输出本进程 PID；同服务不同实例靠行尾启动标识区分。
- 默认记录四级，将高频常规细节移入 DEBUG，保留每次对接证据，INFO 聚焦关键进度与结果。
- 每文件最多 20 MiB，满时按完整记录淘汰最早内容，不另存分段；保留 14 天上限。

## Capabilities

### New Capabilities
无。

### Modified Capabilities
- `application-contract`：修改 P-10 的分级、容量、进程隔离和默认日志验收规则。

## Impact

涉及共用诊断写入、事件级别、日志读取与验收工具、LOGGING.md。每处活动文件合计上限由 10 MiB 提至 80 MiB。独立性能数据、界面运行日志及业务导出不变。
