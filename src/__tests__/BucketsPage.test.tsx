import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { BucketsPage } from "../pages/BucketsPage";
import type { AppConfig } from "../types";
import { useSyncStore } from "../store";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const invokeMock = vi.mocked(invoke);
const config: AppConfig = {
  bucket_name: "principal",
  aws_region: "sa-east-1",
  local_path: "/drive/principal",
  s3_prefix: null,
  sync_interval_secs: 60,
  exclusion_patterns: [],
  use_iam_role: true,
  notifications: { sync_complete_enabled: true, conflict_enabled: true, error_enabled: true },
};
const bucket = {
  id: 17, bucket_name: "arquivo", aws_region: "sa-east-1",
  local_path: "/drive/arquivo", s3_prefix: "documentos/",
  enabled: false, running: false, busy: false, state: "UpToDate", error: null,
};

describe("Buckets", () => {
  beforeEach(() => {
    invokeMock.mockReset().mockImplementation(async (command) => {
      if (command === "list_sync_buckets") return [bucket];
      if (command === "list_aws_connections") return [{ id: "legacy", name: "Pessoal", aws_account_id: "111111111111", aws_region: "sa-east-1", use_iam_role: true, endpoint_url: null, force_path_style: false }];
      if (command === "get_bucket_details") return { files: [], logs: [], conflicts: [] };
      if (command === "get_bucket_deletions") return [];
      if (command === "add_sync_bucket") return bucket.id;
      return null;
    });
  });

  function renderBuckets() {
    render(<BucketsPage config={config} primaryStatus="Em dia" onOpenPrimary={vi.fn()} onOpenConfig={vi.fn()} />);
  }

  it("only releases a paused batch after explicit approval for the correct bucket", async () => {
    invokeMock.mockImplementation(async (command) => {
      if (command === "list_sync_buckets") return [{
        ...bucket, running: true, enabled: true, state: "Syncing",
        mass_review: { source: "queue", revision: "revision-1", affected: 6, tracked: 12,
          deletions: 2, renames: 1, examples: ["docs/report.txt"] },
      }];
      if (command === "approve_mass_review") throw new Error("stale");
      return [];
    });
    renderBuckets();
    const panel = within(await screen.findByRole("region", { name: "Proteção contra alterações em massa" }));
    expect(panel.getByText(/6 de 12 arquivos afetados/)).toBeInTheDocument();
    fireEvent.click(panel.getByText("Revisar alterações"));
    expect(panel.getByText("docs/report.txt")).toBeVisible();
    expect(invokeMock).not.toHaveBeenCalledWith("approve_mass_review", expect.anything());
    fireEvent.click(panel.getByRole("button", { name: "Aprovar lote e retomar" }));
    await panel.findByText(/Não foi possível liberar o lote/);
    expect(invokeMock).toHaveBeenCalledWith("approve_mass_review", { bucketId: 17, revision: "revision-1" });
  });

  it("creates a private bucket and then configures its local folder in a separate action", async () => {
    renderBuckets();
    await screen.findByRole("option", { name: /Pessoal/ });
    fireEvent.click(screen.getByRole("button", { name: "Criar novo bucket" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Nome do bucket" }), { target: { value: "novo-bucket" } });
    fireEvent.click(screen.getByRole("button", { name: "Criar bucket" }));
    await screen.findByText(/Bucket novo-bucket criado/);
    expect(invokeMock).toHaveBeenCalledWith("create_s3_bucket", { bucketName: "novo-bucket", awsRegion: "sa-east-1", connectionId: "legacy" });
    expect(invokeMock.mock.calls.some(([command]) => command === "add_sync_bucket")).toBe(false);

    fireEvent.change(screen.getByRole("textbox", { name: "Pasta local" }), { target: { value: "/drive/novo" } });
    fireEvent.click(screen.getByRole("button", { name: "Adicionar bucket" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("add_sync_bucket", {
      input: { bucket_name: "novo-bucket", aws_region: "sa-east-1", local_path: "/drive/novo", s3_prefix: null, connection_id: "legacy", sync_direction: "Bidirectional" },
    }));
    expect(invokeMock.mock.calls.some(([command]) => command === "set_bucket_sync_enabled")).toBe(false);
  });

  it("starts and loads activity by bucket ID", async () => {
    renderBuckets();
    const heading = await screen.findByRole("heading", { name: "arquivo" });
    const card = within(heading.closest("article")!);
    fireEvent.click(card.getByRole("button", { name: "Iniciar" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("set_bucket_sync_enabled", { id: 17, enabled: true }));
    fireEvent.click(card.getByRole("button", { name: "Atividade" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("get_bucket_details", { id: 17 }));
    expect(invokeMock).toHaveBeenCalledWith("get_bucket_deletions", { id: 17 });
  });

  it("uses the selected account for discovery and the new sync without pausing another account", async () => {
    invokeMock.mockImplementation(async (command) => {
      if (command === "list_aws_connections") return [
        { id: "legacy", name: "Pessoal", aws_account_id: "111111111111", aws_region: "sa-east-1", use_iam_role: true, endpoint_url: null, force_path_style: false },
        { id: "work", name: "Trabalho", aws_account_id: "222222222222", aws_region: "us-east-1", use_iam_role: false, endpoint_url: null, force_path_style: false },
      ];
      if (command === "list_sync_buckets") return [{ ...bucket, running: true, enabled: true, connection_id: "legacy" }];
      if (command === "discover_s3_buckets") return [["work-bucket", "us-east-1"]];
      if (command === "add_sync_bucket") return 18;
      return [];
    });
    renderBuckets();
    const selector = await screen.findByRole("combobox", { name: "Conexão AWS" });
    await screen.findByRole("option", { name: /Trabalho/ });
    fireEvent.change(selector, { target: { value: "work" } });
    fireEvent.click(screen.getByRole("button", { name: "Buscar buckets da conta" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("discover_s3_buckets", { connectionId: "work" }));
    const found = await screen.findByRole("combobox", { name: "Buckets encontrados" });
    fireEvent.change(found, { target: { value: "work-bucket" } });
    fireEvent.change(screen.getByRole("textbox", { name: "Pasta local" }), { target: { value: "/drive/work" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Direção da sincronização" }), { target: { value: "UploadOnly" } });
    fireEvent.click(screen.getByRole("button", { name: "Adicionar bucket" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("add_sync_bucket", { input: {
      connection_id: "work", bucket_name: "work-bucket", aws_region: "us-east-1", local_path: "/drive/work", s3_prefix: null, sync_direction: "UploadOnly",
    } }));
    expect(invokeMock.mock.calls.some(([command]) => command === "stop_sync" || command === "set_bucket_sync_enabled")).toBe(false);
  });

  it("adds a connection without replacing the primary account or starting transfers", async () => {
    const connections = [{ id: "legacy", name: "Pessoal", aws_account_id: "111111111111", aws_region: "sa-east-1", use_iam_role: true, endpoint_url: null, force_path_style: false }];
    invokeMock.mockImplementation(async (command) => {
      if (command === "list_aws_connections") return [...connections];
      if (command === "list_sync_buckets") return [bucket];
      if (command === "save_aws_connection") {
        const added = { ...connections[0], id: "work", name: "Trabalho", aws_account_id: "222222222222", aws_region: "us-east-1" };
        connections.push(added);
        return added;
      }
      return null;
    });
    useSyncStore.getState().setConfig(config);
    renderBuckets();
    fireEvent.click(screen.getByRole("button", { name: "Adicionar conexão" }));
    fireEvent.change(screen.getByLabelText("Nome da conexão"), { target: { value: "Trabalho" } });
    fireEvent.click(screen.getByLabelText("Usar IAM Role do ambiente"));
    fireEvent.click(screen.getByRole("button", { name: "Salvar conexão" }));
    await screen.findByText("Conexão adicionada. Selecione-a ao adicionar uma sincronização.");
    expect(screen.getByRole("combobox", { name: "Conexão AWS" })).toHaveValue("work");
    expect(useSyncStore.getState().config).toEqual(config);
    expect(invokeMock).toHaveBeenCalledWith("save_aws_connection", { input: {
      id: null, name: "Trabalho", endpoint_url: null, force_path_style: false,
      creds: { access_key_id: "", secret_access_key: "", session_token: null, region: "us-east-1", use_iam_role: true },
    } });
    expect(invokeMock.mock.calls.some(([command]) => ["save_credentials", "save_config", "start_sync", "stop_sync", "set_bucket_sync_enabled"].includes(command))).toBe(false);
  });
});
