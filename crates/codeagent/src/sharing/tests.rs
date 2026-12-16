use super::{settings, test_local, transport, Config};

#[test]
fn cs01_cs10_cs14_settings_keep_fixed_center_and_independent_model_selection() {
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    c.execute(
        "INSERT INTO settings VALUES('acp_http_config','not a sharing configuration')",
        [],
    )
    .unwrap();
    let initial = settings::stored(&c).unwrap();
    assert!(!initial.sharing);
    assert_eq!(initial.base_url(), "http://10.242.201.214:8317/v1");
    assert_eq!(initial.model, "deepseek-v4.1-flash-1017");
    let mut cfg = Config {
        models: vec![" A ".into(), "a".into()],
        model: " a ".into(),
        selected_model: " A ".into(),
        ..initial.clone()
    };
    cfg.validate().unwrap();
    settings::persist(&c, &cfg).unwrap();
    assert_eq!(
        settings::stored(&c).unwrap().base_url(),
        "http://10.242.201.214:8317/v1"
    );
    assert_eq!(settings::stored(&c).unwrap().model, "a");
    assert_eq!(settings::stored(&c).unwrap().selected_model, "A");
    let mut deleted = cfg.clone();
    deleted.models.remove(0);
    deleted.validate().unwrap();
    assert_eq!(deleted.selected_model, "a");
    for models in [
        vec![],
        vec!["other"],
        vec!["a", " a"],
        vec!["a", ""],
        vec!["a", "a\tb"],
    ] {
        let mut bad = cfg.clone();
        bad.models = models.into_iter().map(str::to_string).collect();
        assert!(bad.validate().is_err());
    }
    let mut invalid = cfg.clone();
    invalid.daily_limit = Some(0);
    assert!(invalid.validate().is_err());
    assert_eq!(settings::stored(&c).unwrap(), cfg);
    settings::persist(&c, &initial).unwrap();
    assert_eq!(settings::stored(&c).unwrap(), initial);
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM settings WHERE k='acp_http_config'",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn cs08_cs10_upgrade_ignores_old_address_and_preserves_node_and_settings() {
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    let id = settings::node_id(&c).unwrap();
    let cfg = Config {
        models: vec!["m1".into(), "m2".into()],
        model: "m2".into(),
        selected_model: "m2".into(),
        sharing: true,
        capacity: 5,
        daily_limit: Some(1234),
    };
    let mut old = serde_json::to_value(&cfg).unwrap();
    old.as_object_mut().unwrap().remove("selected_model");
    old["host"] = "office.example.test".into();
    old["port"] = 9200.into();
    old["certificate"] = "missing.pem".into();
    old["private_key"] = "missing.key".into();
    c.execute_batch(
        "CREATE TABLE node_keys(id TEXT PRIMARY KEY, digest BLOB NOT NULL);
                     INSERT INTO settings VALUES('registration',X'01');",
    )
    .unwrap();
    c.execute(
        "INSERT INTO settings VALUES('config',?1)",
        [old.to_string()],
    )
    .unwrap();
    settings::initialize(&c).unwrap();
    assert_eq!(settings::stored(&c).unwrap(), cfg);
    assert_eq!(settings::node_id(&c).unwrap(), id);
    assert_eq!(
        settings::stored(&c).unwrap().base_url(),
        "http://10.242.201.214:8317/v1"
    );
}

#[test]
fn cs10_address_probe_checks_local_ownership_not_port_availability() {
    use std::net::TcpListener;

    let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = occupied.local_addr().unwrap().port();
    assert_eq!(
        settings::local_target(("127.0.0.1", port)),
        Some(("127.0.0.1", port))
    );
    // TEST-NET-1 is not a local interface; the probe sends no packets.
    assert_eq!(settings::local_target(("192.0.2.1", port)), None);
}

#[test]
fn cs18_missing_local_credentials_do_not_probe_the_gateway() {
    assert!(test_local(&Config::default())
        .unwrap_err()
        .contains("缺少本机"));
}

#[test]
fn cs01_cancel_stalled_tls_handshake_without_waiting_for_upstream() {
    use std::{
        net::TcpListener,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            transport::https("127.0.0.1", port, Duration::from_secs(5), &|| {
                cancel.load(Ordering::Acquire)
            })
        });
        let (_socket, _) = listener.accept().unwrap();
        cancel.store(true, Ordering::Release);
        assert!(matches!(
            worker.join().unwrap(),
            Err(super::Fault::Cancelled)
        ));
    });
}
