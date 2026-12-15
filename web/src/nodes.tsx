import { NodeGroupsDialog, WorkspaceChoices } from "./node-groups";
import type { NodeGroup } from "./node-groups";
import { NodeEnrollmentPanel, NodeSetupStatus } from "./node-enrollment";
import type { NodeEnrollment } from "./node-enrollment";
import { useContext, useEffect, useId, useState } from "react";
import { PageNavigationContext } from "./navigation";
import { Clock, CircleAlert, Server, Check, Pause, ChevronRight, ArrowUpRight, Search } from "./icons";
import { CopyButton, CreateButton, Loading, Modal, Notice, PageHeader, dateText, errorText, useApi, useResource } from "./ui";
import { NodeQuotaForm, NodeQuotaSummary } from "./node-traffic-quota";
import type { NodeQuota } from "./node-traffic-quota";
import { bytes } from "./traffic-quota";
import "./nodes.css";

export type NodeLatency = { device_id: string; device_name: string; rtt_ms: number; jitter_ms?: number; checked_at: number; samples: number; fresh: boolean };
export type RelayNode = { traffic_quota?: NodeQuota; can_manage_quota?: boolean; id: string; name: string; public_ipv4: string; control_port: number; status: string; approved: boolean; enabled: boolean; registered: boolean; can_enroll?: boolean; assigned?: boolean; selectable?: boolean; reverse_proxy_supported?: boolean; reverse_proxy_selectable?: boolean; enrollment_expires_at?: number; os?: string; architecture?: string; version?: string; last_seen?: number; connections: number; services: { id: string; name: string; enabled?: boolean; quality_score?: number | null; selection_reason?: string | null; alternatives?: { id: string; name: string }[] }[]; workspace_ids?: string[]; latencies: NodeLatency[]; error?: string; update?: { stage: string; target_version: string; error?: string }; events?: { message: string; occurred_at: number }[] };
type NodeRelease = { version: string; architectures: string[] };
type UpdateJob = { id: string; target_version: string; status: string; items: { node_id: string; stage: string; error?: string }[] };
export type NodeList = { nodes: RelayNode[]; server_version: string };
const statuses: Record<string, string> = { online: "在线", offline: "离线", unregistered: "待安装", expired: "凭证已过期", pending: "待审批", disabled: "已停用", maintenance: "维护中" };
const stages: Record<string, string> = { queued: "等待执行", downloading: "下载并校验", withdrawing: "撤出 DNS，等待缓存过期", draining: "等待连接结束", installing: "安装重启", verifying: "核验节点", restoring: "恢复入口", failed: "更新失败", rolled_back: "已回退", rollback_failed: "回退失败", unknown: "结果待确认" };
const newer = (current: string | undefined, target: string) => !!current && /^\d+\.\d+\.\d+$/.test(current) && target.split(".").map(Number).some((v, i, all) => v > Number(current.split(".")[i]) && all.slice(0, i).every((p, j) => p === Number(current.split(".")[j])));
const canUpdate = (node: RelayNode, releases?: NodeRelease[] | null) => node.id !== "local" && node.status === "online" && !node.update && !!releases?.some(release => release.architectures.includes(node.architecture ?? "") && newer(node.version, release.version));
const platformText = (node: RelayNode) => [node.os, node.architecture === "aarch64" ? "ARM64" : node.architecture, node.version ? `v${node.version}` : "版本待上报"].filter(Boolean).join(" · ");

/** 状态同时使用图标和文字；错误优先着色，避免在线状态掩盖维护失败。 */
function NodeStatus({ node }: { node: RelayNode }) {
  const failed = !!(node.error || node.update?.error);
  const Icon = failed ? CircleAlert : node.status === "online" ? Check : node.status === "disabled" ? Pause : Clock;
  return <span className={`node-status ${failed ? "failed" : node.status === "online" ? "online" : ""}`}><Icon size={14} aria-hidden="true" />{statuses[node.status] ?? node.status}</span>;
}

/** 只汇总新鲜样本；历史样本独立标注，不用 0 ms 表示待测速或离线。 */
export function NodeLatencyView({ node, compact = false, onDetails }: { node: RelayNode; compact?: boolean; onDetails?: () => void }) {
  const fresh = node.latencies.filter(sample => node.status === "online" && sample.fresh && Date.now() / 1000 - sample.checked_at < 45);
  const samples = fresh.length ? fresh : node.latencies;
  const values = samples.map(sample => sample.rtt_ms);
  const low = Math.min(...values), high = Math.max(...values);
  const label = values.length ? `${low === high ? low : `${low}–${high}`} ms` : "待测速";
  if (compact) return <button className="node-latency-summary" data-fresh={!!fresh.length} onClick={onDetails} aria-label={`查看 ${node.name} 逐设备延迟`}>
    <span className="node-latency-caption"><span>延迟</span>{!fresh.length && !!samples.length && <small>已过期</small>}</span>
    <span className="node-latency-reading"><strong className={values.length ? "" : "node-measurement-pending"}>{values.length ? <>{low === high ? low : `${low}–${high}`}<small> ms</small></> : "待测速"}</strong><ChevronRight size={14} aria-hidden="true" /></span>
  </button>;
  return <div className="node-latency" aria-label="设备到节点延迟"><span className="helper">设备到节点</span><strong>{label}</strong>{!fresh.length && !!samples.length && <small>上次测量 · 已过期</small>}
    {!!node.latencies.length && <details><summary>逐设备延迟（{node.latencies.length}）</summary><ul>{node.latencies.map(sample => <li key={sample.device_id}><span>{sample.device_name}</span><strong>{sample.rtt_ms} ms</strong><small>{!fresh.includes(sample) && "上次测量 "}{dateText(sample.checked_at)}{sample.jitter_ms != null && sample.samples >= 2 && ` · 抖动 ${sample.jitter_ms} ms`}</small></li>)}</ul></details>}
    <span className="helper">{node.status === "online" ? "活跃连接" : "上次连接数"}</span><strong>{node.connections}</strong>
  </div>;
}

/** 浏览与批量维护分开；轮询仅保留仍可更新的选择，避免提交失效节点。 */
export function NodesPage({ admin, active, csrf }: { admin: boolean; active: boolean; csrf?: string | null }) {
  const navigation = useContext(PageNavigationContext); const desktop = navigation?.desktop;
  const topHeader = Boolean(navigation && (navigation.standalone || !desktop));
  const api = useApi();
  const resource = useResource(signal => api<NodeList>("/api/v1/nodes", { signal }), active, 10000);
  const releases = useResource(signal => api<NodeRelease[]>("/api/v1/node-releases", { signal }), active && admin, false);
  const jobs = useResource(signal => api<UpdateJob[]>("/api/v1/node-update-jobs", { signal }), active && admin, 10000);
  const [forceJob, setForceJob] = useState<string | null>(null);
  const groups = useResource(signal => api<NodeGroup[]>("/api/v1/node-groups", { signal }), active, 60000);
  const [groupFilter, setGroupFilter] = useState(""); const [groupDialog, setGroupDialog] = useState(false);
  const [search, setSearch] = useState(""); const [filter, setFilter] = useState("");
  const [selected, setSelected] = useState<string[]>([]); const [creating, setCreating] = useState(false);
  const [selecting, setSelecting] = useState(false);
  const [detail, setDetail] = useState<RelayNode | null>(null); const [update, setUpdate] = useState<RelayNode[] | null>(null);
  const [removing, setRemoving] = useState<RelayNode | null>(null);
  const [error, setError] = useState<string | null>(null);
  const data = resource.data;
  const available = (n: RelayNode) => canUpdate(n, releases.data);
  useEffect(() => {
    if (groupFilter && groups.data && !groups.data.some(group => group.id === groupFilter)) setGroupFilter("");
  }, [groupFilter, groups.data]);
  useEffect(() => {
    setSelected(current => {
      const next = current.filter(id => data?.nodes.some(node => node.id === id && canUpdate(node, releases.data)));
      return next.length === current.length ? current : next;
    });
  }, [data, releases.data]);
  const selectedNodes = (data?.nodes ?? []).filter(node => selected.includes(node.id) && available(node));
  const nodes = (data?.nodes ?? []).filter(n => (!groupFilter || groups.data?.find(group => group.id === groupFilter)?.node_ids.includes(n.id)) && `${n.name} ${n.public_ipv4}`.toLowerCase().includes(search.trim().toLowerCase()) && (!filter || (filter === "updates" ? available(n) : n.status === filter)));
  async function open(node: RelayNode) { try { setError(null); setDetail(await api<RelayNode>(`/api/v1/nodes/${encodeURIComponent(node.id)}`)); } catch (e) { setError(errorText(e)); } }
  const searchField = <label className="node-search"><Search size={18} aria-hidden="true" /><input type="search" aria-label="搜索节点名称或 IP" placeholder="搜索名称或 IP" value={search} onChange={e => { setSearch(e.target.value); setSelected([]); }} /></label>;
  return <div className="nodes-page">
    <PageHeader title="节点" topContent={searchField} action={admin && desktop && <button className="secondary-button" disabled={!groups.data} onClick={() => setGroupDialog(true)}>节点组</button>} createAction={(desktop || !detail) && <CreateButton label="节点" onClick={() => setCreating(true)} />} />
    <div className="node-filters">{!topHeader && searchField}<span className="node-filter-control"><select aria-label="筛选节点" value={filter} onChange={e => { setFilter(e.target.value); setSelected([]); }}><option value="">全部状态</option>{Object.entries(statuses).map(([key, label]) => <option key={key} value={key}>{label}</option>)}{admin && <option value="updates">可更新</option>}</select></span><span className="node-filter-control"><select aria-label="筛选节点组" value={groupFilter} onChange={e => { setGroupFilter(e.target.value); setSelected([]); }}><option value="">全部节点组</option>{groups.data?.map(group => <option key={group.id} value={group.id}>{group.name}</option>)}</select></span>{admin && !desktop && <button className="text-button" disabled={!groups.data} onClick={() => setGroupDialog(true)}>节点组</button>}{admin && !selecting && <button className="text-button" disabled={!nodes.some(available)} onClick={() => setSelecting(true)}>批量更新</button>}</div>
    {!!nodes.length && (search || filter || groupFilter) && <div className="service-filter-result"><span role="status">找到 {nodes.length} 个节点</span><button className="text-button" onClick={() => { setSearch(""); setFilter(""); setGroupFilter(""); setSelected([]); }}>清除筛选</button></div>}
    {admin && selecting && <div className="node-batch-bar" role="region" aria-label="批量更新选择"><span role="status">已选择 {selectedNodes.length} 个节点</span><div><button className="text-button" onClick={() => { setSelecting(false); setSelected([]); }}>取消</button><button className="primary-button" disabled={!selectedNodes.length} onClick={() => setUpdate(selectedNodes)}>继续</button></div></div>}
    <Notice error={resource.error ?? groups.error ?? releases.error ?? jobs.error ?? error} onRetry={() => { setError(null); void resource.reload(); void groups.reload(); if (admin) { void releases.reload(); void jobs.reload(); } }} updatedAt={resource.updatedAt} />
    {admin && jobs.data?.filter(job => ["queued", "running", "paused"].includes(job.status)).map(job => <section className="panel node-job" key={job.id} aria-label="节点维护任务"><strong>顺序更新 · v{job.target_version} · {job.status === "paused" ? "已暂停" : "进行中"}</strong><ol>{job.items.map(item => <li key={item.node_id}>{data?.nodes.find(n => n.id === item.node_id)?.name ?? item.node_id} · {stages[item.stage] ?? item.stage}{item.error && <p className="form-error">{item.error}</p>}</li>)}</ol>{["queued", "paused"].includes(job.status) && <div className="node-dialog-actions">{(job.items.some(item => item.stage === "draining") ? [["wait", "继续等待"], ["force", "中断连接后更新"], ["cancel", "取消任务"]] : [["retry", "重试"], ["skip", "跳过当前节点"], ["cancel", "取消余下任务"]]).map(([action, label]) => <button className="text-button" key={action} onClick={async () => { if (action === "force" && forceJob !== job.id) { setForceJob(job.id); return; } try { await api(`/api/v1/node-update-jobs/${job.id}`, { method: "POST", body: JSON.stringify({ action }) }, csrf); setForceJob(null); void jobs.reload(); void resource.reload(); } catch (e) { setError(errorText(e)); } }}>{action === "force" && forceJob === job.id ? "确认中断连接并更新" : label}</button>)}</div>}</section>)}
    {!data && resource.busy ? <Loading /> : <div className="node-grid">{nodes.map(node => {
      return <article className="node-card" key={node.id} aria-label={node.name} data-selected={selected.includes(node.id)}>
        <header className="node-card-heading"><span className="node-symbol" aria-hidden="true"><Server size={20} /></span><h2>{node.name}</h2><NodeStatus node={node} />{admin && selecting && node.id !== "local" && <label className="node-selection"><input type="checkbox" aria-label={`选择 ${node.name}`} checked={selectedNodes.some(item => item.id === node.id)} disabled={!available(node)} onChange={e => setSelected(e.target.checked ? [...selected, node.id] : selected.filter(id => id !== node.id))} /></label>}</header>
        <div className="node-address"><span>{node.public_ipv4 || "管理 Server"}</span>{node.public_ipv4 && <CopyButton iconOnly value={node.public_ipv4} label={`复制 ${node.name} IP`} />}</div>
        <p className="node-platform">{platformText(node)}</p>
        <div className="node-metrics"><NodeLatencyView node={node} compact onDetails={() => void open(node)} /><dl><div><dd>{node.services.length}</dd><dt>服务</dt></div><div><dd>{node.connections}</dd><dt>{node.status === "online" ? "连接" : "上次连接"}</dt></div></dl></div>
        {node.traffic_quota && <p className="node-context" role={node.traffic_quota.exhausted ? "status" : undefined}>{!node.traffic_quota.supported ? "升级后可计量流量" : node.traffic_quota.exhausted ? "本月额度已用尽 · 转发暂停" : `本月已用 ${bytes(node.traffic_quota.used_bytes)} / ${node.traffic_quota.monthly_limit_bytes === null ? "不限制" : bytes(node.traffic_quota.monthly_limit_bytes)}`}</p>}
        {node.approved && node.assigned === false && <p className="node-context">等待管理员分配工作空间</p>}
        {node.status === "offline" && <p className="node-context">最近在线 {dateText(node.last_seen)}</p>}
        {node.update && <p className="node-context" role="status">{stages[node.update.stage] ?? node.update.stage} · v{node.update.target_version}</p>}
        <Notice error={node.update?.error ?? node.error} />
        <footer><span className="node-footer-note">{node.id === "local" ? "本地节点" : selecting && available(node) ? "有新版本" : "远程节点"}</span><div>
          {admin && node.id !== "local" && node.status === "offline" && !selecting && <button className="text-button danger-text" onClick={() => setRemoving(node)}>移除节点</button>}
          {admin && available(node) && !selecting && <button className="text-button" onClick={() => setUpdate([node])}>更新版本<ArrowUpRight size={14} aria-hidden="true" /></button>}<button className="text-button node-manage-button" onClick={() => void open(node)}>{admin && node.id !== "local" ? "管理" : "详情"}<ChevronRight size={15} aria-hidden="true" /></button></div></footer>
      </article>;
    })}</div>}
    {data && !nodes.length && <section className="node-empty"><Server size={32} aria-hidden="true" /><h2>{data.nodes.length ? "没有符合筛选条件的节点" : "尚未接入节点"}</h2>{data.nodes.length ? <button className="secondary-button" onClick={() => { setSearch(""); setFilter(""); setGroupFilter(""); setSelected([]); }}>清除筛选</button> : <button className="primary-button" onClick={() => setCreating(true)}>添加节点</button>}</section>}
    {groupDialog && <NodeGroupsDialog groups={groups.data ?? []} nodes={data?.nodes ?? []} csrf={csrf} onClose={() => { setGroupDialog(false); void groups.reload(); void resource.reload(); }} />}
    {creating && <NodeCreate csrf={csrf} onClose={() => { setCreating(false); void resource.reload(); }} />}
    {detail && <NodeDetail node={detail} admin={admin} csrf={csrf} onRemove={setRemoving} onClose={() => { setDetail(null); void resource.reload(); }} />}
    {removing && <NodeRemoval node={removing} groups={groups.data ?? []} csrf={csrf} onClose={() => setRemoving(null)} onRemoved={() => {
      setRemoving(null); setDetail(null); void resource.reload(); void groups.reload();
    }} />}
    {update && data && <NodeUpdate nodes={update} releases={releases.data ?? []} version={data.server_version} csrf={csrf} onClose={() => { setUpdate(null); setSelected([]); setSelecting(false); void resource.reload(); void jobs.reload(); }} />}
  </div>;
}

function NodeCreate({ csrf, onClose }: { csrf?: string | null; onClose: () => void }) {
  const api = useApi(); const [name, setName] = useState(""); const [ip, setIp] = useState(""); const [busy, setBusy] = useState(false); const [error, setError] = useState<string | null>(null);
  const [enrollment, setEnrollment] = useState<NodeEnrollment | null>(null);
  const [quotaMode, setQuotaMode] = useState("unlimited"); const [quotaAmount, setQuotaAmount] = useState("");
  const quotaLimit = Number(quotaAmount) * 1024 ** 3;
  const quotaValid = quotaMode === "unlimited" || (/^[1-9]\d*$/.test(quotaAmount) && Number.isSafeInteger(quotaLimit));
  return <Modal className="node-modal" title="添加节点" onClose={onClose} busy={busy} dirty={!!(name || ip || quotaMode === "limited") && !enrollment}>
    {enrollment ? <>
      <div className="modal-body"><NodeEnrollmentPanel initial={enrollment} nodeId={enrollment.id} csrf={csrf} /></div>
      <footer className="modal-actions"><button className="primary-button" onClick={onClose}>返回列表</button></footer>
    </> : <form className="modal-form" onSubmit={async e => { e.preventDefault(); setBusy(true); setError(null); try { setEnrollment(await api("/api/v1/nodes", { method: "POST", body: JSON.stringify({ name, public_ipv4: ip, monthly_limit_bytes: quotaMode === "limited" ? quotaLimit : undefined }) }, csrf)); } catch (e) { setError(errorText(e)); } finally { setBusy(false); } }}>
      <div className="modal-body node-form-fields">
        <label>名称<input required maxLength={80} value={name} onChange={e => setName(e.target.value)} /></label>
        <label>公网 IPv4<input required value={ip} onChange={e => setIp(e.target.value)} placeholder="203.0.113.10" /></label>
        <label>流量限制<select value={quotaMode} onChange={e => setQuotaMode(e.target.value)}><option value="unlimited">不限制</option><option value="limited">设置月额度</option></select></label>
        {quotaMode === "limited" && <><label>月额度（GiB）<input type="number" min={1} max={8388607} step={1} inputMode="numeric" required value={quotaAmount} onChange={e => setQuotaAmount(e.target.value)} /></label><p className="helper">安装新版节点后生效。所有用户上传下载合计，每月 1 日北京时间 00:00 重置。</p></>}
        <p className="helper">Debian 12/13、Ubuntu 22.04/24.04 · x86_64 / ARM64</p><Notice error={error} />
      </div>
      <footer className="modal-actions"><button className="primary-button" disabled={busy || !quotaValid}>{busy ? "正在创建…" : "继续"}</button></footer>
    </form>}
  </Modal>;
}

/** 概览读取实时数据，配置草稿只在打开时初始化；轮询不会覆盖输入，关闭复用公共草稿保护。 */
function NodeDetail({ node, admin, csrf, onClose, onRemove }: { node: RelayNode; admin: boolean; csrf?: string | null; onClose: () => void; onRemove: (node: RelayNode) => void }) {
  const api = useApi(); const [name, setName] = useState(node.name); const [ip, setIp] = useState(node.public_ipv4); const [port, setPort] = useState(node.control_port); const [grants, setGrants] = useState(node.workspace_ids ?? []); const [enabled, setEnabled] = useState(node.enabled);
  const [busy, setBusy] = useState(false); const [error, setError] = useState<string | null>(null); const [restart, setRestart] = useState(false); const [interruption, setInterruption] = useState(false);
  async function perform(path: string, method: string, body?: unknown) { setBusy(true); setError(null); try { await api(path, { method, body: body === undefined ? undefined : JSON.stringify(body) }, csrf); onClose(); } catch (e) { setError(errorText(e)); } finally { setBusy(false); } }
  const path = `/api/v1/nodes/${encodeURIComponent(node.id)}`;
  const live = useResource(signal => api<RelayNode>(path, { signal }), true, 3000, true);
  const current = live.data ?? node;
  const editable = admin;
  const [tab, setTab] = useState("overview");
  const [quotaEditing, setQuotaEditing] = useState(false);
  const tabId = useId();
  const dirty = editable && (name !== node.name || ip !== node.public_ipv4 || port !== node.control_port || enabled !== node.enabled || grants.length !== (node.workspace_ids ?? []).length || grants.some(id => !node.workspace_ids?.includes(id)));
  async function approve() {
    setBusy(true); setError(null);
    try {
      await api(path, { method: "PUT", body: JSON.stringify({ name, public_ipv4: ip, control_port: port, enabled, workspace_ids: grants }) }, csrf);
      await api(`${path}/approve`, { method: "POST" }, csrf);
      onClose();
    } catch (e) { setError(errorText(e)); }
    finally { setBusy(false); }
  }
  return <>
    <Modal className="node-modal node-detail-modal" title={node.name} onClose={onClose} busy={busy} dirty={dirty}>
      {editable && <div className="node-tabs" role="tablist" aria-label="节点详情" onKeyDown={event => {
        if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
        event.preventDefault();
        const next = event.key === "Home" ? "overview" : event.key === "End" ? "config" : tab === "overview" ? "config" : "overview";
        setTab(next); document.getElementById(`${tabId}-${next}-tab`)?.focus();
      }}>{[["overview", "概览"], ["config", "配置"]].map(([key, label]) => <button key={key} id={`${tabId}-${key}-tab`} role="tab" aria-selected={tab === key} aria-controls={`${tabId}-${key}`} tabIndex={tab === key ? 0 : -1} onClick={() => setTab(key)}>{label}</button>)}</div>}
      <div className="modal-body node-overview" id={`${tabId}-overview`} role={editable ? "tabpanel" : undefined} aria-labelledby={editable ? `${tabId}-overview-tab` : undefined} hidden={tab !== "overview"} tabIndex={0}>
        <section className="node-detail-identity"><div className="node-card-heading"><span className="node-symbol" aria-hidden="true"><Server size={22} /></span><strong>{current.name}</strong><NodeStatus node={current} /></div><div className="node-address"><span>{current.public_ipv4 || "管理 Server"}</span>{current.public_ipv4 && <CopyButton iconOnly value={current.public_ipv4} label={`复制 ${current.name} IP`} />}</div><p className="node-platform">{platformText(current)}</p></section>
        {current.can_enroll ? <NodeEnrollmentPanel nodeId={node.id} csrf={csrf} /> : <NodeSetupStatus node={current} />}
        {current.update && <p className="node-context" role="status">{stages[current.update.stage] ?? current.update.stage} · v{current.update.target_version}</p>}
        <Notice error={current.update?.error ?? current.error ?? live.error} onRetry={live.error ? () => void live.reload() : undefined} />
        {current.traffic_quota && <NodeQuotaSummary quota={current.traffic_quota} onEdit={current.can_manage_quota ? () => setQuotaEditing(true) : undefined} />}
        <section className="node-section"><h3>设备延迟</h3><NodeLatencyView node={current} /></section>
        <section className="node-section"><h3>关联服务 <span>{current.services.length}</span></h3>
          {current.services.some(service => service.quality_score != null) && <p className="helper">综合评分越低越好，按各服务的回源质量、节点负载和入口探测计算。</p>}
          {current.services.length ? <ul className="node-service-list">{current.services.map(service => <li key={service.id}>
            <a href={`#/services/${encodeURIComponent(service.id)}`} onClick={() => { if (!dirty) onClose(); }}>{service.name}<ChevronRight size={16} aria-hidden="true" /></a>
            {service.quality_score != null && <p className="helper">综合评分 {service.quality_score}</p>}
            {service.selection_reason && <p className="helper">选中原因：{service.selection_reason}</p>}
          </li>)}</ul> : <p className="helper">尚无关联服务</p>}
        </section>
        {!!current.events?.length && <details className="node-section node-events"><summary>操作记录（{current.events.length}）</summary><ul>{current.events.map((event, i) => <li key={i}><span>{event.message}</span><small>{dateText(event.occurred_at)}</small></li>)}</ul></details>}
      </div>
      {editable && <form className="modal-form node-config" id={`${tabId}-config`} role="tabpanel" aria-labelledby={`${tabId}-config-tab`} hidden={tab !== "config"} onSubmit={e => { e.preventDefault(); if (!busy && !current.update) void perform(path, "PUT", { name, public_ipv4: ip, control_port: port, enabled, workspace_ids: grants }); }}>
        <div className="modal-body node-form-fields">
          {node.id !== "local" && <section className="node-form-fields"><h3>基本信息</h3><label>节点名称<input value={name} onChange={e => setName(e.target.value)} required maxLength={80} /></label><div className="node-field-pair"><label>公网 IPv4<input required value={ip} onChange={e => setIp(e.target.value)} /></label><label>数据端口<input type="number" min={1} max={65535} value={port} onChange={e => setPort(Number(e.target.value))} /></label></div><label className="node-check"><input type="checkbox" checked={enabled} onChange={e => setEnabled(e.target.checked)} />启用节点</label></section>}
          {node.id === "local" && <p className="helper">为以下工作空间授权内置节点反向代理，包括访问 Server 本机及其可达内网。穿透权限不受影响。</p>}
          {tab === "config" && <WorkspaceChoices value={grants} onChange={setGrants} />}
          {node.id !== "local" && <section className="node-section node-maintenance"><h3>维护操作</h3><div><small>有健康备用时先切流，再等待连接结束</small><button type="button" className="text-button" disabled={busy || !!current.update || current.status !== "online"} onClick={() => { setError(null); setInterruption(false); setRestart(true); }}>重启节点服务</button></div><div><small>{current.update ? "请先在节点列表中处理未结束的维护任务" : "撤销身份，保留 VPS 数据"}</small><button type="button" className="text-button danger-text" disabled={busy || !!current.update} onClick={() => onRemove(current)}>移除节点</button></div></section>}
          <Notice error={error ?? live.error} />
        </div>
        <footer className="modal-actions"><button className={current.approved ? "primary-button" : "secondary-button"} disabled={busy || !!current.update}>保存配置</button>{!current.approved && <button type="button" className="primary-button" disabled={busy || !!current.update || !current.registered} onClick={event => { if (event.currentTarget.form?.reportValidity()) void approve(); }}>批准并保存配置</button>}</footer>
      </form>}
    </Modal>
    {quotaEditing && <NodeQuotaForm node={current} csrf={csrf} onClose={() => setQuotaEditing(false)} onSaved={() => { setQuotaEditing(false); void live.reload(); }} />}
    {restart && <Modal className="node-modal" title="重启节点服务" busy={busy} onClose={() => setRestart(false)}><div className="modal-body node-form-fields"><h3>{current.name}</h3><p className="helper">{current.version ? `v${current.version} · ` : ""}仅重启 Nexo 节点服务。有健康备用的服务先切流；无备用的服务保留 DNS，重启期间会中断。影响 {current.services.filter(service => service.enabled !== false).length} 个服务。</p><NodeImpact node={current} /><label className="node-check"><input type="checkbox" checked={interruption} onChange={e => setInterruption(e.target.checked)} />没有其他健康 IPv4 入口时，我接受服务中断</label><Notice error={error} /></div><footer className="modal-actions"><button className="secondary-button modal-dismiss" disabled={busy} onClick={() => setRestart(false)}>取消</button><button className="primary-button" disabled={busy || !!current.update || current.status !== "online" || (!interruption && needsInterruption(current))} onClick={() => void perform("/api/v1/node-update-jobs", "POST", { operation: "restart", node_ids: [node.id], target_version: current.version, accept_interruption: interruption })}>确认重启 Nexo 服务</button></footer></Modal>}
  </>;
}

function NodeRemoval({ node, groups, csrf, onClose, onRemoved }: { node: RelayNode; groups: NodeGroup[]; csrf?: string | null; onClose: () => void; onRemoved: () => void }) {
  const api = useApi();
  const path = `/api/v1/nodes/${encodeURIComponent(node.id)}`;
  const live = useResource(signal => api<RelayNode>(path, { signal }), true, 3000, true);
  const current = live.data ?? node;
  const memberOf = groups.filter(group => group.node_ids.includes(node.id));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  async function remove() {
    setBusy(true); setError(null);
    try { await api(path, { method: "DELETE" }, csrf); onRemoved(); }
    catch (e) { setError(errorText(e)); }
    finally { setBusy(false); }
  }
  return <Modal className="node-modal" title="移除节点" onClose={onClose} busy={busy}>
    <div className="modal-body node-form-fields">
      <h3>{current.name}</h3><NodeStatus node={current} />
      <p>移除将撤销节点身份并解除各工作空间的服务绑定。失去全部节点的服务将停用，VPS 数据和服务配置会保留。</p>
      {!!memberOf.length && <p>所属节点组：{memberOf.map(group => group.name).join("、")}。离线节点会同时移出这些组，每组需至少保留两个节点。</p>}
      <NodeImpact node={current} />
      {current.update && <p className="helper">请先在节点列表中处理未结束的维护任务。</p>}
      <Notice error={error ?? live.error} />
    </div>
    <footer className="modal-actions">
      <button className="secondary-button modal-dismiss" disabled={busy} onClick={onClose}>取消</button>
      <button className="danger-button" disabled={busy || !!current.update} onClick={() => void remove()}>{busy ? "正在移除…" : "确认移除"}</button>
    </footer>
  </Modal>;
}

const needsInterruption = (node: RelayNode) => node.services.some(service => service.enabled !== false && !service.alternatives?.length);

/** 按服务展示已通过公网检查的 IPv4 备用入口；实际执行前服务端再次核对。 */
function NodeImpact({ node }: { node: RelayNode }) {
  const services = node.services.filter(service => service.enabled !== false);
  if (!services.length) return <p className="helper">没有启用中的关联服务</p>;
  return <ul className="node-impact-list">{services.map(service => <li key={service.id}><strong>{service.name}</strong><p className="helper">{service.alternatives?.length ? `健康备用入口：${service.alternatives.map(node => node.name).join("、")}` : "暂无已确认的健康 IPv4 备用入口"}</p></li>)}</ul>;
}

function NodeUpdate({ nodes, version, releases, csrf, onClose }: { nodes: RelayNode[]; version: string; releases: NodeRelease[]; csrf?: string | null; onClose: () => void }) {
  const api = useApi(); const [busy, setBusy] = useState(false); const [error, setError] = useState<string | null>(null);
  const compatible = releases.filter(release => nodes.every(node => release.architectures.includes(node.architecture ?? "") && newer(node.version, release.version)));
  const [target, setTarget] = useState(compatible.find(release => release.version === version)?.version ?? compatible[0]?.version ?? "");
  return <Modal className="node-modal" title="顺序更新节点" busy={busy} onClose={onClose}><div className="modal-body node-form-fields"><label>目标版本<select value={target} onChange={e => setTarget(e.target.value)}>{compatible.map(release => <option key={release.version} value={release.version}>v{release.version}</option>)}</select></label>{!compatible.length && <p className="form-error" role="alert">所选节点暂无共同兼容的新版本，请返回重新选择。</p>}<p className="helper">按下列顺序逐台更新，确认节点安装结果后逐服务恢复入口。</p><ol className="node-update-list">{nodes.map(node => <li key={node.id}><strong>{node.name}</strong><p className="helper">{node.version ? `v${node.version} → v${target || "—"} · ` : ""}影响 {node.services.filter(service => service.enabled !== false).length} 个服务</p><NodeImpact node={node} /></li>)}</ol><p className="helper">更新会重启节点并中断该节点上的现有业务连接。点击开始更新后，安装包下载校验完成即安装重启。</p><Notice error={error} /></div><footer className="modal-actions"><button className="secondary-button modal-dismiss" disabled={busy} onClick={onClose}>取消</button><button className="primary-button" disabled={busy || !target} onClick={async () => { setBusy(true); setError(null); try { await api("/api/v1/node-update-jobs", { method: "POST", body: JSON.stringify({ node_ids: nodes.map(n => n.id), target_version: target }) }, csrf); onClose(); } catch (e) { setError(errorText(e)); } finally { setBusy(false); } }}>{busy ? "正在提交…" : "开始更新"}</button></footer></Modal>;
}
