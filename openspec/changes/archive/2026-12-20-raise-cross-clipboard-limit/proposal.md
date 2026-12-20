# Proposal

## Why

大段正文进入编辑框会卡住界面。为兼顾手机同步，原件合计最多 1 MB；避免全文排版，并把图片和文件转换移到接收端。

## What Changes

- 超过 10 KB 的文字显示摘要，原始内容合计不超过 1 MB（1,048,576 字节）。
- **BREAKING** 用户主动发送图片、文字和文件原件，所有接收端在后台转换最新一批内容。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `cross-clipboard`：调整 CC-02 至 CC-04 的草稿、传输、接收和日志。
- `application-contract`：P-03 明确仅手动发送本批原件。

## Impact

两端均需升级。原件及文件名不加密，仅使用可信私有仓库；旧对象可能保留。
