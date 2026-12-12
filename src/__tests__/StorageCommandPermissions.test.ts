/// <reference types="vite/client" />
import capability from "../../src-tauri/capabilities/default.json";
import permission from "../../src-tauri/permissions/main.toml?raw";
import { expect, it } from "vitest";

it("allows the storage screen commands through the main window capability", () => {
  const allowedCommands = permission.match(/commands\.allow\s*=\s*\[([\s\S]*?)\]/)?.[1];

  expect(capability.windows).toContain("main");
  expect(capability.permissions).toContain("allow-main-commands");
  expect(permission).toContain('identifier = "allow-main-commands"');
  for (const command of ["get_local_transfer_usage", "get_s3_public_prices", "get_s3_monthly_spend"]) {
    expect(allowedCommands).toContain(`"${command}"`);
  }
});
