import { useState } from "react";
import { DetailField, Notice, errorText, useApi, useResource } from "./ui";
import type { Tunnel } from "./ui";

const modes = { inherit: "跟随本机配置", auto: "自动选择", tcp: "仅 TCP", quic: "优先 QUIC" };
type Mode = Exclude<keyof typeof modes, "inherit">;
const states = { waiting: "等待连接", disabled: "已关闭", idle: "暂无适用服务", unsupported: "未协商，使用 TCP", connecting: "连接中", ready: "已就绪", unavailable: "路径不可用，回退 TCP 并重试" };
type Flow = { service_id: string; quic: boolean; compressed: boolean };
type Link = { node_id: string; tcp_lanes: number; quic: keyof typeof states; quic_rtt_ms: number | null; flows: Flow[] };
type Transport = {
  online: boolean; supported: boolean; mode: Mode | null; sampled_at?: number;
  nodes?: Record<string, { name: string; rtt_ms: number | null }>;
  report?: { local_mode: Mode; effective_mode: Mode; links: Link[]; truncated: boolean };
};

// 详情页独立轮询，避免列表为每台设备请求实时会话。切换设备时父级按设备 ID 重建。
function useTransport(id: string, active: boolean) {
  const api = useApi();
  const url = `/api/v1/devices/${encodeURIComponent(id)}/transport`;
  const resource = useResource(signal => api<Transport>(url, { signal }), active, 5000, true);
  return { ...resource, api, url, report: resource.error ? undefined : resource.data?.report };
}

function protocols(flows: Flow[]) {
  const quic = flows.filter(flow => flow.quic).length;
  const tcp = flows.length - quic;
  return [tcp && `TCP × ${tcp}`, quic && `QUIC × ${quic}`].filter(Boolean).join(" · ") || "暂无活跃流";
}

export function TransportSettings({ id, active, csrf }: { id: string; active: boolean; csrf?: string | null }) {
  const [draft, setDraft] = useState<keyof typeof modes | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const resource = useTransport(id, active && !saving);
  const { data, report } = resource;
  const selected = data?.mode ?? "inherit";
  const pending = report && report.effective_mode !== (data?.mode ?? report.local_mode);
  const unsupported = data?.online && !data.supported;
  const dirty = draft !== null && selected !== draft;
  async function save() {
    if (!dirty || saving) return;
    setSaving(true); setError(null);
    try {
      const next = await resource.api<Transport>(resource.url, { method: "PUT", body: JSON.stringify({ mode: draft }) }, csrf);
      resource.setData(next); setDraft(null); setSaved(true);
    } catch (e) { setError(errorText(e)); } finally { setSaving(false); }
  }
  return <section className="panel detail-panel transport-settings" aria-label="传输设置">
    <div className="detail-heading"><h2>传输设置</h2>{report && <span className="helper">已应用：{modes[report.effective_mode]}</span>}</div>
    <Notice error={resource.error} onRetry={() => void resource.reload()} />
    {data && <>
      <div className="transport-controls"><label>传输模式<select value={draft ?? selected} disabled={saving || (unsupported && selected === "inherit")} onChange={event => { setDraft(event.target.value as keyof typeof modes); setError(null); setSaved(false); }}>
        {Object.entries(modes).map(([key, text]) => <option key={key} value={key} disabled={unsupported && key !== "inherit"}>{text}{key === "inherit" && report ? `（${modes[report.local_mode]}）` : ""}</option>)}
      </select></label><button className="primary-button" disabled={!dirty || saving || (unsupported && draft !== "inherit")} onClick={() => void save()}>{saving ? "保存中…" : "保存模式"}</button></div>
      <p className="helper" role="status">{saved && "已保存。"}{unsupported ? "请升级设备客户端以支持远程设置。" : !data.online ? "设备离线，支持此功能的客户端上线后应用。" : dirty ? "切换模式可能中断现有 QUIC 连接，TCP 连接不受影响。" : !report || pending ? "等待设备确认传输模式。" : "自动模式根据并发量和延迟选路。此设置不影响 UDP 数据报。"}</p>
      <Notice error={error} />
      {report?.links.map(link => {
        const node = data.nodes?.[link.node_id];
        return <div className="transport-link" key={link.node_id}>
          <strong>{node?.name ?? link.node_id}</strong>
          <dl><DetailField label="活跃业务流">{protocols(link.flows)}</DetailField>
            <DetailField label="TCP 通道">{link.tcp_lanes} 条{node?.rtt_ms != null && ` · 回源 RTT ${node.rtt_ms} ms`}</DetailField>
            <DetailField label="可靠 QUIC">{states[link.quic]}{link.quic_rtt_ms != null && ` · RTT ${link.quic_rtt_ms} ms`}</DetailField></dl>
        </div>;
      })}
      {report && data.sampled_at && <small className="helper">设备采样 · {new Date(data.sampled_at * 1000).toLocaleTimeString()}{report.truncated && " · 仅显示部分连接"}</small>}
    </>}
  </section>;
}

/** 仅显示当前服务真实活跃流；通道已建立不表示已有业务，压缩协商也不等同每块都压缩。 */
export function ServiceTransport({ service }: { service: Tunnel }) {
  const { report, data, error } = useTransport(service.device_id ?? "", Boolean(service.device_id && service.enabled && service.protocol !== "udp"));
  if (service.protocol === "udp" || !service.enabled || !service.device_id) return null;
  const links = report?.links.map(link => ({ ...link, flows: link.flows.filter(f => f.service_id === service.id) })).filter(link => link.flows.length);
  const flows = links?.flatMap(link => link.flows) ?? [];
  const compressed = flows.filter(flow => flow.compressed).length;
  return <>
    <DetailField label={service.protocol === "tcp_udp" ? "TCP 部分传输" : "隧道传输"} className="service-detail-meta"><div>{links?.length ? links.map(link => <p key={link.node_id}>{data?.nodes?.[link.node_id]?.name ?? link.node_id} · {protocols(link.flows)}</p>) : error ? "暂时无法读取" : data && !data.online ? "设备离线" : data && !data.supported ? "客户端未支持上报" : report ? "暂无活跃流" : "等待设备采样"}{report?.truncated && <small>仅显示部分连接</small>}</div></DetailField>
    <DetailField label="隧道压缩" className="service-detail-meta">{!service.compression_enabled ? "未开启" : !flows.length ? "已开启，等待连接" : compressed ? `已协商 ${compressed}/${flows.length} 条流` : "已开启，当前未协商"}</DetailField>
  </>;
}
