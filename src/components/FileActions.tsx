import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { FileStatus } from "../types";
import { t } from "../i18n";
import { Icon } from "./Icon";

export type MenuTarget = { file: FileStatus; x: number; y: number };
export function FileMenu({ target, close, preview, open, reveal, copy, inspect, retry, remove }: {
  target: MenuTarget; close: () => void; preview: () => void; open: () => void;
  reveal: () => void; copy: () => void; inspect: () => void; retry: () => void; remove: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const menu = ref.current!;
    if (menu.showModal) menu.showModal();
    else menu.setAttribute("open", "");
    menu.style.left = Math.max(6, Math.min(target.x, innerWidth - menu.offsetWidth - 6)) + "px";
    menu.style.top = Math.max(6, Math.min(target.y, innerHeight - menu.offsetHeight - 6)) + "px";
    return () => menu.close?.();
  }, [target]);
  const entries: [React.ComponentProps<typeof Icon>["name"], string, () => void][] = [
    ["eye", t("Preview"), preview], ["open", t("Open file"), open],
    ["folder", t("Reveal in Explorer / Finder"), reveal],
    ["link", t("Copy link (1 hour)"), copy], ["info", t("Inspect object metadata"), inspect],
  ];
  if (target.file.state.type === "Error") entries.push(["retry", t("Retry sync"), retry]);
  entries.push(["trash", t("Delete Object (Local + S3)"), remove]);
  return <dialog ref={ref} className="file-menu" aria-label={target.file.path}
    onCancel={close} onClick={e => { if (e.target === e.currentTarget) close(); }}
    onContextMenu={e => { e.preventDefault(); close(); }}
    onKeyDown={e => {
      if (!["ArrowDown", "ArrowUp"].includes(e.key)) return;
      e.preventDefault();
      const buttons = Array.from(e.currentTarget.querySelectorAll("button"));
      const i = buttons.findIndex(b => b === document.activeElement);
      buttons[(i + (e.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length].focus();
    }}>
    {entries.map(([icon, label, run]) => <button key={icon} onClick={() => { ref.current?.close?.(); close(); run(); }}>
      <Icon name={icon}/>{label}</button>)}
  </dialog>;
}

const images: Record<string, string> = { png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", webp: "image/webp", gif: "image/gif" };

export function FilePreview({ path, close }: { path: string; close: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [content, setContent] = useState<{ text?: string; image?: string; error?: boolean }>({});
  useEffect(() => {
    const element = dialog.current!;
    if (element.showModal) element.showModal();
    else element.setAttribute("open", "");
    let live = true;
    let url: string | undefined;
    const ext = path.split(".").pop()!.toLowerCase();
    const mime = Object.prototype.hasOwnProperty.call(images, ext) ? images[ext] : undefined;
    invoke<ArrayBuffer>("preview_local_file", { s3Key: path }).then(bytes => {
      if (!live) return;
      if (mime) {
        url = URL.createObjectURL(new Blob([bytes], { type: mime }));
        setContent({ image: url });
      } else {
        setContent({ text: new TextDecoder("utf-8", { fatal: true }).decode(bytes) });
      }
    }).catch(() => { if (live) setContent({ error: true }); });
    return () => { live = false; element.close?.(); if (url) URL.revokeObjectURL(url); };
  }, [path]);
  return <dialog className="file-preview" ref={dialog} aria-label={t("Preview")} onCancel={close}>
    <header><strong>{path}</strong><button className="btn-compact" onClick={close} aria-label={t("Close")}><Icon name="close"/></button></header>
    {content.error ? <p role="alert">{t("Preview unavailable. Use a local file up to 2 MiB in UTF-8 (TXT, MD, CSV, JSON, LOG), PNG, JPEG, GIF or WebP.")}</p>
      : content.image ? <img src={content.image} alt={path} onError={() => setContent({ error: true })}/>
      : content.text !== undefined ? <pre>{content.text || t("Empty file")}</pre> : <p role="status">{t("Loading preview…")}</p>}
  </dialog>;
}
