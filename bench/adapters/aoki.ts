// Aoki: a fork of T3 Code (github.com/rockhounds/aoki). Its code, settings, CLI and layout come from T3 Code, so this
// adapter follows t3code.ts step by step, with Aoki's own names, folders and variables. The reasons for each step are in
// t3code.ts. Window regions: T3 Code's, checked on Aoki 0.4.4 for Linux at 1600 x 1000 on 2026-12-25. Empty thread:
// composer box x 541 to 1275, y 446 to 557, first line at y 474. Open thread: composer box y 868 to 979, first line at
// y 896, messages x 544 to 1276, side panel from x 1308.
//
// Three versions of Aoki are measured. `aoki` is the published release. `aoki-words` is a build with our own Markdown
// engine and message box ("words") in place of @pierre/words and Tiptap. The message box is off by default there, so
// that adapter turns it on (composerMorphEnabled). `aoki-main` is the commit `aoki-words` starts from, without words, so
// the two differ only by words. All keep their data in ~/.aoki, so reset swaps the whole state, ~/.aoki/bin too: its
// `aoki` command starts the app that wrote it.
import { existsSync } from "node:fs";
import { basename, join } from "node:path";
import type { Adapter, AdapterContext, RunOptions, Trigger } from "../core/contracts.ts";
import { restore } from "../core/snapshot.ts";
import {
  click,
  isRealRun,
  killPids,
  moveAside,
  paste,
  pause,
  pidsFor,
  press,
  quitApp,
  resizeWindow,
  restoreSeed,
  runTool,
  setJsonKeys,
  setenv,
  waitForPid,
  waitGone,
  writeTextFile,
  type PidHints,
} from "./macos.ts";
import { waitForEndOfTurn, type SessionAgent } from "./session-log.ts";
import { checkApp, cleanSnapshotDir, missingValue, planMessage, processHints } from "./support.ts";
import { AGENT_EXECUTABLES } from "../core/agents.ts";

const BUNDLE_ID = "io.github.rockhounds.aoki";
const VENDOR_DIR = "~/.aoki";
const TELEMETRY_ENV = "AOKI_TELEMETRY_ENABLED";
const APP_LAUNCH_TIMEOUT_MS = 30_000;
const QUIT_TIMEOUT_MS = 10_000;
const WINDOW = { w: 1600, h: 1000 };
const NEW_THREAD_WORDING = 'ADES.md 3.1: "New thread (A3) | unknown, find in pilot"';
const AOKI_CLI = "~/.aoki/bin/aoki";
const AOKI_CLI_MISSING =
  "~/.aoki/bin/aoki is missing: open Aoki once in this account, or install it in Settings > About > aoki command";
const PROJECT_SETTLE_MS = 3_000;
const COMPOSER_FOCUS = { x: 700, y: 472 };
const NEW_THREAD_FOCUS_MS = 500;
const APP_BOOT_MS = 8_000;
const SETTINGS_PATH = "~/.aoki/userdata/settings.json";
const SEED_PATHS = [".aoki/userdata", ".aoki/bin"];
const DATA_DIRS = ["~/.aoki/userdata", "~/.aoki/bin", "~/Library/Application Support/aoki-v2"];
const CLIENT_SETTINGS = "~/.aoki/userdata/client-settings.json";
const CLIENT_SETTINGS_FIXED = { sidebarThreadSortOrder: "created_at" };

const SERVER_HINTS: PidHints = { names: ["aoki"] };

export interface AokiCalibration {
  newThreadShortcut: string | null;
}

export const calibration: AokiCalibration = { newThreadShortcut: "cmd+n" };

export function serverSettings(agent: SessionAgent, model: string | null, effort: string | null): string {
  const instanceId = agent === "codex" ? "codex" : "claudeAgent";
  const effortId = agent === "codex" ? "reasoningEffort" : "effort";
  const selection: Record<string, unknown> = { instanceId, model };
  if (effort !== null) selection.options = [{ id: effortId, value: effort }];
  const settings = {
    defaultModelSelection: model === null ? null : selection,
    ...(model === null ? {} : { textGenerationModelSelection: selection }),
    defaultRuntimeMode: "full-access",
    defaultThreadEnvMode: "worktree",
    newWorktreesStartFromOrigin: false,
    enableProviderUpdateChecks: false,
  };
  return `${JSON.stringify(settings, null, 2)}\n`;
}

export interface AokiState {
  agent: SessionAgent;
  model: string | null;
  effort: string | null;
  pid: number | null;
  since: number;
}

function setTelemetry(ctx: AdapterContext): void {
  setenv(ctx, TELEMETRY_ENV, "false");
}

function sessionLogCwdPrefix(ctx: AdapterContext): string {
  return join(ctx.home, ".aoki", "worktrees", basename(ctx.worktree));
}

interface AokiVersion {
  id: string;
  name: string;
  appName: string;
  /** Client settings this version is measured with, next to the ones every version gets. */
  clientSettings?: Record<string, unknown>;
}

function aokiAdapter(version: AokiVersion): Adapter {
  const APP_NAME = version.appName;
  const APP_PATH = `/Applications/${APP_NAME}.app`;
  const APP_HINTS: PidHints = { bundlePaths: [APP_PATH], names: [APP_NAME] };
  const state: AokiState = { agent: "claude", model: null, effort: null, pid: null, since: 0 };
  const pidOrZero = (): number => state.pid ?? 0;
  return {
    id: version.id,
    name: version.name,
    family: "EL-SDK",
    agents: ["claude", "codex"],
    calibration: {
      appName: APP_NAME,
      bundleId: BUNDLE_ID,
      composerRect: { x: 548, y: 448, w: 720, h: 48 },
      activeComposerRect: { x: 545, y: 880, w: 720, h: 36 },
      threadRect: { x: 270, y: 60, w: 1020, h: 760 },
      focusClick: null,
      masks: [{ x: 1300, y: 60, w: 300, h: 240 }],
      drive: "cdp",
      dataDirs: DATA_DIRS,
      launchAgents: [],
    },
    login: { kind: "agent-cli", files: [], signIn: null },
    orchestrationTrigger: "Use delegate_task to split this build across sub-agents and coordinate their work.",
    orchestrationWorkers: "sessions",
    get timed(): Adapter["timed"] {
      const newThread: Trigger[] =
        calibration.newThreadShortcut === null ? [] : [{ kind: "keys", combo: calibration.newThreadShortcut }];
      return {
        launch: [{ kind: "open", appPath: APP_PATH }],
        newThread,
        send: [{ kind: "enter" }],
        longThread: [{ kind: "keys", combo: "cmd+1" }],
        shortThread: [{ kind: "keys", combo: "cmd+2" }],
      };
    },
    installCheck: () => checkApp(APP_NAME, APP_PATH),
    async reset(ctx: AdapterContext): Promise<void> {
      isRealRun(ctx);
      const appPids = await pidsFor(ctx, APP_HINTS);
      quitApp(ctx, APP_NAME);
      const alive = await waitGone(ctx, appPids, QUIT_TIMEOUT_MS);
      killPids(ctx, alive);
      const servers = await pidsFor(ctx, SERVER_HINTS);
      if (!ctx.dryRun && servers.length > 0) {
        throw new Error(`t3 server survived reset: ${servers.join(", ")}`);
      }
      moveAside(ctx, version.id, DATA_DIRS);
      restoreSeed(ctx, version.id, SEED_PATHS);
      setJsonKeys(ctx, CLIENT_SETTINGS, { ...CLIENT_SETTINGS_FIXED, ...version.clientSettings });
      const dir = cleanSnapshotDir();
      if (ctx.dryRun) ctx.log(planMessage("restoreSnapshot", [dir, "(apply)"]));
      else restore(dir, ctx.home, { apply: true });
    },
    async configure(ctx: AdapterContext, options: RunOptions): Promise<void> {
      isRealRun(ctx);
      if (options.agent === "own") throw new Error("Aoki runs Claude and Codex only (ADES.md 3.1)");
      state.agent = options.agent;
      state.model = options.model;
      state.effort = options.effort;
      setTelemetry(ctx);
      writeTextFile(ctx, SETTINGS_PATH, serverSettings(options.agent, options.model, options.effort));
      if (!ctx.dryRun && !existsSync(join(ctx.home, ".aoki", "bin", "aoki"))) throw new Error(AOKI_CLI_MISSING);
      runTool(ctx, [AOKI_CLI, "project", "add", "--title", "arena", ctx.worktree]);
      if ((await pidsFor(ctx, APP_HINTS)).length > 0) {
        runTool(ctx, [AOKI_CLI, "app", ctx.worktree]);
        await pause(ctx, PROJECT_SETTLE_MS);
      }
    },
    async launch(ctx: AdapterContext): Promise<{ pid: number }> {
      isRealRun(ctx);
      for (const name of Object.keys(ctx.env).sort()) setenv(ctx, name, ctx.env[name]!);
      setTelemetry(ctx);
      runTool(ctx, ["open", APP_PATH]);
      const pid = await waitForPid(ctx, APP_HINTS, APP_LAUNCH_TIMEOUT_MS);
      if (!ctx.dryRun && pid === null) throw new Error(`${APP_NAME} did not start within 30 s`);
      state.pid = pid;
      await resizeWindow(ctx, pidOrZero(), WINDOW);
      await pause(ctx, APP_BOOT_MS);
      runTool(ctx, [AOKI_CLI, "app", ctx.worktree]);
      await pause(ctx, PROJECT_SETTLE_MS);
      return { pid: pidOrZero() };
    },
    async newThread(ctx: AdapterContext): Promise<void> {
      isRealRun(ctx);
      const shortcut =
        calibration.newThreadShortcut ??
        missingValue(ctx, "newThreadShortcut", NEW_THREAD_WORDING, "<newThreadShortcut>");
      await press(ctx, pidOrZero(), shortcut);
      await pause(ctx, NEW_THREAD_FOCUS_MS);
      await click(ctx, pidOrZero(), COMPOSER_FOCUS);
      state.since = Date.now();
    },
    async send(ctx: AdapterContext, text: string): Promise<void> {
      isRealRun(ctx);
      state.since = Date.now();
      await paste(ctx, pidOrZero(), text);
      await press(ctx, pidOrZero(), "enter");
    },
    async waitDone(ctx: AdapterContext, timeoutMs: number): Promise<{ done: boolean; reason: string }> {
      isRealRun(ctx);
      if (ctx.dryRun) {
        ctx.log(
          planMessage("waitForEndOfTurn", [`agent=${state.agent}`, `cwd=${ctx.worktree}`, `timeoutMs=${timeoutMs}`]),
        );
        return { done: true, reason: "dry run" };
      }
      return waitForEndOfTurn({
        ctx,
        agent: state.agent,
        cwd: ctx.worktree,
        since: state.since || Date.now(),
        timeoutMs,
        pollMs: 2000,
        cwdPrefix: sessionLogCwdPrefix(ctx),
        idleFallback: false,
      });
    },
    sessionLogCwdPrefix,
    async quit(ctx: AdapterContext): Promise<void> {
      isRealRun(ctx);
      const appPids = await pidsFor(ctx, APP_HINTS);
      quitApp(ctx, APP_NAME);
      const alive = await waitGone(ctx, appPids, QUIT_TIMEOUT_MS);
      if (!ctx.dryRun) {
        const list = alive.length === 0 ? "none" : alive.join(",");
        ctx.log(`quit: attributed processes still alive after ${QUIT_TIMEOUT_MS / 1000} s: ${list}`);
      }
    },
    processes: () =>
      processHints({ bundlePaths: [APP_PATH], vendorDirs: [VENDOR_DIR], agentExecutables: [...AGENT_EXECUTABLES] }),
  };
}

export const aoki = aokiAdapter({ id: "aoki", name: "Aoki", appName: "Aoki (Beta)" });

export const aokiMain = aokiAdapter({ id: "aoki-main", name: "Aoki without words", appName: "Aoki Main (Beta)" });

export const aokiWords = aokiAdapter({
  id: "aoki-words",
  name: "Aoki with words",
  appName: "Aoki Words (Beta)",
  clientSettings: { composerMorphEnabled: true },
});
