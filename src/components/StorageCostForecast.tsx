import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { t, locale } from "../i18n";
import { formatBytes } from "../pages/StatusView";

interface PriceTier { start_gb: number; end_gb: number | null; usd_per_gb: number; }
interface PublicPrices { storage: PriceTier[]; transfer: PriceTier[]; }
interface TransferUsage { month: string; upload_bytes: number; download_bytes: number; started_at: string | null; }
interface Props { storageUsd: number; storageBytes?: number; region: string; customEndpoint?: boolean; }
function tieredCost(volume: number, tiers: PriceTier[]) {
  return tiers.reduce((cost, tier) => cost + Math.max(0, Math.min(volume, tier.end_gb ?? volume) - tier.start_gb) * tier.usd_per_gb, 0);
}
export function StorageCostForecast({ storageUsd, storageBytes = 0, region, customEndpoint }: Props) {
  const usd = new Intl.NumberFormat(locale, { style: "currency", currency: "USD", maximumFractionDigits: 4 });
  const [usage, setUsage] = useState<TransferUsage | null>(null);
  const [usageFailed, setUsageFailed] = useState(false);
  const [prices, setPrices] = useState<PublicPrices | null>(null);
  const [loadingPrices, setLoadingPrices] = useState(false);
  useEffect(() => {
    let disposed = false;
    const refresh = () => invoke<TransferUsage>("get_local_transfer_usage")
      .then((result) => { if (!disposed) { setUsage(result); setUsageFailed(false); } })
      .catch(() => { if (!disposed) setUsageFailed(true); });
    void refresh();
    const timer = window.setInterval(() => void refresh(), 5000);
    return () => { disposed = true; window.clearInterval(timer); };
  }, []);
  useEffect(() => {
    setPrices(null);
    setLoadingPrices(Boolean(region && !customEndpoint));
    if (!region || customEndpoint) return;
    let disposed = false;
    invoke<PublicPrices>("get_s3_public_prices")
      .then((result) => { if (!disposed && result) setPrices(result); })
      .catch(() => {})
      .finally(() => { if (!disposed) setLoadingPrices(false); });
    return () => { disposed = true; };
  }, [region, customEndpoint]);
  const downloadGb = usage ? usage.download_bytes / 1024 ** 3 : null;
  const transferUsd = downloadGb === null || customEndpoint ? null
    : prices?.transfer.length ? tieredCost(downloadGb, prices.transfer)
    : region === "us-east-1" ? downloadGb * 0.09 : null;
  const monthlyStorage = prices?.storage.length ? tieredCost(storageBytes / 1024 ** 3, prices.storage) : storageUsd;
  const totalUsd = transferUsd === null || usageFailed ? null : monthlyStorage + transferUsd;
  return (
    <section className="analytics-breakdown cost-forecast" aria-labelledby="cost-forecast-title">
      <h3 id="cost-forecast-title">{t("Automatic usage estimate")}</h3>
      <p>{t("Completed transfers this month (UTC)")}{usage ? ` · ${usage.month}` : ""}</p>
      {usageFailed && <p role="alert">{t("Could not load local usage.")}</p>}
      {!usage && !usageFailed && <p role="status">{t("Loading metrics…")}</p>}
      <dl className="cost-forecast-totals" aria-live="polite">
        <div><dt>{t("Uploaded by this app")}</dt><dd>{usage && !usageFailed ? formatBytes(usage.upload_bytes) : "—"}</dd></div>
        <div><dt>{t("Downloaded by this app")}</dt><dd>{usage && !usageFailed ? formatBytes(usage.download_bytes) : "—"}</dd></div>
      </dl>
      <p>{usage?.started_at ? t("Recorded since {0}", new Date(usage.started_at).toLocaleString(locale)) : usage ? t("No completed transfers recorded this month.") : ""}</p>
      {loadingPrices && <p role="status">{t("Fetching AWS rates…")}</p>}
      <p>{t("Local history covers completed sync transfers on this device from this version onward. Earlier usage, other apps, partial transfers and retries are not included.")}</p>
      <p>{t("Transfer estimate before shared free allowances. AWS rates are fetched automatically; us-east-1 uses USD 0.09/GB when unavailable.")}</p>
      {totalUsd !== null && totalUsd > 0 && <div className="cost-share" aria-hidden="true">
        <span style={{ width: (100 * monthlyStorage / totalUsd) + "%" }} />
      </div>}
      <dl className="cost-forecast-totals cost-legend" aria-live="polite">
        <div><dt>{t("Storage")}</dt><dd>{usd.format(monthlyStorage)}</dd></div>
        <div><dt>{t("Internet egress")}</dt><dd>{transferUsd === null || usageFailed ? "—" : usd.format(transferUsd)}</dd></div>
        <div className="cost-forecast-total"><dt>{t("Monthly storage + recorded transfers")}</dt><dd>{totalUsd === null ? "—" : usd.format(totalUsd)}</dd></div>
      </dl>
      <p>{t("The forecast uses tracked volume and the configured storage class. It excludes requests, retrieval, acceleration, per-object minimums, and taxes.")}</p>
    </section>
  );
}
