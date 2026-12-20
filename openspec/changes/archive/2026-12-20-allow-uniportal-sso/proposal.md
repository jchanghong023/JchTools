## Why

W3 验证通过后，WeLink 返回指向 uniportal.huawei.com 的 302。P-03 缺少该登录来源，客户端在首跳以 origin_denied 停止。

## What Changes

仅为会议登录增加 UniPortal 的 HTTPS GET 跳转。保持其他来源、凭据、证书和预约重放限制。用模拟响应验证首跳、相对跳转、固定回调及令牌获取。
