/** Isolated Host regression: a silent search must not strand file tools. */
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PROTOCOL_VERSION } from "../packages/shared/dist/protocol.js";
import { assert, assertToolSuccess, shortJson } from "./e2e/assert.mjs";
import { withScenario } from "./e2e/fixture.mjs";
import { resolveHostBinary } from "./e2e/host.mjs";
import { configureSession, createSession } from "./e2e/session.mjs";
import { waitFor } from "./e2e/wait.mjs";

const root = await mkdtemp(join(tmpdir(), "pi-search-admission-"));
try {
  const windows = process.platform === "win32";
  const rg = join(root, windows ? "rg.cmd" : "rg");
  await writeFile(rg, windows
    ? '@echo off\r\npowershell.exe -NoProfile -NonInteractive -Command "Set-Content -Path started -Value $PID; Start-Sleep -Seconds 30"\r\n'
    : '#!/bin/sh\necho $$ >started\nexec sleep 30\n', { mode: 0o700 });
  delete process.env.PI_DESKTOP_DISABLE_RG;
  process.env.PI_DESKTOP_RG = rg;
  await withScenario("search-admission", async ({ host, workspace }) => {
    const a = await createSession(host, workspace, "Search");
    const b = await createSession(host, workspace, "Independent file tools");
    for (const session of [a, b]) await configureSession(host, session, "agent", "auto");
    const marker = join(workspace, "started");
    const search = (toolCallId) => ({ sessionId: a.id, toolCallId, toolName: "Grep" });
    for (const mode of ["yield", "cancel"]) {
      const call = search(mode);
      const running = host.call("tools.execute", { ...call, args: { pattern: "needle" }, mode: "agent" }, 8000);
      // Observe early RPC failure even if waiting for the marker also fails.
      running.catch(() => {});
      try {
        await waitFor(() => existsSync(marker), 5000, "silent rg startup");
        const started = Date.now();
        if (mode === "cancel") await host.call("tools.abort", call);
        const path = `${mode}.txt`;
        const write = await host.call("tools.execute", {
          sessionId: b.id, toolCallId: `write-${mode}`, toolName: "Write",
          mode: "agent", args: { path, content: "verified\n" },
        }, 5000);
        const elapsed = Date.now() - started;
        assertToolSuccess(write, `write-${mode}`);
        const result = await running;
        assert(!result.ok && (mode === "cancel" ? result.errorCode === "TOOL_ABORTED"
          : result.content?.truncated && result.content?.retryable), `unexpected search: ${shortJson(result)}`);
        const read = await host.call("tools.execute", {
          sessionId: b.id, toolCallId: `read-${mode}`, toolName: "Read", mode: "agent", args: { path },
        }, 3000);
        assertToolSuccess(read, `read-${mode}`);
        assert(JSON.stringify(read.content).includes("verified"), "wrong file content");
        const pid = Number((await readFile(marker, "utf8")).trim());
        assert(Number.isInteger(pid) && pid > 0, "missing child PID");
        await waitFor(() => {
          try { process.kill(pid, 0); return false; } catch (error) { return error.code === "ESRCH"; }
        }, 2000, "rg process cleanup");
        const budget = (await host.call("app.health")).toolBudget;
        assert(budget.active === 0 && budget.queued === 0, shortJson(budget));
        console.log(`PASS search ${mode}: Write ${elapsed}ms; read verified, child gone, queue empty`);
      } finally {
        await host.call("tools.abort", call).catch(() => {});
        await running.catch(() => {});
        await rm(marker, { force: true });
      }
    }
  }, resolveHostBinary(), root, PROTOCOL_VERSION);
} finally {
  await rm(root, { recursive: true, force: true });
}
