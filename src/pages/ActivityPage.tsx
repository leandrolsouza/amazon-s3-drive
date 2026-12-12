import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useSyncStore } from "../store";
import type { FileStatus } from "../types";
import { t, locale } from "../i18n";
import { runSyncCommand } from "../syncCommands";
import { Icon } from "../components/Icon";
import { FileGlyph } from "../components/FileGlyph";
import { formatBytes } from "./StatusView";

type Destination = "status" | "transfers" | "storage" | "buckets" | "config";
const filters = ["Syncing", "Pending", "Error", "Synced"] as const;

export function ActivityPage({ overview, status, navigate }: {
  overview: boolean; status: string; navigate: (page: Destination) => void;
}) {
  const { config, fileStatuses, transferProgress, syncRunning, syncAction, setFileStatuses } = useSyncStore();
  const [feedback, setFeedback] = useState("");
  const [filter, setFilter] = useState<typeof filters[number] | null>(null);
  const [limit, setLimit] = useState(50);
  const [failed, setFailed] = useState(false);
  const [revision, refresh] = useState(0);
  useEffect(() => {
    if (!config?.bucket_name || !config.local_path) return;
    let live = true;
    const before = useSyncStore.getState().fileStatuses;
    invoke<FileStatus[]>("get_sync_status").then(files => {
      if (!live) return;
      if (!Array.isArray(files)) throw Error();
      if (useSyncStore.getState().fileStatuses === before) setFileStatuses(files);
      setFailed(false);
    }).catch(() => { if (live) setFailed(true); });
    return () => { live = false; };
  }, [config, revision, setFileStatuses]);

  const { groups, recent, bytes } = useMemo(() => {
    const groups: Record<FileStatus["state"]["type"], FileStatus[]> = { Syncing: [], Pending: [], Error: [], Synced: [] };
    let bytes = 0;
    const recent: FileStatus[] = [];
    for (const file of fileStatuses) {
      groups[file.state.type].push(file);
      bytes += file.size_bytes;
      if (overview && file.last_modified) {
        const stamp = file.last_modified.replace("T", " ").slice(0, 19);
        const i = recent.findIndex(other => other.last_modified!.replace("T", " ").slice(0, 19) < stamp);
        if (i >= 0 || recent.length < 6) recent.splice(i < 0 ? recent.length : i, 0, file);
        if (recent.length > 6) recent.pop();
      }
    }
    return { groups, recent, bytes };
  }, [fileStatuses, overview]);

  const rows = useMemo(() => overview ? recent : filter ? groups[filter]
    : [...groups.Syncing, ...groups.Pending, ...groups.Error], [overview, recent, groups, filter]);

  if (!config?.bucket_name || !config.local_path) return <div className="empty-table-view">
    <h2 className="pane-title">{overview ? t("Overview") : t("Transfers")}</h2>
    <p>{t("Set up the primary bucket and local folder to see sync activity.")}</p>
    <button className="btn-primary-compact" onClick={() => navigate("config")}>{t("Settings")}</button>
  </div>;

  const total = fileStatuses.length;
  const share = total ? groups.Synced.length / total : 0;
  const labels = { Syncing: t("In progress"), Pending: t("Pending"), Error: t("Errors"), Synced: t("Synced") };
  async function perform(action: Promise<unknown>, message = "") {
    setFeedback("");
    try {
      await action;
      setFeedback(message);
      refresh(n => n + 1);
    } catch (error) { setFeedback(String(error)); }
  }
  return <div className="pane-container">
    <header className="command-bar activity-heading">
      <h2 className="pane-title">{overview ? t("Overview") : t("Transfers")}</h2>
      <button className="btn-compact" onClick={() => navigate("buckets")}><Icon name="bucket"/>{t("Connections and syncs")}</button>
    </header>
    <div className="activity-content">
      <section className="drive-summary">
        <svg viewBox="0 0 100 100" aria-hidden="true">
          <circle cx="50" cy="50" r="43" fill="none" stroke="var(--border)" strokeWidth="8"/>
          <circle cx="50" cy="50" r="43" fill="none" stroke="var(--accent)" strokeWidth="8" pathLength="100"
            strokeDasharray={share * 100 + " 100"} transform="rotate(-90 50 50)"/>
          <text x="50" y="56" textAnchor="middle">{total ? Math.floor(groups.Synced.length * 100 / total) + "%" : "—"}</text>
        </svg>
        <div><small>{t("PRIMARY BUCKET")} · {config.aws_region}</small>
          <h3>{config.bucket_name}</h3><span>{status} · {t("{0} of {1} synced", groups.Synced.length, total)}</span></div>
        <button className="btn-primary-compact" disabled={!!syncAction || syncRunning === null}
          onClick={() => void perform(runSyncCommand(syncRunning ? "stop_sync" : "start_sync"))}>
          <Icon name={syncRunning ? "stop" : "play"}/>{syncRunning ? t("Stop sync") : t("Start sync")}
        </button>
      </section>
      {failed && <p role="alert">{t("Could not refresh file status.")} <button onClick={() => refresh(n => n+1)}>{t("Try again")}</button></p>}
      {feedback && <p role="status">{feedback}</p>}
      {overview ? <div className="drive-metrics">
        {([
          ["status", "folder", t("Files"), total.toLocaleString(locale)],
          ["storage", "chart", t("Tracked volume"), formatBytes(bytes)],
          ["transfers", "transfer", t("Pending or in progress"), groups.Syncing.length + groups.Pending.length],
          ["transfers", "retry", t("Errors"), groups.Error.length],
        ] as const).map(([page, icon, label, value]) =>
          <button key={icon} onClick={() => { setFilter(icon === "retry" ? "Error" : null); navigate(page); }}>
            <Icon name={icon}/><strong>{value}</strong>{label}
          </button>)}
      </div> : <div className="transfer-tabs">
        <button aria-pressed={!filter} onClick={() => {setFilter(null); setLimit(50);}}>{t("Queue")}</button>
        {filters.map(key => <button key={key} aria-pressed={filter === key} onClick={() => {setFilter(key); setLimit(50);}}>
          {labels[key]} · {groups[key].length}</button>)}
      </div>}
      <div className="activity-list-title"><h3>{overview ? t("Recent activity") : filter ? labels[filter] : t("Queue")}</h3>
        <button onClick={() => navigate("status")}>{t("View files")} <Icon name="chevronRight"/></button></div>
      {!rows.length && <p className="drive-empty">{overview ? t("No recent activity.") : t("No transfers in this view.")}</p>}
      {rows.slice(0, limit).map(file => {
        const progress = file.state.type === "Syncing" && transferProgress[file.path];
        return <div key={file.path} className="activity-row">
          <FileGlyph path={file.path}/>
          <div><strong title={file.path}>{file.path}</strong>
            {overview && <small>{new Date(file.last_modified!.replace(" UTC", "Z").replace(" ", "T")).toLocaleString(locale)}</small>}
            {progress && <><small>{t(progress.operation)} · {formatBytes(progress.bytes_transferred)} / {formatBytes(progress.total_bytes)} · {progress.percent}%</small>
              <progress value={progress.percent} max={100}/></>}
            {file.state.type === "Error" && <small>{file.state.message}</small>}
          </div>
          <span>{formatBytes(file.size_bytes)}</span>
          {file.state.type === "Error" ? <button className="btn-compact"
            onClick={() => void perform(invoke("retry_file_sync", { s3Key: file.path }), t("Sync requeued for {0}", file.path))}>
            <Icon name="retry"/>{t("Retry sync")}</button> : <span className={"activity-" + file.state.type}>{labels[file.state.type]}</span>}
        </div>;
      })}
      {rows.length > limit && <button className="btn-compact" onClick={() => setLimit(n => n+50)}>{t("Show more")}</button>}
    </div>
  </div>;
}
