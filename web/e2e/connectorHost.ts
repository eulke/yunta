import { execFileSync } from "node:child_process";
import { createHash, createHmac } from "node:crypto";
import fs from "node:fs";
import { createServer } from "node:http";
import path from "node:path";
import { gzipSync } from "node:zlib";

import { test as base, expect, type Page } from "@playwright/test";
import type { MethodName, MethodParams } from "../src/protocol/generated";
import { jira, providerApis, publicURL, slack } from "./connectorProviders";
import {
  type DaemonHandle,
  initGitRepo,
  makeShortTmpDir,
  mintLocalOpenUrl,
  startLocalDaemon,
  stopLocalDaemon,
  YUNTA_BIN,
} from "./daemon";

const archive = (name: string) => {
  const bin = path.dirname(YUNTA_BIN);
  const tar = execFileSync("tar", ["-C", bin, "-cf", "-", `yunta-bridge-${name}`], {
    env: { ...process.env, COPYFILE_DISABLE: "1" },
    maxBuffer: 256 * 1024 * 1024,
  });
  return gzipSync(tar, { level: 1 });
};

function secretService(root: string) {
  const keys = path.join(root, "keys");
  const executable = path.join(root, "secret-tool");
  const config = path.join(root, "stores.json");
  fs.mkdirSync(keys, { mode: 0o700 });
  fs.writeFileSync(
    executable,
    `#!/bin/sh
set -eu
umask 077
cd "$(dirname "$0")/keys"
op=$1
shift
if [ "$op" = store ]; then
  [ "$1" = --label=Yunta ] || exit 2
  shift
fi
[ "$#" = 2 ] && [ "$1" = yunta-connector ] || exit 2
case "$2" in ""|*/*|.*|-*) exit 2 ;; esac
case "$op" in
  store) set -C; cat > "$2" ;;
  lookup) [ -f "$2" ] || exit 1; cat "$2" ;;
  clear) [ -f "$2" ] || exit 1; rm "$2" ;;
  *) exit 2 ;;
esac
`,
    { mode: 0o700 },
  );
  fs.writeFileSync(
    config,
    JSON.stringify({
      deployment: "browser-test",
      standalone: { kind: "secret_service", executable },
      organizations: { acme: { kind: "secret_service", executable } },
    }),
    { mode: 0o600 },
  );
  return {
    config,
    count: () => fs.readdirSync(keys).length,
    lock: (locked: boolean) => fs.chmodSync(executable, locked ? 0o600 : 0o700),
  };
}

async function providers(root: string) {
  const store = secretService(root);
  const trust = path.join(root, "trusted-releases");
  fs.writeFileSync(trust, "", { mode: 0o600 });
  const apis = providerApis();
  const files = new Map<string, Buffer>();
  const target = process.platform === "darwin" ? "apple-darwin" : "unknown-linux-musl";
  const arch = process.arch === "arm64" ? "aarch64" : "x86_64";
  const version = JSON.parse(fs.readFileSync(path.resolve("package.json"), "utf-8")).version;
  let corrupt = false;
  const listener = createServer((req, res) => {
    const { pathname } = new URL(req.url ?? "/", "http://127.0.0.1");
    if (pathname.startsWith(`/v${version}/`)) {
      const program = files.get(path.basename(pathname));
      if (!program) res.writeHead(404).end();
      else if (corrupt) {
        // Only change the gzip timestamp. Extraction and the support probe still succeed.
        const replacement = Buffer.from(program);
        replacement.writeUInt32LE(program.readUInt32LE(4) ? 0 : 1, 4);
        res.end(replacement);
      } else res.end(program);
      return;
    }
    apis.handle(req, res, pathname).catch(() => res.writeHead(500).end());
  });
  await new Promise<void>((resolve, reject) => {
    listener.once("error", reject);
    listener.listen(0, "127.0.0.1", resolve);
  });
  const address = listener.address();
  if (!address || typeof address === "string") throw new Error("Missing provider port");
  const baseURL = `http://127.0.0.1:${address.port}`;
  return {
    env: {
      YUNTA_RELEASES_URL: baseURL,
      YUNTA_CONNECTOR_STORES: store.config,
      YUNTA_CONNECTOR_TRUST: trust,
      YUNTA_PUBLIC_URL: publicURL,
      GITHUB_API_URL: `${baseURL}/github`,
      YUNTA_SLACK_API_URL: `${baseURL}/slack`,
      YUNTA_JIRA_API_URL: `${baseURL}/jira`,
    },
    ...apis,
    store,
    release(name: string) {
      const file = `yunta-bridge-${name}-${version}-${arch}-${target}.tar.gz`;
      const data = archive(name);
      files.set(file, data);
      fs.appendFileSync(trust, `${createHash("sha256").update(data).digest("hex")}  ${file}\n`);
    },
    corrupt(value: boolean) {
      corrupt = value;
    },
    close() {
      listener.close();
      listener.closeAllConnections();
    },
  };
}

export async function githubEvent(
  destination: number | { url: URL; forwarded: boolean },
  event: string,
  payload: unknown,
  delivery: string,
  secret = "sample-signing",
) {
  const body = JSON.stringify(payload);
  const signature = createHmac("sha256", secret).update(body).digest("hex");
  const direct = typeof destination === "number";
  const url = direct ? `http://127.0.0.1:${destination}/github/webhook` : destination.url;
  return fetch(url, {
    method: "POST",
    headers: {
      ...(!direct && destination.forwarded ? { "x-forwarded-proto": "https" } : {}),
      "content-type": "application/json",
      "x-github-event": event,
      "x-github-delivery": delivery,
      "x-hub-signature-256": `sha256=${signature}`,
    },
    body,
  });
}

export async function slackRequest(port: number, fields: Record<string, string>) {
  const body = new URLSearchParams(fields).toString();
  const timestamp = Math.floor(Date.now() / 1000);
  const digest = createHmac("sha256", slack.YUNTA_SLACK_SIGNING_SECRET)
    .update(`v0:${timestamp}:${body}`)
    .digest("hex");
  const path = "payload" in fields ? "interactions" : "commands";
  const response = await fetch(`http://127.0.0.1:${port}/slack/${path}`, {
    method: "POST",
    headers: {
      "content-type": "application/x-www-form-urlencoded",
      "x-slack-request-timestamp": String(timestamp),
      "x-slack-signature": `v0=${digest}`,
    },
    body,
  });
  const text = await response.text();
  if (!response.ok) throw new Error(`Slack returned ${response.status} for ${path}`);
  return text ? JSON.parse(text) : undefined;
}

export async function rpc<M extends MethodName>(page: Page, method: M, params: MethodParams<M>) {
  return page.evaluate(
    async ({ method, params }) => {
      const response = await fetch("/rpc", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      });
      return response.json();
    },
    { method, params },
  );
}

function project(root: string) {
  initGitRepo(root);
  const settings = path.join(root, ".yunta");
  fs.mkdirSync(path.join(settings, "workflows"), { recursive: true });
  fs.writeFileSync(path.join(settings, "config.yaml"), "project: { base: main }\n");
  fs.writeFileSync(
    path.join(settings, "workflows", "fix.yaml"),
    `version: 1
description: Check a request
nodes:
  check:
    kind: gate
    ask: always
    options: [{ id: done, label: Done }]
`,
  );
  execFileSync("git", ["add", ".yunta"], { cwd: root });
  execFileSync("git", ["commit", "-qm", "Configure project"], { cwd: root });
}

function checkCustody(home: string, log: string, privateKey: string) {
  const markers = [
    privateKey.slice(40, 85),
    "sample-signing",
    "sample-replacement",
    "fixture-installation-token-",
    slack.SLACK_CLIENT_SECRET,
    slack.YUNTA_SLACK_SIGNING_SECRET,
    "fixture-consent-code",
    "fixture-bot-access-",
    "fixture-bot-refresh-",
    jira.JIRA_CLIENT_SECRET,
    jira.YUNTA_JIRA_WEBHOOK_SECRET,
    "fixture-jira-access",
  ];
  const files = fs
    .readdirSync(home, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => path.join(entry.parentPath, entry.name));
  for (const file of [...files, log]) {
    const data = fs.readFileSync(file);
    if (markers.some((marker) => data.includes(marker)))
      throw new Error(`Plaintext connector credential in ${path.relative(home, file)}`);
  }
}

export interface ConnectorHost {
  tools: Awaited<ReturnType<typeof providers>>;
  home: string;
  mobile: string;
  restart: () => Promise<void>;
}

export const test = base.extend<{ host: ConnectorHost }>({
  host: async ({ page }, use, info) => {
    const root = makeShortTmpDir("yc-");
    const tools = await providers(root).catch((error) => {
      fs.rmSync(root, { recursive: true, force: true });
      throw error;
    });
    const logPath = path.join(root, "daemon.log");
    const repoDir = path.join(root, "shop");
    const mobile = path.join(root, "mobile");
    const homeDir = path.join(root, "home");
    let daemon: DaemonHandle | null = null;
    const stop = async () => {
      await stopLocalDaemon(daemon);
      if (daemon) checkCustody(homeDir, logPath, tools.github.GITHUB_PRIVATE_KEY);
      daemon = null;
    };
    const restart = async () => {
      await stop();
      const ready = await startLocalDaemon({
        repoDir,
        homeDir,
        sockPath: path.join(root, "d.sock"),
        logPath,
        providers: tools.env,
      });
      daemon = ready.handle;
      await page.goto(mintLocalOpenUrl(daemon), { waitUntil: "networkidle" });
      await page.goto(new URL("/settings/connectors", page.url()).href);
      // A missing connector also looks absent while the catalog is still loading.
      await expect(page.getByRole("button", { name: "Refresh connectors" })).toBeVisible();
    };
    try {
      project(repoDir);
      project(mobile);
      await restart();
      await use({ tools, mobile, home: homeDir, restart });
    } finally {
      try {
        await stop();
        if (info.status !== info.expectedStatus && fs.existsSync(logPath)) {
          await info.attach("daemon", { path: logPath });
        }
        expect(tools.deniedRoutes, "Unexpected provider credentials or token scope").toEqual([]);
      } finally {
        tools.close();
        fs.rmSync(root, { recursive: true, force: true });
      }
    }
  },
});
