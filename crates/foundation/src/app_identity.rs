//! 工具箱运行映像名与内部宿主协议；交付重命名不改变 Cargo 目标名。

pub const DESKTOP_EXE: &str = "JchTools.exe";
pub const BACKGROUND_EXE: &str = "JchTools.Background.exe";

/// 后台服务握手版本；版本 1 只用于识别不兼容的旧宿主。
pub const BACKGROUND_SERVICE_PROTOCOL: u64 = 2;
pub const SHARED_XBERG_PROTOCOL: u64 = 3;

pub fn background_supports(capabilities: &serde_json::Value) -> bool {
    capabilities["background_service_protocol"] == BACKGROUND_SERVICE_PROTOCOL
        && capabilities["shared_xberg_protocol"] == SHARED_XBERG_PROTOCOL
}

#[cfg(test)]
mod tests {
    use super::background_supports;
    use serde_json::json;

    #[test]
    fn handshake_rejects_legacy_future_and_non_numeric_protocols() {
        assert!(background_supports(&json!({
            "background_service_protocol": 2,
            "shared_xberg_protocol": 3
        })));
        for incompatible in [
            json!({"background_service_protocol": 1, "shared_xberg_protocol": 2}),
            json!({"background_service_protocol": 3, "shared_xberg_protocol": 3}),
            json!({"background_service_protocol": 2, "shared_xberg_protocol": "3"}),
            json!({"background_service_protocol": 2}),
        ] {
            assert!(!background_supports(&incompatible), "{incompatible}");
        }
    }
}
