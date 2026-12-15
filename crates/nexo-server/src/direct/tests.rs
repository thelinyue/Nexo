use super::*;
use serde_json::json;

pub(crate) fn fixture() -> (AppState, String) {
    let (state, _) = crate::tests::domain_fixture();
    let domain = Uuid::new_v4().to_string();
    let db = state.db.lock().unwrap();
    db.execute("INSERT INTO devices(id,tenant_id,name,status,created_at,updated_at) VALUES('agent','default','NAS','online',0,0),('other','default','other','online',0,0)",[]).unwrap();
    db.execute("INSERT INTO public_domains(id,tenant_id,domain,https_enabled,created_at,updated_at) VALUES(?1,'default','direct.test',1,0,0)",[&domain]).unwrap();
    db.execute("INSERT INTO domain_settings(domain_id,certificate_mode,verified,verification_token) VALUES(?1,'cloudflare_dns',1,'proof')",[&domain]).unwrap();
    let file = crate::domains::write_credential(
        &state
            .domain_runtime
            .supervisor
            .config()
            .cloudflare_token_root,
        &domain,
        "test-token",
    )
    .unwrap();
    db.execute(
        "UPDATE domain_settings SET credential_file=?1 WHERE domain_id=?2",
        params![file, domain],
    )
    .unwrap();
    db.execute("INSERT INTO tunnels(id,tenant_id,device_id,name,protocol,local_address,local_port,hostname,public_domain_id,https_port,ipv6_direct_enabled,created_at,updated_at) VALUES('media','default','agent','媒体','https','127.0.0.1',8096,'emby',?1,9443,1,0,0)",[&domain]).unwrap();
    drop(db);
    sync(&state, "agent", vec!["2001:4860::123".into()], vec![]).unwrap();
    (state, domain)
}

#[tokio::test]
async fn direct_failover_requires_fresh_samples_healthy_published_ipv4_and_quota() {
    let (mut state, domain) = fixture();
    let svc = service(&state, "agent", "media", 1).unwrap();
    let now = unix_now();
    let record = |offset, error| {
        dns::record_probe(
            &state.db.lock().unwrap(),
            "agent",
            &svc,
            error,
            now + offset,
        )
        .unwrap()
    };
    let held = || {
        state
            .db
            .lock()
            .unwrap()
            .query_row("SELECT probe_fallback FROM direct_services", [], |r| {
                r.get::<_, bool>(0)
            })
            .unwrap()
    };
    {
        let db = state.db.lock().unwrap();
        db.execute("INSERT INTO direct_services(service_id,revision,ready,reported_at) VALUES('media',1,1,?1)",[now]).unwrap();
        db.execute("INSERT INTO direct_certificates(service_id,device_id,hostname,csr,expires_at) VALUES('media','agent','emby.direct.test','test',?1)",[now+3600]).unwrap();
        db.execute("INSERT INTO tunnel_applied_states(tunnel_id,revision,status,updated_at) VALUES('media',1,'ready',?1)",[now]).unwrap();
        db.execute("INSERT INTO relay_service_health(node_id,service_id,revision,healthy,checked_at) VALUES('local','media',1,1,?1)",[now]).unwrap();
        db.execute("INSERT INTO relay_public_health(node_id,service_id,revision,healthy,checked_at,probe_kind,address) VALUES('local','media',1,1,?1,'https','192.0.2.10')",[now]).unwrap();
        db.execute("INSERT INTO relay_dns_records VALUES('media',?1,'emby.direct.test','192.0.2.10',NULL,'{}')",[domain]).unwrap();
        db.execute("INSERT INTO traffic_quota_limits VALUES('default',1)", [])
            .unwrap();
    }
    for offset in [-60, -59, -30] {
        record(offset, Some("timeout"));
    }
    assert!(!held());
    record(0, Some("timeout"));
    assert!(held());
    Arc::make_mut(&mut state.config).direct.probe_enabled = true;
    assert!(!dns::fallback_ready(&state, &svc, "").await.unwrap());
    Arc::make_mut(&mut state.config).direct.probe_failover = true;
    assert!(dns::fallback_ready(&state, &svc, "").await.unwrap());
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE relay_public_health SET healthy=0", [])
        .unwrap();
    assert!(!dns::fallback_ready(&state, &svc, "").await.unwrap());
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE relay_public_health SET healthy=1", [])
        .unwrap();
    let quota = state.tunnel_runtime.quotas.get(&state, "default").unwrap();
    let token = quota.connection().unwrap();
    assert_eq!(quota.datagram(1, &token, || 1), Some(1));
    assert!(!dns::fallback_ready(&state, &svc, "").await.unwrap());
    record(30, None);
    assert!(held());
    record(60, None);
    assert!(!held());
    state
        .db
        .lock()
        .unwrap()
        .execute(
            "UPDATE direct_agents SET selected_address='2001:4860::456'",
            [],
        )
        .unwrap();
    for offset in [90, 120, 150] {
        record(offset, Some("stale"));
    }
    assert!(!held());
    let db = state.db.lock().unwrap();
    assert_eq!(
        db.query_row("SELECT probe_status FROM direct_services", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "verified"
    );
    db.execute("UPDATE direct_services SET ready=0", [])
        .unwrap();
    assert!(db
        .query_row(
            "SELECT probed_at IS NULL AND probe_streak=0 FROM direct_services",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
}

#[tokio::test]
async fn analytics_sync_and_replay_follow_authenticated_device_ownership() {
    let (state, _) = fixture();
    let batch = || nexo_core::telemetry::Batch {
        events: vec![nexo_core::telemetry::Event {
            id: Uuid::new_v4().simple().to_string(),
            service: "media".into(),
            at: unix_now(),
            kind: "request".into(),
            protocol: "https".into(),
            status: 206,
            path: "/video?token=private".into(),
            to_public: 3,
            ..Default::default()
        }],
        dropped: 0,
    };
    let first = batch();
    let response = handle(
        &state,
        "agent",
        Request::Sync {
            addresses: vec!["2001:4860::123".into()],
            reports: vec![],
            analytics: Some(first.clone()),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        response,
        DirectResponse::Services {
            analytics_supported: true,
            ..
        }
    ));
    let response = handle(
        &state,
        "agent",
        Request::Analytics {
            batch: first.clone(),
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(response, DirectResponse::AnalyticsAck { id: Some(id) } if id == first.events[0].id)
    );
    // 使用新主键测试越权，不能让主键去重掩盖设备归属校验缺失。
    handle(&state, "other", Request::Analytics { batch: batch() })
        .await
        .unwrap();
    state
        .db
        .lock()
        .unwrap()
        .execute(
            "UPDATE tunnels SET ipv6_direct_enabled=0 WHERE id='media'",
            [],
        )
        .unwrap();
    handle(&state, "agent", Request::Analytics { batch: batch() })
        .await
        .unwrap();
    let db = state.db.lock().unwrap();
    let (count, node, payload): (i64, String, String) = db
        .query_row(
            "SELECT COUNT(*),MIN(node_id),MIN(payload) FROM analytics_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(node, "direct:agent");
    assert!(!payload.contains("private"));
    assert_eq!(
        db.query_row("SELECT SUM(requests) FROM analytics_hours", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn ipv6_candidates_exclude_nonpublic_and_automatically_select_multiple_addresses() {
    for ip in [
        "::",
        "::1",
        "fe80::1",
        "fd00::1",
        "ff02::1",
        "2001:db8::1",
        "::ffff:8.8.8.8",
        "1.2.3.4",
    ] {
        assert!(!public_address(ip), "{ip}");
    }
    let (state, _) = fixture();
    // 首次上报多个地址时自动选取；无效地址和重复项不参与选择。
    state
        .db
        .lock()
        .unwrap()
        .execute("DELETE FROM direct_agents", [])
        .unwrap();
    sync(
        &state,
        "agent",
        vec![
            "2400:3200::1".into(),
            "::1".into(),
            "2001:4860::123".into(),
            "2001:4860::123".into(),
        ],
        vec![],
    )
    .unwrap();
    assert_eq!(
        service(&state, "agent", "media", 1).unwrap().ipv6,
        "2001:4860::123"
    );
    sync(
        &state,
        "agent",
        vec!["2001:4860::124".into(), "2400:3200::1".into()],
        vec![],
    )
    .unwrap();
    assert_eq!(
        service(&state, "agent", "media", 1).unwrap().ipv6,
        "2001:4860::124"
    );
    sync(&state, "agent", vec!["2400:3200::1".into()], vec![]).unwrap();
    assert_eq!(
        service(&state, "agent", "media", 1).unwrap().ipv6,
        "2400:3200::1"
    );
    // 候选增多或顺序改变时保留有效旧地址，避免不必要的监听和 DNS 切换。
    for candidates in [
        vec!["2001:4860::124".into(), "2400:3200::1".into()],
        vec!["2400:3200::1".into(), "2001:4860::124".into()],
    ] {
        sync(&state, "agent", candidates, vec![]).unwrap();
        assert_eq!(
            service(&state, "agent", "media", 1).unwrap().ipv6,
            "2400:3200::1"
        );
    }
    sync(&state, "agent", vec!["fe80::1".into()], vec![]).unwrap();
    assert!(service(&state, "agent", "media", 1).is_err());
    // 公网地址恢复后无需人工重新选择。
    sync(
        &state,
        "agent",
        vec!["2400:3200::2".into(), "2400:3200::3".into()],
        vec![],
    )
    .unwrap();
    assert_eq!(
        service(&state, "agent", "media", 1).unwrap().ipv6,
        "2400:3200::2"
    );
}

#[tokio::test]
async fn authority_device_revision_and_csr_boundaries_fail_closed() {
    let (state, _) = fixture();
    assert!(service(&state, "other", "media", 1).is_err());
    assert!(service(&state, "agent", "media", 2).is_err());
    let svc = service(&state, "agent", "media", 1).unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    for names in [
        vec!["other.direct.test"],
        vec!["emby.direct.test", "other.direct.test"],
        vec!["*.direct.test"],
    ] {
        let csr =
            rcgen::CertificateParams::new(names.into_iter().map(str::to_owned).collect::<Vec<_>>())
                .unwrap()
                .serialize_request(&key)
                .unwrap()
                .pem()
                .unwrap();
        assert!(certificates::request(&state, "agent", &svc, csr)
            .await
            .is_err());
    }
    let request = |authority: &str| Request::Access {
        service_id: "media".into(),
        revision: 1,
        path: "/check".into(),
        headers: vec![
            ("x-nexo-access-authority".into(), authority.into()),
            ("x-nexo-access-method".into(), "GET".into()),
        ],
        body: vec![],
    };
    let DirectResponse::Access { status, .. } =
        handle(&state, "agent", request("emby.direct.test:9443"))
            .await
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(status, 204);
    let DirectResponse::Access { status, .. } =
        handle(&state, "agent", request("emby.direct.test:443"))
            .await
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(status, 400);
    assert!(handle(&state, "other", request("emby.direct.test:9443"))
        .await
        .is_err());
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE tenants SET enabled=0 WHERE id='default'", [])
        .unwrap();
    assert!(handle(&state, "agent", request("emby.direct.test:9443"))
        .await
        .is_err());
}

#[tokio::test]
async fn csr_common_name_is_checked_before_persisting_or_issuing() {
    let (state, _) = fixture();
    let svc = service(&state, "agent", "media", 1).unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    for name in [
        "rcgen self signed cert",
        "other.direct.test",
        "*.direct.test",
    ] {
        let mut params = rcgen::CertificateParams::new(vec![svc.hostname.clone()]).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let csr = params.serialize_request(&key).unwrap().pem().unwrap();
        let error = certificates::request(&state, "agent", &svc, csr)
            .await
            .err()
            .expect("非法 CN 必须拒绝");
        assert!(error.to_string().contains("Common Name"));
    }
    let count: i64 = state
        .db
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM direct_certificates", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
    // 已有任务占位，验证合法 CN/SAN 入库时不访问公网 ACME。
    state
        .tunnel_runtime
        .direct
        .jobs
        .lock()
        .await
        .insert("media".into());
    for name in [None, Some(svc.hostname.as_str())] {
        let mut params = rcgen::CertificateParams::new(vec![svc.hostname.clone()]).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        if let Some(name) = name {
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, name);
        }
        let csr = params.serialize_request(&key).unwrap().pem().unwrap();
        assert!(certificates::request(&state, "agent", &svc, csr)
            .await
            .is_ok());
    }
}

#[test]
fn old_ready_report_cannot_publish_changed_address_or_revision() {
    let (state, _) = fixture();
    let report = |address: &str, revision| Report {
        address: address.into(),
        service_id: "media".into(),
        revision,
        ready: true,
        error: None,
    };
    sync(
        &state,
        "agent",
        vec!["2001:4860::124".into(), "2400:3200::1".into()],
        vec![report("2001:4860::123", 1)],
    )
    .unwrap();
    assert_eq!(status(&state.db.lock().unwrap(), "media")["ready"], false);
    sync(
        &state,
        "agent",
        vec!["2001:4860::124".into()],
        vec![report("2001:4860::124", 1)],
    )
    .unwrap();
    assert_eq!(status(&state.db.lock().unwrap(), "media")["ready"], true);
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE tunnels SET apply_revision=2 WHERE id='media'", [])
        .unwrap();
    sync(
        &state,
        "agent",
        vec!["2001:4860::124".into()],
        vec![report("2001:4860::124", 1)],
    )
    .unwrap();
    assert_eq!(status(&state.db.lock().unwrap(), "media")["ready"], false);
    assert_eq!(
        status(&state.db.lock().unwrap(), "media")["public_reachability"],
        "unverified"
    );
}

#[tokio::test]
async fn direct_login_shares_existing_service_session_and_revocation() {
    let _guard = crate::auth::PASSWORD_TEST_LOCK.lock().await;
    let (state, _) = fixture();
    let hash = auth::hash_password("pass!").unwrap();
    state
        .db
        .lock()
        .unwrap()
        .execute(
            "UPDATE tunnels SET access_mode='password',access_password_hash=?1 WHERE id='media'",
            [hash],
        )
        .unwrap();
    let svc = service(&state, "agent", "media", 1).unwrap();
    let headers = vec![
        (
            "x-nexo-access-authority".into(),
            "emby.direct.test:9443".into(),
        ),
        ("origin".into(), "https://emby.direct.test:9443".into()),
        ("x-nexo-access-ip".into(), "2001:4860::5".into()),
        ("x-nexo-access-method".into(), "POST".into()),
    ];
    let response = crate::service_access::direct_request(
        &state,
        &svc,
        "/.nexo-access/login".into(),
        headers.clone(),
        serde_json::to_vec(&json!({"password":"pass!","return_to":"/videos"})).unwrap(),
    )
    .await
    .unwrap();
    let DirectResponse::Access {
        status,
        headers: login,
        ..
    } = response
    else {
        panic!()
    };
    assert_eq!(status, 200);
    let cookie = login
        .iter()
        .find(|(k, _)| k == "set-cookie")
        .unwrap()
        .1
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let mut headers = headers;
    headers.push(("cookie".into(), cookie));
    let DirectResponse::Access { status, .. } = crate::service_access::direct_request(
        &state,
        &svc,
        "/check".into(),
        headers.clone(),
        vec![],
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert_eq!(status, 204);
    // 真实本机认证 HTTP 接口读取同一会话，证明切换转发路径不需要再次登录。
    let access = crate::service_access::Runtime::start(&state).await.unwrap();
    let mut request = nexo_core::http_client_builder()
        .build()
        .unwrap()
        .get(format!("http://{}/check", access.address));
    for (k, v) in &headers {
        request = request.header(k, v);
    }
    let response = request
        .header("x-nexo-access-service", "media")
        .header("x-nexo-access-host", "emby.direct.test")
        .header("x-nexo-access-proto", "https")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    state
        .db
        .lock()
        .unwrap()
        .execute("UPDATE tunnels SET https_port=8443 WHERE id='media'", [])
        .unwrap();
    assert_eq!(
        state
            .db
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM service_access_sessions", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}
