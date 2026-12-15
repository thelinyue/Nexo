import { useEffect, useId, useRef, useState } from "react";
import type { ReactNode } from "react";
import { ArrowDownLeft, ArrowUpRight } from "./icons";
import { Loading, Notice, dateText, request, useResource } from "./ui";
import { bytes } from "./traffic-quota";
export type Rates = { to_origin: number; to_public: number };
type Realtime = { sampled_at: number | null; status: "collecting" | "ready" | "stale"; rates: Rates };
type Point = { at: number; seconds: number; covered_seconds: number; bytes: Rates; rates: Rates | null };
type History = { start: number; end: number; step: number; sampled_at: number | null; total: Rates; points: Point[] };
export type Range = "1h" | "24h" | "7d";
/** 图表按实际容器尺寸绘制，不缩放文字或压扁手机曲线。
 * 缺口及不完整采样拆成独立线段，渐变与折线使用同一分段，避免暗示未采集时段有流量。
 * 指针、点按与原生 range 共用选点状态；range 仅视觉隐藏，保留键盘和读屏语义。
 */
function TrafficChart({ history }: { history: History }) {
  const id = useId();
  const plot = useRef<HTMLDivElement>(null);
  const tooltip = useRef<HTMLDivElement>(null);
  const [size, setSize] = useState({ width: 600, height: 220 });
  const [tipWidth, setTipWidth] = useState(210);
  const [selected, setSelected] = useState<number | null>(null);
  const [showTip, setShowTip] = useState(false);
  useEffect(() => {
    const observer = new ResizeObserver(([entry]) => {
      if (entry.contentRect.width > 0) setSize({ width: entry.contentRect.width, height: entry.contentRect.height });
    });
    if (plot.current) observer.observe(plot.current);
    return () => observer.disconnect();
  }, []);
  useEffect(() => {
    if (!showTip) return;
    const observer = new ResizeObserver(([entry]) => setTipWidth(entry.borderBoxSize?.[0]?.inlineSize ?? entry.contentRect.width));
    if (tooltip.current) observer.observe(tooltip.current);
    const dismiss = (event: PointerEvent) => { if (!plot.current?.contains(event.target as Node)) setShowTip(false); };
    document.addEventListener("pointerdown", dismiss);
    return () => { observer.disconnect(); document.removeEventListener("pointerdown", dismiss); };
  }, [showTip]);
  const points = history.points;
  const index = Math.max(0, Math.min(selected ?? points.length - 1, points.length - 1));
  const point = points[index];
  const peak = Math.max(0, ...points.flatMap(item => item.rates ? [item.rates.to_origin, item.rates.to_public] : []));
  const unitIndex = Math.min(4, Math.max(0, Math.floor(Math.log(Math.max(1, peak)) / Math.log(1024))));
  const unit = ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s"][unitIndex];
  const divisor = 1024 ** unitIndex;
  const max = peak ? Math.ceil(peak / divisor * 1.1) * divisor : 1;
  const left = 38, right = Math.max(left + 1, size.width - 8), top = 26, bottom = size.height - 28;
  const x = (at: number) => left + (at - history.start) / Math.max(1, history.end - history.start) * (right - left);
  const y = (value: number) => bottom - value / max * (bottom - top);
  const segments: number[][] = [];
  points.forEach((item, i) => {
    if (!item.rates) return;
    const previous = points[i - 1];
    const continuous = previous?.rates && previous.covered_seconds >= previous.seconds - 1 && item.covered_seconds >= item.seconds - 1 && item.at === previous.at + previous.seconds;
    if (continuous) segments[segments.length - 1].push(i);
    else segments.push([i]);
  });
  const line = (segment: number[], direction: keyof Rates) => segment.map((i, n) => `${n ? "L" : "M"}${x(points[i].at)},${y(points[i].rates![direction])}`).join(" ");
  const choose = (clientX: number) => {
    const box = plot.current!.getBoundingClientRect();
    const at = history.start + Math.max(0, Math.min(1, (clientX - box.left - left) / (right - left))) * (history.end - history.start);
    const nearest = points.reduce((best, item, i) => Math.abs(item.at - at) < Math.abs(points[best].at - at) ? i : best, 0);
    setSelected(nearest); setShowTip(true);
  };
  const tickCount = size.width < 540 ? 3 : 5;
  const crossesDay = new Date(history.start * 1000).toDateString() !== new Date(history.end * 1000).toDateString();
  const tickText = (at: number) => new Date(at * 1000).toLocaleString("zh-CN", crossesDay ? { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false } : { hour: "2-digit", minute: "2-digit", hour12: false });
  const reading = point ? `${dateText(point.at)} · ${point.rates ? `发往内网 ${bytes(point.rates.to_origin, true)} · 返回公网 ${bytes(point.rates.to_public, true)}${point.covered_seconds < point.seconds - 1 ? " · 部分时间未采集" : ""}` : "此时段未采集"}` : "尚无采集记录";
  const cursorX = point ? x(point.at) : left;
  const tipLeft = Math.max(4, Math.min(size.width - tipWidth - 4, cursorX + 14 + tipWidth <= size.width ? cursorX + 14 : cursorX - tipWidth - 14));
  return <div className="traffic-chart">
    <div className="traffic-legend"><span className="to-origin">发往内网</span><span className="to-public">返回公网</span></div>
    <div ref={plot} className="chart-plot" onPointerMove={event => { if (event.pointerType === "mouse" && points.length) choose(event.clientX); }} onPointerLeave={event => { if (event.pointerType === "mouse") setShowTip(false); }} onClick={event => { if (points.length) choose(event.clientX); }}>
      {points.some(item => item.covered_seconds > 0) ? <svg viewBox={`0 0 ${size.width} ${size.height}`} role="img" aria-label="双向速率趋势，点按图表或使用键盘选择时间点">
        <defs>{(["origin", "public"] as const).map(direction => <linearGradient key={direction} id={`${id}-${direction}`} x1="0" y1="0" x2="0" y2="1"><stop offset="0%" stopColor={direction === "origin" ? "var(--primary)" : "var(--chart-public)"} stopOpacity=".12" /><stop offset="100%" stopColor={direction === "origin" ? "var(--primary)" : "var(--chart-public)"} stopOpacity="0" /></linearGradient>)}</defs>
        <text x="0" y="13" className="chart-axis">{unit}</text>
        {[max, max / 2, 0].map(value => <g key={value}><line x1={left} x2={right} y1={y(value)} y2={y(value)} className="chart-grid" /><text x={left - 8} y={y(value) + 4} textAnchor="end" className="chart-axis">{(value / divisor).toLocaleString("zh-CN", { maximumFractionDigits: 1 })}</text></g>)}
        {(["to_origin", "to_public"] as const).map(direction => {
          const color = direction === "to_origin" ? "origin" : "public";
          return <g key={direction}>{segments.map((segment, n) => <g key={n}>
            {segment.length > 1 && <path className="chart-area" d={`${line(segment, direction)} L${x(points[segment[segment.length - 1]].at)},${bottom} L${x(points[segment[0]].at)},${bottom} Z`} fill={`url(#${id}-${color})`} />}
            <path d={line(segment, direction)} className={`chart-${color}`} />
            {segment.length === 1 && <circle cx={x(points[segment[0]].at)} cy={y(points[segment[0]].rates![direction])} r="2.5" className={`chart-${color}-dot`} />}
          </g>)}</g>;
        })}
        {Array.from({ length: tickCount }, (_, i) => {
          const at = history.start + (history.end - history.start) * i / (tickCount - 1);
          return <text key={i} x={x(at)} y={size.height - 5} textAnchor={i === 0 ? "start" : i === tickCount - 1 ? "end" : "middle"} className="chart-axis chart-time">{tickText(at)}</text>;
        })}
        {selected !== null && point && <g className="chart-selection"><line x1={cursorX} x2={cursorX} y1={top} y2={bottom} className="chart-cursor" />{point.rates && <><circle cx={cursorX} cy={y(point.rates.to_origin)} r="4" className="chart-origin-dot chart-selected-dot" /><circle cx={cursorX} cy={y(point.rates.to_public)} r="4" className="chart-public-dot chart-selected-dot" /></>}</g>}
      </svg> : <p className="traffic-empty">尚无采集记录</p>}
      {point && <input className="chart-keyboard sr-only" type="range" min="0" max={points.length - 1} value={index} aria-label="查看流量时间点" aria-describedby={`${id}-hint`} aria-valuetext={reading} onFocus={() => { setSelected(index); setShowTip(true); }} onBlur={() => setShowTip(false)} onChange={event => { setSelected(Number(event.target.value)); setShowTip(true); }} onKeyDown={event => { if (event.key === "Escape") setShowTip(false); }} />}
      {showTip && point && <div ref={tooltip} className="chart-tooltip" style={{ left: tipLeft }} aria-hidden="true"><time>{dateText(point.at)}</time>{point.rates ? <><span>发往内网 <strong>{bytes(point.rates.to_origin, true)}</strong></span><span>返回公网 <strong>{bytes(point.rates.to_public, true)}</strong></span>{point.covered_seconds < point.seconds - 1 && <small>部分时间未采集</small>}</> : <span>此时段未采集</span>}</div>}
    </div>
    {point && <p id={`${id}-hint`} className="chart-hint">点按图表或用方向键选择时间点</p>}
    {selected !== null && point && <p className="chart-reading">{reading}</p>}
  </div>;
}

export function TrafficReadings({ active, base, query, range, rangeControl }: { active: boolean; base: string; query: string; range: Range; rangeControl: ReactNode }) {
  const realtime = useResource(signal => request<Realtime>(`${base}/realtime?${query}`, { signal }), active);
  const history = useResource(signal => request<History>(`${base}/history?${query}&range=${range}`, { signal }), active, 60000);
  const live = realtime.data;
  const ready = live?.status === "ready";
  return <>
    <Notice error={realtime.error} updatedAt={realtime.updatedAt} onRetry={() => void realtime.reload()} />
    <div className="traffic-numbers">
      {([["to_origin", "发往内网", ArrowDownLeft], ["to_public", "返回公网", ArrowUpRight]] as const).map(([direction, label, Icon]) => <div key={direction}><span><Icon size={16} />{label}<small>实时</small></span><strong>{ready ? <>{bytes(live.rates[direction], true).split(" ")[0]} <small>{bytes(live.rates[direction], true).split(" ")[1]}</small></> : "—"}</strong></div>)}
    </div>
    {live && !ready && <p className="helper" role="status">{live.status === "collecting" ? "正在采集实时速率…" : "采集暂未更新，请稍后重试。"}</p>}
    <Notice error={history.error} updatedAt={history.updatedAt} onRetry={() => void history.reload()} />
    <div className="traffic-trend-heading"><h3>速率趋势</h3>{rangeControl}</div>
    {!history.data && history.busy && <Loading />}
    {history.data && <><TrafficChart history={history.data} /><div className="traffic-total"><span>时段累计</span><strong>{bytes(history.data.total.to_origin + history.data.total.to_public)}</strong><small>发往内网 {bytes(history.data.total.to_origin)} · 返回公网 {bytes(history.data.total.to_public)}</small></div></>}
    {live?.sampled_at && <p className="traffic-updated">速率更新于 {dateText(live.sampled_at)}</p>}
  </>;
}
