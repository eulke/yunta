import { execFileSync } from "node:child_process";
import { createHash, createHmac } from "node:crypto";
import fs from "node:fs";
import { createServer } from "node:http";
import path from "node:path";
import { gzipSync } from "node:zlib";

import { test as base, type Page } from "@playwright/test";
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

/** Only the download site and the tools' public APIs are doubles. The daemon launches the
 * actual programs from checked release archives, in a fresh home for each test. */
async function providers() {
  const files = new Map<string, Buffer>();
  const target = process.platform === "darwin" ? "apple-darwin" : "unknown-linux-musl";
  const arch = process.arch === "arm64" ? "aarch64" : "x86_64";
  const version = JSON.parse(fs.readFileSync(path.resolve("package.json"), "utf-8")).version;
  const release = `/v${version}`;
  let corrupt = false;
  const comments: string[] = [];
  const modals: {
    view: { blocks: { block_id: string; element?: { type: string; action_id: string } }[] };
  }[] = [];
  const listener = createServer(async (req, res) => {
    const url = new URL(req.url ?? "/", "http://127.0.0.1");
    const reply = (body: unknown, status = 200) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };
    const resource = url.pathname;
    if (resource === `${release}/checksums.txt`) {
      res.end(
        [...files]
          .map(([file, data]) => `${createHash("sha256").update(data).digest("hex")}  ${file}`)
          .join("\n"),
      );
    } else if (resource.startsWith(`${release}/`)) {
      const program = files.get(path.basename(resource));
      if (program) res.end(corrupt ? "broken" : program);
      else reply({}, 404);
    } else if (resource === "/user" || resource === "/user/repos") {
      if (req.headers.authorization !== "Bearer sample-access") {
        reply({ message: "Unauthenticated" }, 401);
      } else if (resource === "/user") {
        reply({ login: "helper" });
      } else {
        reply([{ full_name: "acme/shop" }, { full_name: "acme/tools" }]);
      }
    } else if (resource.endsWith("/comments")) {
      if (req.method === "GET") return reply([]);
      const parts = [];
      for await (const chunk of req) parts.push(chunk);
      comments.push(Buffer.concat(parts).toString());
      reply(
        { id: comments.length, html_url: `https://example.com/comment/${comments.length}` },
        201,
      );
    } else if (resource === "/auth.test") {
      reply({
        ok: true,
        team_id: "T01",
        user_id: "U01",
        bot_id: "B01",
        team: "Acme",
        user: "yunta",
      });
    } else if (resource === "/conversations.list") {
      reply({
        ok: true,
        channels: [
          { id: "C01", name: "support" },
          { id: "C02", name: "company" },
        ],
      });
    } else if (resource === "/views.open" || resource.startsWith("/chat.")) {
      const parts = [];
      for await (const part of req) parts.push(part);
      if (resource === "/views.open") modals.push(JSON.parse(Buffer.concat(parts).toString()));
      reply({ ok: true, view: { id: `VROOT${modals.length}` }, ts: "100.001" });
    } else if (resource === "/rest/api/3/myself") {
      reply({ accountId: "bot", active: true, displayName: "Yunta Bot" });
    } else if (resource === "/rest/api/3/project/search") {
      reply({ isLast: true, values: [{ key: "WEB", name: "Website" }] });
    } else {
      reply({}, 404);
    }
  });
  await new Promise<void>((resolve) => listener.listen(0, "127.0.0.1", resolve));
  const address = listener.address();
  if (!address || typeof address === "string") throw new Error("Missing provider port");
  const baseURL = `http://127.0.0.1:${address.port}`;
  return {
    env: {
      YUNTA_RELEASES_URL: baseURL,
      GITHUB_API_URL: baseURL,
      YUNTA_SLACK_API_URL: baseURL,
      YUNTA_JIRA_API_URL: baseURL,
    },
    comments,
    modals,
    release(name: string) {
      const file = `yunta-bridge-${name}-${version}-${arch}-${target}.tar.gz`;
      files.set(file, archive(name));
    },
    corrupt(value: boolean) {
      corrupt = value;
    },
    close() {
      listener.closeAllConnections();
      listener.close();
    },
  };
}

export async function githubEvent(
  port: number,
  event: string,
  payload: unknown,
  delivery: string,
  secret = "sample-signing",
) {
  const body = JSON.stringify(payload);
  const signature = createHmac("sha256", secret).update(body).digest("hex");
  return fetch(`http://127.0.0.1:${port}/github/webhook`, {
    method: "POST",
    headers: {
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
  const digest = createHmac("sha256", "signed-requests")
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

export async function rpc(page: Page, method: string, params: unknown = {}) {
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

interface ConnectorHost {
  tools: Awaited<ReturnType<typeof providers>>;
  home: string;
  mobile: string;
  restart: () => Promise<void>;
}

export const test = base.extend<{ host: ConnectorHost }>({
  host: async ({ page }, use, info) => {
    const root = makeShortTmpDir("yc-");
    const tools = await providers();
    const repoDir = path.join(root, "shop");
    const mobile = path.join(root, "mobile");
    const homeDir = path.join(root, "home");
    let daemon: DaemonHandle | null = null;
    const restart = async () => {
      await stopLocalDaemon(daemon);
      const ready = await startLocalDaemon({
        repoDir,
        homeDir,
        sockPath: path.join(root, "d.sock"),
        logPath: path.join(root, "daemon.log"),
        providers: tools.env,
      });
      daemon = ready.handle;
      await page.goto(mintLocalOpenUrl(daemon), { waitUntil: "networkidle" });
      await page.goto(new URL("/settings/connectors", page.url()).href);
    };
    try {
      project(repoDir);
      project(mobile);
      await restart();
      await use({ tools, mobile, home: homeDir, restart });
    } finally {
      await stopLocalDaemon(daemon);
      tools.close();
      if (info.status !== info.expectedStatus && fs.existsSync(path.join(root, "daemon.log"))) {
        await info.attach("daemon", { path: path.join(root, "daemon.log") });
      }
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
});
