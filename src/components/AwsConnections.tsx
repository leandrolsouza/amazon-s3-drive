import { FormEvent, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { AwsConnection } from "../types";
import { t } from "../i18n";

export function AwsConnections({ connections, onSaved, disabled, onBusyChange }: {
  connections: AwsConnection[];
  onSaved: (connection: AwsConnection) => void;
  disabled?: boolean;
  onBusyChange?: (busy: boolean) => void;
}) {
  const [editing, setEditing] = useState<AwsConnection | "new" | null>(null);
  const [name, setName] = useState("");
  const [region, setRegion] = useState("us-east-1");
  const [accessKey, setAccessKey] = useState("");
  const [secretKey, setSecretKey] = useState("");
  const [token, setToken] = useState("");
  const [iamRole, setIamRole] = useState(false);
  const [endpoint, setEndpoint] = useState("");
  const [pathStyle, setPathStyle] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  function open(connection?: AwsConnection) {
    setEditing(connection ?? "new");
    setName(connection?.name ?? "");
    setRegion(connection?.aws_region || "us-east-1");
    setIamRole(connection?.use_iam_role ?? false);
    setEndpoint(connection?.endpoint_url ?? "");
    setPathStyle(connection?.force_path_style ?? false);
    setAccessKey(""); setSecretKey(""); setToken(""); setError(""); setNotice("");
  }

  async function save(event: FormEvent) {
    event.preventDefault();
    if (busy || !editing) return;
    setBusy(true); setError(""); setNotice("");
    onBusyChange?.(true);
    try {
      const connection = await invoke<AwsConnection>("save_aws_connection", { input: {
        id: editing === "new" ? null : editing.id,
        name: name.trim(), endpoint_url: endpoint.trim() || null, force_path_style: pathStyle,
        creds: { access_key_id: accessKey.trim(), secret_access_key: secretKey,
          session_token: token.trim() || null, region: region.trim(), use_iam_role: iamRole },
      } });
      setAccessKey(""); setSecretKey(""); setToken("");
      onSaved(connection);
      setNotice(t(editing === "new" ? "Connection added. Choose it when adding a sync."
        : "Connection updated. Only its syncs were paused; start them to use the new credentials."));
      setEditing(null);
    } catch (error) { setError(String(error)); }
    finally { setBusy(false); onBusyChange?.(false); }
  }

  return <section className="settings-group bucket-card" aria-labelledby="connections-title">
    <div className="bucket-card-heading">
      <h3 id="connections-title">{t("AWS connections")}</h3>
      <button type="button" className="btn-primary-compact" disabled={busy || disabled} onClick={() => open()}>{t("Add connection")}</button>
    </div>
    <p>{t("Each connection has its own credentials. Syncs from different accounts can run at the same time.")}</p>
    <ul className="connection-list">
      {connections.map((connection) => <li key={connection.id}>
        <div><strong>{connection.name}</strong><span className="prop-sub">{connection.aws_account_id || (connection.endpoint_url ? t("Custom S3 endpoint") : t("Account verified when credentials are updated"))}</span></div>
        <button type="button" className="btn-compact" disabled={busy || disabled} onClick={() => open(connection)}
          aria-label={t("Update credentials for {0}", connection.name)}>{t("Update credentials")}</button>
      </li>)}
    </ul>
    {editing && <form className="site-form" onSubmit={(event) => void save(event)}>
      <fieldset className="bucket-fields" disabled={busy || disabled}>
        <legend>{t(editing === "new" ? "New connection" : "Update connection")}</legend>
        <label>{t("Connection name")}<input type="text" value={name} maxLength={80} required onChange={(event) => setName(event.target.value)} autoComplete="off" /></label>
        <label>{t("Connection region")}<input type="text" value={region} required onChange={(event) => setRegion(event.target.value)} /></label>
        <label className="check-inline"><input type="checkbox" checked={iamRole} disabled={editing !== "new"}
          onChange={(event) => setIamRole(event.target.checked)} />{t("Use environment IAM role")}</label>
        {!iamRole && <>
          <label>Access Key ID<input type="text" value={accessKey} required minLength={20} maxLength={20} autoComplete="off" spellCheck={false}
            onChange={(event) => setAccessKey(event.target.value)} /></label>
          <label>Secret Access Key<input type="password" value={secretKey} required minLength={40} maxLength={40} autoComplete="new-password"
            onChange={(event) => setSecretKey(event.target.value)} /></label>
          <label>{t("Session token (optional)")}<input type="password" value={token} autoComplete="new-password" onChange={(event) => setToken(event.target.value)} /></label>
        </>}
        <label>{t("Connection endpoint (optional)")}<input type="url" value={endpoint} disabled={editing !== "new"}
          placeholder="https://s3.example.com" onChange={(event) => setEndpoint(event.target.value)} /></label>
        <label className="check-inline"><input type="checkbox" checked={pathStyle} disabled={editing !== "new"}
          onChange={(event) => setPathStyle(event.target.checked)} />{t("Force path-style addressing")}</label>
        <div className="bucket-actions">
          <button type="submit" className="btn-primary-compact">{t(busy ? "Please wait…" : "Save connection")}</button>
          <button type="button" className="btn-compact" onClick={() => { setEditing(null); setAccessKey(""); setSecretKey(""); setToken(""); setError(""); }}>{t("Cancel")}</button>
        </div>
      </fieldset>
    </form>}
    {error && <p role="alert" className="field-error">{error}</p>}
    {notice && <p role="status">{notice}</p>}
  </section>;
}
