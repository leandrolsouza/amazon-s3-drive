import { forwardRef, useEffect, useImperativeHandle, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { DeletionReview } from "../types";
import { t } from "../i18n";

export interface DeletionReviewHandle { open: () => void }

export const DeletionReviewPanel = forwardRef<DeletionReviewHandle, {
  bucketId?: number;
  paused?: boolean;
  onReviewsChange?: (reviews: DeletionReview[]) => void;
}>(function DeletionReviewPanel({ bucketId, paused = false, onReviewsChange }, ref) {
  const [open, setOpen] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const dialog = useRef<HTMLDialogElement>(null);
  useImperativeHandle(ref, () => ({ open: () => setOpen(true) }), []);
  const [reviews, setReviews] = useState<DeletionReview[]>([]);
  const [busy, setBusy] = useState(false);
  const resolving = useRef(false);
  const revision = useRef(0);
  const [error, setError] = useState("");
  const visible = open && reviews.length > 0;
  useEffect(() => {
    if (!visible) return;
    const previousFocus = document.activeElement as HTMLElement | null;
    const element = dialog.current;
    if (element?.showModal) element.showModal();
    else element?.setAttribute("open", "");
    return () => previousFocus?.focus();
  }, [visible]);
  useEffect(() => {
    if (!reviews.length) { setOpen(false); setSelected(new Set()); }
  }, [reviews]);
  useEffect(() => {
    onReviewsChange?.(reviews);
  }, [onReviewsChange, reviews]);
  useEffect(() => {
    let mounted = true;
    let loading = false;
    const refresh = async () => {
      if (loading || resolving.current) return;
      const requestedRevision = revision.current;
      loading = true;
      try {
        const pending = bucketId === undefined
          ? await invoke<DeletionReview[]>("get_deletion_reviews")
          : await invoke<DeletionReview[]>("get_bucket_deletions", { id: bucketId });
        if (mounted && requestedRevision === revision.current && Array.isArray(pending)) setReviews(pending);
      } catch { /* O próximo ciclo tenta novamente. */ }
      finally { loading = false; }
    };
    void refresh();
    const timer = setInterval(refresh, 2000);
    return () => { mounted = false; clearInterval(timer); };
  }, [bucketId]);
  const resolve = async (items: DeletionReview[], restore: boolean) => {
    if (resolving.current) return;
    resolving.current = true;
    revision.current += 1;
    setBusy(true);
    setError("");
    try {
      for (const item of items) {
        if (bucketId === undefined) {
          await invoke("resolve_deletion", { review: item, restore });
        } else {
          await invoke("resolve_bucket_deletion", { id: bucketId, review: item, restore });
        }
        setReviews((current) => current.filter((r) => r.s3_key !== item.s3_key));
        setSelected((current) => { const next = new Set(current); next.delete(item.s3_key); return next; });
      }
    } catch (cause) {
      setError(t("Could not complete the operation. {0}", String(cause)));
    } finally {
      resolving.current = false;
      setBusy(false);
    }
  };
  if (!reviews.length) return null;
  const selectedReviews = reviews.filter((item) => selected.has(item.s3_key));
  const deletable = selectedReviews.filter((item) => !item.other_side_changed);
  return <>
    <div className="deletion-review-banner" role="region" aria-label={t("Review deletions")}>
      <strong>{reviews.length} {t("deletion(s) awaiting review")}</strong>
      <button type="button" className="btn-compact" onClick={() => setOpen(true)}>{t("Review deletions")}</button>
    </div>
    {visible && createPortal(<dialog ref={dialog} className="deletion-review-drawer" aria-label={t("Review deletions")}
      onCancel={(event) => { event.preventDefault(); if (!busy) setOpen(false); }}>
      <header className="deletion-review-heading">
        <div><h2>{t("Review deletions")}</h2><span>{reviews.length} {t("deletion(s) awaiting review")}</span></div>
        <button type="button" autoFocus disabled={busy} onClick={() => setOpen(false)}>{t("Close")}</button>
      </header>
      <div className="deletion-review-intro">
        <p>{t("Files will not be removed or restored automatically. Before deletion, a copy will be saved in .s3-drive-trash on the side where deletion takes place.")}</p>
        {paused && <p role="status">{t("Start syncing this bucket to complete the review.")}</p>}
        {error && <p role="alert">{error}</p>}
        <label><input type="checkbox" disabled={busy || paused} checked={selectedReviews.length === reviews.length}
          onChange={(event) => setSelected(event.target.checked ? new Set(reviews.map((item) => item.s3_key)) : new Set())} />{t("Select all")}</label>
      </div>
      <ul className="deletion-review-list">{reviews.map((item) => {
        const slash = item.s3_key.lastIndexOf("/");
        return <li key={item.s3_key} className={item.other_side_changed ? "has-conflict" : undefined}>
          <label className="deletion-review-file"><input type="checkbox" disabled={busy || paused}
            aria-label={t("Select {0}", item.s3_key)} checked={selected.has(item.s3_key)}
            onChange={(event) => setSelected((current) => {
              const next = new Set(current);
              if (event.target.checked) next.add(item.s3_key); else next.delete(item.s3_key);
              return next;
            })} /><span><strong>{item.s3_key.slice(slash + 1)}</strong>
              {slash >= 0 && <small className="mono">{item.s3_key.slice(0, slash + 1)}</small>}</span></label>
          <p>{t("— deleted") + " "}{item.deleted_side === "local" ? t("on this computer") : t("in S3")}</p>
          {(item.queued || item.other_side_changed) && <p className="deletion-review-conflict">{item.queued
            ? t(" Confirm the remote revision before deleting.") : t(" Conflict: the other version was edited.")}</p>}
          <div className="deletion-review-actions">
            <button type="button" disabled={busy || paused} onClick={() => void resolve([item], true)}>{t("Restore file")}</button>
            <button type="button" disabled={busy || paused} onClick={() => void resolve([item], false)}>{t("Confirm deletion")}</button>
          </div>
        </li>;
      })}</ul>
      <footer className="deletion-review-footer">
        <span role="status">{busy ? t("Processing…") : t("{0} selected", selectedReviews.length)}</span>
        <div className="deletion-review-actions">
          <button type="button" disabled={busy || paused || !selectedReviews.length} onClick={() => void resolve(selectedReviews, true)}>{t("Restore selected")}</button>
          <button type="button" disabled={busy || paused || !deletable.length} onClick={() => void resolve(deletable, false)}>{t("Confirm selected deletions without conflicts")}</button>
        </div>
      </footer>
    </dialog>, document.body)}
  </>;
});
