// A daemon of its own for each walk that needs an agent, over a project the walk writes. Its CLIs
// are the protocol doubles, so no real one of the machine runs.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { test as base, expect } from "@playwright/test";
import {
  buildIsolatedEnv,
  type DaemonHandle,
  initGitRepo,
  makeShortTmpDir,
  mintLocalOpenUrl,
  providerModels,
  startLocalDaemon,
  stopLocalDaemon,
  WEB_DIST,
  YUNTA_BIN,
} from "./daemon";
import { type Clis, HAS_DOUBLES, plantClis } from "./doubles";

/** The project of a walk: its configuration, and the nodes of each of its workflows. */
interface Project {
  /** Without a configuration, `yunta init` supplies it and installs the bundled packs. */
  config?: string;
  /** The nodes of each workflow. One that uses `inputs.request` asks for it. */
  workflows?: Record<string, string>;
  /** What each of its files says, by path. A plan is refused when it says it read one it lacks. */
  files?: Record<string, string>;
}

export interface Yunta {
  /** The checkout this test starts in, inside its temporary directory. */
  readonly checkout: string;
  /** Starts the daemon and opens the app on it. */
  start(clis?: Clis): Promise<void>;
  /** The address of a page of the app. */
  at(page: string): string;
  config(): string;
  workflow(name: string): string;
  /** The log of a run, as the daemon holds it. */
  events(run: string): string;
}

/** A dedicated browser run must exercise its agent walks. Standalone Playwright can skip them. */
export function testOver({ config, workflows = {}, files = {} }: Project) {
  if (process.env.YUNTA_E2E_BIN && !HAS_DOUBLES) {
    throw new Error(
      "Build the test agents with `cargo build --locked -p yunta-testkit --bins`. Keep fake-claude and fake-codex next to the yunta executable.",
    );
  }
  const test = base.extend<{ yunta: Yunta }>({
    yunta: async ({ page }, use, testInfo) => {
      const root = makeShortTmpDir("yunta-own-");
      const repoDir = path.join(root, "repo");
      const homeDir = path.join(root, "home");
      const yunta = path.join(repoDir, ".yunta");
      let daemon: DaemonHandle | null = null;
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(error.message));
      try {
        initGitRepo(repoDir);
        fs.mkdirSync(path.join(yunta, "workflows"), { recursive: true });
        if (config !== undefined) fs.writeFileSync(path.join(yunta, "config.yaml"), config);
        for (const [name, nodes] of Object.entries(workflows)) {
          fs.writeFileSync(
            path.join(yunta, `workflows/${name}.yaml`),
            `version: 1
${nodes.includes("inputs.request") ? "inputs: { request: { type: text } }\n" : ""}defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
${nodes}`,
          );
        }
        for (const [name, says] of Object.entries(files)) {
          fs.mkdirSync(path.dirname(path.join(repoDir, name)), { recursive: true });
          fs.writeFileSync(path.join(repoDir, name), says);
        }
        const commit = () => {
          execFileSync("git", ["add", ".yunta", ...Object.keys(files)], { cwd: repoDir });
          execFileSync("git", ["commit", "-qm", "Set up Yunta"], { cwd: repoDir });
        };
        if (config !== undefined) commit();
        await use({
          checkout: repoDir,
          async start(clis) {
            const started = await startLocalDaemon({
              repoDir,
              homeDir,
              sockPath: path.join(root, "s.sock"),
              logPath: path.join(root, "daemon.log"),
              extraPathDir: plantClis(homeDir, clis),
            });
            daemon = started.handle;
            if (config === undefined) {
              execFileSync(YUNTA_BIN, ["--socket", daemon.sockPath, "init"], {
                cwd: repoDir,
                env: buildIsolatedEnv(daemon),
              });
              commit();
            }
            await page.goto(mintLocalOpenUrl(daemon), { waitUntil: "networkidle" });
          },
          at: (address) => new URL(address, page.url()).href,
          config: () => fs.readFileSync(path.join(yunta, "config.yaml"), "utf8"),
          workflow: (name) => fs.readFileSync(path.join(yunta, `workflows/${name}.yaml`), "utf8"),
          events(run) {
            if (!daemon) throw new Error("the daemon of the walk is not started");
            return execFileSync(YUNTA_BIN, ["--socket", daemon.sockPath, "--json", "events", run], {
              cwd: repoDir,
              env: buildIsolatedEnv(daemon),
              encoding: "utf8",
            });
          },
        });
        expect(errors).toEqual([]);
      } finally {
        if (daemon && testInfo.status !== testInfo.expectedStatus) {
          // A page without lists looks the same whatever the reason. The daemon has it.
          await testInfo.attach("models", { body: providerModels(daemon) });
        }
        await stopLocalDaemon(daemon);
        fs.rmSync(root, { recursive: true, force: true });
      }
    },
  });
  test.skip(
    !HAS_DOUBLES || !fs.existsSync(YUNTA_BIN) || !fs.existsSync(path.join(WEB_DIST, "index.html")),
    "Requires the compiled daemon and doubles, and the web bundle",
  );
  return test;
}

/** A step of a workflow that an agent takes, which hands in `summary`. */
export const agent = (name: string, more = "") => `  ${name}:
    kind: agent
    permissions: read
    network: none
    prompt: Do ${name}
    outputs: { summary: text }
${more}`;
