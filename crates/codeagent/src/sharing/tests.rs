use super::{settings, test_local, Config};

// CS-14：模拟旧版自建列表及绕过 GUI 的本地保存。
#[test]
fn cs14_non_center_cannot_publish_a_private_catalog() {
    let root = tempfile::tempdir().unwrap();
    let db = settings::open(root.path()).unwrap();
    db.execute(
        "INSERT INTO settings VALUES('config',?1)",
        [r#"{"models":["private"],"model":"private","capacity":7,"sharing":false,"daily_limit":null}"#],
    )
    .unwrap();
    let forged = Config {
        models: vec!["injected".into()],
        model: "injected".into(),
        selected_model: "injected".into(),
        capacity: 7,
        ..Config::default()
    };
    assert!(
        settings::apply(&db, &forged, settings::Section::All, false).is_err(),
        "普通节点越权保存目录"
    );
    let local = settings::stored_for(&db, false).unwrap();
    assert!(local.models.is_empty() && local.model.is_empty());
    assert_eq!(local.capacity, 7);
}

#[test]
fn cs01_cs10_cs14_settings_keep_fixed_center_and_independent_model_selection() {
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    c.execute(
        "INSERT INTO settings VALUES('acp_http_config','not a sharing configuration')",
        [],
    )
    .unwrap();
    let initial = settings::stored_for(&c, true).unwrap();
    assert!(!initial.sharing);
    assert_eq!(initial.capacity, 3);
    assert_eq!(initial.base_url(), "http://10.242.201.214:8317/v1");
    assert_eq!(initial.model, "deepseek-v4.1-flash-1017");
    let mut cfg = Config {
        models: vec![" A ".into(), "a".into()],
        model: " a ".into(),
        selected_model: " A ".into(),
        ..initial.clone()
    };
    cfg.validate().unwrap();
    settings::apply(&c, &cfg, settings::Section::All, true).unwrap();
    assert_eq!(
        settings::stored_for(&c, true).unwrap().base_url(),
        "http://10.242.201.214:8317/v1"
    );
    assert_eq!(settings::stored_for(&c, true).unwrap().model, "a");
    assert_eq!(settings::stored_for(&c, true).unwrap().selected_model, "A");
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
    assert_eq!(settings::stored_for(&c, true).unwrap(), cfg);
    settings::apply(&c, &initial, settings::Section::All, true).unwrap();
    assert_eq!(settings::stored_for(&c, true).unwrap(), initial);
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
fn cs05_cs08_cs10_upgrade_ignores_old_address_and_preserves_node_and_settings() {
    for (old, capacity) in [
        (
            r#"{"host":"office.example.test","port":9200,"certificate":"missing.pem","private_key":"missing.key",
                "models":["m1","m2"],"model":"m2","sharing":true,"daily_limit":1234}"#,
            3,
        ),
        (
            r#"{"host":"office.example.test","port":9200,"certificate":"missing.pem","private_key":"missing.key",
                "models":["m1","m2"],"model":"m2","sharing":true,"capacity":2,"daily_limit":1234}"#,
            2,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let c = settings::open(root.path()).unwrap();
        let id = settings::node_id(&c).unwrap();
        c.execute_batch(
            "CREATE TABLE node_keys(id TEXT PRIMARY KEY, digest BLOB NOT NULL);
                         INSERT INTO settings VALUES('registration',X'01');",
        )
        .unwrap();
        c.execute("INSERT INTO settings VALUES('config',?1)", [old])
            .unwrap();
        settings::initialize(&c).unwrap();

        let migrated = settings::stored_for(&c, true).unwrap();
        assert_eq!(
            migrated,
            Config {
                models: vec!["m1".into(), "m2".into()],
                model: "m2".into(),
                selected_model: "m2".into(),
                sharing: true,
                capacity,
                daily_limit: Some(1234),
            }
        );
        assert_eq!(settings::node_id(&c).unwrap(), id);
        assert_eq!(migrated.base_url(), "http://10.242.201.214:8317/v1");
    }
}

#[test]
fn cs14_catalog_lifetime_selection_and_stale_health_response() {
    use super::{settings::Section, Catalog};
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    let mut cfg = Config {
        model: "A".into(),
        models: vec!["A".into(), "B".into()],
        selected_model: "B".into(),
        ..Config::default()
    };
    settings::apply(&c, &cfg, Section::All, true).unwrap();
    let original = Catalog::default().updated(&cfg);
    assert!(settings::stored_for(&c, false).unwrap().models.is_empty());
    settings::cache(&c, &original, true).unwrap();
    assert_eq!(settings::ws_revision(&c), 1);
    cfg.models.reverse();
    cfg.models.push("C".into());
    let added = original.updated(&cfg);
    assert_eq!(added.versions["A"], original.versions["A"]);
    assert_eq!(added.versions["B"], original.versions["B"]);
    settings::cache(&c, &added, false).unwrap();
    assert_eq!(settings::stored_for(&c, false).unwrap().selected_model, "B");
    // 较早的 WS 帧晚于健康查询到达，不能回滚新增项，也不是坏帧。
    assert_eq!(
        settings::cache(&c, &original, true).unwrap(),
        settings::Cache::Stale
    );
    let mut conflicting = added.clone();
    conflicting.model = "B".into();
    assert!(settings::cache(&c, &conflicting, true).is_err());
    assert_eq!(settings::ws_revision(&c), 1);
    assert_eq!(
        settings::stored_for(&c, false).unwrap().models,
        added.models
    );
    cfg.models.remove(0);
    let removed = added.updated(&cfg);
    settings::cache(&c, &removed, true).unwrap();
    assert!(settings::cache(&c, &original, false).is_err());
    let local = settings::stored_for(&c, false).unwrap();
    assert_eq!(local.selected_model, "A");
    assert!(settings::changed(&c));
    let mut obsolete = local.clone();
    obsolete.selected_model = "B".into();
    assert_eq!(
        settings::apply(&c, &obsolete, Section::Selection, false).unwrap_err(),
        "所选模型已从中心目录移除，请重新选择"
    );
    assert_eq!(settings::stored_for(&c, false).unwrap(), local);
    cfg.models.push("B".into());
    let restored = removed.updated(&cfg);
    assert_ne!(restored.versions["B"], original.versions["B"]);
    settings::cache(&c, &restored, true).unwrap();
    let mut stale = local;
    stale.capacity = 8;
    let (saved, _) = settings::apply(&c, &stale, Section::Preferences, false).unwrap();
    assert_eq!(saved.models, cfg.models);
    assert_eq!(saved.capacity, 8);
    assert_eq!(saved.selected_model, "A");
    assert_eq!(
        settings::stored_for(&c, true).unwrap().models,
        original.models
    );
    assert!(settings::apply(&c, &saved, Section::Catalog, false).is_err());
    let mut invalid = restored;
    invalid.versions.clear();
    assert!(settings::cache(&c, &invalid, true).is_err());
    assert_eq!(settings::stored_for(&c, false).unwrap(), saved);
}

#[test]
fn cs18_missing_local_credentials_do_not_probe_the_gateway() {
    assert!(test_local(&Config::default())
        .unwrap_err()
        .contains("缺少本机"));
}

#[test]
fn fault_classification_covers_status_messages_and_retry() {
    use super::{transport::ConnectFault, Fault};
    let cases = [
        (Fault::Invalid, 400),
        (Fault::UnknownModel, 404),
        (Fault::UpstreamNotFound, 404),
        (Fault::Forbidden, 403),
        (Fault::Auth, 503),
        (Fault::Quota(Some(30)), 429),
        (Fault::Rate(None), 429),
        (Fault::Limited, 429),
        (Fault::Busy, 503),
        (Fault::Offline, 503),
        (Fault::Gateway(ConnectFault::Dns), 503),
        (Fault::Timeout, 503),
        (Fault::Deadline, 504),
        (Fault::Cancelled, 503),
        (Fault::Broken, 503),
        (Fault::NoCredential, 503),
        (Fault::RefreshFailed, 503),
    ];
    for (fault, status) in cases {
        assert_eq!(fault.status(), status, "{fault:?}");
        assert!(!fault.message().is_empty(), "{fault:?}");
    }
    assert_eq!(Fault::Quota(Some(30)).retry_after(), Some(30));
    assert_eq!(Fault::Rate(Some(7)).retry_after(), Some(7));
    assert_eq!(Fault::Rate(None).retry_after(), None);
    assert_eq!(Fault::Offline.retry_after(), None);
    assert_eq!(
        Fault::Gateway(ConnectFault::TcpTimeout).message(),
        "上游网关 TCP 连接超时"
    );
}

#[test]
fn catalog_update_preserves_versions_and_validate_rejects_damage() {
    use super::{Catalog, Uuid};
    use std::collections::HashMap;
    let mut cfg = Config::default();
    cfg.models = vec!["A".into(), "B".into()];
    cfg.model = "A".into();
    let first = Catalog::default().updated(&cfg);
    assert!(first.serial > 0);
    assert!(first.validate().is_ok());

    let mut next_cfg = cfg.clone();
    next_cfg.models = vec!["B".into(), "C".into()];
    next_cfg.model = "C".into();
    let second = first.updated(&next_cfg);
    assert!(second.serial > first.serial);
    assert_eq!(second.versions["B"], first.versions["B"]);
    assert!(!second.versions.contains_key("A"));
    assert!(second.versions.contains_key("C"));
    assert!(second.validate().is_ok());

    let mut damaged = second.clone();
    damaged.serial = 0;
    assert!(damaged.validate().is_err());
    let mut damaged = second.clone();
    damaged.versions.remove("B");
    assert!(damaged.validate().is_err());
    let mut damaged = second;
    damaged.versions.insert("B".into(), Uuid::nil());
    assert!(damaged.validate().is_err());
    let mut damaged = Catalog {
        serial: 1,
        models: vec!["A".into()],
        model: "missing".into(),
        versions: HashMap::from([("A".into(), Uuid::new_v4())]),
    };
    assert!(damaged.validate().is_err());
    damaged.model = "A".into();
    damaged.versions.insert("extra".into(), Uuid::new_v4());
    assert!(damaged.validate().is_err());
}

#[test]
fn day_code_is_a_yyyymmdd_number() {
    let value = super::day();
    let text = value.to_string();
    assert_eq!(text.len(), 8);
    let month: u32 = text[4..6].parse().unwrap();
    let day_of_month: u32 = text[6..8].parse().unwrap();
    assert!((1..=12).contains(&month));
    assert!((1..=31).contains(&day_of_month));
}
