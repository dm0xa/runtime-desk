import { useState } from "react";
import { fmtSize, parseHumanBytes } from "../lib/format";
import { BroomIcon, CheckIcon, ChevronDownIcon, ChevronUpIcon, TriangleAlertIcon, XIcon } from "./icons";

/** One prune stage as the backend reported it. A stage arrives twice — running, then ok or
 *  failed — because docker prune prints nothing until it is done. */
export type PruneStep = { label: string; state: "running" | "ok" | "failed"; output: string; error: string };

/** What the prune card draws. It lives in App state, so navigating between pages or closing
 *  the dialog never interrupts the reading of a running prune. */
export type PruneJob = {
  total: number;
  steps: PruneStep[];
  running: boolean;
  done: boolean;
  minimized: boolean;
  /** Combined CLI output of the whole run, from the `done` event. */
  output: string;
  /** Why the run itself could not finish (command error, not a per-stage warning). */
  error: string;
};

export type PruneEventMsg = {
  kind: "start" | "step" | "done";
  index: number;
  total: number;
  label: string;
  state: "running" | "ok" | "failed" | "";
  output: string;
  error: string;
};

export const EMPTY_PRUNE_JOB: PruneJob = { total: 0, steps: [], running: true, done: false, minimized: false, output: "", error: "" };

export function applyPruneEvent(job: PruneJob, ev: PruneEventMsg): PruneJob {
  if (ev.kind === "start") return { ...EMPTY_PRUNE_JOB, total: ev.total, running: ev.total > 0, done: ev.total === 0 };
  if (ev.kind === "done") {
    return {
      ...job,
      running: false,
      done: true,
      output: ev.output || job.output,
      error: ev.error || job.error,
      // A failure must not sit inside a collapsed pill the user never opens.
      minimized: ev.state === "failed" ? false : job.minimized,
    };
  }
  const steps = job.steps.slice();
  const prev = steps[ev.index - 1];
  steps[ev.index - 1] = {
    label: ev.label,
    state: ev.state === "ok" || ev.state === "failed" ? ev.state : "running",
    output: ev.output || prev?.output || "",
    error: ev.error || prev?.error || "",
  };
  return { ...job, steps, running: !job.done, minimized: ev.state === "failed" ? false : job.minimized };
}

/** Bytes Docker said it reclaimed, summed over the per-command totals it prints. */
function reclaimedBytes(output: string): number {
  let total = 0;
  for (const line of output.split("\n")) {
    const m = line.match(/Total reclaimed space:\s*([\d.]+)\s*([kKmMgGtT]?[bB])/);
    if (m) total += parseHumanBytes(`${m[1]}${m[2]}`);
  }
  return total;
}

function StepIcon({ state }: { state: PruneStep["state"] }) {
  if (state === "ok") return <CheckIcon size={11} />;
  if (state === "failed") return <TriangleAlertIcon size={11} />;
  return <span className="prune-spin" aria-hidden="true" />;
}

/**
 * Prune progress as a background task, not a modal: the dialog closes when the run starts,
 * the card floats above the status bar, and minimizing it leaves a one-row pill so every
 * page stays usable. An in-flight run cannot be dismissed, only minimized — the CLI would
 * keep running with nothing on screen saying so.
 */
export function PruneProgress({ job, onMinimize, onExpand, onDismiss }: {
  job: PruneJob;
  onMinimize: () => void;
  onExpand: () => void;
  onDismiss: () => void;
}) {
  const [details, setDetails] = useState(false);
  const settled = job.steps.filter((s) => s.state !== "running").length;
  const failed = job.steps.filter((s) => s.state === "failed").length;
  const current = job.steps.find((s) => s.state === "running");
  const reclaimed = job.done ? reclaimedBytes(job.output) : 0;
  const title = job.done
    ? failed
      ? `Prune finished with ${failed} warning${failed === 1 ? "" : "s"}`
      : "Prune finished"
    : "Pruning unused data";
  const sub = job.done
    ? job.error && failed === 0
      ? job.error.split("\n")[0]
      : reclaimed > 0
        ? `${fmtSize(reclaimed)} reclaimed`
        : "Nothing to reclaim"
    : current
      ? `${current.label} · ${settled} of ${job.total} done`
      : `Finishing · ${settled} of ${job.total} done`;
  const evidence = job.steps
    .map((s) => ({ label: s.label, body: (s.output || s.error).trim() }))
    .filter((s) => s.body)
    .map((s) => `${s.label}\n${s.body}`)
    .join("\n\n") || job.error;

  if (job.minimized) {
    return (
      <div className={`prune-card prune-card-min ${job.done ? (failed ? "failed" : "done") : "running"}`}>
        <button className="prune-min-main" onClick={onExpand} title="Show prune progress" aria-label="Show prune progress">
          <span className="prune-min-icon" aria-hidden="true">
            {job.done ? (failed ? <TriangleAlertIcon size={13} /> : <CheckIcon size={13} />) : <span className="prune-spin" />}
          </span>
          <span className="prune-min-copy">
            <span className="prune-min-title">{title}</span>
            <span className="prune-min-sub">{sub}</span>
          </span>
          <ChevronUpIcon size={14} />
        </button>
        {job.done && (
          <button className="icon-plain prune-card-btn" onClick={onDismiss} title="Dismiss" aria-label="Dismiss prune progress">
            <XIcon size={13} />
          </button>
        )}
      </div>
    );
  }

  return (
    <section className={`prune-card ${job.done ? (failed ? "failed" : "done") : "running"}`} role="status" aria-live="polite" aria-label="Prune unused data">
      <div className="prune-card-head">
        <span className="prune-card-icon" aria-hidden="true"><BroomIcon size={14} /></span>
        <div className="prune-card-heading">
          <div className="prune-card-title">{title}</div>
          <div className="prune-card-sub">{sub}</div>
        </div>
        <div className="prune-card-tools">
          {job.done && (
            <button className="icon-plain prune-card-btn" onClick={onDismiss} title="Dismiss" aria-label="Dismiss prune progress">
              <XIcon size={13} />
            </button>
          )}
          <button className="icon-plain prune-card-btn" onClick={onMinimize} title="Minimize" aria-label="Minimize prune progress">
            <ChevronDownIcon size={14} />
          </button>
        </div>
      </div>

      <div
        className={job.running ? "prune-bar running" : "prune-bar"}
        role="progressbar"
        aria-label="Prune progress"
        aria-valuemin={0}
        aria-valuemax={job.total}
        aria-valuenow={settled}
      >
        <span className="prune-bar-fill" style={{ width: `${job.total ? (settled / job.total) * 100 : 0}%` }} />
      </div>

      {job.steps.length > 0 && (
        <div className="prune-steps">
          {job.steps.map((s, i) => (
            <div className={`prune-step ${s.state}`} key={`${i}-${s.label}`}>
              <span className="prune-step-icon" aria-hidden="true"><StepIcon state={s.state} /></span>
              <span className="prune-step-label">{s.label}</span>
              {s.state === "failed" && <span className="prune-step-note">failed</span>}
            </div>
          ))}
        </div>
      )}

      {evidence && (
        <>
          <button className="notice-link prune-details-toggle" onClick={() => setDetails(!details)} aria-expanded={details}>
            {details ? "Hide details" : "Details"}
          </button>
          {details && <pre className="prune-log" title="The CLI's own output">{evidence}</pre>}
        </>
      )}
    </section>
  );
}
