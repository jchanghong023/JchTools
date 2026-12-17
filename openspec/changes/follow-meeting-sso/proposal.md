## Why

WeLink 让 UniPortal 继续跳转到 api.inner.welink.huawei.com。固定枚举中间主机和路径导致每次认证路由调整都需要发布客户端。

## What Changes

MB-06 的登录与回调 GET 依据服务端 Location 导航，保留 HTTPS 校验、凭据作用域、取消及循环保护。密码提交、业务请求及令牌接口仍按固定地址发送。模拟多级跳转，区分中间和最终授权码。
