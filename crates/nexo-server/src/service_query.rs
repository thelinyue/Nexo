//! 列表和单项回读共用租户边界。按关系批量读取，避免联接多组一对多记录造成行数相乘。
use super::*;

pub(crate) fn query_tunnels(
    connection: &Connection,
    tenant: &str,
    only: Option<&str>,
    headers: &HeaderMap,
    http_port: u16,
    local_ipv4: Option<std::net::Ipv4Addr>,
) -> rusqlite::Result<Vec<Tunnel>> {
    // Host 仅用于当前响应的地址展示，不参与监听或身份校验；不猜测 127.0.0.1 为公网地址。
    let authority = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.parse::<axum::http::uri::Authority>().ok());
    let mut nodes = nodes::services::batch(connection, tenant, only)?;
    let mut entries = nodes::entry::batch(connection, tenant, only, local_ipv4)?;
    let mut direct = direct::statuses(connection, tenant, only)?;
    let sql="SELECT t.id,t.tenant_id,t.device_id,d.name,t.name,t.protocol,t.local_address,t.local_port,t.public_port,t.hostname,t.enabled,t.apply_status,t.apply_error,t.apply_revision,t.public_domain_id,t.deleted_at,p.domain,t.lan_redirect_enabled,CASE WHEN t.protocol IN ('tcp','udp','tcp_udp') THEN NULL ELSE COALESCE(t.origin_protocol,'http') END,t.service_mode,t.access_mode,t.protocol_statuses,t.http_redirect_enabled,t.https_port,t.ipv6_direct_enabled,t.icon_id,t.origin_tls_verification,t.origin_ca_pem,t.compression_enabled,
        t.node_group_id,t.preferred_node_id,t.distribution_mode,r.node_id,r.reason,r.selected_at
        FROM tunnels t LEFT JOIN relay_selection r ON r.service_id=t.id LEFT JOIN devices d ON d.id=t.device_id LEFT JOIN public_domains p ON p.id=t.public_domain_id WHERE t.tenant_id=?1 AND t.deleted_at IS NULL AND (?2 IS NULL OR t.id=?2) ORDER BY t.created_at DESC";
    let mut q = connection.prepare(sql)?;
    let rows = q
        .query_map(params![tenant, only], |row| {
            let port: Option<u16> = row.get(8)?;
            let hostname: Option<String> = row.get(9)?;
            let protocol: String = row.get(5)?;
            let public_domain: Option<String> = row.get(16)?;
            let https_port: u16 = row.get(23)?;
            let public_address = if protocol=="tcp" && hostname.is_some() && public_domain.is_some() {
                port.map(|port|format!("{}.{}:{port}",hostname.as_deref().unwrap(),public_domain.as_deref().unwrap()))
            } else if nexo_tunnel::udp::is_port(&protocol) {
                port.zip(authority.as_ref())
                    .map(|(port, authority)| format!("{}:{port}", authority.host()))
            } else {
                hostname
                    .as_ref()
                    .zip(public_domain.as_ref())
                    .map(|(host, domain)| {
                        if protocol == "http" && http_port != 80 {
                            format!("http://{host}.{domain}:{http_port}")
                        } else {
                            https_ports::url(&protocol, &format!("{host}.{domain}"), https_port)
                        }
                    })
            };
            let id: String = row.get(0)?;
            let (node_ids,statuses) = nodes.remove(&id).unwrap_or_default();
            let node_selection = match row.get::<_,Option<String>>(32)? {
                Some(node) => serde_json::json!({"node_id":node,"reason":row.get::<_,String>(33)?,"selected_at":row.get::<_,i64>(34)?}),
                None => serde_json::Value::Null,
            };
            Ok(Tunnel {
                sync_pending:false,
                node_group_id:row.get(29)?,
                preferred_node_id:row.get(30)?,
                node_selection,
                node_ids,
                distribution_mode:row.get(31)?,
                node_statuses:serde_json::Value::Array(statuses),
                node_entry:entries.remove(&id),
                icon_id: row.get(25)?,
                protocol_statuses: serde_json::from_str(&row.get::<_, String>(21)?)
                    .unwrap_or_default(),
                access_mode: row.get(20)?,
                service_mode: row.get(19)?,
                id: row.get(0)?,
                tenant_id: row.get(1)?,
                device_id: row.get(2)?,
                device_name: row.get(3)?,
                name: row.get(4)?,
                protocol,
                origin_protocol: row.get(18)?,
                origin_tls_verification: row.get(26)?,
                origin_ca_pem: row.get(27)?,
                local_address: row.get(6)?,
                local_port: row.get(7)?,
                public_port: port,
                https_port,
                ipv6_direct_enabled: row.get(24)?,
                direct_status: direct.remove(&id).unwrap_or_default(),
                hostname: hostname.clone(),
                enabled: row.get::<_, i64>(10)? != 0,
                lan_redirect_enabled: row.get(17)?,
                http_redirect_enabled: row.get(22)?,
                compression_enabled: row.get(28)?,
                apply_status: row.get(11)?,
                apply_error: row.get(12)?,
                apply_revision: row.get(13)?,
                public_address,
                public_domain,
                deletion_pending: false,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}
