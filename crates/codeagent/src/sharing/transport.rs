//! 共享服务用普通 TCP 承载 HTTP 和 WS；只有固定的上游网关使用 TLS。
use super::{wire::websocket::ConnStream, Fault};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

type Client = StreamOwned<ClientConnection, TcpStream>;
type Addresses = Vec<std::net::SocketAddr>;

mod certificates;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum ConnectFault {
    Dns,
    Tcp,
    TcpTimeout,
    Tls,
    NoRoots,
    UnknownIssuer,
    CertificateTime,
    CertificateName,
    Certificate,
}
impl ConnectFault {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Dns => "上游网关 DNS 解析失败",
            Self::TcpTimeout => "上游网关 TCP 连接超时",
            Self::Tcp => "上游网关 TCP 连接失败",
            Self::Tls => "上游 TLS 握手失败",
            Self::NoRoots => "Windows 根证书库不可用",
            Self::UnknownIssuer => "上游证书链不受信任，请检查根证书和中间证书",
            Self::CertificateTime => "上游证书不在有效期内，请检查系统时间",
            Self::CertificateName => "上游证书与网关域名不匹配",
            Self::Certificate => "上游证书校验失败",
        }
    }
}

fn tls_fault(err: &std::io::Error) -> ConnectFault {
    use rustls::CertificateError as Cert;
    match err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
    {
        Some(rustls::Error::InvalidCertificate(cause)) => match cause {
            Cert::UnknownIssuer => ConnectFault::UnknownIssuer,
            Cert::Expired
            | Cert::ExpiredContext { .. }
            | Cert::NotValidYet
            | Cert::NotValidYetContext { .. } => ConnectFault::CertificateTime,
            Cert::NotValidForName | Cert::NotValidForNameContext { .. } => {
                ConnectFault::CertificateName
            }
            _ => ConnectFault::Certificate,
        },
        _ => ConnectFault::Tls,
    }
}

pub(super) fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    // 显式锁定 ring 实现；rustls 的弃用提示仅因 ring 暂不提供后量子密钥交换。
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

static CLIENT: LazyLock<Result<Arc<ClientConfig>, ConnectFault>> =
    LazyLock::new(certificates::windows_client);

pub(super) fn network_error(e: &std::io::Error) -> Fault {
    if matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) {
        Fault::Timeout
    } else {
        Fault::Offline
    }
}

const POLL: Duration = Duration::from_millis(200);

pub(super) fn resolve(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
) -> Result<Addresses, Fault> {
    resolve_with(host, port, timeout, cancel, |host, port| {
        (host, port).to_socket_addrs()
    })
}

fn resolve_with<A: IntoIterator<Item = std::net::SocketAddr>>(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
    lookup: impl FnOnce(&str, u16) -> std::io::Result<A> + Send + 'static,
) -> Result<Addresses, Fault> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    if let Ok(ip) = host.parse() {
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }
    // 系统 DNS 不提供本次调用的截止时间，限制同时阻塞的解析数，不能拖住维护退出。
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    ACTIVE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < 64).then_some(n + 1)
        })
        .map_err(|_| Fault::Busy)?;
    let (send, recv) = mpsc::sync_channel(1);
    let host = host.to_owned();
    if std::thread::Builder::new()
        .spawn(move || {
            let result = lookup(&host, port).map(|a| {
                a.into_iter()
                    .filter(|addr| !addr.ip().is_unspecified() && !addr.ip().is_multicast())
                    .collect()
            });
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
            let _ = send.send(result);
        })
        .is_err()
    {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
        return Err(Fault::Busy);
    }
    let until = Instant::now() + timeout;
    while !cancel() {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Fault::Timeout);
        }
        match recv.recv_timeout(remaining.min(POLL)) {
            Ok(result) => {
                return result.map_err(|e| {
                    tracing::warn!(
                        component = "codeagent",
                        event = "codeagent_dns_failed",
                        os_code = e.raw_os_error(),
                        kind = ?e.kind(),
                        "域名解析失败"
                    );
                    Fault::Offline
                })
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Fault::Offline),
        }
    }
    Err(Fault::Cancelled)
}

pub(super) fn tcp(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
) -> Result<TcpStream, Fault> {
    tcp_with(host, port, timeout, cancel, resolve, connect_socket)
}

fn connect_socket(addr: &std::net::SocketAddr, timeout: Duration) -> std::io::Result<TcpStream> {
    let socket = TcpStream::connect_timeout(addr, timeout)?;
    let _ = socket.set_nodelay(true);
    Ok(socket)
}

fn tcp_with<S: ConnStream>(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
    resolve: impl FnOnce(&str, u16, Duration, &dyn Fn() -> bool) -> Result<Addresses, Fault>,
    connect: impl Fn(&std::net::SocketAddr, Duration) -> std::io::Result<S>,
) -> Result<S, Fault> {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    tracing::debug!(event = "sharing_tcp_requested", %operation_id, %host, port, timeout_ms = timeout.as_millis() as u64, "请求连接共享节点");
    let until = Instant::now() + timeout;
    let mut last = Fault::Offline;
    for addr in resolve(host, port, timeout, cancel)? {
        if cancel() {
            return Err(Fault::Cancelled);
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Fault::Timeout);
        }
        // 单个内网地址的 TCP 建连不能耗尽整个首事件窗口，也不能拖住维护退出。
        let mut socket = match connect(&addr, remaining.min(Duration::from_secs(2))) {
            Ok(s) => s,
            Err(e) => {
                last = network_error(&e);
                tracing::warn!(event = "sharing_tcp_attempt_failed", %operation_id, address = %addr, error_kind = ?e.kind(), "共享节点连接失败");
                continue;
            }
        };
        tracing::debug!(event = "sharing_tcp_connected", %operation_id, address = %addr, "共享节点连接成功");
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Fault::Timeout);
        }
        socket
            .set_read_timeout(Some(left))
            .map_err(|_| Fault::Offline)?;
        socket
            .set_write_timeout(Some(left))
            .map_err(|_| Fault::Offline)?;
        return Ok(socket);
    }
    tracing::warn!(event = "sharing_tcp_failed", %operation_id, %host, port, "共享节点连接未完成");
    Err(last)
}

pub(super) fn https(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
) -> Result<Client, Fault> {
    https_with(host, port, timeout, cancel, || CLIENT.clone(), resolve, connect_socket)
}

fn https_with<S: ConnStream>(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
    client: impl FnOnce() -> Result<Arc<ClientConfig>, ConnectFault>,
    resolve: impl FnOnce(&str, u16, Duration, &dyn Fn() -> bool) -> Result<Addresses, Fault>,
    connect: impl Fn(&std::net::SocketAddr, Duration) -> std::io::Result<S>,
) -> Result<StreamOwned<ClientConnection, S>, Fault> {
    let until = Instant::now() + timeout;
    let client = client().map_err(Fault::Gateway)?;
    let name =
        ServerName::try_from(host.to_owned()).map_err(|_| Fault::Gateway(ConnectFault::Dns))?;
    let addresses = resolve(
        host,
        port,
        until.saturating_duration_since(Instant::now()),
        cancel,
    )
    .map_err(|e| {
        tracing::warn!(component = "codeagent", event = "codeagent_gateway_dns_failed", fault = ?e, "上游网关域名解析失败");
        if e == Fault::Offline {
            Fault::Gateway(ConnectFault::Dns)
        } else {
            e
        }
    })?;
    connect_gateway(&addresses, &name, &client, until, cancel, connect)
}

// 只在发出 HTTP 请求之前切换地址，每个地址使用原始域名校验身份。
fn connect_gateway<S: ConnStream>(
    addresses: &[std::net::SocketAddr],
    name: &ServerName<'static>,
    client: &Arc<ClientConfig>,
    until: Instant,
    cancel: &dyn Fn() -> bool,
    connect: impl Fn(&std::net::SocketAddr, Duration) -> std::io::Result<S>,
) -> Result<StreamOwned<ClientConnection, S>, Fault> {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let mut last = Fault::Gateway(ConnectFault::Dns);
    for (index, addr) in addresses.iter().enumerate() {
        if cancel() {
            return Err(Fault::Cancelled);
        }
        let start = Instant::now();
        let left = until.saturating_duration_since(start);
        if left.is_zero() {
            return Err(Fault::Timeout);
        }
        tracing::debug!(event = "codeagent_gateway_tcp_attempt", %operation_id, address = %addr, address_index = index, "尝试连接上游 TCP");
        let socket = match connect(addr, left.min(Duration::from_secs(2))) {
            Ok(socket) => socket,
            Err(e) => {
                tracing::warn!(
                    component = "codeagent",
                    event = "codeagent_gateway_tcp_failed",
                    %operation_id, address = %addr,
                    address_index = index,
                    addresses = addresses.len(),
                    kind = ?e.kind(),
                    os_code = e.raw_os_error(),
                    elapsed_ms = %start.elapsed().as_millis(),
                    "上游 TCP 建连失败"
                );
                last = Fault::Gateway(if e.kind() == std::io::ErrorKind::TimedOut {
                    ConnectFault::TcpTimeout
                } else {
                    ConnectFault::Tcp
                });
                continue;
            }
        };
        tracing::debug!(event = "codeagent_gateway_tcp_connected", %operation_id, address = %addr, address_index = index, "上游 TCP 连接成功");
        let end = if index + 1 < addresses.len() {
            until.min(start + Duration::from_secs(5))
        } else {
            until
        };
        tracing::debug!(event = "codeagent_gateway_tls_attempt", %operation_id, address = %addr, address_index = index, "尝试上游 TLS 握手");
        match handshake(
            socket,
            Arc::clone(client),
            name.clone(),
            end,
            cancel,
            addr,
            index,
        ) {
            Ok(socket) => {
                tracing::debug!(event = "codeagent_gateway_tls_connected", %operation_id, address = %addr, address_index = index, "上游 TLS 握手成功");
                if index != 0 {
                    tracing::info!(
                        component = "codeagent",
                        event = "codeagent_gateway_address_recovered",
                        address_index = index,
                        "切换上游地址后握手成功"
                    );
                }
                return Ok(socket);
            }
            Err(Fault::Cancelled) => {
                tracing::warn!(event = "codeagent_gateway_tls_failed", %operation_id, address = %addr, address_index = index, fault = ?Fault::Cancelled, "上游 TLS 握手取消");
                return Err(Fault::Cancelled);
            }
            Err(fault) => {
                tracing::warn!(
                    component = "codeagent",
                    event = "codeagent_gateway_tls_failed",
                    %operation_id, address = %addr,
                    address_index = index,
                    addresses = addresses.len(),
                    ?fault,
                    elapsed_ms = %start.elapsed().as_millis(),
                    "上游 TLS 建连失败"
                );
                last = fault;
            }
        }
    }
    Err(last)
}

fn handshake<S: ConnStream>(
    mut socket: S,
    client: Arc<ClientConfig>,
    name: ServerName<'static>,
    until: Instant,
    cancel: &dyn Fn() -> bool,
    addr: &std::net::SocketAddr,
    index: usize,
) -> Result<StreamOwned<ClientConnection, S>, Fault> {
    let mut conn =
        ClientConnection::new(client, name).map_err(|_| {
            tracing::warn!(event = "codeagent_tls_setup_failed", address = %addr, address_index = index, stage = "client_connection", reason = "tls_configuration", "TLS 握手设置失败");
            Fault::Gateway(ConnectFault::Tls)
        })?;
    while conn.is_handshaking() {
        if cancel() {
            return Err(Fault::Cancelled);
        }
        let slice = until.saturating_duration_since(Instant::now()).min(POLL);
        if slice.is_zero() {
            return Err(Fault::Timeout);
        }
        socket
            .set_read_timeout(Some(slice))
            .map_err(|e| {
                tracing::warn!(event = "codeagent_tls_setup_failed", address = %addr, address_index = index, stage = "read_timeout", kind = ?e.kind(), os_code = e.raw_os_error(), "TLS 握手设置失败");
                Fault::Gateway(ConnectFault::Tls)
            })?;
        socket
            .set_write_timeout(Some(slice))
            .map_err(|e| {
                tracing::warn!(event = "codeagent_tls_setup_failed", address = %addr, address_index = index, stage = "write_timeout", kind = ?e.kind(), os_code = e.raw_os_error(), "TLS 握手设置失败");
                Fault::Gateway(ConnectFault::Tls)
            })?;
        if let Err(e) = conn.complete_io(&mut socket) {
            if network_error(&e) != Fault::Timeout {
                let reason = tls_fault(&e);
                tracing::warn!(
                    component = "codeagent",
                    event = "codeagent_tls_io_failed",
                    address = %addr, address_index = index,
                    kind = ?e.kind(),
                    os_code = e.raw_os_error(),
                    ?reason,
                    "TLS 握手读写失败"
                );
                return Err(Fault::Gateway(reason));
            }
        }
    }
    Ok(StreamOwned::new(conn, socket))
}
