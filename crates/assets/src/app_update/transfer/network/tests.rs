#![allow(clippy::unwrap_used)]

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use super::*;
use jchtools_foundation::{
    download_http::{failure_reason, proxy_connection_failed},
    system_proxy::SystemProxy,
};
use ureq::Error;

const TEST_BUDGET: Duration = Duration::from_secs(2);

fn loopback(run: impl FnOnce(TcpStream) + Send + 'static) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let thread = thread::spawn(move || {
        let deadline = Instant::now() + TEST_BUDGET;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("等待隔离连接失败：{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(TEST_BUDGET)).unwrap();
        stream.set_write_timeout(Some(TEST_BUDGET)).unwrap();
        run(stream);
    });
    (address, thread)
}

fn expect_anonymous_connect(stream: &mut TcpStream) {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(headers.len() < 4096);
        let mut next = [0];
        stream.read_exact(&mut next).unwrap();
        headers.push(next[0]);
    }
    let headers = String::from_utf8(headers).unwrap().to_ascii_lowercase();
    assert!(headers.starts_with("connect 127.0.0.1:"), "{headers}");
    assert!(!headers.contains("authorization:"));
    assert!(!headers.contains("cookie:"));
    assert!(!headers.contains("installer"));
    assert!(headers.contains("\r\nuser-agent: jchtools-appupdate/1\r\n"));
}

fn reject_unknown_certificate(stream: TcpStream) {
    let config = ServerConfig::builder_with_provider(crate::download_tls::ring_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(
                include_bytes!("../../../../tests/fixtures/download-server.der").to_vec(),
            )],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                include_bytes!("../../../../tests/fixtures/download-server-key.der").to_vec(),
            )),
        )
        .unwrap();
    let connection = ServerConnection::new(config.into()).unwrap();
    let mut tls = StreamOwned::new(connection, stream);
    // 客户端可以直接关闭套接字而不刷新告警帧；关键是未完成握手且未发出 HTTP 请求。
    let error = tls.read(&mut [0]).unwrap_err();
    assert!(tls.conn.is_handshaking(), "不可信证书通过了握手：{error}");
}

#[test]
fn failed_proxy_connect_falls_back_to_strict_tls() {
    let (direct, direct_thread) = loopback(reject_unknown_certificate);
    let (proxy, proxy_thread) = loopback(|mut stream| {
        expect_anonymous_connect(&mut stream);
        stream
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
    });
    let result = get(
        &format!("https://{direct}/installer/test.exe"),
        &SystemProxy::from_registry_values(1, Some(&proxy.to_string()), None),
        TEST_BUDGET,
        &AtomicBool::new(false),
    );
    assert!(result.err().unwrap().contains("证书或握手验证失败"));
    proxy_thread.join().unwrap();
    direct_thread.join().unwrap();
}

#[test]
fn invalid_certificate_through_proxy_does_not_attempt_direct_connection() {
    let direct = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    direct.set_nonblocking(true).unwrap();
    let target = direct.local_addr().unwrap();
    let (proxy, thread) = loopback(|mut stream| {
        expect_anonymous_connect(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .unwrap();
        reject_unknown_certificate(stream);
    });
    let result = get(
        &format!("https://{target}/stable-index.json"),
        &SystemProxy::from_registry_values(1, Some(&proxy.to_string()), None),
        TEST_BUDGET,
        &AtomicBool::new(false),
    );
    assert!(result.err().unwrap().contains("证书或握手验证失败"));
    thread.join().unwrap();
    assert_eq!(
        direct.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn redirects_and_offline_connections_are_failures_not_release_candidates() {
    for location in [
        "https://github.com/installer.exe",
        "http://maven.cnb.cool/installer.exe",
        "https://maven.cnb.cool/other/installer.exe",
    ] {
        let response = Response::builder()
            .status(302)
            .header("Location", location)
            .body(Body::builder().data(Vec::new()))
            .unwrap();
        assert!(accept(response).err().unwrap().contains("跳转"));
    }
    let result = get(
        "https://127.0.0.1:0/",
        &SystemProxy::default(),
        TEST_BUDGET,
        &AtomicBool::new(false),
    );
    assert!(result.is_err());
}

// P-09 / P-16：代理拒绝 CONNECT 后，即使直连也失败，仍应看到原始原因。
#[test]
fn failed_direct_retry_keeps_the_proxy_status() {
    let (proxy, thread) = loopback(|mut stream| {
        expect_anonymous_connect(&mut stream);
        stream
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
    });
    let result = get(
        "https://127.0.0.1:0/stable-index.json",
        &SystemProxy::from_registry_values(1, Some(&proxy.to_string()), None),
        TEST_BUDGET,
        &AtomicBool::new(false),
    );
    thread.join().unwrap();
    let message = result.err().unwrap();
    assert!(
        message.contains("407") && message.contains("直连"),
        "{message}"
    );
}

// P-09 / P-16：当前区域可变，无需命令行环境变量，直连与代理均须校验系统信任链。
#[test]
fn update_uses_system_trust_with_and_without_a_gateway() {
    for server in ["east.corp.example:8080", "west.corp.example:3128"] {
        let settings = SystemProxy::from_registry_values(
            1,
            Some(server),
            Some("*.corp.example;10.*;127.0.0.1;<local>"),
        );
        for target in [
            "https://maven.cnb.cool/",
            "https://host.corp.example/",
            "https://local/",
        ] {
            let config = Download::new(target, &settings)
                .config(super::settings(TEST_BUDGET))
                .unwrap();
            if target == "https://maven.cnb.cool/" {
                let proxy = config.proxy().unwrap();
                assert_eq!(format!("{}:{}", proxy.host(), proxy.port()), server);
                assert!(!proxy.resolve_target());
            } else {
                assert!(config.proxy().is_none());
            }
            assert!(config.https_only());
            assert!(matches!(
                config.tls_config().root_certs(),
                ureq::tls::RootCerts::PlatformVerifier
            ));
            assert!(!config.tls_config().disable_verification());
        }
    }
}

// P-10：rustls 握手错误常由 I/O 包装，不能归入连接失败并回退直连。
#[test]
fn tls_errors_keep_the_specific_cause_and_stop() {
    use rustls::CertificateError as Cert;
    for (cause, expected) in [
        (Cert::UnknownIssuer, "签发者"),
        (Cert::Revoked, "吊销"),
        (Cert::Expired, "过期"),
        (Cert::NotValidForName, "域名"),
    ] {
        let error = Error::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(cause),
        ));
        assert!(!proxy_connection_failed(&error));
        assert!(failure_reason(&error).contains(expected));
    }
}

// P-09 / P-16：单次读限制也作用于 CONNECT、TLS 和响应头，不能提前截断阶段预算。
#[test]
fn update_read_limit_covers_connection_and_response_headers() {
    let config = Download::new("https://example.invalid/", &SystemProxy::default())
        .config(settings(Duration::from_secs(30)))
        .unwrap();
    let per_read = config.timeout_per_read().expect("大包下载保留停滞上限");
    assert!(per_read >= config.timeouts().connect.unwrap());
    assert!(per_read >= config.timeouts().recv_response.unwrap());
    assert!(per_read <= Duration::from_secs(60));
}

// P-09 / P-10：同为单次读取超时，仅隧道建立前的代理故障允许回退直连。
#[test]
fn update_read_timeouts_distinguish_proxy_connect_from_tls() {
    for established in [false, true] {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let (proxy, server) = loopback(move |mut stream| {
            expect_anonymous_connect(&mut stream);
            if established {
                stream
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .unwrap();
                let mut hello = [0_u8; 1];
                stream.read_exact(&mut hello).unwrap();
                assert_eq!(hello[0], 22);
            }
            let _ = wait.recv_timeout(TEST_BUDGET);
        });
        let system = SystemProxy::from_registry_values(1, Some(&proxy.to_string()), None);
        let error = Download::new("https://127.0.0.1:443/index", &system)
            .request(settings(TEST_BUDGET).timeout_per_read(Some(Duration::from_millis(300))))
            .unwrap()
            .call()
            .unwrap_err();
        drop(done);
        server.join().unwrap();
        assert_eq!(proxy_connection_failed(&error), !established, "{error:?}");
        let reason = failure_reason(&error);
        assert!(
            reason.contains(if established { "TLS" } else { "隧道" }),
            "{reason}"
        );
    }
}

// P-09：网关可能不响应拆成多次写入的 CONNECT。检查传输层写入次数，
// 不能通过服务端 read 的次数推断，因为 TCP 可以合并或拆分字节流。
#[test]
fn update_connect_submits_complete_headers_in_one_write() {
    use std::sync::{Arc, Mutex};
    use ureq::unversioned::{
        resolver::{DefaultResolver, Resolver},
        transport::{
            time, Buffers, ConnectProxyConnector, ConnectionDetails, Connector, LazyBuffers,
            NextTimeout, Transport,
        },
    };

    #[derive(Debug)]
    struct Capture {
        buffers: LazyBuffers,
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Transport for Capture {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }
        fn transmit_output(&mut self, amount: usize, _: NextTimeout) -> Result<(), Error> {
            self.writes
                .lock()
                .unwrap()
                .push(self.buffers.output()[..amount].to_vec());
            Ok(())
        }
        fn await_input(&mut self, _: NextTimeout) -> Result<bool, Error> {
            let reply = b"HTTP/1.1 200 Connection established\r\n\r\n";
            self.buffers.input_append_buf()[..reply.len()].copy_from_slice(reply);
            self.buffers.input_appended(reply.len());
            Ok(true)
        }
        fn is_open(&mut self) -> bool {
            true
        }
    }

    let url = "https://maven.cnb.cool/stable-index.json";
    let proxy = SystemProxy::from_registry_values(1, Some("127.0.0.1:8080"), None);
    let config = Download::new(url, &proxy)
        .config(settings(TEST_BUDGET))
        .unwrap();
    let resolver = DefaultResolver::default();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&writes);
    let size = config.output_buffer_size();
    let details = ConnectionDetails {
        uri: &url.parse().unwrap(),
        addrs: resolver.empty(),
        config: &config,
        request_level: false,
        resolver: &resolver,
        now: time::Instant::now(),
        timeout: NextTimeout::default(),
        current_time: Arc::new(time::Instant::now),
        run_connector: Arc::new(move |_| {
            Ok(Capture {
                buffers: LazyBuffers::new(1024, size),
                writes: Arc::clone(&captured),
            }
            .boxed())
        }),
        register_shutdown: Arc::new(|_| Ok(())),
    };
    assert!(ConnectProxyConnector::default()
        .connect(&details, None::<()>)
        .unwrap()
        .is_some());
    let writes = writes.lock().unwrap();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0], b"CONNECT maven.cnb.cool:443 HTTP/1.1\r\nHost: maven.cnb.cool:443\r\nUser-Agent: JchTools-AppUpdate/1\r\nProxy-Connection: Keep-Alive\r\n\r\n");
}
