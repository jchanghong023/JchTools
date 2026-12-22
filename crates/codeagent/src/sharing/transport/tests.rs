use super::*;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

#[test]
fn network_error_maps_timeout_kinds_only() {
    for kind in [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock] {
        assert_eq!(
            network_error(&io::Error::new(kind, "probe")),
            Fault::Timeout
        );
    }
    for kind in [
        io::ErrorKind::ConnectionRefused,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::UnexpectedEof,
    ] {
        assert_eq!(
            network_error(&io::Error::new(kind, "probe")),
            Fault::Offline
        );
    }
}

#[test]
fn connect_fault_messages_are_distinct_and_nonempty() {
    use ConnectFault::*;
    let all = [
        Dns,
        Tcp,
        TcpTimeout,
        Tls,
        NoRoots,
        UnknownIssuer,
        CertificateTime,
        CertificateName,
        Certificate,
    ];
    let messages: std::collections::HashSet<&str> = all.iter().map(|f| f.message()).collect();
    assert_eq!(messages.len(), all.len());
    assert!(all.iter().all(|f| !f.message().is_empty()));
}

#[test]
fn tls_fault_maps_certificate_causes() {
    use rustls::CertificateError as Cert;
    let wrap = |error: rustls::Error| io::Error::new(io::ErrorKind::InvalidData, error);
    let map = |error: rustls::Error| tls_fault(&wrap(error));
    assert_eq!(
        map(rustls::Error::InvalidCertificate(Cert::UnknownIssuer)),
        ConnectFault::UnknownIssuer
    );
    let epoch = rustls::pki_types::UnixTime::since_unix_epoch(Duration::ZERO);
    for cause in [
        Cert::Expired,
        Cert::NotValidYet,
        Cert::ExpiredContext {
            time: epoch,
            not_after: epoch,
        },
        Cert::NotValidYetContext {
            time: epoch,
            not_before: epoch,
        },
    ] {
        assert_eq!(
            map(rustls::Error::InvalidCertificate(cause)),
            ConnectFault::CertificateTime
        );
    }
    for cause in [
        Cert::NotValidForName,
        Cert::NotValidForNameContext {
            expected: ServerName::try_from("y.example").unwrap(),
            presented: vec!["x.example".into()],
        },
    ] {
        assert_eq!(
            map(rustls::Error::InvalidCertificate(cause)),
            ConnectFault::CertificateName
        );
    }
    assert_eq!(
        map(rustls::Error::InvalidCertificate(Cert::BadEncoding)),
        ConnectFault::Certificate
    );
    assert_eq!(
        map(rustls::Error::General("other".into())),
        ConnectFault::Tls
    );
    assert_eq!(
        tls_fault(&io::Error::new(io::ErrorKind::BrokenPipe, "plain")),
        ConnectFault::Tls
    );
}

#[test]
fn resolve_parses_ip_literals_without_network() {
    let v4 = resolve("127.0.0.1", 8317, Duration::from_secs(1), &|| true).unwrap();
    assert_eq!(v4, [SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 8317)]);
    let v6 = resolve("::1", 443, Duration::from_secs(1), &|| false).unwrap();
    assert_eq!(
        v6,
        [SocketAddr::new(IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1]), 443)]
    );
}

#[test]
fn tcp_cancel_and_zero_timeout_never_connect() {
    // 取消检查在建连之前，IP 字面量解析亦不访问网络。
    assert!(matches!(
        tcp("127.0.0.1", 8317, Duration::from_secs(5), &|| true),
        Err(Fault::Cancelled)
    ));
    assert!(matches!(
        tcp("127.0.0.1", 8317, Duration::ZERO, &|| false),
        Err(Fault::Timeout)
    ));
}

const LIMIT: Duration = Duration::from_secs(2);

#[test]
fn hostname_resolution_filters_unroutable_results_and_reports_failure() {
    let addresses = resolve_with("node.invalid", 443, LIMIT, &|| false, |_, port| {
        Ok([
            SocketAddr::new(IpAddr::from([0, 0, 0, 0]), port),
            SocketAddr::new(IpAddr::from([224, 0, 0, 1]), port),
            SocketAddr::new(IpAddr::from([192, 0, 2, 4]), port),
            SocketAddr::new(IpAddr::from([192, 0, 2, 5]), port),
        ])
    });
    assert_eq!(
        addresses.unwrap(),
        ["192.0.2.4:443".parse::<SocketAddr>().unwrap(), "192.0.2.5:443".parse().unwrap()]
    );
    assert_eq!(
        resolve_with("node.invalid", 443, LIMIT, &|| false, |_, _| {
            Err::<[SocketAddr; 0], _>(io::ErrorKind::NotFound.into())
        }),
        Err(Fault::Offline)
    );
}

#[test]
fn pending_dns_does_not_delay_cancellation_or_an_expired_budget() {
    for (cancelled, timeout, expected) in [
        (true, LIMIT, Fault::Cancelled),
        (false, Duration::ZERO, Fault::Timeout),
    ] {
        let (release, hold) = std::sync::mpsc::sync_channel::<()>(0);
        let outcome = resolve_with(
            "node.invalid",
            443,
            timeout,
            &|| cancelled,
            move |_, _| {
                let _ = hold.recv_timeout(LIMIT);
                Ok([SocketAddr::from(([192, 0, 2, 1], 443))])
            },
        );
        drop(release);
        assert_eq!(outcome, Err(expected));
    }
}

#[test]
fn tcp_falls_through_unavailable_addresses_and_surfaces_the_last_failure() {
    use super::super::test_stream::MemStream;

    let (socket, mut peer) = MemStream::pair();
    let first = SocketAddr::from(([192, 0, 2, 1], 443));
    let second = SocketAddr::from(([192, 0, 2, 2], 443));
    let resolve = |_: &str, _, _, _: &dyn Fn() -> bool| Ok(vec![first, second]);
    let mut connected = tcp_with(
        "node.invalid",
        443,
        LIMIT,
        &|| false,
        resolve,
        |addr, _| {
            if *addr == first {
                Err(io::ErrorKind::ConnectionRefused.into())
            } else {
                Ok(socket.clone())
            }
        },
    )
    .unwrap();
    use std::io::{Read, Write};
    connected.write_all(b"request").unwrap();
    let mut bytes = [0; 7];
    peer.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"request");
    let failed = tcp_with::<MemStream>(
        "node.invalid",
        443,
        LIMIT,
        &|| false,
        resolve,
        |addr, _| {
            let kind = if *addr == first {
                io::ErrorKind::ConnectionRefused
            } else {
                io::ErrorKind::TimedOut
            };
            Err(kind.into())
        },
    );
    assert_eq!(failed.err(), Some(Fault::Timeout));
}

#[test]
fn silent_gateway_expires_during_tls_before_any_http_can_be_sent() {
    use super::super::test_stream::MemStream;
    use std::io::Read;

    let (client, mut peer) = MemStream::pair();
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    let result = handshake(
        client,
        client_config(),
        ServerName::try_from("gateway.invalid").unwrap(),
        Instant::now() + Duration::from_millis(100),
        &|| false,
        &SocketAddr::from(([192, 0, 2, 10], 443)),
        0,
    );
    assert_eq!(result.err(), Some(Fault::Timeout));
    let mut records = Vec::new();
    peer.read_to_end(&mut records).unwrap();
    assert_eq!(records.first(), Some(&22), "missing TLS handshake record");
}

#[test]
fn https_resolves_and_dials_the_requested_target_and_sends_its_tls_name() {
    use super::super::test_stream::MemStream;
    use std::io::Read;

    let host = "gateway.invalid";
    let port = 8443;
    let address = SocketAddr::from(([192, 0, 2, 10], port));
    let (client, mut peer) = MemStream::pair();
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    // 只收集真实 TLS ClientHello，不模拟 TLS，也不访问网络。
    peer.shutdown_write().unwrap();
    let result = https_with(
        host,
        port,
        LIMIT,
        &|| false,
        || Ok(client_config()),
        |name, service, _, _| {
            assert_eq!((name, service), (host, port));
            Ok(vec![address])
        },
        |target, _| {
            assert_eq!(*target, address);
            Ok(client.clone())
        },
    );
    assert!(result.is_err(), "对端未完成 TLS 握手");
    drop(client);

    let mut records = Vec::new();
    peer.read_to_end(&mut records).unwrap();
    let mut acceptor = rustls::server::Acceptor::default();
    acceptor.read_tls(&mut records.as_slice()).unwrap();
    let accepted = acceptor.accept().unwrap_or_else(|_| panic!("ClientHello 无效"));
    assert_eq!(accepted.unwrap().client_hello().server_name(), Some(host));
}

fn client_config() -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth(),
    )
}

#[test]
fn gateway_preserves_connection_failure_stage_and_stops_on_cancellation() {
    use super::super::test_stream::MemStream;

    let dial = |_: &SocketAddr, _: Duration| -> io::Result<MemStream> {
        Err(io::ErrorKind::TimedOut.into())
    };
    let address = SocketAddr::from(([192, 0, 2, 1], 443));
    let resolve = |_: &str, _, _, _: &dyn Fn() -> bool| Ok(vec![address]);
    let client = || Ok(client_config());
    for (outcome, fault) in [
        (
            https_with("node.invalid", 443, LIMIT, &|| false, || Err(ConnectFault::NoRoots), resolve, dial),
            Fault::Gateway(ConnectFault::NoRoots),
        ),
        (
            https_with("not a hostname", 443, LIMIT, &|| false, client, resolve, dial),
            Fault::Gateway(ConnectFault::Dns),
        ),
        (
            https_with("node.invalid", 443, LIMIT, &|| false, client, |_, _, _, _| Err(Fault::Offline), dial),
            Fault::Gateway(ConnectFault::Dns),
        ),
        (
            https_with("node.invalid", 443, LIMIT, &|| false, client, |_, _, _, _| Err(Fault::Timeout), dial),
            Fault::Timeout,
        ),
        (
            https_with("node.invalid", 443, Duration::ZERO, &|| false, client, resolve, dial),
            Fault::Timeout,
        ),
        (
            https_with("node.invalid", 443, LIMIT, &|| false, client, resolve, dial),
            Fault::Gateway(ConnectFault::TcpTimeout),
        ),
        (
            https_with("node.invalid", 443, LIMIT, &|| true, client, resolve, dial),
            Fault::Cancelled,
        ),
    ] {
        assert_eq!(outcome.err(), Some(fault));
    }

    let (socket, mut peer) = MemStream::pair();
    std::io::Write::write_all(&mut peer, b"not a TLS response").unwrap();
    peer.shutdown_write().unwrap();
    let second = SocketAddr::from(([192, 0, 2, 2], 443));
    let outcome = https_with(
        "node.invalid",
        443,
        LIMIT,
        &|| false,
        client,
        |_, _, _, _| Ok(vec![address, second]),
        |addr, _| {
            if *addr == address {
                Ok(socket.clone())
            } else {
                Err(io::ErrorKind::ConnectionRefused.into())
            }
        },
    );
    assert_eq!(outcome.err(), Some(Fault::Gateway(ConnectFault::Tcp)));
    let cancelled = std::cell::Cell::new(false);
    let outcome = https_with(
        "node.invalid",
        443,
        LIMIT,
        &|| cancelled.get(),
        client,
        resolve,
        |_, _| {
            cancelled.set(true);
            Ok(socket.clone())
        },
    );
    assert_eq!(outcome.err(), Some(Fault::Cancelled));
}

