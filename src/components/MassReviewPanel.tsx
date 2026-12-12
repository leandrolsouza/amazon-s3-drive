import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { t } from "../i18n";
import type { MassReview } from "../types";

export function MassReviewPanel({ review, bucket, bucketId, enabled }: {
  review: MassReview;
  bucket: string;
  bucketId?: number;
  enabled: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const [confirmed, setConfirmed] = useState(false);
  const approve = async () => {
    setBusy(true);
    setFailed(false);
    try {
      await invoke("approve_mass_review", { bucketId: bucketId ?? null, revision: review.revision });
      setConfirmed(true);
    } catch {
      setFailed(true);
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className="notification-warning mass-review" aria-label={t("Bulk change protection")}>
      <strong role="alert">{t("Sync paused for {0} · {1} of {2} files affected", bucket, review.affected, review.tracked)}</strong>
      <details>
        <summary>{t("Review changes")}</summary>
        <p>{t(review.source === "scan" ? "Bucket check" : "Local queue")} · {t("Deletions: {0} · Renames: {1}", review.deletions, review.renames)}</p>
        <p>{t("Examples from this batch")}</p>
        <ul>{review.examples.map((key) => <li key={key} className="mono">{key}</li>)}</ul>
        <p>{t("Only continue if you recognize these changes. Otherwise leave sync paused and check the folder and bucket.")}</p>
        {failed && <p role="alert">{t("Could not release this batch. Check the connection and review the latest changes.")}</p>}
        <button type="button" className="btn-primary-compact" disabled={!enabled || busy || confirmed} onClick={approve}>
          {t(busy ? "Checking…" : "Approve batch and resume")}
        </button>
      </details>
    </section>
  );
}
