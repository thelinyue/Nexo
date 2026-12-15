//! 服务入口的只读投影：DNS 写入记录、策略选择和健康候选分别表达已确认事实与当前意图。
//! 选择先于 DNS 写入，部分写入也可能失败；读取接口不触发协调、不改记录，不把候选当成已发布入口。
use super::*;
use std::collections::BTreeSet;

/// 地址只有唯一对应当前绑定中的未删除节点时才附带名称；旧地址保留 IPv4，避免错误归因。
#[derive(Debug, Serialize, Deserialize)]
pub struct RecordedEntry {
    pub ipv4: String,
    pub node_id: Option<String>,
    pub node_name: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    Synced,
    Pending,
    Failed,
    Disabled,
    Unmanaged,
}

/// 同步时间只使用既有完整同步结果；直连记录没有独立 DNS 时间，不能用心跳时间冒充。
#[derive(Debug, Serialize, Deserialize)]
pub struct NodeEntry {
    pub entries: Vec<RecordedEntry>,
    pub sync_status: SyncStatus,
    pub synced_at: Option<i64>,
}

#[cfg(test)]
pub fn summary(
    db: &Connection,
    tenant: &str,
    id: &str,
    local_ipv4: Option<Ipv4Addr>,
) -> rusqlite::Result<Option<NodeEntry>> {
    Ok(batch(db, tenant, Some(id), local_ipv4)?.remove(id))
}

/// 健康候选与维护期保留的旧入口分开，避免错误地把保留入口用于新选择。
struct Binding {
    id: String,
    name: String,
    address: String,
    healthy: bool,
    preserved: bool,
}

/// 三个查询分别拉取节点、当前域名记录和服务配置。所有关系先按租户和服务过滤，
/// 不把历史域名的写入或维护中的候选误作当前发布结果。
pub fn batch(
    db: &Connection,
    tenant: &str,
    only: Option<&str>,
    local_ipv4: Option<Ipv4Addr>,
) -> rusqlite::Result<std::collections::HashMap<String, NodeEntry>> {
    use std::collections::HashMap;
    let mut bindings: HashMap<String, Vec<Binding>> = HashMap::new();
    let sql=format!("SELECT t.id,n.id,n.name,CASE WHEN n.id='local' THEN ?3 ELSE n.public_ipv4 END,
        EXISTS(SELECT 1 FROM relay_healthy_service_nodes h WHERE h.service_id=t.id AND h.node_id=n.id),
        EXISTS(SELECT 1 FROM ({}) k WHERE k.service_id=t.id AND k.node_id=n.id)
        AND NOT EXISTS(SELECT 1 FROM node_traffic_limits l LEFT JOIN node_traffic_months m ON m.node_id=l.node_id AND m.month=?4
            WHERE l.node_id=n.id AND l.monthly_limit_bytes IS NOT NULL AND (n.traffic_quota_supported=0 OR COALESCE(m.used_bytes,0)>=l.monthly_limit_bytes))
        FROM tunnels t JOIN service_nodes s ON s.service_id=t.id JOIN relay_nodes n ON n.id=s.node_id
        WHERE t.tenant_id=?1 AND (?2 IS NULL OR t.id=?2) AND t.deleted_at IS NULL AND n.removed_at IS NULL ORDER BY t.id,n.id",super::updates::PRESERVED);
    let mut q = db.prepare(&sql)?;
    let mut rows = q.query(params![
        tenant,
        only,
        local_ipv4.map(|ip| ip.to_string()).unwrap_or_default(),
        super::quota::period(unix_now()).0
    ])?;
    while let Some(r) = rows.next()? {
        bindings.entry(r.get(0)?).or_default().push(Binding {
            id: r.get(1)?,
            name: r.get(2)?,
            address: r.get(3)?,
            healthy: r.get(4)?,
            preserved: r.get(5)?,
        });
    }
    let mut records: HashMap<String, Vec<String>> = HashMap::new();
    let mut q=db.prepare("SELECT t.id,r.written FROM tunnels t JOIN public_domains p ON p.id=t.public_domain_id AND p.tenant_id=t.tenant_id
        JOIN (SELECT service_id,domain_id,hostname,written FROM relay_dns_records UNION ALL SELECT service_id,domain_id,hostname,written FROM direct_dns_records WHERE kind='A') r
        ON r.service_id=t.id AND r.domain_id=p.id AND r.hostname=t.hostname||'.'||p.domain
        WHERE t.tenant_id=?1 AND (?2 IS NULL OR t.id=?2) AND t.deleted_at IS NULL AND r.written IS NOT NULL")?;
    let mut rows = q.query(params![tenant, only])?;
    while let Some(r) = rows.next()? {
        records.entry(r.get(0)?).or_default().push(r.get(1)?);
    }
    let sql=format!("SELECT t.enabled AND w.enabled,t.service_mode,t.protocol,t.apply_revision,t.public_domain_id,t.hostname||'.'||p.domain,t.distribution_mode,t.preferred_node_id,t.ipv6_direct_enabled,
        t.id,EXISTS(SELECT 1 FROM ({}) WHERE id=t.id),d.revision,d.synced_at,d.error,r.node_id,x.intended,s.revision,s.dns_error,s.published_address,a.selected_address
        FROM tunnels t JOIN tenants w ON w.id=t.tenant_id LEFT JOIN public_domains p ON p.id=t.public_domain_id AND p.tenant_id=t.tenant_id
        LEFT JOIN relay_dns_state d ON d.service_id=t.id LEFT JOIN relay_selection r ON r.service_id=t.id
        LEFT JOIN direct_dns_records x ON x.service_id=t.id AND x.domain_id=p.id AND x.hostname=t.hostname||'.'||p.domain AND x.kind='A'
        LEFT JOIN direct_services s ON s.service_id=t.id LEFT JOIN direct_agents a ON a.device_id=t.device_id
        WHERE t.tenant_id=?1 AND (?2 IS NULL OR t.id=?2) AND t.deleted_at IS NULL",super::dns::MANAGED_SERVICES);
    let mut q = db.prepare(&sql)?;
    let rows = q.query_map(params![tenant, only], |r| {
        let id: String = r.get(9)?;
        let written = records.remove(&id).unwrap_or_default();
        let nodes = bindings.remove(&id).unwrap_or_default();
        let enabled: bool = r.get(0)?;
        let mode: String = r.get(1)?;
        let protocol: String = r.get(2)?;
        let revision: i64 = r.get(3)?;
        let host: Option<String> = r.get(5)?;
        let strategy: String = r.get(6)?;
        let preferred: Option<String> = r.get(7)?;
        let direct: bool = r.get(8)?;
        let mut result = NodeEntry {
            entries: vec![],
            sync_status: SyncStatus::Unmanaged,
            synced_at: None,
        };
        if !enabled {
            result.sync_status = SyncStatus::Disabled;
            return Ok((id, result));
        }
        if mode != "tunnel" || !matches!(protocol.as_str(), "http" | "https" | "tcp") {
            return Ok((id, result));
        }
        let Some(host) = host else {
            return Ok((id, result));
        };
        let mut recorded = BTreeSet::new();
        for value in written {
            let record: crate::dns_provider::Record =
                serde_json::from_str(&value).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
            if record.kind == "A" && record.name == host {
                if let Ok(address) = record.value.parse::<Ipv4Addr>() {
                    recorded.insert(address.to_string());
                }
            }
        }
        result.entries = recorded
            .iter()
            .map(|address| {
                let mut matches = nodes.iter().filter(|n| &n.address == address);
                let unique = matches.next().filter(|_| matches.next().is_none());
                RecordedEntry {
                    ipv4: address.clone(),
                    node_id: unique.map(|n| n.id.clone()),
                    node_name: unique.map(|n| n.name.clone()),
                }
            })
            .collect();

        if r.get::<_, bool>(10)? {
            let sync = match r.get::<_, Option<i64>>(11)? {
                Some(rev) => Some((rev, r.get::<_, i64>(12)?, r.get::<_, Option<String>>(13)?)),
                None => None,
            };
            result.synced_at = sync
                .as_ref()
                .and_then(|(_, at, _)| (*at > 0).then_some(*at));
            let healthy = nodes
                .iter()
                .filter(|n| n.healthy && !n.address.is_empty())
                .collect::<Vec<_>>();
            let selection: Option<String> = r.get(14)?;
            let selected = match strategy.as_str() {
                "manual" => healthy
                    .iter()
                    .find(|n| Some(&n.id) == preferred.as_ref())
                    .or_else(|| healthy.iter().find(|n| Some(&n.id) == selection.as_ref())),
                "latency" => healthy.iter().find(|n| Some(&n.id) == selection.as_ref()),
                _ => None,
            };
            let mut desired = if matches!(strategy.as_str(), "single" | "dns") {
                healthy
                    .iter()
                    .map(|n| n.address.clone())
                    .collect::<BTreeSet<_>>()
            } else {
                selected
                    .map(|n| BTreeSet::from([n.address.clone()]))
                    .unwrap_or_default()
            };
            // 沿用维护期间保留已有 A 的规则；只读展示不能把维护误报为新的 DNS 切换。
            for node in &nodes {
                if node.preserved {
                    desired.insert(node.address.clone());
                }
            }
            let choosing = !healthy.is_empty()
                && matches!(strategy.as_str(), "manual" | "latency")
                && selected.is_none();
            result.sync_status = match sync {
                Some((_, _, Some(_))) => SyncStatus::Failed,
                Some((current, at, None))
                    if current == revision && at > 0 && !choosing && recorded == desired =>
                {
                    SyncStatus::Synced
                }
                _ => SyncStatus::Pending,
            };
        } else {
            // IPv6 直连的 A 由直连协调器保存。既有记录省略同步时间，保留完整直连 DNS 错误。
            let intended: Option<String> = r.get(15)?;
            if direct || intended.is_some() {
                let state = match r.get::<_, Option<i64>>(16)? {
                    Some(rev) => Some((
                        rev,
                        r.get::<_, Option<String>>(17)?,
                        r.get::<_, Option<String>>(18)?,
                        r.get::<_, Option<String>>(19)?,
                    )),
                    None => None,
                };
                let address = local_ipv4.map(|ip| ip.to_string());
                let confirmed = address.as_ref().is_some_and(|ip| {
                    intended.as_ref() == Some(ip) && recorded == BTreeSet::from([ip.clone()])
                });
                // IPv6 地址选择不会增加服务版本；旧发布地址存在也不代表当前直连 DNS 已同步。
                result.sync_status = if direct && state.as_ref().is_some_and(|s| s.1.is_some()) {
                    SyncStatus::Failed
                } else if confirmed
                    && (!direct
                        || state.is_some_and(|s| s.0 == revision && s.2.is_some() && s.2 == s.3))
                {
                    SyncStatus::Synced
                } else {
                    SyncStatus::Pending
                };
            }
        }
        Ok((id, result))
    })?;
    rows.collect()
}

#[cfg(test)]
mod tests;
