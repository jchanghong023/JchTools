use {
    super::is_unicast,
    jchtools_foundation::logging,
    std::{io, mem::size_of, net::Ipv4Addr, ptr},
    windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR},
        NetworkManagement::{
            IpHelper::{
                GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
                GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{IpDadStateDeprecated, IpDadStatePreferred, AF_INET, SOCKADDR_IN},
    },
};

/// 当前可选的本机 IPv4。与发布路由和监听无依赖关系。
pub fn local_ips() -> Result<Vec<String>, String> {
    enumerate(|buffer, bytes| {
        // 缓冲区按适配器结构对齐，容量由 bytes 传给系统。
        unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET),
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                ptr::null(),
                buffer,
                bytes,
            )
        }
    })
}

fn enumerate(mut get: impl FnMut(*mut IP_ADAPTER_ADDRESSES_LH, &mut u32) -> u32) -> Result<Vec<String>, String> {
    const MAX_ATTEMPTS: u32 = 3;
    let id = logging::new_operation_id();
    let mut bytes = 15 * 1024;
    for attempt in 1..=MAX_ATTEMPTS {
        let _scope = tracing::info_span!("file_server_adapters", operation_id = %id, request_id = %id, attempt, api = "GetAdaptersAddresses", family = "IPv4").entered();
        tracing::info!(event = "file_server_adapters_requested", buffer_bytes = bytes, "枚举本机网卡地址");
        let started = std::time::Instant::now();
        let mut buffer = Vec::<IP_ADAPTER_ADDRESSES_LH>::with_capacity((bytes as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>()));
        let code = get(buffer.as_mut_ptr(), &mut bytes);
        let elapsed_ms = logging::elapsed_ms(started);
        match code {
            NO_ERROR => {
                // 成功时 Windows 返回指向此缓冲区内有效、对齐的空指针终止列表。
                let ips = unsafe { collect(buffer.as_ptr()) };
                tracing::info!(event = "file_server_adapters_finished", code, elapsed_ms, ips = ?ips, "本机网卡地址已更新");
                return Ok(ips);
            }
            ERROR_NO_DATA => {
                tracing::info!(event = "file_server_adapters_finished", code, elapsed_ms, "没有可用的本机 IPv4 地址");
                return Ok(Vec::new());
            }
            ERROR_BUFFER_OVERFLOW if attempt < MAX_ATTEMPTS => {
                tracing::info!(event = "file_server_adapters_resized", code, elapsed_ms, required_bytes = bytes, "调整网卡枚举缓冲区后重试");
            }
            _ => {
                let error = io::Error::from_raw_os_error(code as i32);
                tracing::warn!(event = "file_server_adapters_failed", code, elapsed_ms, %error, "无法枚举本机网卡地址");
                return Err(format!("无法获取本机 IPv4 地址：{error}"));
            }
        }
    }
    unreachable!("最后一次枚举总是返回")
}

unsafe fn collect(mut current: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<String> {
    let mut ips = Vec::new();
    // 调用方提供系统初始化且在本次遍历结束前一直有效的列表。
    unsafe {
        while let Some(adapter) = current.as_ref() {
            current = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp {
                continue;
            }
            let mut node = adapter.FirstUnicastAddress;
            while let Some(unicast) = node.as_ref() {
                node = unicast.Next;
                if ![IpDadStatePreferred, IpDadStateDeprecated].contains(&unicast.DadState)
                    || unicast.Address.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32
                {
                    continue;
                }
                if let Some(addr) = unicast.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref() {
                    if addr.sin_family == AF_INET {
                        let ip = Ipv4Addr::from(addr.sin_addr.S_un.S_addr.to_ne_bytes());
                        if is_unicast(ip) {
                            ips.push(ip);
                        }
                    }
                }
            }
        }
    }
    ips.sort_unstable();
    ips.dedup();
    ips.into_iter().map(|ip| ip.to_string()).collect()
}

#[cfg(test)]
mod tests;
