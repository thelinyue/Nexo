import { ApplicationModal } from "./application-modal";
import { useCollectionLayoutMorph } from "./components/leibox/collection-layout-morph/CollectionLayoutMorph";
import { ServiceIcon } from "./service-icons";
import { PageNavigationContext, useResourceDeletions } from "./navigation";
import { useContext, useEffect, useRef, useState } from "react";
import type { FormEvent, MouseEvent as ReactMouseEvent, PointerEvent as ReactPointerEvent } from "react";
import { CircleCheck, ChevronDown, ChevronRight, Globe, LayoutGrid, List, Power, PowerOff, Plus, Search, Server, Trash2 } from "./icons";
import { Confirm, CopyButton, CreateButton, currentCreateButton, DetailField, Empty, Loading, Modal, Notice, PageHeader, Status, WorkspaceHeaderContext, errorText, isPortProtocol, protocolLabel, localTarget, useApi, useResource } from "./ui";
import type { Device, Domain, Tunnel } from "./ui";
import "./nodes.css";
import { ServiceEditor } from "./service-editor";
import { ServiceTransport } from "./transport-settings";

export type ServiceData = { tunnels: Tunnel[]; devices: Device[]; domains: Domain[] };
const loadServices = async (request: ReturnType<typeof useApi>, signal?: AbortSignal): Promise<ServiceData> => { const [tunnels, devices, domains] = await Promise.all([request<Tunnel[]>("/api/v1/tunnels", { signal }), request<Device[]>("/api/v1/devices", { signal }), request<Domain[]>("/api/v1/public-domains", { signal })]); return { tunnels, devices, domains: domains.filter(domain => domain.verification_status !== "pending") }; };
const hasServiceDomain = (item: Tunnel) => ["http", "https", "tcp"].includes(item.protocol) && Boolean(item.public_domain && item.hostname);

/** 批量换设备复用单项更新接口。提交前读取最新配置，逐项保留协议、域名、端口和启停状态；
 * 成功项立即更新并移出待办，失败项留在表单中重试，避免部分成功被误报为整体成功。
 */
function BatchAgentEditor({ items, devices, csrf, onSaved, onClose, onComplete }: { items: Tunnel[]; devices: Device[]; csrf?: string | null; onSaved: (item: Tunnel) => void; onClose: () => void; onComplete: () => void }) {
  const request = useApi();
  const [target, setTarget] = useState(""); const [pending, setPending] = useState(items);
  const [busy, setBusy] = useState(false); const [errors, setErrors] = useState<string[]>([]);
  const [completed, setCompleted] = useState(0);
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  async function save(event: FormEvent) {
    event.preventDefault(); if (busy || !target) return;
    setBusy(true); setErrors([]);
    try {
      const latest = await loadServices(request);
      if (!latest.devices.some(item => item.id === target)) throw new Error("目标设备已不存在，请关闭表单并刷新设备列表");
      const failed: Tunnel[] = []; const failures: string[] = [];
      for (const original of pending) {
        if (!mounted.current) return;
        try {
          const item = latest.tunnels.find(item => item.id === original.id);
          if (!item) throw new Error("服务已不存在，请关闭表单并刷新列表");
          const domain = latest.domains.find(domain => domain.domain === item.public_domain);
          if (!isPortProtocol(item.protocol) && !domain) throw new Error("原域名不可用，请先检查该服务的域名配置");
          const updated = item.device_id === target ? item : await request<Tunnel>(`/api/v1/tunnels/${encodeURIComponent(item.id)}`, { method: "PUT", body: JSON.stringify({
            device_id: target, https_port: item.https_port ?? 443, ipv6_direct_enabled: item.ipv6_direct_enabled ?? false, name: item.name, protocol: item.protocol, origin_protocol: isPortProtocol(item.protocol) ? null : item.origin_protocol ?? "http",
            local_address: item.local_address, local_port: item.local_port, public_port: isPortProtocol(item.protocol) ? item.public_port : null,
            hostname: isPortProtocol(item.protocol) ? null : item.hostname, public_domain_id: isPortProtocol(item.protocol) ? null : domain!.id,
            enabled: item.enabled, lan_redirect_enabled: !isPortProtocol(item.protocol) && item.lan_redirect_enabled,
          }) }, csrf);
          if (!mounted.current) return;
          onSaved(updated); setCompleted(value => value + 1);
        } catch (error) { failed.push(original); failures.push(`${original.name}：${errorText(error)}`); }
      }
      if (!mounted.current) return;
      setPending(failed); setErrors(failures);
      if (!failed.length) { onComplete(); onClose(); }
    } catch (error) { if (mounted.current) setErrors([errorText(error)]); }
    finally { if (mounted.current) setBusy(false); }
  }
  return <Modal title="批量修改设备" full dirty={Boolean(target) && pending.length > 0} busy={busy} onClose={onClose}>{close =>
    <form className="modal-form batch-agent-form" onSubmit={save}><div className="modal-body">
      <details className="batch-agent-items"><summary><span>已选 {pending.length} 个服务</span><ChevronDown size={16} aria-hidden="true" /></summary><ul>{pending.map(item => <li key={item.id}>{item.name}</li>)}</ul></details>
      <fieldset className="batch-agent-options" disabled={busy}><legend>选择目标设备</legend>{devices.map(item => <label className="batch-agent-option" key={item.id}>
        <Server size={20} aria-hidden="true" /><span className="batch-agent-name" title={item.name}>{item.name}</span><Status kind="agent" value={item.status} />
        <input type="radio" name="batch-agent-target" aria-label={`${item.name} · ${item.status === "online" ? "在线" : "离线"}`} value={item.id} checked={target === item.id} required onChange={() => setTarget(item.id)} />
      </label>)}</fieldset>
      <p className="helper batch-agent-hint">目标设备需能访问现有内网地址。</p>
      {pending.some(item => item.origin_tls_verification === "insecure_skip_verify") && <p className="quota-warning">所选服务包含跳过内网证书验证的配置，目标设备需升级至支持此功能的 Agent，否则无法回源。</p>}
      {devices.find(item => item.id === target)?.status === "offline" && <p className="helper batch-agent-hint">设备当前离线，恢复连接后下发配置。</p>}
      {(busy || completed > 0) && <p role="status">已完成 {completed} / {items.length} 项</p>}
      {errors.length > 0 && <div className="notice error batch-agent-errors" role="alert"><p>以下服务未完成，可重试：</p><ul>{errors.map(error => <li key={error}>{error}</li>)}</ul></div>}
    </div><footer className="modal-actions"><button type="button" className="secondary-button desktop-modal-cancel modal-dismiss" onClick={close} disabled={busy}>取消</button><button className="primary-button" disabled={busy || !target || !pending.length}>{busy ? "修改中…" : errors.length ? "重试未完成项" : "保存修改"}</button></footer></form>}
  </Modal>;
}

/** 批量换根域名只处理已绑定域名的服务。每次提交读取最新配置，省略图标、密码和节点字段，
 * 由现有接口保留这些配置；成功项退出待办，部分成功后固定目标域名，重试只处理失败项。
 */
function BatchDomainEditor({ items, domains, csrf, onSaved, onClose, onComplete }: { items: Tunnel[]; domains: Domain[]; csrf?: string | null; onSaved: (item: Tunnel) => void; onClose: () => void; onComplete: (completed: number, skipped: number) => void }) {
  const request = useApi();
  const [target, setTarget] = useState(""); const [pending, setPending] = useState(() => items.filter(hasServiceDomain));
  const [skipped, setSkipped] = useState(() => items.filter(item => !hasServiceDomain(item)).length);
  const [busy, setBusy] = useState(false); const [errors, setErrors] = useState<string[]>([]); const [completed, setCompleted] = useState(0);
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  const verified = domains.filter(domain => domain.verification_status === "verified");
  const selectedDomain = verified.find(domain => domain.id === target);
  function address(item: Tunnel, domain: string) {
    const host = `${item.hostname}.${domain}`;
    // 替换地址中的原主机，保留自定义 HTTP/HTTPS 端口与 TCP 公网端口。
    return item.public_address ? item.public_address.replace(`${item.hostname}.${item.public_domain}`, host) : isPortProtocol(item.protocol) ? `${host}:${item.public_port}` : `${item.protocol}://${host}${item.protocol === "https" && item.https_port && item.https_port !== 443 ? `:${item.https_port}` : ""}`;
  }
  async function save(event: FormEvent) {
    event.preventDefault(); if (busy || !target) return;
    setBusy(true); setErrors([]);
    try {
      const latest = await loadServices(request);
      const domain = latest.domains.find(domain => domain.id === target && domain.verification_status === "verified");
      if (!domain) throw new Error("目标域名已不存在或未完成验证，请关闭表单并刷新域名列表");
      const failed: Tunnel[] = []; const failures: string[] = []; let done = completed; let ignored = skipped;
      for (const original of pending) {
        if (!mounted.current) return;
        const item = latest.tunnels.find(item => item.id === original.id);
        try {
          if (!item) throw new Error("服务已不存在，请关闭表单并刷新列表");
          if (!hasServiceDomain(item)) { ignored++; setSkipped(ignored); continue; }
          const updated = item.public_domain === domain.domain ? item : await request<Tunnel>(`/api/v1/tunnels/${encodeURIComponent(item.id)}`, { method: "PUT", body: JSON.stringify({
            name: item.name, service_mode: item.service_mode ?? "tunnel", device_id: item.device_id ?? null,
            protocol: item.protocol, origin_protocol: isPortProtocol(item.protocol) ? null : item.origin_protocol ?? "http",
            local_address: item.local_address, local_port: item.local_port, public_port: isPortProtocol(item.protocol) ? item.public_port : null,
            hostname: item.hostname, public_domain_id: domain.id, https_port: item.https_port ?? 443,
            ipv6_direct_enabled: item.ipv6_direct_enabled ?? false, access_mode: item.access_mode,
            enabled: item.enabled, lan_redirect_enabled: !isPortProtocol(item.protocol) && item.lan_redirect_enabled,
            http_redirect_enabled: item.http_redirect_enabled ?? false,
          }) }, csrf);
          if (!mounted.current) return;
          onSaved(updated); setCompleted(++done);
        } catch (error) { failed.push(item ?? original); failures.push(`${item?.name ?? original.name}：${errorText(error)}`); }
      }
      if (!mounted.current) return;
      setPending(failed); setErrors(failures);
      if (!failed.length) { onComplete(done, ignored); onClose(); }
    } catch (error) { if (mounted.current) setErrors([errorText(error)]); }
    finally { if (mounted.current) setBusy(false); }
  }
  return <Modal title="批量修改域名" full dirty={Boolean(target) && pending.length > 0} busy={busy} onClose={onClose}>{close =>
    <form className="modal-form batch-domain-form" onSubmit={save}><div className="modal-body">
      <details className="batch-agent-items" open><summary><span>待修改 {pending.length} 个服务</span><ChevronDown size={16} aria-hidden="true" /></summary><ul className="batch-domain-preview">{pending.map(item => <li key={item.id}><strong>{item.name}</strong><code>{address(item, item.public_domain!)}</code>{selectedDomain && <code className="batch-domain-next">→ {address(item, selectedDomain.domain)}</code>}</li>)}</ul></details>
      {skipped > 0 && <p className="helper batch-agent-hint">已跳过 {skipped} 个无域名服务</p>}
      <fieldset className="batch-agent-options" disabled={busy || completed > 0}><legend>选择目标根域名</legend>{verified.map(domain => <label className="batch-agent-option" key={domain.id}><Globe size={20} aria-hidden="true" /><span className="batch-agent-name">{domain.domain}</span><input type="radio" name="batch-domain-target" aria-label={domain.domain} value={domain.id} checked={target === domain.id} required onChange={() => setTarget(domain.id)} /></label>)}</fieldset>
      {!verified.length && <p className="helper batch-agent-hint">请关闭表单后到域名页添加并验证根域名。</p>}
      <p className="helper batch-agent-hint">保留主机名，原访问地址将变更。新地址可用时间受 DNS 与证书更新影响。</p>
      {(busy || completed > 0) && <p role="status">已完成 {completed} / {items.length - skipped} 项</p>}
      {errors.length > 0 && <div className="notice error batch-agent-errors" role="alert"><p>以下服务未完成，可重试：</p><ul>{errors.map(error => <li key={error}>{error}</li>)}</ul></div>}
    </div><footer className="modal-actions"><button type="button" className="secondary-button desktop-modal-cancel modal-dismiss" onClick={close} disabled={busy}>取消</button><button className="primary-button" disabled={busy || !selectedDomain || !pending.length}>{busy ? "修改中…" : errors.length ? "重试未完成项" : "保存修改"}</button></footer></form>}
  </Modal>;
}

const serviceViewKey = "nexo.services.view";
const distributionLabels: Record<string, string> = { single: "单节点", dns: "DNS 分流", latency: "智能优选", manual: "主备切换" };
const nodeName = (item: Tunnel, id: string) => item.node_statuses?.find(node => node.node_id === id)?.node_name ?? (id === "local" ? "内置节点" : id);

/** 入口主值只取 Server 已确认的写入记录。配置节点和选择目标作为明确标注的辅助信息，
 * 保留部分写入失败的事实；旧接口不以健康候选推断已同步，避免把待切换节点当成当前入口。
 */
function ServiceEntrySummary({ item }: { item: Tunnel }) {
  const ids = item.node_ids ?? ["local"];
  const configured = ids.map(id => nodeName(item, id)).join("、") || "未绑定节点";
  const entry = item.node_entry;
  const state = !item.enabled ? "disabled" : entry?.sync_status;
  const recorded = state && !["disabled", "unmanaged"].includes(state) ? entry?.entries ?? [] : [];
  const text = recorded.length ? recorded.map(node => node.node_name ?? node.ipv4).join("、")
    : state === "synced" ? "暂无可用 IPv4 入口" : state === "pending" ? "等待入口同步" : state === "failed" ? "暂无已记录入口" : configured;
  const hint = state === "synced" ? "已同步" : state === "pending" ? `${recorded.length ? "最近记录 · " : ""}待同步`
    : state === "failed" ? `${recorded.length ? "最近记录 · " : ""}同步失败` : state ? "配置节点" : "入口状态未提供";
  const strategy = item.distribution_mode ?? "single";
  const preferred = item.preferred_node_id && item.node_statuses?.some(node => node.node_id === item.preferred_node_id && node.healthy) ? item.preferred_node_id : null;
  const selected = strategy === "single" ? ids[0] : strategy === "manual" && preferred ? preferred : ["latency", "manual"].includes(strategy) ? item.node_selection?.node_id : null;
  const target = state === "pending" && selected && ids.includes(selected) && !recorded.some(node => node.node_id === selected) ? nodeName(item, selected) : null;
  const time = entry?.synced_at ? `最近完整同步：${new Date(entry.synced_at * 1000).toLocaleString()}` : undefined;
  return <div className="service-entry" data-sync-status={state ?? "unknown"}>
    <span className="sr-only">{item.ipv6_direct_enabled ? "IPv4 入口：" : "公网入口："}</span>
    <span className="service-entry-names">{text}</span>
    <small className="service-entry-hint" title={time}>{item.ipv6_direct_enabled && "IPv4 · "}{hint}</small>
    {target && <small className="service-entry-target">目标：{target}</small>}
    {!recorded.length && (state === "pending" || state === "failed") && !target && <small className="service-entry-target">配置：{configured}</small>}
  </div>;
}

/** 列表在二级详情和其他页之间保持挂载，保存筛选、选择和表单草稿。 */
export function ServicesPage({ route, active, admin, csrf }: { route: string; active: boolean; admin?: boolean; csrf?: string | null; back?: string }) {
  const request = useApi();
  const navigation = useContext(PageNavigationContext);
  const workspaceHeader = useContext(WorkspaceHeaderContext);
  // 视图是本浏览器的显示偏好；存储不可用时仍可切换，不影响服务配置。
  const [view, setView] = useState<"list" | "icons">(() => { try { return localStorage.getItem(serviceViewKey) === "icons" ? "icons" : "list"; } catch { return "list"; } });
  useEffect(() => { try { localStorage.setItem(serviceViewKey, view); } catch { /* 本次会话继续使用所选视图。 */ } }, [view]);
  const [protocol, setProtocol] = useState("all"); const [agent, setAgent] = useState("all");
  const [query, setQuery] = useState(""); const [filter, setFilter] = useState("all"); const [selecting, setSelecting] = useState(false); const [selected, setSelected] = useState<string[]>([]);
  const [pressing, setPressing] = useState<string | null>(null);
  const press = useRef<{ timer: number; pointer: number; x: number; y: number } | null>(null);
  const longPressed = useRef(false);
  const [editor, setEditor] = useState<Tunnel | "new" | "new-proxy" | null>(null); const [busy, setBusy] = useState(false); const [actionError, setActionError] = useState<string | null>(null); const [deleting, setDeleting] = useState<Tunnel[] | null>(null);
  const [message, setMessage] = useState<{ text: string } | null>(null);
  // 每次成功都创建独立提示，相同文案也会重新计时。页面隐藏时继续计时。
  useEffect(() => {
    if (!message) return;
    const timer = window.setTimeout(() => {
      setMessage(current => current === message ? null : current);
    }, 5000);
    return () => window.clearTimeout(timer);
  }, [message]);
  const [changingAgent, setChangingAgent] = useState<Tunnel[] | null>(null);
  const [changingDomain, setChangingDomain] = useState<Tunnel[] | null>(null);
  const [creationMenu, setCreationMenu] = useState(false);
  const creationTrigger = useRef<HTMLButtonElement | null>(null);
  const [detailId, setDetailId] = useState<string | null>(() => route.startsWith("#/services/") ? route.slice("#/services/".length) : null);
  useEffect(() => { if (active && route.startsWith("#/services/")) setDetailId(route.slice("#/services/".length)); }, [active, route]);
  const pendingDetailRoute = useRef<string | null>(null);
  useEffect(() => {
    // 子弹窗的卸载清理先于此 effect，路由不会再被刚关闭的弹窗拦截。
    if (!detailId && pendingDetailRoute.current) { const next = pendingDetailRoute.current; pendingDetailRoute.current = null; window.location.hash = next; }
  }, [detailId]);
  const detailPresentation = useRef<{ origin: HTMLElement | null; trigger: HTMLElement | null; animate: boolean; scroll: number }>({ origin: null, trigger: null, animate: false, scroll: 0 });
  const seenDetail = useRef<string | null>(null);
  const resource = useResource(signal => loadServices(request, signal), active && !editor && !deleting && !changingAgent && !changingDomain, true, Boolean(detailId));
  useResourceDeletions(routes => { if (routes.some(route => route.startsWith("#/services/"))) resource.setData(previous => previous && ({ ...previous, tunnels: previous.tunnels.filter(item => !routes.includes(`#/services/${encodeURIComponent(item.id)}`)) })); });
  const data = resource.data;
  const tunnels = data?.tunnels ?? [];
  const detail = tunnels.find(item => encodeURIComponent(item.id) === detailId);
  if (detail) seenDetail.current = detailId;
  function detailFocus() {
    const trigger = detailPresentation.current.trigger;
    if (trigger?.isConnected && !trigger.closest("[hidden]")) return trigger;
    const page = document.querySelector('.page-slot:not([hidden])');
    // 手机搜索框投递到工作区顶部；来源被删除后仍把焦点交回当前服务列表。
    return page?.querySelector<HTMLElement>('input[aria-label="搜索服务"],.empty .primary-button') ?? workspaceHeader?.querySelector<HTMLElement>('input[aria-label="搜索服务"]') ?? null;
  }
  function closeDetail(next?: string) {
    pendingDetailRoute.current = next ?? (route.startsWith("#/services/") ? "#/services" : null);
    setDetailId(null); setActionError(null);
  }
  function openDetail(event: ReactMouseEvent<HTMLAnchorElement>, item: Tunnel) {
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    detailPresentation.current = { origin: event.currentTarget.closest(".service-row")?.querySelector<HTMLElement>(".application-icon") ?? null, trigger: event.currentTarget, animate: true, scroll: 0 };
    setActionError(null); setMessage(null); setDetailId(encodeURIComponent(item.id));
  }
  const detailProxy = detail?.service_mode === "reverse_proxy";
  const selectedProxy = tunnels.some(item => selected.includes(item.id) && item.service_mode === "reverse_proxy");
  // 手机共用底部添加入口；选择后切换到独立表单，关闭表单时焦点回到加号。
  useEffect(() => { if (!active || navigation?.desktop || detailId || selecting) setCreationMenu(false); }, [active, navigation?.desktop, detailId, selecting]);
  useEffect(() => {
    if (creationMenu || editor || !creationTrigger.current) return;
    if (active && !detailId && !selecting) (creationTrigger.current.isConnected ? creationTrigger.current : currentCreateButton("服务"))?.focus({ preventScroll: true });
    creationTrigger.current = null;
  }, [creationMenu, editor, active, detailId, selecting]);
  function create(mode: "new" | "new-proxy") { setCreationMenu(false); setEditor(mode); setMessage(null); }
  const detailDomain = data?.domains.find(item => item.domain === detail?.public_domain);
  const matching = tunnels.filter(item => !query || `${item.name} ${item.device_name ?? ""} ${item.public_address ?? ""}`.toLowerCase().includes(query.toLowerCase()));
  const matchesFilter = (item: Tunnel, value: string) => value === "all" || (value === "web" ? !isPortProtocol(item.protocol) : value === "attention" ? ["failed", "error", "partial"].includes(item.apply_status) : value === "disabled" ? !item.enabled : item.enabled);
  const visible = matching.filter(item => matchesFilter(item, filter) && (protocol === "all" || (protocol === "web" ? !isPortProtocol(item.protocol) : item.protocol === protocol)) && (agent === "all" || item.device_id === agent));
  const layout = useCollectionLayoutMorph(view, active && !detailId && !editor && !deleting && !changingAgent && !changingDomain, data?.tunnels);
  // 全选只作用于当前筛选结果，切换筛选后不把隐藏的服务带入批量操作。
  useEffect(() => { if (data) { setSelected(current => current.filter(id => visible.some(item => item.id === id))); if (!data.tunnels.length) setSelecting(false); } }, [data, query, filter, protocol, agent]);
  useEffect(() => { if (!active) return; document.body.classList.toggle("selection-mode", selecting && !detailId); return () => document.body.classList.remove("selection-mode"); }, [active, selecting, detailId]);
  function cancelPress() { if (press.current) window.clearTimeout(press.current.timer); press.current = null; setPressing(null); }
  function selectionTarget(target: EventTarget) { return target instanceof Element && !target.closest('input,textarea,label,select,code') && (!target.closest('button,a') || Boolean(target.closest('.service-name,.service-open,.application-copy,.application-unavailable'))); }
  function toggleSelected(id: string) { if (!busy) setSelected(current => current.includes(id) ? current.filter(value => value !== id) : [...current, id]); }
  /** 单元空白复用原生图标入口，网页打开新标签页，端口服务复制地址；名称与独立控件不触发访问。
   * 长按与多选已在捕获阶段消费点击，键盘用户仍通过现有链接访问，无需增加嵌套链接。
   */
  function openCard(event: ReactMouseEvent<HTMLElement>) {
    if (selecting || event.defaultPrevented || !(event.target instanceof Element)
      || event.target.closest("a,button,input,textarea,select,label")
      || window.getSelection()?.isCollapsed === false) return;
    // 异常角标直达详情，其余空白只复用可用的访问入口。
    const selector = event.target.closest(".application-status") ? ".service-name" : ".service-open,.application-copy";
    event.currentTarget.querySelector<HTMLElement>(selector)?.click();
  }
  /** 长按只在手机布局启用；滑动、滚动和多指立即取消计时，不阻止浏览器原生滚动。
   * 成功后吞掉抬手产生的点击，避免进入详情或把刚选中的项再次取消。
   */
  function startPress(event: ReactPointerEvent, id: string) {
    cancelPress(); longPressed.current = false;
    if (!active || navigation?.desktop || selecting || event.button !== 0 || !event.isPrimary || !selectionTarget(event.target)) return;
    setPressing(id);
    press.current = { pointer: event.pointerId, x: event.clientX, y: event.clientY, timer: window.setTimeout(() => {
      longPressed.current = true; setPressing(null); setSelecting(true); setSelected([id]);
    }, 450) };
  }
  useEffect(() => {
    if (!active || navigation?.desktop || detailId) return;
    const scroll = () => cancelPress();
    const anotherPointer = (event: PointerEvent) => { if (press.current && event.pointerId !== press.current.pointer) cancelPress(); };
    window.addEventListener("scroll", scroll, true);
    window.addEventListener("pointerdown", anotherPointer);
    window.addEventListener("blur", scroll);
    return () => { cancelPress(); window.removeEventListener("scroll", scroll, true); window.removeEventListener("pointerdown", anotherPointer); window.removeEventListener("blur", scroll); };
  }, [active, navigation?.desktop, detailId, data, query, filter, protocol, agent, view]);
  const addProxyButton = <button className="secondary-button service-add-proxy" onClick={() => create("new-proxy")}><Plus size={18} aria-hidden="true" /><span>添加反向代理</span></button>;
  const merge = (updated: Tunnel) => resource.setData(current => current && ({ ...current, tunnels: current.tunnels.some(item => item.id === updated.id) ? current.tunnels.map(item => item.id === updated.id ? updated : item) : [updated, ...current.tunnels] }));
  async function toggle(items: Tunnel[], enabled: boolean) {
    setBusy(true); setActionError(null); setMessage(null);
    try {
      const updated = items.length === 1
        ? [await request<Tunnel>(`/api/v1/tunnels/${encodeURIComponent(items[0].id)}/${enabled ? "enable" : "disable"}`, { method: "POST" }, csrf)]
        : await request<Tunnel[]>(`/api/v1/tunnels/batch/${enabled ? "enable" : "disable"}`, { method: "POST", body: JSON.stringify({ tunnel_ids: items.map(item => item.id) }) }, csrf);
      updated.forEach(merge); setMessage({ text: updated.some(item => item.sync_pending) ? "配置已保存，等待同步" : enabled ? "已启用，等待应用配置" : "已关闭服务" });
    } catch (e) { setActionError(errorText(e)); } finally { setBusy(false); }
  }
  async function remove(items: Tunnel[]) {
    const result = items.length === 1 ? await request<{ sync_pending?: boolean }>(`/api/v1/tunnels/${encodeURIComponent(items[0].id)}`, { method: "DELETE" }, csrf)
      : await request<{ sync_pending?: boolean }>("/api/v1/tunnels/batch", { method: "DELETE", body: JSON.stringify({ tunnel_ids: items.map(item => item.id) }) }, csrf);
    const ids = new Set(items.map(item => item.id));
    resource.setData(current => current && ({ ...current, tunnels: current.tunnels.filter(item => !ids.has(item.id)) }));
    setSelected(current => current.filter(id => !ids.has(id)));
    navigation?.removePages(items.map(item => `#/services/${encodeURIComponent(item.id)}`), "#/services");
    setMessage({ text: `已删除 ${items.length} 个服务${result?.sync_pending ? "，等待清理运行配置" : ""}` });
  }
  const topSearch = Boolean(navigation && (navigation.standalone || !navigation.desktop) && !detailId && tunnels.length);
  const viewToggle = <div className="service-view-toggle" role="group" aria-label="服务视图">{([["list", "列表", List], ["icons", "图标", LayoutGrid]] as const).map(([value, label, Icon]) => <button type="button" key={value} aria-label={`${label}视图`} title={`${label}视图`} aria-pressed={view === value} onClick={() => { cancelPress(); longPressed.current = false; if (value !== view) layout.capture(); setView(value); }}>{!navigation?.desktop && <Icon size={20} />}<span>{label}</span></button>)}</div>;
  const searchRow = <div className="service-search-row"><label className="search"><Search size={19} /><input aria-label="搜索服务" placeholder="搜索服务" value={query} onChange={e => setQuery(e.target.value)} /></label>{!navigation?.desktop && viewToggle}<button className="text-button service-selection-toggle" data-selecting={selecting} disabled={busy} onClick={() => { setSelecting(value => !value); setSelected([]); }}><CircleCheck size={18} aria-hidden="true" /><span>{selecting ? "完成" : "选择"}</span></button></div>;
  return <>
    <PageHeader title={route.startsWith("#/services/") ? detail?.name ?? "服务详情" : "服务"} topContent={topSearch && searchRow} createAction={(navigation?.desktop || !detailId) && !selecting && Boolean(tunnels.length) && (!navigation?.desktop
      ? <button className="primary-button page-create" data-resource="服务" aria-label="添加" aria-haspopup="dialog" aria-expanded={creationMenu} onClick={event => { creationTrigger.current = event.currentTarget; setCreationMenu(true); }}><Plus size={24} aria-hidden="true" /></button>
      : <>{addProxyButton}<CreateButton label="服务" onClick={() => create("new")} /></>)} />
    {!detailId && <><Notice updatedAt={resource.updatedAt} error={resource.error} onRetry={() => void resource.reload()} /><Notice error={actionError} />{message && <p className="action-status" role="status">{message.text}</p>}</>}
    {!data && resource.busy && <Loading />}
    {data && <>
      {tunnels.length > 0 && <div className="toolbar service-toolbar">
        {!topSearch && searchRow}
        <div className="service-filters-row"><div className="toolbar-row">
          <div className="service-filter-control" data-active={filter !== "all"}><select aria-label="服务筛选" value={filter} onChange={e => setFilter(e.target.value)}>{[["all", "全部状态"], ["attention", "需处理"], ["enabled", "已启用"], ["disabled", "已关闭"]].map(([value, label]) => <option key={value} value={value}>{label}{navigation?.desktop ? ` ${matching.filter(item => matchesFilter(item, value)).length}` : ""}</option>)}</select><ChevronDown size={14} aria-hidden="true" /></div>
          <div className="service-filter-control" data-active={protocol !== "all"}><select aria-label="类型筛选" value={protocol} onChange={e => setProtocol(e.target.value)}><option value="all">全部类型</option><option value="web">网页服务</option><option value="tcp">TCP 服务</option><option value="udp">UDP 服务</option><option value="tcp_udp">TCP+UDP</option></select><ChevronDown size={14} aria-hidden="true" /></div>
          <div className="service-filter-control" data-active={agent !== "all"}><select aria-label="设备筛选" title={agent === "all" ? "全部设备" : data.devices.find(item => item.id === agent)?.name} value={agent} onChange={e => setAgent(e.target.value)}><option value="all">全部设备</option>{data.devices.map(item => <option key={item.id} value={item.id}>{item.name}</option>)}</select><ChevronDown size={14} aria-hidden="true" /></div>
        </div>{navigation?.desktop && viewToggle}</div>
        {visible.length > 0 && (query || filter !== "all" || protocol !== "all" || agent !== "all") && <div className="service-filter-result"><span role="status">找到 {visible.length} 个服务</span><button className="text-button" onClick={() => { setQuery(""); setFilter("all"); setProtocol("all"); setAgent("all"); }}>清除筛选</button></div>}
      </div>}
      {!visible.length ? <Empty kind={tunnels.length ? "search" : "services"} title={tunnels.length ? "没有匹配的服务" : "还没有服务"} detail={!tunnels.length && !data.domains.length ? "TCP/UDP 服务可直接创建，网页服务需先配置域名。" : undefined}>{tunnels.length ? <button className="secondary-button" onClick={() => { setQuery(""); setFilter("all"); setProtocol("all"); setAgent("all"); }}>清除筛选</button> : <><button className="primary-button" onClick={() => setEditor("new")}>创建服务</button>{addProxyButton}{!data.domains.length && <a href="#/domains" className="text-button">配置网页域名</a>}</>}</Empty> : <section ref={layout.ref} className={`service-list ${selecting ? "selectable" : ""}`} data-view={view} aria-label="服务列表">{view === "list" && <div className="service-list-heading" aria-hidden="true"><span>服务</span><span>公网入口</span><span>模式</span><span>状态</span></div>}{visible.map(item => <article className="service-row" key={item.id} onClick={openCard} data-opens-application={!selecting && item.enabled && Boolean(item.public_address)} data-pressing={pressing === item.id} data-selected={selecting && selected.includes(item.id)} onPointerDown={event => startPress(event, item.id)} onPointerMove={event => { const current = press.current; if (current && (current.pointer !== event.pointerId || Math.hypot(event.clientX - current.x, event.clientY - current.y) > 10)) cancelPress(); }} onPointerUp={cancelPress} onPointerCancel={cancelPress} onPointerLeave={cancelPress} onContextMenu={event => { if (longPressed.current || press.current) event.preventDefault(); }} onClickCapture={event => { if (longPressed.current) { longPressed.current = false; event.preventDefault(); event.stopPropagation(); } else if (selecting && event.target instanceof Element && !event.target.closest("input,label")) { event.preventDefault(); event.stopPropagation(); toggleSelected(item.id); } }}><div className="application-launch">
        {selecting && <label className="check"><input type="checkbox" aria-label={`选择${item.name}`} checked={selected.includes(item.id)} disabled={busy} onChange={() => toggleSelected(item.id)} /></label>}
        {!item.enabled || !item.public_address ? <button type="button" className="application-unavailable" aria-disabled="true" aria-label={`${isPortProtocol(item.protocol) ? "复制" : "打开"}${item.name}`}><ServiceIcon id={item.icon_id} protocol={item.protocol} /></button> : isPortProtocol(item.protocol) ? <CopyButton value={item.public_address} label={`复制${item.name}地址`}><ServiceIcon id={item.icon_id} protocol={item.protocol} /></CopyButton> : <a className="service-open" href={item.public_address} target="_blank" rel="noopener noreferrer" aria-label={`打开${item.name}`}><ServiceIcon id={item.icon_id} protocol={item.protocol} /></a>}
        {view === "icons" && (!item.enabled || item.apply_status !== "ready" || !item.public_address) && <Status badge kind={item.service_mode === "reverse_proxy" ? "reverse_proxy" : "service"} value={!item.enabled ? "disabled" : item.apply_status === "ready" && !item.public_address ? "waiting_address" : item.apply_status} />}
      </div>
      <div className="service-identity"><a className="service-name" href={`#/services/${encodeURIComponent(item.id)}`} onClick={event => openDetail(event, item)} title={`${item.name} · 查看详情`}><strong>{item.name}</strong></a>{view === "list" && <small className="service-device" title={`${protocolLabel(item.protocol)}${item.device_name ? ` · ${item.device_name}` : ""}`}>{protocolLabel(item.protocol)}{item.device_name && ` · ${item.device_name}`}</small>}</div>
      {view === "list" && <><ServiceEntrySummary item={item} /><div className="service-modes"><span><span className="sr-only">服务方式：</span>{item.service_mode === "reverse_proxy" ? "反向代理" : "内网穿透"}</span><small><span className="sr-only">节点策略：</span>{distributionLabels[item.distribution_mode ?? "single"] ?? "未知策略"}</small>{item.ipv6_direct_enabled && <small className="service-direct-label">IPv6 直连</small>}</div><Status kind={item.service_mode === "reverse_proxy" ? "reverse_proxy" : "service"} value={!item.enabled ? "disabled" : item.apply_status === "ready" && !item.public_address ? "waiting_address" : item.apply_status} /></>}
      </article>)}</section>}
      {selecting && selectedProxy && <p className="helper" role="status">选择中包含反向代理，不能修改设备。</p>}
      {selecting && <div className="batch-actions"><div className="batch-selection"><span aria-live="polite">已选择 {selected.length} 项</span><button className="text-button" disabled={busy || !visible.length} onClick={() => setSelected(selected.length === visible.length ? [] : visible.map(item => item.id))}>{visible.length > 0 && selected.length === visible.length ? "取消全选" : "全选"}</button>{!navigation?.desktop && <button className="text-button" disabled={busy} onClick={() => { setSelecting(false); setSelected([]); }}>完成</button>}</div><div className="batch-commands"><button className="secondary-button" title={selectedProxy ? "反向代理不能修改设备，请仅选择内网穿透服务" : undefined} disabled={!selected.length || busy || !data.devices.length || selectedProxy} onClick={() => { setActionError(null); setMessage(null); setChangingAgent(tunnels.filter(item => selected.includes(item.id))); }}><Server size={20} aria-hidden="true" /><span>修改设备</span></button><button className="secondary-button" disabled={busy || !tunnels.some(item => selected.includes(item.id) && hasServiceDomain(item))} onClick={() => { setActionError(null); setMessage(null); setChangingDomain(tunnels.filter(item => selected.includes(item.id))); }}><Globe size={20} aria-hidden="true" /><span>修改域名</span></button><button className="secondary-button" disabled={!selected.length || busy} onClick={() => void toggle(tunnels.filter(item => selected.includes(item.id)), true)}><Power size={20} aria-hidden="true" /><span>启用</span></button><button className="secondary-button" disabled={!selected.length || busy} onClick={() => void toggle(tunnels.filter(item => selected.includes(item.id)), false)}><PowerOff size={20} aria-hidden="true" /><span>关闭</span></button><button className="danger-button" disabled={!selected.length || busy} onClick={() => setDeleting(tunnels.filter(item => selected.includes(item.id)))}><Trash2 size={20} aria-hidden="true" /><span>删除</span></button></div></div>}
    </>}
    {detailId && active && !editor && <ApplicationModal title={detail?.name ?? "服务详情"} header={detail ? <div className="application-summary"><ServiceIcon id={detail.icon_id} protocol={detail.protocol} /><div><h2>{detail.name}</h2><Status kind={detailProxy ? "reverse_proxy" : "service"} value={detail.enabled ? detail.apply_status : "disabled"} /></div></div> : undefined} origin={detailPresentation.current.origin} enterFromOrigin={detailPresentation.current.animate} returnFocus={detailFocus} busy={busy} dismissWhen={Boolean(data && !detail && seenDetail.current === detailId)} onClose={() => closeDetail()}>{leave => <div className="modal-body service-detail-body" ref={element => { if (element) element.scrollTop = detailPresentation.current.scroll; }} onScroll={event => { detailPresentation.current.scroll = event.currentTarget.scrollTop; }}>
      <Notice updatedAt={resource.updatedAt} error={resource.error} onRetry={() => void resource.reload()} /><Notice error={actionError} />{message && <p className="action-status" role="status">{message.text}</p>}
      {!data ? <Loading /> : !detail ? <Empty title="服务不存在"><button className="secondary-button" onClick={() => leave()}>返回服务列表</button></Empty> : <>
        {detail.apply_error && detail.apply_status !== "partial" && <div className="notice error"><strong>{detail.apply_error === "暂无可用 IPv4 入口" ? detail.apply_error : "转发配置需处理"}</strong><p>{detail.apply_error === "暂无可用 IPv4 入口" ? "请检查下方节点状态。" : detailProxy ? "请检查目标地址与域名配置。" : "当前服务可能无法访问。请核对设备连接与内网地址；网页服务还需检查域名配置。"}</p>{detail.apply_error !== "暂无可用 IPv4 入口" && <details><summary>技术详情</summary><p>{detail.apply_error}</p></details>}</div>}
        {!detailProxy && detail.origin_protocol === "https" && detail.origin_tls_verification === "insecure_skip_verify" && <div className="notice error"><span>内网证书验证已关闭，无法确认内网服务身份，请注意中间人攻击风险。</span></div>}
        {detail.apply_error && detail.apply_status === "partial" && <p className="service-detail-note">可用协议继续运行，请检查下方异常协议。</p>}
        <section className="service-detail-section service-detail-addresses"><dl>
          <DetailField label="公网地址"><div className="service-detail-address">{detail.public_address && !isPortProtocol(detail.protocol) ? <a className="service-public-link" href={detail.public_address} target="_blank" rel="noopener noreferrer" title="在新标签页打开"><code>{detail.public_address}</code></a> : <code>{detail.public_address ?? "等待配置"}</code>}{detail.public_address && <CopyButton value={detail.public_address} label="复制公网地址" iconOnly />}</div></DetailField>
          <DetailField label={detailProxy ? "目标地址" : "内网地址"}><div className="service-detail-address"><code>{localTarget(detail)}</code><CopyButton value={localTarget(detail)} label="复制内网地址" iconOnly /></div></DetailField>
        </dl></section>
        <section className="service-detail-section"><h3>服务配置</h3><dl>
          <DetailField label="入口节点" className="service-detail-meta"><div><ServiceEntrySummary item={detail} />{detail.enabled && detail.node_selection && ["manual", "latency"].includes(detail.distribution_mode ?? "") && <p className="helper">{distributionLabels[detail.distribution_mode!]} · {detail.node_selection.reason}</p>}</div></DetailField>
          {!detailProxy && <ServiceTransport key={`${detail.id}:${detail.device_id}`} service={detail} />}
          {!detailProxy && !isPortProtocol(detail.protocol) && <DetailField label="内网重定向" className="service-detail-meta">{detail.lan_redirect_enabled ? "已开启" : "未开启"}</DetailField>}
          {!isPortProtocol(detail.protocol) && <DetailField label="访问规则" className="service-detail-meta">{detail.access_mode === "password" ? "认证访问" : "公开访问"}</DetailField>}
          <DetailField label="服务类型" className="service-detail-meta">{detailProxy ? "反向代理" : isPortProtocol(detail.protocol) ? `${protocolLabel(detail.protocol)} 服务` : "网页服务"}</DetailField>
          {!detailProxy && <DetailField label="设备" className="service-detail-meta">{detail.device_id ? <a className="text-link" href={`#/agents/${encodeURIComponent(detail.device_id)}`} onClick={event => { if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return; event.preventDefault(); const href = event.currentTarget.hash; leave(() => closeDetail(href)); }}>{detail.device_name ?? "查看设备"}</a> : "未分配设备"}</DetailField>}
        {!isPortProtocol(detail.protocol) && <DetailField label="域名配置" className="service-detail-meta"><a className="text-link" href={detailDomain ? `#/domains/${encodeURIComponent(detailDomain.id)}` : "#/domains"} onClick={event => { if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return; event.preventDefault(); const href = event.currentTarget.hash; leave(() => closeDetail(href)); }}>域名与 DNS</a></DetailField>}
        </dl></section>
        {(detail.ipv6_direct_enabled || detail.node_ids?.some(id => id !== "local") || detail.node_statuses?.some(node => node.error || node.public_probe?.checked_at != null) || (isPortProtocol(detail.protocol) && Object.keys(detail.protocol_statuses ?? {}).length > 0)) && <section className="service-detail-section service-detail-connections"><h3>连接状态</h3><dl>
          {detail.node_statuses?.filter(node => node.node_id !== "local" || detail.node_ids?.some(id => id !== "local") || node.error || node.public_probe?.checked_at != null).map(node => {
            const probe = node.public_probe;
            const fresh = probe?.checked_at != null && Date.now() / 1000 - probe.checked_at < 45;
            const kind = probe?.kind.toUpperCase();
            return <DetailField key={node.node_id} label={node.node_name ?? (node.node_id === "local" ? "内置节点" : node.node_id)} className="service-detail-meta"><div className="service-node-state"><Status value={detail.enabled ? node.healthy ? "ready" : "checking" : "disabled"} /><span>{probe ? `${kind} 检查${probe.kind === "tcp" && !isPortProtocol(detail.protocol) ? "（兼容）" : ""}` : "待检查"}</span>{probe && <span className="helper">{probe.checked_at == null ? "待检查" : fresh ? probe.error ? "检查失败" : probe.healthy ? "健康" : "确认中" : "已过期"}</span>}{probe?.checked_at != null && <time className="helper" dateTime={new Date(probe.checked_at * 1000).toISOString()}>{new Date(probe.checked_at * 1000).toLocaleString()}</time>}{[node.error, probe?.error].filter((error, index, errors): error is string => !!error && errors.indexOf(error) === index).map(error => {
              const message = error.split(": ", 1)[0];
              return message === error ? <p className="form-error" key={error}>{message}</p> : <details className="service-node-error" key={error}><summary className="form-error">{message}</summary><p className="helper">{error}</p></details>;
            })}</div></DetailField>;
          })}
          {isPortProtocol(detail.protocol) && Object.entries(detail.protocol_statuses ?? {}).map(([protocol, state]) => <DetailField key={protocol} label={protocolLabel(protocol)} className="service-detail-meta"><div className="service-protocol-state"><Status value={state.status} />{state.error_message && <span className="helper">{state.error_message}</span>}</div></DetailField>)}
          {detail.ipv6_direct_enabled && <DetailField label="IPv6 直连"><div><p>{detail.direct_status?.status === "fallback" ? "已回退 IPv4，等待直连恢复" : detail.direct_status?.status === "configured" ? (detail.direct_status?.public_reachability === "verified" ? "已配置，探测通过" : "已配置，公网未验证") : detail.direct_status?.status === "disabled" ? "已停用" : detail.direct_status?.status === "offline" ? "设备未连接" : detail.direct_status?.status === "address_required" ? "等待公网 IPv6" : "配置中"}</p>{detail.direct_status?.address && <code>{detail.direct_status.address}</code>}{detail.direct_status?.certificate_expires_at && <p className="helper">证书到期：{new Date(detail.direct_status.certificate_expires_at * 1000).toLocaleString()}</p>}{[detail.direct_status?.error, detail.direct_status?.dns_error, detail.direct_status?.certificate_error].filter(Boolean).map((error, i) => <p className="form-error" key={i}>{error}</p>)}{detail.direct_status?.public_reachability === "verified" && <p className="helper">探测结果不代表当前连接路径。</p>}{detail.direct_status?.probe_error && <p className="helper">{detail.direct_status.probe_error}</p>}</div></DetailField>}
        </dl></section>}
        {detail.enabled && detail.apply_status === "ready" && <details className="service-state-explanation"><summary>状态说明</summary><span>{detailProxy ? "入口配置已生效，不代表目标服务健康。请通过公网地址测试实际访问；反代不计入穿透流量。" : ["udp", "tcp_udp"].includes(detail.protocol) ? "转发入口和数据通道已建立，不代表 UDP 目标应用已响应。请通过公网地址测试实际访问。" : detail.node_statuses?.some(node => node.public_probe?.checked_at != null) ? "入口和回源链路已就绪。应用与访问者网络需实际访问验证。" : "设备已连接，内网地址连接检查已通过。请通过公网地址测试实际访问。"}</span></details>}
        <div className="service-detail-actions"><button className="primary-button" disabled={busy} onClick={() => leave(() => { detailPresentation.current.animate = false; setEditor(detail); })}>编辑服务</button><button className="secondary-button" disabled={busy} onClick={() => void toggle([detail], !detail.enabled)}>{busy ? "提交中…" : detail.enabled ? "关闭服务" : "启用服务"}</button><div className="service-detail-danger"><button className="danger-button" disabled={busy} onClick={() => setDeleting([detail])}><Trash2 size={18} aria-hidden="true" />删除服务</button></div></div>
      </>}
    </div>}</ApplicationModal>}
    {creationMenu && active && <Modal title="添加" onClose={() => setCreationMenu(false)}><div className="modal-body service-create-options">
      <button aria-label="创建服务" onClick={() => create("new")}><Server size={22} aria-hidden="true" /><span>创建服务<small>通过设备访问内网服务</small></span><ChevronRight size={18} aria-hidden="true" /></button>
      <button aria-label="添加反向代理" onClick={() => create("new-proxy")}><Globe size={22} aria-hidden="true" /><span>添加反向代理<small>直接转发到目标地址</small></span><ChevronRight size={18} aria-hidden="true" /></button>
    </div></Modal>}
    {editor && data && <ServiceEditor key={typeof editor === "string" ? editor : editor.id} mode={editor === "new-proxy" ? "reverse_proxy" : "tunnel"} active={active} admin={admin} tunnel={typeof editor === "string" ? undefined : editor} data={data} csrf={csrf} onClose={() => setEditor(null)} onSaved={item => { merge(item); setMessage({ text: item.sync_pending ? "配置已保存，等待同步，请勿重复提交" : "配置已保存" }); }} />}
    {changingAgent && active && data && <BatchAgentEditor items={changingAgent} devices={data.devices} csrf={csrf} onSaved={item => { merge(item); setSelected(current => current.filter(id => id !== item.id)); }} onComplete={() => setMessage({ text: `已完成 ${changingAgent.length} 个服务的设备配置` })} onClose={() => setChangingAgent(null)} />}
    {changingDomain && active && data && <BatchDomainEditor items={changingDomain} domains={data.domains} csrf={csrf} onSaved={item => { merge(item); setSelected(current => current.filter(id => id !== item.id)); }} onComplete={(completed, skipped) => { setMessage({ text: `已保存 ${completed} 个服务的域名配置${skipped ? `，跳过 ${skipped} 个无域名服务` : ""}` }); setSelected(current => current.filter(id => !changingDomain.some(item => item.id === id))); }} onClose={() => setChangingDomain(null)} />}
    {deleting && active && <Confirm title={deleting.length === 1 ? `删除 ${deleting[0].name}？` : `删除 ${deleting.length} 个服务？`} description="配置同步后将停止新的连接，此操作无法撤销。" label="删除服务" onClose={() => setDeleting(null)} onConfirm={() => remove(deleting.filter(item => tunnels.some(current => current.id === item.id)))} />}
  </>;
}
