import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { StrictMode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { App } from "../App";
import { initializeLocale } from "../i18n";
import { LogsView } from "../pages/LogsView";
import { useSyncStore } from "../store";
import { syncPresentation } from "../syncPresentation";
import { runSyncCommand } from "../syncCommands";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn().mockResolvedValue(() => {}) }));

const config = {
  bucket_name: "test-bucket", local_path: "/test", s3_prefix: null, aws_region: "us-east-1",
  sync_interval_secs: 60, exclusion_patterns: [], use_iam_role: true,
  notifications: { sync_complete_enabled: true, conflict_enabled: true, error_enabled: true },
};

const verified = {
  has_failed_operations: false,
  running: true, state: "UpToDate", verification: "Verified",
  last_success: "2026-01-01T12:00:00Z", needs_review: false,
  queue: { pending_count: 0, is_full: false },
} as const;

describe("UI state and recovery", () => {
  beforeEach(() => {
    useSyncStore.getState().resetStore();
    vi.mocked(invoke).mockReset().mockResolvedValue(null);
  });

  it("opens the failed items from the overview and shows live transfer progress", async () => {
    useSyncStore.getState().setConfig(config);
    vi.mocked(invoke).mockImplementation(async command => {
      if (command === "get_sync_running") return true;
      if (command === "get_sync_status") return [
        { path: "broken.csv", state: { type: "Error", message: "offline" }, size_bytes: 100, last_modified: null },
        { path: "active.csv", state: { type: "Syncing" }, size_bytes: 100, last_modified: null },
      ];
      return null;
    });
    useSyncStore.getState().setTransferProgress({
      path: "active.csv", operation: "Upload", percent: 42, bytes_transferred: 42, total_bytes: 100,
    });
    render(<App />);
    await screen.findByTestId("file-item-broken.csv");
    fireEvent.click(screen.getByRole("button", { name: "Visão geral" }));
    fireEvent.click(screen.getByRole("button", { name: "1 Erros" }));
    expect(screen.getByText("offline")).toBeInTheDocument();
    expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Em andamento · 1" }));
    expect(screen.getByRole("progressbar")).toHaveAttribute("value", "42");
  });

  it("opens the same deletion drawer from the notification and compact banner", async () => {
    useSyncStore.getState().setConfig(config);
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === "get_sync_running") return true;
      if (command === "get_deletion_reviews") return [{
        s3_key: "docs/pending.txt", local_path: "/test/docs/pending.txt", deleted_side: "local",
        other_side_changed: false, remote_etag: null, local_hash: null,
      }];
      return null;
    });
    render(<App />);
    const notification = await screen.findByTestId("notification-deletions");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    fireEvent.click(within(notification).getByRole("button", { name: "Revisar exclusões" }));
    expect(within(screen.getByRole("dialog")).getByText("pending.txt")).toBeInTheDocument();
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Fechar" }));
    fireEvent.click(within(screen.getByRole("region", { name: "Revisar exclusões" })).getByRole("button", { name: "Revisar exclusões" }));
    expect(screen.getAllByRole("dialog")).toHaveLength(1);
    expect(within(screen.getByRole("dialog")).getByText("pending.txt")).toBeInTheDocument();
  });

  it("keeps the current folder, filter and inspected object across workspace navigation", async () => {
    const files = [
      { path: "docs/first.txt", state: { type: "Synced" }, last_modified: null, size_bytes: 10 },
      { path: "docs/second.txt", state: { type: "Synced" }, last_modified: null, size_bytes: 20 },
    ];
    useSyncStore.getState().setConfig(config);
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === "get_sync_running") return true;
      if (command === "get_sync_status") return files;
      if (command === "get_object_details") return { local_path: "/test/docs/first.txt", size_bytes: 10 };
      if (command === "list_object_versions") return [];
      return null;
    });

    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Abrir Pasta" }));
    const search = screen.getByRole("textbox", { name: "Filtrar arquivos" });
    fireEvent.change(search, { target: { value: "missing" } });
    expect(screen.getByText("Nenhum arquivo corresponde a esses filtros.")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Limpar filtros" }));
    expect(search).toHaveFocus();
    fireEvent.change(search, { target: { value: "first" } });
    fireEvent.click(screen.getByRole("button", { name: "Inspecionar first.txt" }));
    const inspector = screen.getByRole("complementary", { name: "Inspector de Objeto" });
    expect(await within(inspector).findByText("/test/docs/first.txt")).toBeInTheDocument();
    expect(invoke).toHaveBeenCalledWith("get_object_details", { s3Key: "docs/first.txt" });

    const navigation = screen.getByRole("navigation", { name: /navegação principal/i });
    fireEvent.click(within(navigation).getByRole("button", { name: "Configurações" }));
    expect(screen.queryByRole("textbox", { name: "Filtrar arquivos" })).not.toBeInTheDocument();
    await act(async () => { fireEvent.click(within(navigation).getByRole("button", { name: /^Arquivos/ })); });
    expect(screen.getByRole("textbox", { name: "Filtrar arquivos" })).toHaveValue("first");
    expect(screen.getByRole("button", { name: "docs" })).toHaveAttribute("aria-current", "location");
    expect(within(screen.getByRole("complementary", { name: "Inspector de Objeto" })).getByText("/test/docs/first.txt")).toBeInTheDocument();
    expect(screen.queryByTestId("file-item-docs/second.txt")).not.toBeInTheDocument();
  });

  it("does not report ready before configuration or while stopped", () => {
    const label = () => syncPresentation(useSyncStore.getState()).text;
    expect(label()).toBe("Não configurado");
    useSyncStore.getState().setConfig(config);
    expect(label()).toBe("Estado indisponível");
    useSyncStore.getState().setSyncRunning(false);
    useSyncStore.getState().updateFileStatus("sample.txt", { type: "Pending" });
    expect(label()).toBe("Parado");
    useSyncStore.getState().setSyncAction("starting");
    expect(label()).toBe("Conectando…");
    useSyncStore.getState().setSyncAction(null);
    useSyncStore.getState().setSyncRunning(true);
    expect(label()).toBe("Sincronizando");
    useSyncStore.getState().setOnline(false);
    expect(label()).toBe("Sem conexão");
    useSyncStore.getState().setOnline(true);
    useSyncStore.getState().updateFileStatus("sample.txt", { type: "Synced" });
    expect(label()).toBe("Estado indisponível");
    useSyncStore.getState().setHealth(verified);
    expect(label()).toBe("Atualizado");
    useSyncStore.getState().setCredentialAlert("Credenciais inválidas");
    expect(label()).toBe("Verifique as credenciais");
  });

  it("requires a successful check and an empty queue before showing up to date", () => {
    const { setConfig, setHealth, updateFileStatus } = useSyncStore.getState();
    const label = () => syncPresentation(useSyncStore.getState()).text;
    setConfig(config);
    setHealth({ ...verified, verification: "Checking" });
    expect(label()).toBe("Verificando…");
    setHealth({ ...verified, state: "Error", verification: "Failed" });
    updateFileStatus("finished.txt", { type: "Synced" });
    expect(label()).toBe("Falha na verificação");
    setHealth({ ...verified, needs_review: true });
    expect(label()).toBe("Revisão necessária");
    setHealth({ ...verified, queue: { pending_count: 1, is_full: false } });
    expect(label()).toBe("Sincronizando");
    setHealth(verified);
    expect(label()).toBe("Atualizado");
    setHealth(null);
    expect(label()).toBe("Estado indisponível");
  });

  it("shows active sync files in the status bar across screens", async () => {
    await act(async () => { render(<App />); });
    const footer = within(screen.getByRole("contentinfo"));
    const { updateFileStatus, setTransferProgress } = useSyncStore.getState();
    const download = "nested/folder/download.txt";
    const firstUpload = "folder/first.txt";
    const secondUpload = "folder/second.txt";

    act(() => updateFileStatus(download, { type: "Syncing" }));
    expect(footer.getByText("download.txt")).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Logs & Diagnóstico" }));
    });
    act(() => setTransferProgress({ path: download, operation: "Download", bytes_transferred: 0, total_bytes: 0, percent: 15 }));
    expect(footer.getByText("Baixando")).toBeInTheDocument();
    expect(footer.getByText("download.txt")).toBeInTheDocument();
    expect(footer.queryByText("15%")).not.toBeInTheDocument();

    act(() => {
      updateFileStatus(firstUpload, { type: "Syncing" });
      setTransferProgress({ path: firstUpload, operation: "Upload", bytes_transferred: 42, total_bytes: 100, percent: 42 });
      updateFileStatus(secondUpload, { type: "Syncing" });
      setTransferProgress({ path: secondUpload, operation: "Upload", bytes_transferred: 0, total_bytes: 100, percent: 0 });
    });
    expect(footer.getByText("+2")).toBeInTheDocument();
    act(() => updateFileStatus(download, { type: "Synced" }));
    expect(footer.getByText("Enviando")).toBeInTheDocument();
    expect(footer.getByText("first.txt")).toBeInTheDocument();
    expect(footer.getByText("42%")).toBeInTheDocument();
    expect(footer.getByText("+1")).toBeInTheDocument();

    act(() => updateFileStatus(firstUpload, { type: "Synced" }));
    expect(footer.getByText("second.txt")).toBeInTheDocument();
    act(() => updateFileStatus(secondUpload, { type: "Synced" }));
    expect(footer.queryByText("Enviando")).not.toBeInTheDocument();
    expect(footer.queryByText("second.txt")).not.toBeInTheDocument();
  });

  it("tracks pending commands and clears credential warnings only after successful start", async () => {
    useSyncStore.getState().setConfig(config);
    useSyncStore.getState().setCredentialAlert("Credenciais inválidas");
    let finish!: () => void;
    vi.mocked(invoke).mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
    const start = runSyncCommand("start_sync");
    expect(useSyncStore.getState().syncAction).toBe("starting");
    finish();
    await start;
    expect(useSyncStore.getState().syncRunning).toBe(true);
    expect(useSyncStore.getState().credentialAlert).toBeNull();
    await runSyncCommand("stop_sync");
    expect(syncPresentation(useSyncStore.getState()).text).toBe("Parado");
  });

  it("keeps logs visible when refresh fails and allows retry", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(["[INFO] sample"]);
    render(<LogsView />);
    await screen.findByText("[INFO] sample");
    vi.mocked(invoke).mockRejectedValueOnce(new Error("failure"));
    fireEvent.click(screen.getByRole("button", { name: "Atualizar" }));
    await screen.findByRole("alert");
    expect(screen.getByText("[INFO] sample")).toBeInTheDocument();
    vi.mocked(invoke).mockResolvedValueOnce(["[INFO] recovered"]);
    fireEvent.click(screen.getByRole("button", { name: "Tentar novamente" }));
    await screen.findByText("[INFO] recovered");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("does not present a failed log load as an empty history", async () => {
    vi.mocked(invoke).mockRejectedValue(new Error("failure"));
    render(<LogsView />);
    await screen.findByRole("alert");
    expect(screen.queryByText("Nenhum registro de log encontrado.")).not.toBeInTheDocument();
  });

  it("shows folder errors and retries opening the folder", async () => {
    useSyncStore.getState().setConfig(config);
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === "open_local_folder") throw new Error("failure");
      if (command === "get_sync_running") return false;
      return null;
    });
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "Abrir no Explorer" }));
    await screen.findByText("Não foi possível abrir a pasta local.");
    vi.mocked(invoke).mockResolvedValue(null);
    fireEvent.click(screen.getByRole("button", { name: "Tentar novamente" }));
    await waitFor(() => expect(screen.queryByText("Não foi possível abrir a pasta local.")).not.toBeInTheDocument());
  });
});

describe("Startup and draft navigation", () => {
  beforeEach(() => {
    useSyncStore.getState().resetStore();
    vi.mocked(invoke).mockReset();
  });

  it("opens synchronization after loading a saved configuration", async () => {
    vi.mocked(invoke).mockImplementation(async (command) => command === "get_config" ? config : command === "get_sync_running" ? false : []);
    render(<StrictMode><App /></StrictMode>);
    await screen.findByRole("heading", { name: "Arquivos e transferências" });
    expect(screen.queryByRole("heading", { name: "Preferências do Sistema" })).not.toBeInTheDocument();
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("start_sync"));
    expect(vi.mocked(invoke).mock.calls.filter(([command]) => command === "start_sync")).toHaveLength(1);
  });

  it("does not restart an already running engine", async () => {
    vi.mocked(invoke).mockImplementation(async (command) => command === "get_config" ? config : command === "get_sync_running" ? true : []);
    render(<App />);
    await waitFor(() => expect(useSyncStore.getState().syncRunning).toBe(true));
    expect(invoke).not.toHaveBeenCalledWith("start_sync");
  });

  it("shows startup progress, reports failure and retries only on request", async () => {
    let rejectStart!: (error: Error) => void;
    vi.mocked(invoke).mockImplementation(async (command) => {
      if (command === "get_config") return config;
      if (command === "get_sync_running") return false;
      if (command === "start_sync") return new Promise((_, reject) => { rejectStart = reject; });
      return [];
    });
    render(<App />);
    await screen.findByText("Conectando e verificando arquivos…");
    await act(async () => { rejectStart(new Error("Bucket inacessível")); });
    await screen.findByText(/Não foi possível iniciar a sincronização:.*Bucket inacessível/);
    expect(vi.mocked(invoke).mock.calls.filter(([command]) => command === "start_sync")).toHaveLength(1);
    vi.mocked(invoke).mockImplementation(async (command) => command === "get_sync_running" ? false : []);
    fireEvent.click(screen.getByRole("button", { name: "Tentar novamente" }));
    await waitFor(() => expect(useSyncStore.getState().syncRunning).toBe(true));
    expect(screen.queryByText(/Não foi possível iniciar a sincronização:/)).not.toBeInTheDocument();
  });

  it("opens the setup guide for an unconfigured app", async () => {
    vi.mocked(invoke).mockImplementation(async (command) => command === "get_config" ? { ...config, bucket_name: "", local_path: "" } : []);
    render(<App />);
    await screen.findByRole("list", { name: "Etapas da configuração inicial" });
    expect(screen.queryByRole("heading", { name: "Objetos & Transferências" })).not.toBeInTheDocument();
    expect(invoke).not.toHaveBeenCalledWith("start_sync");
  });

  it("keeps unsaved edits when switching between screens", async () => {
    useSyncStore.getState().setConfig(config);
    vi.mocked(invoke).mockResolvedValue([]);
    await act(async () => { render(<App />); });
    fireEvent.click(screen.getByRole("button", { name: "Configurações" }));
    fireEvent.change(screen.getByLabelText("Nome do Bucket S3"), { target: { value: "draft-bucket" } });
    fireEvent.click(screen.getByRole("button", { name: "Logs & Diagnóstico" }));
    fireEvent.click(screen.getByRole("button", { name: "Configurações" }));
    expect(screen.getByLabelText("Nome do Bucket S3")).toHaveValue("draft-bucket");
    expect(screen.getByText("Alterações não salvas")).toBeVisible();
    expect(useSyncStore.getState().config).toEqual(config);
  });
});

describe("Language preference", () => {
  it("defaults to English and switches the interface to Portuguese after saving", async () => {
    initializeLocale(undefined);
    useSyncStore.getState().resetStore();
    vi.mocked(invoke).mockReset().mockResolvedValue(null);

    try {
      render(<App />);
      expect(document.documentElement).toHaveAttribute("lang", "en-US");
      expect(screen.getByRole("button", { name: "Settings" })).toBeInTheDocument();
      const selector = screen.getByRole("combobox", { name: "Language" });
      expect(selector).toHaveValue("en-US");

      fireEvent.change(selector, { target: { value: "pt-BR" } });

      await screen.findByRole("button", { name: "Configurações" });
      expect(invoke).toHaveBeenCalledWith("set_language", { language: "pt-BR" });
      expect(document.documentElement).toHaveAttribute("lang", "pt-BR");
      expect(screen.getByRole("combobox", { name: "Idioma" })).toHaveValue("pt-BR");
    } finally {
      initializeLocale("pt-BR");
    }
  });
});
