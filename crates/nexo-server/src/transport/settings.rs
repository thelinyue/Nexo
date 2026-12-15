//! 策略是设备的持久配置；实时状态只属于当前已认证的控制会话，断开、替换即丢弃。
use crate::*;
use nexo_protocol::transport::{Mode, Report, MAX_FLOWS, MAX_PATHS};
use serde_json::{json, Value};
use tokio::sync::watch;

pub(super) struct Live {
    pub mode: watch::Sender<Option<Mode>>,
    pub latest: watch::Receiver<Option<(i64, Report)>>,
}

pub(super) fn bounded(report: &Report) -> bool {
    report.links.len() <= MAX_PATHS
        && report.links.iter().map(|l| l.flows.len()).sum::<usize>() <= MAX_FLOWS
        && report.links.iter().all(|l| {
            l.tcp_lanes as usize <= nexo_tunnel::lanes::MAX
                && l.node_id.len() <= 128
                && l.flows.iter().all(|f| f.service_id.len() <= 128)
        })
}

pub(super) fn mode(db: &Connection, id: &str) -> Result<Option<Mode>> {
    let value: Option<String> = db
        .query_row(
            "SELECT mode FROM device_transport WHERE device_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    value
        .map(|v| serde_json::from_value(Value::String(v)).map_err(Into::into))
        .transpose()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub(super) mode: String,
}

pub async fn get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    access(&state, &headers, &id, None).await
}
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<Input>,
) -> Result<Json<Value>, ApiError> {
    access(&state, &headers, &id, Some(input)).await
}

/// 注册、保存、下发和撤销使用同一锁序。watch 只保留最新策略，连续保存不挤占服务快照队列。
async fn access(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    input: Option<Input>,
) -> Result<Json<Value>, ApiError> {
    let connections = state.tunnel_runtime.connections.lock().await;
    let session = if input.is_some() {
        require_write(state, headers)?
    } else {
        require_session(state, headers)?
    };
    let db = state.db.lock().map_err(db_error)?;
    if !db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id=?1 AND tenant_id=?2)",
            params![id, session.tenant_id],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db_error)?
    {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "设备不存在"));
    }
    let control = connections
        .control
        .get(id)
        .filter(|c| !c.cancel.is_cancelled());
    let live = control.and_then(|c| c.transport.as_ref());
    if let Some(input) = input {
        let requested = match input.mode.as_str() {
            "inherit" => None,
            "tcp" => Some(Mode::Tcp),
            "auto" => Some(Mode::Auto),
            "quic" => Some(Mode::Quic),
            _ => return Err(ApiError::new(StatusCode::BAD_REQUEST, "传输模式无效")),
        };
        if control.is_some() && live.is_none() && requested.is_some() {
            return Err(ApiError::new(StatusCode::CONFLICT, "请先升级设备客户端"));
        }
        let tx = db.unchecked_transaction().map_err(db_error)?;
        if requested.is_some() {
            tx.execute("INSERT INTO device_transport(device_id,mode) VALUES(?1,?2) ON CONFLICT(device_id) DO UPDATE SET mode=excluded.mode",params![id,input.mode]).map_err(db_error)?;
        } else {
            tx.execute("DELETE FROM device_transport WHERE device_id=?1", [id])
                .map_err(db_error)?;
        }
        accounts::audit(&tx, &session, "device_transport_updated", "device", id)?;
        tx.commit().map_err(db_error)?;
        if let Some(live) = live {
            live.mode.send_replace(requested);
        }
    }
    let configured = mode(&db, id).map_err(db_error)?;
    let mut result =
        json!({"mode":configured,"online":control.is_some(),"supported":live.is_some()});
    let Some((at, mut report)) = live
        .and_then(|v| v.latest.borrow().clone())
        .filter(|(at, _)| *at > unix_now() - 20)
    else {
        return Ok(Json(result));
    };
    // Agent 可能仍持有上一版服务快照。只展示本空间仍授权的节点和当前版本，名称由服务端提供。
    let mut paths = std::collections::HashMap::new();
    let mut allowed = std::collections::HashSet::new();
    let mut query=db.prepare("SELECT n.id,n.name,t.id,t.apply_revision,l.rtt_ms FROM relay_nodes n
        LEFT JOIN relay_latency l ON l.node_id=n.id AND l.device_id=?1 AND l.checked_at>unixepoch()-45
        LEFT JOIN (authorized_service_nodes a JOIN tunnels t ON t.id=a.service_id AND t.device_id=?1 AND t.tenant_id=?2 AND t.deleted_at IS NULL AND t.enabled=1) ON a.node_id=n.id
        WHERE n.enabled=1 AND n.approved=1 AND n.removed_at IS NULL AND (n.id='local' OR t.id IS NOT NULL)").map_err(db_error)?;
    let mut rows = query
        .query(params![id, session.tenant_id])
        .map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let node: String = row.get(0).map_err(db_error)?;
        paths.insert(node.clone(),json!({"name":row.get::<_,String>(1).map_err(db_error)?,"rtt_ms":row.get::<_,Option<u32>>(4).map_err(db_error)?}));
        if let Some(service) = row.get::<_, Option<String>>(2).map_err(db_error)? {
            allowed.insert((node, service, row.get::<_, i64>(3).map_err(db_error)?));
        }
    }
    report.links.retain_mut(|link| {
        link.flows.retain(|f| {
            allowed.contains(&(link.node_id.clone(), f.service_id.clone(), f.revision))
        });
        paths.contains_key(&link.node_id)
    });
    result["nodes"] = json!(paths);
    result["sampled_at"] = json!(at);
    result["report"] = json!(report);
    Ok(Json(result))
}
