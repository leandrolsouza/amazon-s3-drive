import { fireEvent, render, screen } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { expect, it, vi } from "vitest";
import { StorageCostForecast } from "../components/StorageCostForecast";
import { S3MonthlySpend } from "../components/S3MonthlySpend";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

it("automatically estimates costs from persisted completed transfers without manual inputs", async () => {
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "get_local_transfer_usage") return {
      month: "2026-11", upload_bytes: 5 * 1024 ** 3, download_bytes: 20 * 1024 ** 3,
      started_at: "2026-11-18T12:00:00Z",
    };
    return { storage: [{ start_gb: 0, end_gb: null, usd_per_gb: 0.02 }],
      transfer: [{ start_gb: 0, end_gb: 10, usd_per_gb: 0.1 }, { start_gb: 10, end_gb: null, usd_per_gb: 0.05 }] };
  });
  render(<StorageCostForecast storageUsd={99} storageBytes={10 * 1024 ** 3} region="sa-east-1" />);
  expect(await screen.findByText(/1,70/)).toBeInTheDocument();
  expect(screen.getByText("20,0 GB")).toBeInTheDocument();
  expect(screen.queryByRole("spinbutton")).not.toBeInTheDocument();
});

it("does not present unavailable local usage as zero cost", async () => {
  vi.mocked(invoke).mockRejectedValue(new Error("Unavailable"));
  render(<StorageCostForecast storageUsd={0.5} region="us-east-1" />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Não foi possível carregar o consumo local.");
  expect(screen.queryByText(/0,50/)).toBeInTheDocument();
});

it("queries billing only on request and labels an incomplete response as a subtotal", async () => {
  vi.mocked(invoke).mockClear().mockResolvedValueOnce({
    fetched_at: "2026-01-10T00:00:00Z",
    start: "2026-01-01",
    end_exclusive: "2026-01-11",
    estimated: true,
    partial: true,
    rows: [{ usage_type: "DataTransfer-Out-Bytes", usd: 2.5 }],
  });
  render(<S3MonthlySpend />);
  expect(invoke).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Consultar gasto do mês" }));
  expect(await screen.findByText("Subtotal da primeira página")).toBeInTheDocument();
  expect(vi.mocked(invoke).mock.calls).toEqual([["get_s3_monthly_spend"]]);
});
