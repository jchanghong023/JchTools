use super::*;
use crate::sharing::Fault;
use std::cell::Cell;

fn running(pid: Option<u32>) -> Result<Status, String> {
    Ok(Status { running: true, pid, ..Status::default() })
}

#[test]
fn initialization_drops_old_controls_and_monitor_but_preserves_preferences_and_node() {
    let root = tempfile::tempdir().unwrap();
    let c = open_local(&root.path().join("fresh")).unwrap();
    let old = initialize(&c).unwrap();
    let status = || running(Some(std::process::id()));
    let id = node_id(&c).unwrap();
    put(&c, "config", r#"{"models":["old"],"model":"old","capacity":9,"daily_limit":8,"sharing":true,"certificate":"obsolete","private_key":"obsolete"}"#).unwrap();
    put(&c, "registration", "obsolete").unwrap();
    publish(&c, Monitor { node_status: "old".into(), ..Monitor::default() }).unwrap();
    c.execute("INSERT INTO controls(instance,action,expires) VALUES(?1,?2,unixepoch()+10)", params![old, r#""RecheckAddress""#]).unwrap();
    c.execute_batch("CREATE TABLE node_keys (obsolete TEXT)").unwrap();

    let current = initialize(&c).unwrap();
    assert_ne!(current, old);
    assert_eq!(live_instance(&c, status().unwrap().pid).unwrap(), current);
    assert!(live_instance(&c, None).is_err());
    assert!(pending(&c, &old).unwrap().is_none());
    assert!(pending(&c, &current).unwrap().is_none());
    assert_eq!(node_id(&c).unwrap(), id);
    let config = load_from(open(&root.path().join("fresh")).unwrap(), |c| stored_for(c, true)).unwrap();
    assert_eq!((config.model.as_str(), config.capacity, config.daily_limit, config.sharing), ("old", 9, Some(8), true));
    let raw = get::<String>(&c, "config").unwrap().unwrap();
    assert!(!raw.contains("obsolete"));
    assert!(get::<String>(&c, "registration").unwrap().is_none());
    assert!(!c.table_exists(None, "node_keys").unwrap());
    assert_eq!(monitor_with(false, status, || open(&root.path().join("fresh")), || 0).err().as_deref(), Some("正在读取共享状态"));
}

#[test]
fn monitor_rejects_stale_or_wrong_instance_snapshots() {
    let root = tempfile::tempdir().unwrap();
    let open = || open(root.path());
    let c = open().unwrap();
    put(&c, "instance", "42:first").unwrap();
    let snapshot = Monitor { node_status: "正在连接中心".into(), today: 23, ..Monitor::default() };
    put(&c, "monitor", serde_json::to_string(&(100, &snapshot)).unwrap()).unwrap();
    let read = |pid, now| monitor_with(false, || running(pid), open, || now);
    let snapshot = read(Some(42), 105).unwrap();
    assert_eq!((snapshot.node_status.as_str(), snapshot.today), ("正在连接中心", 23));
    assert_eq!(read(Some(42), 106).err().as_deref(), Some("共享后台状态已过期"));
    assert_eq!(read(Some(43), 104).err().as_deref(), Some("共享后台尚未就绪"));
    assert_eq!(monitor_with(false, || Ok(Status::default()), open, || 0).err().as_deref(), Some("共享后台未运行"));
}

#[test]
fn controls_wait_for_the_bound_instance_and_remove_acknowledged_results() {
    let root = tempfile::tempdir().unwrap();
    let c = open(root.path()).unwrap();
    let old = initialize(&c).unwrap();
    let instance = initialize(&c).unwrap();
    let now = Instant::now();
    let request = Uuid::new_v4();
    let action = Control::Probe("demo".into(), request);
    let result = send_with(&c, &instance, &action, false, || now, |_| {
        assert!(pending(&c, &old).unwrap().is_none());
        let (id, action) = pending(&c, &instance).unwrap().unwrap();
        assert!(matches!(action, Control::Probe(model, key) if model == "demo" && key == request));
        claim_probe(&c, id).unwrap();
        assert!(pending(&c, &instance).unwrap().is_none());
        respond(&c, id, "模型不可用").unwrap();
    });
    assert_eq!(result.unwrap_err(), "模型不可用");
    let remains = c.query_row("SELECT COUNT(*) FROM controls", [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(remains, 0);

    let next = Control::RecheckAddress;
    send_with(&c, &instance, &next, false, || now, |_| {
        let (id, action) = pending(&c, &instance).unwrap().unwrap();
        assert!(matches!(action, Control::RecheckAddress));
        respond(&c, id, "").unwrap();
    }).unwrap();
    let denied = send_with(&c, &instance, &next, true, Instant::now, |_| panic!("退出时不受理"));
    assert_eq!(denied.unwrap_err(), "应用正在退出，暂不受理共享操作");
    assert!(pending(&c, &instance).unwrap().is_none());
}

#[test]
fn restart_drops_old_request_and_probe_gets_a_longer_acknowledgment_window() {
    let root = tempfile::tempdir().unwrap();
    let c = open(root.path()).unwrap();
    let instance = initialize(&c).unwrap();
    let start = Instant::now();
    let now = Cell::new(start);
    let timeout = "共享后台未确认操作，请检查运行状态";
    let update = Control::RecheckAddress;
    let err = send_with(&c, &instance, &update, false, || now.get(), |_| {
        now.set(start + Duration::from_secs(11));
    }).unwrap_err();
    assert_eq!(err, timeout);
    let instance = initialize(&c).unwrap();
    now.set(start);
    let probe = Control::Probe("demo".into(), Uuid::new_v4());
    let claimed = Cell::new(None);
    send_with(&c, &instance, &probe, false, || now.get(), |_| {
        if let Some(id) = claimed.get() {
            respond(&c, id, "").unwrap();
        } else {
            let (id, _) = pending(&c, &instance).unwrap().unwrap();
            claim_probe(&c, id).unwrap();
            claimed.set(Some(id));
            now.set(start + Duration::from_secs(900));
        }
    }).unwrap();
    now.set(start);
    assert_eq!(send_with(&c, &instance, &probe, false, || now.get(), |_| {
        assert_eq!(now.get(), start);
        now.set(start + Duration::from_secs(11));
    }).unwrap_err(), timeout);
    assert_eq!(send_with(&c, &instance, &update, false, || start, |_| {
        initialize(&c).unwrap();
    }).unwrap_err(), timeout);
}

 #[test]
 fn enabling_sharing_never_commits_when_the_service_is_stopped() {
     let root = tempfile::tempdir().unwrap();
     let candidate = Config { sharing: true, ..Config::default() };
     for section in [Section::Preferences, Section::All] {
         let result = update_with(
             &candidate,
             section,
             false,
             || open(root.path()),
             || Ok(Status::default()),
             || true,
             |_, _, _| panic!("没有后台实例不能投递"),
         );
         assert!(result.is_err(), "未受理的共享开启不能报告成功");
         assert!(!stored_for(&open(root.path()).unwrap(), true).unwrap().sharing);
     }
 }

#[test]
fn updates_apply_locally_only_without_a_running_service() {
    let root = tempfile::tempdir().unwrap();
    let open = || open(root.path());
    let config = Config { capacity: 8, daily_limit: Some(50), ..Config::default() };
    let stopped = || Ok(Status::default());
    let no_delivery = |_: &Connection, _: &str, _: &Control| panic!("没有待确认的后台操作");
    let reject = update_with(&config, Section::Preferences, true, open, stopped, || false, no_delivery);
    assert_eq!(reject.unwrap_err(), "应用正在退出，暂不受理共享设置更新");
    assert!(get::<String>(&open().unwrap(), "config").unwrap().is_none());

    update_with(&config, Section::Preferences, false, open, stopped, || false, no_delivery).unwrap();
    let stored = load_from(open().unwrap(), |c| stored_for(c, false)).unwrap();
    assert_eq!((stored.capacity, stored.daily_limit, stored.models.is_empty()), (8, Some(50), true));
    let c = open().unwrap();
    let next = Config { capacity: 16, ..config };
    let service = || running(Some(std::process::id()));
    assert_eq!(update_with(&next, Section::Preferences, false, open, service, || false, no_delivery).unwrap_err(), "共享后台尚未就绪");
    initialize(&c).unwrap();
    let deliver = |c: &Connection, instance: &str, action: &Control| {
        send_with(c, instance, action, false, Instant::now, |_| {
            let (id, action) = pending(c, instance).unwrap().unwrap();
            let Control::Update(config, section) = action else { panic!("必须投递设置更新"); };
            apply(c, &config, section, false).unwrap();
            respond(c, id, "").unwrap();
        })
    };
    update_with(&next, Section::Preferences, false, open, service, || false, deliver).unwrap();
    assert_eq!(load_from(open().unwrap(), |c| stored_for(c, false)).unwrap().capacity, 16);
}

#[test]
fn manual_test_propagates_failure_without_reissuing_after_a_backend_timeout() {
    let root = tempfile::tempdir().unwrap();
    let open = || open(root.path());
    let c = open().unwrap();
    initialize(&c).unwrap();
    let request = Uuid::new_v4();
    let result = manual_with("demo", request, || Ok(Status::default()), open, |_| Err(Fault::NoCredential), |_, _, _| panic!("后台未运行"));
    assert_eq!(result.unwrap_err(), Fault::NoCredential.message());
    let now = Cell::new(Instant::now());
    let result = manual_with("demo", request, || running(Some(std::process::id())), open, |_| panic!("不得在后台超时后重新探测"), |c, instance, action| {
        send_with(c, instance, action, false, || now.get(), |_| {
            let (id, action) = pending(c, instance).unwrap().unwrap();
            assert!(matches!(action, Control::Probe(model, key) if model == "demo" && key == request));
            claim_probe(c, id).unwrap();
            // 已领取但始终没有回执，跨过完整的模型请求和后台确认时限。
            now.set(now.get() + Duration::from_secs(918));
        })
    });
    assert_eq!(result.unwrap_err(), "共享后台未确认操作，请检查运行状态");
}

#[test]
fn center_start_rechecks_only_a_registered_current_instance() {
    let root = tempfile::tempdir().unwrap();
    let open = || open(root.path());
    let c = open().unwrap();
    let inactive = |_: &Connection, _: &str, _: &Control| panic!("未登记的实例不应收到复查");
    let neighbors = ["10.242.201.213", "10.242.201.215"];
    let non_center = target_if_local(target(), |host| {
        assert_eq!(host, "10.242.201.214");
        neighbors.contains(&host)
    });
    assert_eq!(non_center, None);
    start_local(non_center.is_some(), || panic!("非中心不启动服务"), open, inactive).unwrap();

    let addresses = [neighbors[0], "10.242.201.214", neighbors[1]];
    let center = target_if_local(target(), |host| {
        assert_eq!(host, "10.242.201.214");
        addresses.contains(&host)
    });
    assert_eq!(center, Some(("10.242.201.214", 8317)));
    let status = || running(Some(std::process::id()));
    start_local(center.is_some(), status, open, inactive).unwrap();
    initialize(&c).unwrap();
    let result = start_local(center.is_some(), status, open, |c, instance, action| {
        send_with(c, instance, action, false, Instant::now, |_| {
            let (id, action) = pending(c, instance).unwrap().unwrap();
            assert!(matches!(action, Control::RecheckAddress));
            respond(c, id, "地址复查失败").unwrap();
        })
    });
    assert_eq!(result.unwrap_err(), "地址复查失败");
}

#[test]
fn invalid_model_and_quota_updates_preserve_existing_catalog_and_preferences() {
    let root = tempfile::tempdir().unwrap();
    let c = open(root.path()).unwrap();
    let original = Config {
        models: vec!["demo".into(), "test".into()],
        model: "demo".into(),
        selected_model: "test".into(),
        daily_limit: Some(i64::MAX as u64),
        capacity: 64,
        sharing: true,
    };
    apply(&c, &original, Section::All, true).unwrap();
    for bad in [
        Config { models: vec!["a".repeat(257), "demo".into()], ..original.clone() },
        Config { models: vec!["codeagent/demo".into(), "demo".into()], ..original.clone() },
        Config { models: (0..65).map(|i| format!("demo{i}")).collect(), ..original.clone() },
        Config { daily_limit: Some(i64::MAX as u64 + 1), ..original.clone() },
    ] {
        assert!(apply(&c, &bad, Section::All, true).is_err());
        assert_eq!(stored_for(&c, true).unwrap(), original);
    }
}

#[test]
fn invalid_persisted_identity_is_not_silently_replaced() {
    let root = tempfile::tempdir().unwrap();
    let c = open(root.path()).unwrap();
    put(&c, "uuid", "not-a-node-id").unwrap();
    assert_eq!(node_id(&c).unwrap_err(), "本机节点标识损坏");
    assert_eq!(get::<String>(&c, "uuid").unwrap().as_deref(), Some("not-a-node-id"));
}
