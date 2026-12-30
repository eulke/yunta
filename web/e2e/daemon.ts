import { type ChildProcess, execFileSync, spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export const YUNTA_BIN =
  process.env.YUNTA_BIN ??
  process.env.YUNTA_E2E_BIN ??
  path.resolve(process.cwd(), "../target/debug/yunta");
export const WEB_DIST =
  process.env.YUNTA_WEB_DIST ?? path.resolve(process.cwd(), "../target/web-dist");

export interface DaemonHandle {
  child: ChildProcess;
  logPath: string;
  repoDir: string;
  homeDir: string;
  sockPath: string;
  extraPathDir?: string;
}

export function makeShortTmpDir(prefix: string): string {
  // Prefer `/tmp` when present so Unix domain socket paths stay well below macOS's 104-byte limit.
  const base = fs.existsSync("/tmp") ? "/tmp" : os.tmpdir();
  return fs.mkdtempSync(path.join(base, prefix));
}

export function buildIsolatedEnv(opts: {
  homeDir: string;
  sockPath: string;
  extraPathDir?: string;
  noBrowser?: boolean;
}): NodeJS.ProcessEnv {
  const cleanEnv: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("YUNTA_")) {
      cleanEnv[key] = value;
    }
  }
  // Without the machine's own `PATH`: the daemon asks each CLI it finds there for its models.
  const dirs = [opts.extraPathDir, "/usr/bin", "/bin", "/usr/sbin", "/sbin"];
  return {
    ...cleanEnv,
    HOME: opts.homeDir,
    YUNTA_SOCKET: opts.sockPath,
    YUNTA_WEB_DIST: WEB_DIST,
    PATH: dirs.filter(Boolean).join(path.delimiter),
    ...(opts.noBrowser ? { YUNTA_NO_BROWSER: "1" } : {}),
  };
}

export function initGitRepo(repoDir: string): void {
  fs.mkdirSync(repoDir, { recursive: true });
  execFileSync("git", ["init", "-q", "-b", "main"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["config", "user.email", "e2e@yunta.local"], {
    cwd: repoDir,
    stdio: "pipe",
  });
  execFileSync("git", ["config", "user.name", "Yunta E2E"], {
    cwd: repoDir,
    stdio: "pipe",
  });
}

export async function startLocalDaemon(opts: {
  repoDir: string;
  homeDir: string;
  sockPath: string;
  logPath: string;
  extraPathDir?: string;
  providers?: Record<string, string>;
}): Promise<{ handle: DaemonHandle; status: Record<string, unknown> }> {
  // Unless this says no, the daemon asks the network for the public price list.
  const ownConfig = path.join(opts.homeDir, ".yunta/config.yaml");
  if (!fs.existsSync(ownConfig)) {
    fs.mkdirSync(path.dirname(ownConfig), { recursive: true });
    fs.writeFileSync(ownConfig, "prices: { source: off }\n");
  }
  const logFd = fs.openSync(opts.logPath, "w");
  const child = spawn(YUNTA_BIN, ["daemon", "start", "--socket", opts.sockPath], {
    cwd: opts.repoDir,
    env: { ...buildIsolatedEnv(opts), ...opts.providers },
    stdio: ["ignore", logFd, logFd],
  });
  fs.closeSync(logFd);

  let exitedCode: number | null = null;
  let exitedSignal: NodeJS.Signals | null = null;
  child.once("exit", (code, signal) => {
    exitedCode = code;
    exitedSignal = signal;
  });

  const handle: DaemonHandle = {
    child,
    logPath: opts.logPath,
    repoDir: opts.repoDir,
    homeDir: opts.homeDir,
    sockPath: opts.sockPath,
    ...(opts.extraPathDir ? { extraPathDir: opts.extraPathDir } : {}),
  };

  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    if (exitedCode !== null || exitedSignal !== null) {
      const log = fs.existsSync(opts.logPath) ? fs.readFileSync(opts.logPath, "utf8") : "";
      throw new Error(
        `yunta daemon exited early (code=${exitedCode}, signal=${exitedSignal}):\n${log}`,
      );
    }
    if (fs.existsSync(opts.sockPath)) {
      try {
        const out = execFileSync(
          YUNTA_BIN,
          ["--socket", opts.sockPath, "--json", "daemon", "status"],
          {
            cwd: opts.repoDir,
            env: buildIsolatedEnv(opts),
            stdio: "pipe",
            encoding: "utf8",
          },
        );
        const status = JSON.parse(out) as Record<string, unknown>;
        return { handle, status };
      } catch {
        // Socket exists but daemon is still finishing bind/startup.
      }
    }
    await new Promise((r) => setTimeout(r, 100));
  }

  await stopLocalDaemon(handle);
  const log = fs.existsSync(opts.logPath) ? fs.readFileSync(opts.logPath, "utf8") : "";
  throw new Error(`Timed out waiting for yunta daemon on ${opts.sockPath}:\n${log}`);
}

async function waitForExit(child: ChildProcess, timeoutMs: number): Promise<boolean> {
  if (child.exitCode !== null || child.signalCode !== null) {
    return true;
  }
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      child.off("exit", onExit);
      resolve(false);
    }, timeoutMs);
    const onExit = () => {
      clearTimeout(timer);
      resolve(true);
    };
    child.once("exit", onExit);
  });
}

export async function stopLocalDaemon(handle: DaemonHandle | null): Promise<void> {
  if (!handle) return;
  if (handle.child.exitCode === null && handle.child.signalCode === null) {
    try {
      execFileSync(YUNTA_BIN, ["--socket", handle.sockPath, "daemon", "stop"], {
        cwd: handle.repoDir,
        env: buildIsolatedEnv(handle),
        stdio: "pipe",
        timeout: 5_000,
      });
    } catch {
      // Fall through to signal termination.
    }
    const stoppedCleanly = await waitForExit(handle.child, 5_000);
    if (!stoppedCleanly) {
      handle.child.kill("SIGTERM");
      const stoppedTerm = await waitForExit(handle.child, 3_000);
      if (!stoppedTerm) {
        handle.child.kill("SIGKILL");
        await waitForExit(handle.child, 2_000);
      }
    }
  }
}

/** The models of each provider as the CLI prints them, or why a provider has none. */
export function providerModels(handle: DaemonHandle): string {
  const { stdout, stderr } = spawnSync(
    YUNTA_BIN,
    ["--socket", handle.sockPath, "provider", "models"],
    { cwd: handle.repoDir, env: buildIsolatedEnv(handle), encoding: "utf8" },
  );
  return stdout + stderr;
}

/**
 * The link that opens the web app of a daemon on this machine. It works once and for one minute, so
 * the walk that uses it asks for it.
 */
export function mintLocalOpenUrl(handle: Omit<DaemonHandle, "child" | "logPath">): string {
  const out = execFileSync(YUNTA_BIN, ["--socket", handle.sockPath, "--json", "open"], {
    cwd: handle.repoDir,
    env: buildIsolatedEnv({
      homeDir: handle.homeDir,
      sockPath: handle.sockPath,
      ...(handle.extraPathDir ? { extraPathDir: handle.extraPathDir } : {}),
      noBrowser: true,
    }),
    stdio: "pipe",
    encoding: "utf8",
  });
  const parsed = JSON.parse(out) as { web_url?: string };
  if (!parsed.web_url) {
    throw new Error(`yunta --json open did not return web_url: ${out}`);
  }
  return parsed.web_url;
}
