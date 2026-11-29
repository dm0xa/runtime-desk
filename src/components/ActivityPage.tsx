import { useEffect, useState } from "react";
import { ACTIVITY_STEP_MS, activityCpuPeak, activitySampleAt, activitySnapshot, activitySparkPoints, activityTotals, subscribeActivity, type ActivitySnapshot } from "../lib/activity";
import { fmtBytes, fmtSize, fmtSpan } from "../lib/format";
import { isKubernetesName } from "../lib/origin";
import { memoryPressure } from "../lib/memoryGuard";
import { useLiveWindow } from "../lib/liveWindow";
import type { ContainerStat } from "../types";
import { Sparkline } from "./Sparkline";
import { ChartAxis } from "./ChartAxis";
import { WindowSwitch } from "./WindowSwitch";
import { SortableTh } from "./SortTh";
import { FingerprintIcon } from "./icons";

/** Columns the container table can be ordered by. */
type SortKey = "name" | "cpu" | "mem" | "net" | "block" | "pids";
/** The chosen order belongs to the reader, so it survives tab switches, relaunches and a
 *  profile change — same `runtimeDesk.*` store as the window and the tab. */
const SORT_STORE_KEY = "runtimeDesk.activitySort";
/** A first click on a metric wants the busiest container at the top; a name wants A→Z. */
const FIRST_DIR: Record<SortKey, 1 | -1> = { name: 1, cpu: -1, mem: -1, net: -1, block: -1, pids: -1 };
/** How the order reads in the panel subtitle. */
const SORT_LABEL: Record<SortKey, string> = { name: "name", cpu: "CPU", mem: "memory", net: "network", block: "block I/O", pids: "PIDs" };

type Sort = { key: SortKey; dir: 1 | -1 };

/** The remembered order, or CPU highest-first — the order the table shipped with. */
function savedSort(): Sort {
  try {
    const raw = JSON.parse(localStorage.getItem(SORT_STORE_KEY) ?? "null") as { key?: unknown; dir?: unknown } | null;
    if (raw && typeof raw.key === "string" && raw.key in FIRST_DIR && (raw.dir === 1 || raw.dir === -1)) {
      return { key: raw.key as SortKey, dir: raw.dir };
    }
  } catch { /* private mode, or a value an older build wrote */ }
  return { key: "cpu", dir: -1 };
}

/** What a header sorts by. I/O reads the sum of both directions: the cell prints the pair,
 *  and "busiest" means the total, not whichever half happens to be listed first. */
function sortValue(s: ContainerStat, key: SortKey): string | number {
  switch (key) {
    case "name": return s.name.toLowerCase();
    case "cpu": return s.cpu;
    case "mem": return s.mem;
    case "net": return s.net_rx + s.net_tx;
    case "block": return s.block_read + s.block_write;
    case "pids": return s.pids;
  }
}

export function ActivityPage({ toolOk, profileRunning, profile, vmMemoryBytes, onInvestigate }: {
  toolOk: boolean;
  profileRunning: boolean;
  profile: string;
  /** Guest allocation, so an "unlimited" container's ceiling reads as the VM, not a limit. */
  vmMemoryBytes: number;
  /** Row action: hand the container to Sherlock, the one page that shows everything attached. */
  onInvestigate: (id: string) => void;
}) {
  const [snap, setSnap] = useState<ActivitySnapshot>(() => activitySnapshot());
  useEffect(() => subscribeActivity(() => setSnap(activitySnapshot())), []);
  const win = useLiveWindow();
  const [sort, setSort] = useState<Sort>(savedSort);
  useEffect(() => {
    try { localStorage.setItem(SORT_STORE_KEY, JSON.stringify(sort)); } catch { /* private mode */ }
  }, [sort]);
  /** A new column takes its own first direction; the same column flips. */
  const toggleSort = (key: SortKey) => setSort((prev) => (prev.key === key
    ? { key, dir: prev.dir === 1 ? -1 : 1 }
    : { key, dir: FIRST_DIR[key] }));

  // Ties fall back to the name, so rows do not swap places on every tick when the metric
  // is equal (the common case: several idle containers at 0.0%).
  const stats = [...snap.stats].sort((a, b) => {
    const av = sortValue(a, sort.key);
    const bv = sortValue(b, sort.key);
    if (av < bv) return -sort.dir;
    if (av > bv) return sort.dir;
    return a.name.localeCompare(b.name);
  });
  const totalCpu = stats.reduce((n, s) => n + s.cpu, 0);
  const totalMem = stats.reduce((n, s) => n + s.mem, 0);
  const netRx = stats.reduce((n, s) => n + s.net_rx, 0);
  const netTx = stats.reduce((n, s) => n + s.net_tx, 0);
  const blockRead = stats.reduce((n, s) => n + s.block_read, 0);
  const blockWrite = stats.reduce((n, s) => n + s.block_write, 0);
  const totalPids = stats.reduce((n, s) => n + s.pids, 0);
  // One fixed scale for every row, taken from the recorded history so rows stay
  // comparable and stop rescaling as the busiest container changes.
  const rowCeiling = Math.max(1, activityCpuPeak(win));
  const totals = activityTotals();
  const cpuHistory = totals.cpu.slice(-win);
  const windowPeak = Math.max(0, ...cpuHistory);
  const ceiling = Math.max(100, windowPeak * 1.05);
  const memHistory = totals.mem.slice(-win);
  const memPeak = Math.max(0, ...memHistory);
  const netHistory = totals.netRxRate.slice(-win);
  const netPeak = Math.max(0, ...netHistory);
  const netRateNow = totals.netRxRate[totals.netRxRate.length - 1] ?? 0;
  /** How much of the selected window a series holds, in the reader's own terms. */
  const recordedLabel = (n: number) => n >= win
    ? `last ${fmtSpan(win)}`
    : `${fmtSpan((n * ACTIVITY_STEP_MS) / 1000)} of ${fmtSpan(win)} recorded`;
  // Same threshold the OOM guard in the App uses, so the page and the notices agree.
  const pressure = memoryPressure(stats, vmMemoryBytes);
  const pressuredIds = new Set(pressure.map((p) => p.id));
  /** The monitor starts when this page mounts, so the first tick has no sample to show. The
   *  page must say "reading" instead of asserting 0% and "No running containers". */
  const loading = toolOk && profileRunning && !snap.error && snap.at === 0;
  /** `snap.at` is the accounting tick's stamp and moves even when the child says nothing, so
   *  only the last real sample can tell a stalled stream from a healthy one. The 1 s check
   *  re-renders when the verdict flips (and while a gap lasts, so the count keeps up), never
   *  on a healthy page whose samples arrive every second. */
  const [gap, setGap] = useState({ stale: false, seconds: 0 });
  useEffect(() => {
    const check = () => {
      const at = activitySampleAt();
      const seconds = at > 0 ? Math.floor((Date.now() - at) / 1000) : 0;
      const stale = toolOk && profileRunning && !snap.error && seconds > 6;
      setGap((prev) => (prev.stale === stale && (!stale || prev.seconds === seconds)
        ? prev
        : { stale, seconds }));
    };
    check();
    const id = setInterval(check, 1000);
    return () => clearInterval(id);
  }, [toolOk, profileRunning, snap.error]);
  const stale = gap.stale;
  const staleSeconds = gap.seconds;

  return (
    <div className="activity-page">
      <section className="panel">
        <div className="section-head">
          <div>
            <h3>Live totals</h3>
            <p className="muted">Streamed from <code>docker stats</code> at about 1 Hz while the monitor is on.</p>
          </div>
          <WindowSwitch />
        </div>

        {!toolOk && <p className="muted">Docker CLI is not installed — live stats come from <code>docker stats</code>.</p>}
        {toolOk && !profileRunning && <p className="muted">Profile <code>{profile}</code> is stopped. Start it to collect stats.</p>}
        {snap.error && <p className="muted">{snap.error}</p>}
        {loading && <p className="muted" role="status">Reading the first sample from <code>docker stats</code>…</p>}
        {stale && <p className="muted">No sample for {staleSeconds}s — these are the last numbers read.</p>}
        {pressure.length > 0 && (
          <p className="diag-summary attention">
            {pressure.slice(0, 3).map((p) => p.unbounded
              ? `${p.name} holds ${fmtBytes(p.used)} of the ${fmtBytes(p.limit)} VM with no limit`
              : `${p.name} is at ${p.pct.toFixed(0)}% of its ${fmtBytes(p.limit)} limit`,
            ).join(" · ")}
            {pressure.length > 3 ? ` · +${pressure.length - 3} more` : ""}
            {" — Docker OOM-kills at 100%; set a limit or reduce the workload."}
          </p>
        )}

        {toolOk && profileRunning && !snap.error && (
          <>
            <div className="activity-chart">
              <div className="activity-chart-head">
                <span className="strip-label">Total CPU · last {fmtSpan(win)}</span>
                <span className="activity-chart-value">{loading ? "—" : `${totalCpu.toFixed(1)}%`}</span>
                <span className="muted activity-chart-peak">
                  {cpuHistory.length > 1
                    ? `peak ${windowPeak.toFixed(1)}% · ${recordedLabel(cpuHistory.length)}`
                    : "collecting samples…"}
                </span>
              </div>
              <Sparkline
                values={cpuHistory}
                slots={win} fit
                ceiling={ceiling}
                height={80}
                label={`Total CPU across containers over the last ${fmtSpan(win)}`}
              />
              <ChartAxis seconds={(cpuHistory.length * ACTIVITY_STEP_MS) / 1000} />
            </div>

            <div className="activity-summary">
              <div className="strip-item"><span className="strip-label">CPU</span><span className="strip-value">{loading ? "—" : `${totalCpu.toFixed(1)}%`}</span></div>
              <div className="strip-item"><span className="strip-label">Memory</span><span className="strip-value">{loading ? "—" : fmtBytes(totalMem)}</span></div>
              <div className="strip-item"><span className="strip-label">Network</span><span className="strip-value">{fmtSize(netRx)}</span><span className="strip-sub">received since start · {fmtSize(netTx)} sent</span></div>
              <div className="strip-item"><span className="strip-label">Block I/O</span><span className="strip-value">{fmtSize(blockRead)}</span><span className="strip-sub">{fmtSize(blockWrite)} written · since start</span></div>
              <div className="strip-item"><span className="strip-label">PIDs</span><span className="strip-value">{totalPids}</span></div>
            </div>

            <div className="trend-grid">
              <div className="trend-card">
                <div className="trend-head">
                  <span className="inv-metric-label">Memory</span>
                  <span className="trend-value">{fmtBytes(totalMem)}</span>
                </div>
                <Sparkline values={memHistory} slots={win} fit ceiling={Math.max(memPeak * 1.2, 1)} label={`Total memory across containers over the last ${fmtSpan(win)}`} />
                <ChartAxis seconds={(memHistory.length * ACTIVITY_STEP_MS) / 1000} />
                <span className="inv-metric-sub">peak {fmtBytes(memPeak)} · {recordedLabel(memHistory.length)}</span>
              </div>
              <div className="trend-card">
                <div className="trend-head">
                  <span className="inv-metric-label">Network in</span>
                  <span className="trend-value">{fmtSize(netRateNow)}/s</span>
                </div>
                <Sparkline values={netHistory} slots={win} fit label={`Network receive rate across containers over the last ${fmtSpan(win)}`} />
                <ChartAxis seconds={(netHistory.length * ACTIVITY_STEP_MS) / 1000} />
                <span className="inv-metric-sub">
                  {totals.netRxRate.length > 0 ? `peak ${fmtSize(netPeak)}/s · ${fmtSize(netRx)} received since start` : "waiting for a second sample…"}
                </span>
              </div>
            </div>
          </>
        )}
      </section>

      {toolOk && profileRunning && !snap.error && (
        <section className="panel">
          <div className="section-head">
            <div>
              <h3>Containers</h3>
              <p className="muted">
                {loading
                  ? "Waiting for the first sample."
                  : `${stats.length} running · sorted by ${SORT_LABEL[sort.key]}, ${sort.key === "name"
                    ? (sort.dir === 1 ? "A→Z" : "Z→A")
                    : (sort.dir === -1 ? "highest first" : "lowest first")}; every sparkline shares one scale.`}
              </p>
            </div>
          </div>

          <div className="activity-table-wrap">
            <table className="table activity-table">
              <thead>
                <tr>
                  <SortableTh active={sort.key === "name"} dir={sort.dir} onToggle={() => toggleSort("name")}>Container</SortableTh>
                  <SortableTh
                    active={sort.key === "cpu"} dir={sort.dir} onToggle={() => toggleSort("cpu")}
                    title={`CPU over the last ${fmtSpan(win)}, one vertical scale shared by every row`}
                  >
                    CPU history <span className="activity-scale">0–{rowCeiling.toFixed(1)}%</span>
                  </SortableTh>
                  <SortableTh active={sort.key === "mem"} dir={sort.dir} onToggle={() => toggleSort("mem")} title="Memory in use, not its share of the limit">Memory</SortableTh>
                  <SortableTh active={sort.key === "net"} dir={sort.dir} onToggle={() => toggleSort("net")} title="Received plus sent since the container started">Network I/O</SortableTh>
                  <SortableTh active={sort.key === "block"} dir={sort.dir} onToggle={() => toggleSort("block")} title="Read plus written since the container started">Block I/O</SortableTh>
                  <SortableTh active={sort.key === "pids"} dir={sort.dir} onToggle={() => toggleSort("pids")}>PIDs</SortableTh>
                  <th className="activity-actions">Actions</th>
                </tr>
              </thead>
              <tbody>
                {stats.length === 0 && <tr><td colSpan={7} className="empty">{loading ? "Reading the first sample…" : "No running containers."}</td></tr>}
                {stats.map((s) => (
                  <tr key={s.id}>
                    <td style={{ fontWeight: 600 }} title={s.name}>{isKubernetesName(s.name) && <span className="k8s-chip" title="Created by the profile's Kubernetes cluster, not by you">k8s</span>}{s.name}</td>
                    <td>
                      <div className="ap-cpu">
                        <svg className="ap-spark" viewBox="0 0 120 22" preserveAspectRatio="none" aria-hidden="true">
                          <line className="activity-spark-base" x1="0" y1="21.5" x2="120" y2="21.5" />
                          <polyline points={activitySparkPoints(s.id, 120, 22, rowCeiling, win)} fill="none" stroke="var(--green)" strokeWidth="1.4" strokeLinejoin="round" />
                        </svg>
                        <span>{s.cpu.toFixed(1)}%</span>
                      </div>
                    </td>
                    <td>
                      <div className={`ap-mem${pressuredIds.has(s.id) ? " pressure" : ""}`} title={`${s.mem_pct.toFixed(0)}% of ${fmtBytes(s.mem_limit)}${pressuredIds.has(s.id) ? " — Docker OOM-kills at 100%" : ""}`}>
                        <span className="ap-mem-bar" aria-hidden="true"><span style={{ width: `${Math.min(100, s.mem_pct)}%` }} /></span>
                        <span>{fmtBytes(s.mem)}{s.mem_limit ? <span className="muted"> / {fmtBytes(s.mem_limit)}</span> : null}</span>
                      </div>
                    </td>
                    <td className="muted">↓ {fmtSize(s.net_rx)} · ↑ {fmtSize(s.net_tx)}</td>
                    <td className="muted">{fmtSize(s.block_read)} / {fmtSize(s.block_write)}</td>
                    <td className="muted">{s.pids}</td>
                    <td className="activity-actions">
                      <button
                        className="icon-btn"
                        aria-label={`Open ${s.name} in Sherlock`}
                        title="Open in Sherlock"
                        onClick={() => onInvestigate(s.id)}
                      >
                        <FingerprintIcon size={15} />
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}
    </div>
  );
}
