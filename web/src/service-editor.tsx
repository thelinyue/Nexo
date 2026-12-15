import type { NodeGroup } from "./node-groups";
import type { NodeList } from "./nodes";
import { ServiceIconPicker, readIconUpload } from "./service-icons";
import type { IconUpload } from "./service-icons";
import { useEffect, useId, useMemo, useRef, useState } from "react";
import type { ClipboardEvent as ReactClipboardEvent, FormEvent } from "react";
import { Check, ChevronDown, ChevronRight } from "./icons";
import { Modal, Notice, errorText, isPortProtocol, useApi, useResource } from "./ui";
import type { Tunnel } from "./ui";
import { isLanRedirectAddress } from "./lan-redirect";
import type { ServiceData } from "./services";

/** 仅拆分显式 HTTP/HTTPS 网址；默认端口按协议补齐，IPv6 去掉外层方括号，账号密码不自动丢弃。 */
function parseServiceAddress(input: string) {
  const value = input.trim();
  if (!/^https?:\/\//i.test(value)) return null;
  try {
    const url = new URL(value);
    const port = url.port || (url.protocol === "https:" ? "443" : "80");
    if (url.username || url.password || Number(port) < 1) return null;
    return { address: url.hostname.replace(/^\[|\]$/g, ""), protocol: url.protocol.slice(0, -1), port, ignoredParts: url.pathname !== "/" || Boolean(url.search || url.hash) };
  } catch { return null; }
}

type ServiceSelectOption = { value: string; label: string; status?: "online" | "offline"; disabled?: boolean };

/** 服务表单共享原生顶层浮层，避免被 dialog 的滚动区裁切。焦点留在触发按钮，键盘跳过禁用项，确认后才修改草稿。 */
function ServiceSelect({ label, name, value, placeholder, options, disabled, compact = false, menuMinWidth = compact ? 360 : 0, onChange, ...validation }: {
  label: string; name: string; value: string; placeholder: string; options: ServiceSelectOption[]; disabled?: boolean; compact?: boolean; menuMinWidth?: number;
  onChange: (value: string) => void; "aria-invalid"?: boolean; "aria-describedby"?: string;
}) {
  const id = useId();
  const triggerRef = useRef<HTMLButtonElement>(null); const menuRef = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false); const [highlighted, setHighlighted] = useState(0);
  const selected = options.find(option => option.value === value);
  const enabledIndexes = options.flatMap((option, index) => option.disabled ? [] : [index]);
  const unavailable = disabled || !enabledIndexes.length;
  function close(restoreFocus = false) {
    menuRef.current?.hidePopover(); setOpen(false);
    if (restoreFocus) triggerRef.current?.focus({ preventScroll: true });
  }
  function position() {
    const trigger = triggerRef.current; const menu = menuRef.current;
    if (!trigger || !menu?.matches(":popover-open")) return;
    const body = trigger.closest(".modal-body")!.getBoundingClientRect(); const row = trigger.getBoundingClientRect();
    const viewport = window.visualViewport;
    const top = Math.max(body.top, viewport?.offsetTop ?? 0) + 6;
    const bottom = Math.min(body.bottom, (viewport?.offsetTop ?? 0) + (viewport?.height ?? window.innerHeight)) - 6;
    const left = Math.max(body.left, viewport?.offsetLeft ?? 0) + 6;
    const right = Math.min(body.right, (viewport?.offsetLeft ?? 0) + (viewport?.width ?? window.innerWidth)) - 6;
    if (row.bottom <= top || row.top >= bottom) { close(); return; }
    // 紧凑触发器按内容保留菜单最小宽度，协议无需占满地址行，长域名仍可完整阅读。
    const width = Math.min(Math.max(row.width, menuMinWidth), right - left);
    menu.style.width = `${width}px`; menu.style.left = `${Math.max(left, Math.min(row.left, right - width))}px`;
    const desired = Math.min(menu.scrollHeight + 2, 300);
    const below = Math.max(0, bottom - row.bottom - 6); const above = Math.max(0, row.top - top - 6);
    const down = below >= desired || below >= above;
    const height = Math.min(desired, down ? below : above);
    menu.style.maxHeight = `${height}px`;
    menu.style.top = `${down ? row.bottom + 6 : row.top - 6 - height}px`;
  }
  function show() {
    if (unavailable) return;
    const selectedIndex = options.findIndex(option => option.value === value && !option.disabled);
    setHighlighted(selectedIndex < 0 ? enabledIndexes[0] : selectedIndex);
    triggerRef.current?.scrollIntoView({ block: compact ? "end" : "nearest" });
    triggerRef.current?.focus({ preventScroll: true });
    menuRef.current?.showPopover(); position(); setOpen(true);
  }
  function choose(index: number) {
    if (unavailable || !options[index] || options[index].disabled) return;
    onChange(options[index].value);
    close(true);
  }
  useEffect(() => { if (unavailable) close(); }, [unavailable]);
  useEffect(() => {
    if (!open) return;
    // 定位以可见表单区为边界，软键盘、横竖屏和表单滚动时仍保留标题与保存栏。
    const body = triggerRef.current!.closest(".modal-body")!;
    const observer = new ResizeObserver(position); observer.observe(body); observer.observe(triggerRef.current!);
    body.addEventListener("scroll", position); window.addEventListener("resize", position);
    window.visualViewport?.addEventListener("resize", position); window.visualViewport?.addEventListener("scroll", position);
    return () => { observer.disconnect(); body.removeEventListener("scroll", position); window.removeEventListener("resize", position); window.visualViewport?.removeEventListener("resize", position); window.visualViewport?.removeEventListener("scroll", position); };
  }, [open]);
  useEffect(() => {
    const menu = menuRef.current; const option = menu?.children[highlighted] as HTMLElement | undefined;
    if (!open || !menu || !option) return;
    // 表单高度变化可能产生小数像素，保留菜单内边距，避免末项被裁掉半个像素。
    if (option.offsetTop < menu.scrollTop + 6) menu.scrollTop = option.offsetTop - 6;
    else if (option.offsetTop + option.offsetHeight > menu.scrollTop + menu.clientHeight - 6) menu.scrollTop = Math.ceil(option.offsetTop + option.offsetHeight - menu.clientHeight + 6);
  }, [open, highlighted]);
  const status = (option: ServiceSelectOption) => option.status && <span className={`service-select-status ${option.status}`}><i aria-hidden="true" />{option.status === "online" ? "在线" : "离线"}</span>;
  return <div className={`service-field service-select-field${compact ? " service-select-compact" : ""}`}>
    <button ref={triggerRef} type="button" role="combobox" name={name} value={value} className="service-select-trigger" aria-label={label} aria-haspopup="listbox" aria-expanded={open} aria-controls={id} aria-activedescendant={open ? `${id}-${highlighted}` : undefined} aria-required="true" {...validation} disabled={unavailable} onClick={() => open ? close() : show()} onKeyDown={event => {
      if (event.nativeEvent.isComposing) return;
      if (event.key === "Tab") { close(); return; }
      if (event.key === "Escape" && open) { event.preventDefault(); event.stopPropagation(); close(true); return; }
      if (["Enter", " ", "ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
        event.preventDefault();
        if (!open) { show(); return; }
        if (event.key === "Enter" || event.key === " ") choose(highlighted);
        else setHighlighted(current => {
          const next = event.key === "Home" ? 0 : event.key === "End" ? enabledIndexes.length - 1 : enabledIndexes.indexOf(current) + (event.key === "ArrowDown" ? 1 : -1);
          return enabledIndexes[Math.max(0, Math.min(enabledIndexes.length - 1, next))];
        });
      }
    }}><span className={compact ? "sr-only" : "service-select-caption"}>{label}</span><span className={`service-select-value${selected ? "" : " placeholder"}`}><span className="service-select-name" title={selected?.label}>{selected?.label ?? placeholder}</span>{selected && status(selected)}</span><ChevronDown size={17} aria-hidden="true" /></button>
    <div ref={menuRef} id={id} popover="auto" role="listbox" aria-label={`${label}选项`} className="service-select-menu" onToggle={event => setOpen(event.currentTarget.matches(":popover-open"))} onMouseDown={event => event.preventDefault()}>
      {options.map((option, index) => <div key={option.value} id={`${id}-${index}`} role="option" aria-selected={option.value === value} aria-disabled={option.disabled || undefined} data-active={!option.disabled && highlighted === index} className="service-select-option" onPointerMove={event => { if (event.pointerType === "mouse" && !option.disabled) setHighlighted(index); }} onClick={() => choose(index)}><span className="service-select-option-name">{option.label}</span>{status(option)}<Check size={18} className="service-select-check" aria-hidden="true" /></div>)}
    </div>
  </div>;
}

/** 表单草稿只驻留内存；跳转配置 Agent / 域名时暂时隐藏，返回后继续填写。 */
export function ServiceEditor({ tunnel, mode, data, active, admin, csrf, onClose, onSaved }: { tunnel?: Tunnel; mode: "tunnel" | "reverse_proxy"; data: ServiceData; active: boolean; admin?: boolean; csrf?: string | null; onClose: () => void; onSaved: (item: Tunnel) => void }) {
  const request = useApi();
  const initial = useMemo(() => ({ node_group_id: tunnel?.node_group_id ?? "", node_ids: tunnel?.node_ids ?? ["local"], distribution_mode: tunnel?.distribution_mode ?? "single", preferred_node_id: tunnel?.preferred_node_id ?? "", icon_id: tunnel?.icon_id ?? "", ipv6_direct_enabled: tunnel?.ipv6_direct_enabled ?? false, https_port: String(tunnel?.https_port ?? 443), http_redirect_enabled: tunnel ? tunnel.http_redirect_enabled ?? false : mode === "reverse_proxy", compression_enabled: tunnel?.compression_enabled ?? false, access_mode: tunnel?.access_mode ?? "public", access_password: "", service_mode: tunnel?.service_mode ?? mode, name: tunnel?.name ?? "", protocol: tunnel?.protocol ?? "https", origin_protocol: tunnel?.origin_protocol ?? "http", origin_tls_verification: tunnel?.origin_tls_verification ?? "system", origin_ca_pem: tunnel?.origin_ca_pem ?? "", device_id: tunnel?.device_id ?? data.devices.find(item => item.status === "online")?.id ?? data.devices[0]?.id ?? "", local_address: tunnel?.local_address ?? "127.0.0.1", local_port: String(tunnel?.local_port ?? ""), public_port: String(tunnel?.public_port ?? ""), hostname: tunnel?.hostname ?? "", public_domain_id: tunnel ? data.domains.find(item => item.domain === tunnel.public_domain)?.id ?? "" : data.domains.length === 1 ? data.domains[0].id : "", lan_redirect_enabled: !isPortProtocol(tunnel?.protocol) && (tunnel?.lan_redirect_enabled ?? false) }), []);
  const webProtocol = useRef(!isPortProtocol(tunnel?.protocol) && tunnel?.protocol ? tunnel.protocol : "https");
  const [draft, setDraft] = useState(initial); const [busy, setBusy] = useState(false); const [error, setError] = useState<string | null>(null);
  const [iconUpload, setIconUpload] = useState<IconUpload | null>(null);
  const [iconProcessing, setIconProcessing] = useState(false);
  const [iconPreview, setIconPreview] = useState<string>();
  // 对象 URL 随草稿生命周期释放；表单暂时隐藏时仍保留原文件，返回后可继续预览和保存。
  useEffect(() => {
    if (!iconUpload) { setIconPreview(undefined); return; }
    if ("data_url" in iconUpload) { setIconPreview(iconUpload.data_url); return; }
    const url = URL.createObjectURL(iconUpload.file); setIconPreview(url);
    return () => URL.revokeObjectURL(url);
  }, [iconUpload]);
  const [invalidField, setInvalidField] = useState<keyof typeof initial | null>(null);
  const [addressPartsIgnored, setAddressPartsIgnored] = useState(false);
  const formRef = useRef<HTMLFormElement>(null);
  const [advancedOpen, setAdvancedOpen] = useState(Boolean(tunnel?.public_port));
  const direct = draft.service_mode === "reverse_proxy";
  const compressionSupported = !direct && draft.protocol !== "udp";
  const webOriginDisabled = Boolean(!direct && tunnel && !tunnel.public_domain);
  const nodeData = useResource(signal => request<NodeList>("/api/v1/nodes", { signal }), active, false);
  useEffect(() => {
    if (!direct || tunnel || !nodeData.data || draft.node_ids.some(id => nodeData.data!.nodes.some(node => node.id === id && node.approved && node.enabled && node.reverse_proxy_selectable && node.reverse_proxy_supported))) return;
    const node = nodeData.data.nodes.find(node => node.approved && node.enabled && node.reverse_proxy_selectable && node.reverse_proxy_supported);
    setDraft(current => ({ ...current, node_ids: node ? [node.id] : [] }));
  }, [direct, tunnel, nodeData.data]);
  const nodeGroups = useResource(signal => request<NodeGroup[]>("/api/v1/node-groups", { signal }), active && !direct, false);
  const nodeSupported = !direct && ["http", "https", "tcp"].includes(draft.protocol);
  const selectableGroups = nodeGroups.data?.filter(group => group.selectable !== false) ?? [];
  const remoteTcp = draft.protocol === "tcp" && draft.node_ids.some(id => id !== "local");
  const inspectIpv6 = active && !direct && draft.protocol === "https" && Boolean(draft.device_id) && draft.ipv6_direct_enabled;
  const ipv6 = useResource(signal => request<{ addresses: string[]; selected_address: string | null; supported: boolean }>(`/api/v1/devices/${encodeURIComponent(draft.device_id)}/ipv6`, { signal }), inspectIpv6, true, true);
  const previousDevice = useRef(draft.device_id);
  useEffect(() => {
    if (previousDevice.current === draft.device_id) return;
    previousDevice.current = draft.device_id;
    ipv6.setData(null);
    if (inspectIpv6) void ipv6.reload();
  }, [draft.device_id, inspectIpv6]);
  const dirty = Boolean(iconUpload) || JSON.stringify(draft) !== JSON.stringify(initial);
  const metadataOnly = Boolean(tunnel) && (Object.keys(initial) as (keyof typeof initial)[]).every(field => field === "name" || field === "icon_id" || draft[field] === initial[field]);
  const update = (field: keyof typeof draft, value: string | boolean | string[]) => {
    if (["local_address", "local_port", "origin_protocol", "protocol"].includes(field)) setAddressPartsIgnored(false);
    if (field === "protocol" && !isPortProtocol(String(value))) webProtocol.current = String(value);
    setDraft(current => {
      if (field === "protocol" && typeof value === "string" && isPortProtocol(value)) return { ...current, protocol: value, ...(value !== "tcp" ? { node_group_id: "", node_ids: ["local"], distribution_mode: "single", preferred_node_id: "" } : {}), ipv6_direct_enabled: false, lan_redirect_enabled: false, access_mode: "public", access_password: "" };
      if (field === "protocol" && value === "http") return { ...current, protocol: "http", ipv6_direct_enabled: false };
      if (field === "access_mode" && value === "public") return { ...current, access_mode: "public", access_password: "" };
      return { ...current, [field]: value };
    });
    if (field === invalidField || (invalidField === "access_password" && (field === "access_mode" || (field === "protocol" && isPortProtocol(String(value))))) || (invalidField === "local_address" && (field === "lan_redirect_enabled" || field === "protocol"))) { setInvalidField(null); setError(null); }
  };
  const devices = [...data.devices].sort((a, b) => Number(b.status === "online") - Number(a.status === "online"));
  // 地址行统一选择内网协议；网页服务的公网协议独立保存，跨类型返回时恢复原选择。
  function updateOriginProtocol(value: string) {
    if (isPortProtocol(value)) update("protocol", value);
    else {
      if (isPortProtocol(draft.protocol)) update("protocol", webProtocol.current);
      update("origin_protocol", value);
    }
  }
  /** 从粘贴事件读取文本，无需剪贴板权限；复用协议切换规则，React 批量更新三个连接字段并保留焦点。 */
  function pasteLocalAddress(event: ReactClipboardEvent<HTMLInputElement>) {
    setAddressPartsIgnored(false);
    const address = parseServiceAddress(event.clipboardData.getData("text/plain"));
    if (!address) return;
    event.preventDefault();
    if (webOriginDisabled) { fail("local_address", "此服务未绑定域名，无法切换网页协议；请填写 IP 或主机名，或创建新服务。"); return; }
    updateOriginProtocol(address.protocol);
    update("local_address", address.address);
    update("local_port", address.port);
    setAddressPartsIgnored(address.ignoredParts);
  }
  const selectedDomain = data.domains.find(item => item.id === draft.public_domain_id);
  const finalAddress = isPortProtocol(draft.protocol) ? `公网端口 ${draft.public_port || "自动分配"}` : `${draft.protocol}://${draft.hostname || "主机名"}.${selectedDomain?.domain || tunnel?.public_domain || "根域名"}${draft.protocol === "https" && draft.https_port !== "443" ? `:${draft.https_port}` : ""}`;
  // 从域名配置返回时，只有一个可用域名即可直接填入，多个域名仍由用户明确选择。
  useEffect(() => { if (!tunnel && data.domains.length === 1) setDraft(current => current.public_domain_id ? current : { ...current, public_domain_id: data.domains[0].id }); }, [data.domains, tunnel]);
  useEffect(() => {
    if (!active) return;
    // 键盘改变可见高度后，将正在编辑的字段留在滚动区内，避免落到固定保存栏下面。
    const reveal = () => requestAnimationFrame(() => { const input = document.activeElement; if (input instanceof HTMLInputElement && formRef.current?.contains(input)) input.scrollIntoView({ block: "nearest" }); });
    window.visualViewport?.addEventListener("resize", reveal);
    return () => window.visualViewport?.removeEventListener("resize", reveal);
  }, [active]);
  function fail(field: keyof typeof draft, message: string) {
    setError(message); setInvalidField(field);
    requestAnimationFrame(() => {
      const input = formRef.current?.elements.namedItem(field) as HTMLElement | null;
      const advanced = input?.closest("details"); if (advanced) advanced.open = true;
      input?.focus({ preventScroll: true }); input?.scrollIntoView({ block: "nearest" });
    });
  }
  const fieldProps = (field: keyof typeof draft) => ({ name: field, "aria-invalid": invalidField === field || undefined, "aria-describedby": invalidField === field ? "service-form-error" : undefined });
  async function save(event: FormEvent) {
    event.preventDefault(); setError(null); setInvalidField(null);
    if (busy || iconProcessing) return;
    if (!draft.name.trim()) { fail("name", "请填写服务名称"); return; }
    if (!direct && !devices.some(item => item.id === draft.device_id)) { fail("device_id", "请选择已入网的设备"); return; }
    if (draft.ipv6_direct_enabled && (direct || draft.protocol !== "https" || draft.lan_redirect_enabled)) { fail("ipv6_direct_enabled", "直连需使用 HTTPS，并关闭内网重定向"); return; }
    if (!metadataOnly && draft.ipv6_direct_enabled && !ipv6.data?.supported) { fail("ipv6_direct_enabled", "请连接或升级设备"); return; }
    if (draft.protocol === "https" && (!/^\d+$/.test(draft.https_port) || Number(draft.https_port) < 1 || Number(draft.https_port) > 65535)) { fail("https_port", "请输入 1–65535 的整数端口"); return; }
    if (!draft.local_address.trim()) { fail("local_address", direct ? "请填写目标地址" : "请填写内网地址"); return; }
    if (!/^\d+$/.test(draft.local_port) || Number(draft.local_port) < 1 || Number(draft.local_port) > 65535) { fail("local_port", `${direct ? "目标" : "内网"}端口需要是 1–65535 之间的整数`); return; }
    if (!direct && !isPortProtocol(draft.protocol) && draft.origin_protocol === "https" && draft.origin_tls_verification === "custom_ca" && !draft.origin_ca_pem.trim()) { fail("origin_ca_pem", "请提供受信任的 CA 证书"); return; }
    if (isPortProtocol(draft.protocol) && draft.public_port && (!/^\d+$/.test(draft.public_port) || Number(draft.public_port) < 20000 || Number(draft.public_port) > 29999)) { fail("public_port", "公网端口需要是 20000–29999 之间的整数，留空自动分配"); return; }
    if (direct && !nodeData.data?.nodes.some(node => node.id === draft.node_ids[0] && node.approved && node.enabled && node.reverse_proxy_selectable && node.reverse_proxy_supported)) { fail("node_ids", "请选择已审批、授权且支持反向代理的节点"); return; }
    if (nodeSupported && (draft.node_ids.length === 0 || (draft.distribution_mode !== "single" && draft.node_ids.length < 2))) { fail("node_ids", "多节点至少选择两个授权节点，单节点需选择一个节点"); return; }
    if ((!isPortProtocol(draft.protocol) || remoteTcp) && !draft.hostname.trim()) { fail("hostname", "请填写主机名"); return; }
    if ((!isPortProtocol(draft.protocol) || remoteTcp) && !data.domains.some(item => item.id === draft.public_domain_id)) { fail("public_domain_id", "请选择根域名"); return; }
    if (!isPortProtocol(draft.protocol) && draft.lan_redirect_enabled && !isLanRedirectAddress(draft.local_address)) { fail("local_address", "开启内网重定向时，内网地址必须是私有 IPv4 或 IPv6 ULA；回环地址和主机名不能供浏览器直连"); return; }
    if (draft.access_mode === "password" && (draft.access_password || tunnel?.access_mode !== "password") && !/^[!-~]{4,16}$/.test(draft.access_password)) { fail("access_password", "请输入 4–16 位字母、数字或符号，不含空格"); return; }
    setBusy(true);
    try {
      const tlsOrigin = !direct && !isPortProtocol(draft.protocol) && draft.origin_protocol === "https";
      const body = { ...draft, compression_enabled: compressionSupported && draft.compression_enabled, origin_tls_verification: tlsOrigin ? draft.origin_tls_verification : undefined, origin_ca_pem: tlsOrigin ? draft.origin_tls_verification === "custom_ca" ? draft.origin_ca_pem.trim() : null : undefined, icon_id: iconUpload ? undefined : draft.icon_id || null, icon_upload: iconUpload ? await readIconUpload(iconUpload) : undefined, https_port: Number(draft.https_port), access_password: draft.access_mode === "password" && draft.access_password ? draft.access_password : undefined, device_id: direct ? null : draft.device_id, origin_protocol: isPortProtocol(draft.protocol) ? null : draft.origin_protocol, name: draft.name.trim(), local_address: draft.local_address.trim(), local_port: Number(draft.local_port), public_port: isPortProtocol(draft.protocol) && draft.public_port ? Number(draft.public_port) : null, hostname: isPortProtocol(draft.protocol) && !remoteTcp ? null : draft.hostname.trim(), public_domain_id: isPortProtocol(draft.protocol) && !remoteTcp ? null : draft.public_domain_id, enabled: tunnel?.enabled ?? true, lan_redirect_enabled: !isPortProtocol(draft.protocol) && draft.lan_redirect_enabled };
      onSaved(await request<Tunnel>(tunnel ? `/api/v1/tunnels/${encodeURIComponent(tunnel.id)}` : "/api/v1/tunnels", { method: tunnel ? "PUT" : "POST", body: JSON.stringify(body) }, csrf));
      onClose();
    } catch (e) { setError(errorText(e)); } finally { setBusy(false); }
  }
  if (!active) return null;
  return <Modal title={tunnel ? "编辑服务" : direct ? "添加反向代理" : "创建服务"} full dirty={dirty} busy={busy} onClose={onClose}>{close =>
    <form ref={formRef} onSubmit={save} noValidate className="modal-form service-form" onKeyDown={event => {
      // 软键盘的“下一项”只切换文本字段，最后一项收起键盘，避免误触 Enter 直接提交。
      if (event.key !== "Enter" || event.nativeEvent.isComposing || !(event.target instanceof HTMLInputElement) || event.target.type === "radio" || event.target.type === "checkbox") return;
      event.preventDefault();
      const inputs = Array.from(formRef.current!.querySelectorAll<HTMLInputElement>('input:not([type="radio"]):not([type="checkbox"]):not(:disabled)')).filter(input => !input.closest("details:not([open])") && input.getClientRects().length > 0);
      const next = inputs[inputs.indexOf(event.target) + 1];
      if (next) { next.focus(); next.scrollIntoView({ block: "nearest" }); } else event.target.blur();
    }}>
      <div className="modal-body"><fieldset disabled={busy}>
        {direct && <p className="helper">由所选节点直接访问目标，无需设备，不计入穿透流量。</p>}
        <section className="service-form-section"><h3 className="desktop-form-label">基本信息</h3><div className="service-field-group">
          <div className="application-name-row"><ServiceIconPicker value={draft.icon_id} name={draft.name} protocol={draft.protocol} preview={iconPreview} admin={admin} csrf={csrf} onUpload={upload => { setIconUpload(upload); update("icon_id", ""); }} onProcessing={setIconProcessing} onChange={value => { setIconUpload(null); update("icon_id", value); }} /><label className="service-field"><span>服务名称</span><input {...fieldProps("name")} value={draft.name} onChange={e => update("name", e.target.value)} placeholder="例如：家庭 NAS" enterKeyHint="next" autoComplete="off" required /></label></div>
          {!direct && <ServiceSelect {...fieldProps("device_id")} label="设备" value={draft.device_id} placeholder="选择设备" options={devices.map(item => ({ value: item.id, label: item.name, status: item.status === "online" ? "online" : "offline" }))} disabled={busy} onChange={value => update("device_id", value)} />}
        </div>{!direct && !devices.length && <div className="notice"><span>请关闭表单，到设备页添加设备。</span></div>}{!direct && devices.find(item => item.id === draft.device_id)?.status === "offline" && <p className="helper" role="status">设备当前离线，可保存配置，连接恢复后下发。</p>}</section>
        <section className="service-form-section"><h3>{direct ? "目标地址" : "内网地址"}</h3><div className="service-field-group service-address-input" role="group" aria-label={direct ? "目标连接" : "内网连接"}>
          <ServiceSelect compact menuMinWidth={160} label={direct ? "目标协议" : "内网协议"} {...fieldProps("origin_protocol")} value={isPortProtocol(draft.protocol) ? draft.protocol : draft.origin_protocol} placeholder="选择协议" disabled={busy} options={[{ value: "http", label: "HTTP", disabled: webOriginDisabled }, { value: "https", label: "HTTPS", disabled: webOriginDisabled }, ...(!direct ? [{ value: "tcp", label: "TCP" }, { value: "udp", label: "UDP" }, { value: "tcp_udp", label: "TCP+UDP" }] : [])]} onChange={updateOriginProtocol} />
          <input aria-label={direct ? "目标地址" : "内网地址"} {...fieldProps("local_address")} value={draft.local_address} onChange={e => update("local_address", e.target.value)} onPaste={pasteLocalAddress} placeholder="IP 或主机名" inputMode="url" enterKeyHint="next" autoComplete="off" autoCorrect="off" autoCapitalize="none" spellCheck={false} required />
          <span className="service-address-separator" aria-hidden="true">:</span>
          <input aria-label={direct ? "目标端口" : "内网端口"} {...fieldProps("local_port")} value={draft.local_port} onChange={e => update("local_port", e.target.value)} placeholder="端口" type="text" inputMode="numeric" enterKeyHint={isPortProtocol(draft.protocol) ? "done" : "next"} autoComplete="off" required />
        </div>{addressPartsIgnored && <p className="helper" role="status">已填入协议、地址和端口，路径、参数和片段不会保存。</p>}</section>
        {!direct && !isPortProtocol(draft.protocol) && draft.origin_protocol === "https" && <section className="service-form-section"><h3>内网 HTTPS 证书</h3><div className="service-field-group">
          <ServiceSelect {...fieldProps("origin_tls_verification")} label="验证方式" value={draft.origin_tls_verification} placeholder="选择验证方式" disabled={busy} options={[{ value: "system", label: "系统信任的证书" }, { value: "custom_ca", label: "自定义受信任证书" }, { value: "insecure_skip_verify", label: "跳过验证（不安全）" }]} onChange={value => update("origin_tls_verification", value)} />
          {draft.origin_tls_verification === "custom_ca" && <div className="service-ca-input"><label><span>CA 公钥证书（PEM）</span><textarea {...fieldProps("origin_ca_pem")} aria-label="CA 公钥证书" value={draft.origin_ca_pem} onChange={event => update("origin_ca_pem", event.target.value)} rows={5} maxLength={16384} spellCheck={false} placeholder="粘贴 PEM 格式的 CA 证书" /></label><label className="helper">或选择证书文件<input type="file" aria-label="选择 CA 证书文件" accept=".pem,.crt,.cer" onChange={async event => { const file = event.currentTarget.files?.[0]; if (!file) return; if (file.size > 16384) { setError("回源 CA 证书不能超过 16 KiB"); return; } try { update("origin_ca_pem", await file.text()); } catch { setError("无法读取证书文件，请重新选择"); } }} /></label></div>}
        </div>{draft.origin_tls_verification === "insecure_skip_verify" ? <div className="notice error" role="status"><span>跳过验证后无法确认内网服务的身份，可能遭到中间人攻击并泄露登录凭据。仅在可信内网使用；请先升级 Agent，旧版不支持此选项。</span></div> : <p className="helper">验证证书和内网地址。私有 CA 只用于此服务；请勿上传私钥。</p>}</section>}
        {isPortProtocol(draft.protocol) ? <details className="service-advanced" open={advancedOpen} onToggle={event => setAdvancedOpen(event.currentTarget.open)}><summary><span>公网端口</span><span>{draft.public_port || "自动分配"}</span><ChevronRight size={17} /></summary><label className="service-field"><span>指定端口</span><input {...fieldProps("public_port")} aria-label="公网端口" type="text" inputMode="numeric" enterKeyHint="done" autoComplete="off" value={draft.public_port} onChange={e => update("public_port", e.target.value)} placeholder="留空自动分配" /></label><p className="helper">可用范围：20000–29999。</p></details> : <section className="service-form-section"><h3 id="service-public-label">公网入口</h3><div className="service-field-group service-public-input" role="group" aria-labelledby="service-public-label">
          <ServiceSelect compact menuMinWidth={160} label="公网协议" {...fieldProps("protocol")} value={draft.protocol} placeholder="选择协议" disabled={busy} options={[{ value: "https", label: "HTTPS" }, { value: "http", label: "HTTP" }]} onChange={value => update("protocol", value)} />
          <input aria-label="主机名" {...fieldProps("hostname")} value={draft.hostname} onChange={e => update("hostname", e.target.value)} placeholder="主机名" enterKeyHint="done" autoComplete="off" autoCorrect="off" autoCapitalize="none" spellCheck={false} required />
          <span className="service-address-separator" aria-hidden="true">.</span>
          <ServiceSelect compact {...fieldProps("public_domain_id")} label="根域名" value={draft.public_domain_id} placeholder="选择域名" options={data.domains.map(item => ({ value: item.id, label: item.domain }))} disabled={busy} onChange={value => update("public_domain_id", value)} />
        </div>{draft.protocol === "https" && <div className="service-field-group"><label className="service-field"><span>HTTPS 端口</span><input {...fieldProps("https_port")} aria-label="HTTPS 端口" type="text" inputMode="numeric" value={draft.https_port} onChange={e => update("https_port", e.target.value)} placeholder="443" /></label></div>}{!data.domains.length && <div className="notice"><span>网页服务需要域名，请关闭表单后到域名页添加。</span></div>}</section>}
        {direct && <section className="service-form-section service-node-section"><h3>公网节点</h3><Notice error={nodeData.error} onRetry={() => void nodeData.reload()} /><ServiceSelect {...fieldProps("node_ids")} label="回源节点" value={draft.node_ids[0] ?? ""} placeholder="选择已授权节点" disabled={busy} options={(nodeData.data?.nodes ?? []).filter(node => node.approved && node.enabled && node.reverse_proxy_selectable && node.reverse_proxy_supported).map(node => ({ value: node.id, label: `${node.name}${node.status !== "online" ? " · 当前不可用" : ""}` }))} onChange={value => setDraft(current => ({ ...current, node_ids: [value], node_group_id: "", distribution_mode: "single", preferred_node_id: "" }))} /><p className="helper">目标地址由所选节点访问，127.0.0.1 表示该节点本机。</p>{nodeData.data && !nodeData.data.nodes.some(node => node.approved && node.enabled && node.reverse_proxy_selectable && node.reverse_proxy_supported) && <p className="helper" role="status">没有可选节点，请先获得管理员审批、反向代理授权或升级节点。</p>}</section>}
        {nodeSupported && <section className="service-form-section service-node-section"><h3>公网节点</h3><div className="service-field-group">
          {(selectableGroups.length > 0 || draft.node_group_id) && <ServiceSelect {...fieldProps("node_group_id")} label="节点来源" value={draft.node_group_id} placeholder="选择来源" disabled={busy} options={[{ value: "", label: "手动选择" }, ...selectableGroups.map(group => ({ value: group.id, label: `${group.name} · ${group.node_ids.length} 个节点` }))]} onChange={value => {
            const group = selectableGroups.find(g => g.id === value);
            setDraft(current => ({ ...current, node_group_id: value, ...(group ? { node_ids: group.node_ids, distribution_mode: current.distribution_mode === "single" ? "latency" : current.distribution_mode, preferred_node_id: group.node_ids.includes(current.preferred_node_id) ? current.preferred_node_id : group.node_ids[0] } : {}) }));
          }} />}
          <ServiceSelect {...fieldProps("distribution_mode")} label="选择策略" value={draft.distribution_mode} placeholder="选择策略" disabled={busy} options={[{ value: "single", label: "单节点", disabled: Boolean(draft.node_group_id) }, { value: "dns", label: "DNS 分流" }, { value: "latency", label: "智能优选" }, { value: "manual", label: "主备切换" }]} onChange={value => setDraft(current => ({ ...current, distribution_mode: value, node_ids: value === "single" ? current.node_ids.slice(0, 1) : current.node_ids }))} />
        </div><Notice error={nodeGroups.error} onRetry={() => void nodeGroups.reload()} /><Notice error={nodeData.error} onRetry={() => void nodeData.reload()} />
          {draft.node_group_id ? <div><span className="helper">组内节点</span><ul className="node-group-members" aria-label="组内节点">{draft.node_ids.map(id => { const node = nodeData.data?.nodes.find(item => item.id === id); return <li key={id}>{node?.name ?? id}{node && (node.status !== "online" || !node.enabled) && <span className="helper"> · 当前不可用</span>}</li>; })}</ul></div> : <fieldset><legend>可用节点</legend>{(nodeData.data?.nodes ?? []).filter(node => node.approved && node.enabled && node.selectable !== false).map(node => <label className="node-check" key={node.id}><input type={draft.distribution_mode === "single" ? "radio" : "checkbox"} name="node_ids" checked={draft.node_ids.includes(node.id)} onChange={e => setDraft(current => { const ids = current.distribution_mode === "single" ? [node.id] : e.target.checked ? [...current.node_ids, node.id] : current.node_ids.filter(id => id !== node.id); return { ...current, node_ids: ids, preferred_node_id: ids.includes(current.preferred_node_id) ? current.preferred_node_id : ids[0] ?? "" }; })} />{node.name}{node.status !== "online" && " · 当前不可用"}</label>)}</fieldset>}
          {draft.distribution_mode === "manual" && <div className="service-field-group"><ServiceSelect {...fieldProps("preferred_node_id")} label="首选节点" value={draft.preferred_node_id || draft.node_ids[0] || ""} placeholder="选择节点" disabled={busy} options={draft.node_ids.map(id => ({ value: id, label: nodeData.data?.nodes.find(n => n.id === id)?.name ?? id }))} onChange={value => update("preferred_node_id", value)} /></div>}
          {draft.distribution_mode === "latency" && <p className="helper">综合回源延迟、抖动、连接数和入口健康状况选择节点，持续改善后才切换。</p>}
          {draft.distribution_mode === "manual" && <p className="helper">首选不可用时切换备用，恢复后自动切回。</p>}
          {draft.distribution_mode !== "single" && <p className="helper">共用同一域名；切换受 DNS 缓存与客户端重连影响，已有连接不会迁移。</p>}
          {remoteTcp && <><label className="service-field"><span>主机名</span><input {...fieldProps("hostname")} value={draft.hostname} onChange={e => update("hostname", e.target.value)} /></label><ServiceSelect {...fieldProps("public_domain_id")} label="根域名" value={draft.public_domain_id} placeholder="选择域名" options={data.domains.map(item => ({ value: item.id, label: item.domain }))} disabled={busy} onChange={value => update("public_domain_id", value)} /><p className="helper">TCP 多节点必须使用域名，直接访问 VPS IP 无法自动切换。</p></>}
        </section>}
        {compressionSupported && <section className="service-form-section">
          <div className="service-field-group"><label className="service-field service-toggle-field"><span>隧道压缩</span><span className="service-switch"><input {...fieldProps("compression_enabled")} type="checkbox" role="switch" checked={draft.compression_enabled} onChange={e => update("compression_enabled", e.target.checked)} /><span className="service-switch-track" aria-hidden="true" /></span></label></div>
          {draft.compression_enabled && <p className="helper">入口节点和 Agent 均支持时生效，压缩穿透隧道中的 TCP 字节流。</p>}
        </section>}
        {direct && draft.protocol === "https" && <div className="service-field-group"><label className="service-field service-toggle-field"><span>强制 HTTPS</span><span className="service-switch"><input type="checkbox" role="switch" checked={draft.http_redirect_enabled} onChange={e => update("http_redirect_enabled", e.target.checked)} /><span className="service-switch-track" aria-hidden="true" /></span></label></div>}
        {!direct && draft.protocol === "https" && <section className="service-form-section"><div className="service-field-group"><label className="service-field service-toggle-field"><span>IPv6 直连</span><span className="service-switch"><input {...fieldProps("ipv6_direct_enabled")} type="checkbox" role="switch" checked={draft.ipv6_direct_enabled} disabled={busy || draft.lan_redirect_enabled} onChange={e => update("ipv6_direct_enabled", e.target.checked)} /><span className="service-switch-track" aria-hidden="true" /></span></label></div>{draft.ipv6_direct_enabled && <><Notice error={ipv6.error} onRetry={() => void ipv6.reload()} />{!ipv6.data?.supported ? <p className="helper">请连接或升级设备。</p> : <p className="helper" role="status">{ipv6.data.selected_address ? <>自动选择公网 IPv6：<code>{ipv6.data.selected_address}</code></> : "等待设备自动检测公网 IPv6。"}</p>}<p className="helper">IPv4 转发，IPv6 直连。需配置 DNS 验证，地址变化后自动更新解析，无需另设 DDNS。</p>{draft.access_mode === "password" && <p className="helper">直连仍需访问密码。Emby 客户端建议使用自身认证。</p>}</>}{draft.lan_redirect_enabled && <p className="helper">需先关闭内网重定向。</p>}</section>}
        {!isPortProtocol(draft.protocol) && <details className="service-advanced"><summary><span>高级设置</span><ChevronRight size={17} /></summary><div className="service-advanced-content">
          <section className="service-form-section"><h3>访问规则</h3>
            <fieldset className="protocol-picker"><legend className="sr-only">访问规则</legend>{[["public", "公开访问"], ["password", "认证访问"]].map(([mode, label]) => <label className="protocol-option" key={mode}><input type="radio" name="access_mode" value={mode} checked={draft.access_mode === mode} onChange={() => update("access_mode", mode)} /><span>{label}</span></label>)}</fieldset>
            {draft.access_mode === "password" && <><div className="service-field-group"><label className="service-field"><span>访问密码</span><input {...fieldProps("access_password")} type="password" autoComplete="new-password" value={draft.access_password} onChange={e => update("access_password", e.target.value)} placeholder={tunnel?.access_mode === "password" ? "留空保留原密码" : "4–16 位字母、数字或符号"} /></label></div>{draft.protocol === "http" && <p className="helper" role="status">HTTP 不加密，建议使用 HTTPS</p>}{draft.lan_redirect_enabled && <p className="helper" role="status">内网直达免认证，公网访问需密码</p>}</>}
          </section>
          {!direct && <section className="service-form-section"><div className="service-field-group">
              <label className="service-field service-toggle-field"><span>内网重定向</span><span className="service-switch"><input {...fieldProps("lan_redirect_enabled")} type="checkbox" role="switch" checked={draft.lan_redirect_enabled} disabled={draft.ipv6_direct_enabled} onChange={e => update("lan_redirect_enabled", e.target.checked)} /><span className="service-switch-track" aria-hidden="true" /></span></label>
          </div>{draft.protocol === "http" && draft.lan_redirect_enabled && <p className="helper" role="status">部分浏览器访问 HTTP 域名时无法触发重定向，建议使用 HTTPS。</p>}</section>}
        </div></details>}
        {tunnel && !tunnel.public_domain && <p className="helper">此服务未绑定域名；需要网页访问时，请创建新服务。</p>}
      </fieldset></div>
      <footer className="modal-actions">{!isPortProtocol(draft.protocol) && <div className="service-submit-preview"><span>访问地址</span><code>{finalAddress}</code></div>}{error && <p id="service-form-error" className="form-error" role="alert">{error}</p>}<button type="button" className="secondary-button desktop-modal-cancel modal-dismiss" onClick={close} disabled={busy}>取消</button><button type="submit" className="primary-button" disabled={busy || iconProcessing || (direct && !nodeData.data?.nodes.some(node => node.id === draft.node_ids[0] && node.approved && node.enabled && node.reverse_proxy_selectable && node.reverse_proxy_supported)) || (!direct && !devices.length) || (!isPortProtocol(draft.protocol) && !data.domains.length)}>{busy ? "保存中…" : "保存服务"}</button></footer>
    </form>}
  </Modal>;
}
