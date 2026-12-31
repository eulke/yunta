import { generateKeyPairSync, verify } from "node:crypto";
import type { IncomingMessage, ServerResponse } from "node:http";
import { isDeepStrictEqual } from "node:util";
import { GitHubForge } from "./connectorForge";

export const publicURL = "https://local.yunta.example";
export const consentRedirect = `${publicURL}/connectors/callback`;
export const slackScope = "channels:read,groups:read,commands,app_mentions:read,chat:write";
export const slack = {
  SLACK_CLIENT_ID: "123.456",
  SLACK_CLIENT_SECRET: "fixture-slack-client",
  YUNTA_SLACK_SIGNING_SECRET: "fixture-slack-signing",
};
export const jira = {
  YUNTA_JIRA_URL: "https://acme.atlassian.net",
  JIRA_CLOUD_ID: "00112233-4455-4677-8899-aabbccddeeff",
  JIRA_CLIENT_ID: "fixture-jira-client",
  JIRA_CLIENT_SECRET: "fixture-jira-secret",
  YUNTA_JIRA_WEBHOOK_SECRET: "fixture-jira-signing",
};

const installations = [
  {
    id: 73,
    login: "acme",
    repositories: [
      { id: 123, full_name: "acme/shop" },
      { id: 124, full_name: "acme/tools" },
    ],
  },
  { id: 74, login: "north", repositories: [{ id: 125, full_name: "north/site" }] },
];

type Installation = (typeof installations)[number];
type GitHubGrant =
  | { kind: "discovery"; installation: Installation }
  | {
      kind: "repository";
      repository: Installation["repositories"][number];
      permissions: Record<string, string>;
    };

function scope(grant: GitHubGrant) {
  return grant.kind === "discovery" ? grant.installation.login : grant.repository.full_name;
}

const discoveryPermissions = { metadata: "read" };
const replyPermissions = { issues: "write", pull_requests: "write" };

type Modal = {
  view: { blocks: { block_id: string; element?: { type: string; action_id: string } }[] };
};

export function providerApis() {
  const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
  const github = {
    GITHUB_APP_ID: "42",
    GITHUB_INSTALLATION_ID: "73",
    GITHUB_PRIVATE_KEY: privateKey.export({ type: "pkcs8", format: "pem" }).toString(),
    YUNTA_GITHUB_WEBHOOK_SECRET: "sample-signing",
  };
  const forge = new GitHubForge();
  const tokens = new Map<string, GitHubGrant>();
  const githubScopes = () => Array.from(tokens.values(), scope).sort();
  const botTokens = new Map<string, "active" | "revoked">();
  const deniedRoutes: string[] = [];
  const commentRepositories: string[] = [];
  const modals: Modal[] = [];
  const revokedAccounts: string[] = [];
  let issued = 0;
  let slackGrants = 0;

  async function handle(req: IncomingMessage, res: ServerResponse, resource: string) {
    const reply = (body: unknown, status = 200) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };
    const route = `${req.method} ${resource}`;
    const denied = () => {
      deniedRoutes.push(route);
      reply({ error: "unauthorized" }, 401);
    };
    const parts: Buffer[] = [];
    for await (const chunk of req) parts.push(chunk);
    const body = Buffer.concat(parts).toString();
    const auth = req.headers.authorization ?? "";
    if (resource.startsWith("/github/app")) {
      const [header, claims, signature] = auth.slice(7).split(".");
      if (
        !auth.startsWith("Bearer ") ||
        !header ||
        !claims ||
        !signature ||
        !verify(
          "RSA-SHA256",
          Buffer.from(`${header}.${claims}`),
          publicKey,
          Buffer.from(signature, "base64url"),
        ) ||
        JSON.parse(Buffer.from(claims, "base64url").toString()).iss !== github.GITHUB_APP_ID
      )
        return denied();
      if (route === "GET /github/app") return reply({ id: 42, slug: "yunta-sandbox" });
      for (const installation of installations) {
        const prefix = `/github/app/installations/${installation.id}`;
        if (route === `GET ${prefix}`)
          return reply({
            id: installation.id,
            app_id: 42,
            target_type: "Organization",
            account: { login: installation.login, type: "Organization" },
            suspended_at: null,
            permissions: {
              ...replyPermissions,
              ...discoveryPermissions,
              contents: "read",
              checks: "write",
              statuses: "read",
            },
          });
        if (route === `POST ${prefix}/access_tokens`) {
          const request: unknown = JSON.parse(body);
          const permissions = forge.permissions(request) ?? replyPermissions;
          const repository = installation.repositories.find(({ id }) =>
            isDeepStrictEqual(request, { repository_ids: [id], permissions }),
          );
          if (!repository && !isDeepStrictEqual(request, { permissions: discoveryPermissions }))
            return denied();
          const token = `fixture-installation-token-${++issued}`;
          tokens.set(
            `Bearer ${token}`,
            repository
              ? { kind: "repository", repository, permissions }
              : { kind: "discovery", installation },
          );
          return reply(
            {
              token,
              expires_at: new Date(Date.now() + 3_600_000).toISOString(),
              ...(repository
                ? {
                    permissions: { ...permissions, ...discoveryPermissions },
                    repository_selection: "selected",
                    repositories: [repository],
                  }
                : { permissions: discoveryPermissions }),
            },
            201,
          );
        }
      }
    } else if (resource.startsWith("/github/")) {
      const grant = tokens.get(auth);
      if (!grant) return denied();
      if (route === "DELETE /github/installation/token") {
        tokens.delete(auth);
        if (grant.kind === "discovery") revokedAccounts.push(grant.installation.login);
        res.writeHead(204).end();
        return;
      }
      if (grant.kind === "discovery") {
        if (route !== "GET /github/installation/repositories") return denied();
        return reply({ repositories: grant.installation.repositories });
      }
      const prefix = `/github/repos/${grant.repository.full_name}`;
      if (route === `GET ${prefix}`) return reply(grant.repository);
      if (!isDeepStrictEqual(grant.permissions, replyPermissions)) {
        const response = forge.reply(route, body, grant.permissions);
        return response === undefined ? denied() : reply(response);
      }
      if (resource.startsWith(`${prefix}/`) && resource.endsWith("/comments")) {
        if (req.method === "GET") return reply([]);
        if (req.method !== "POST") return denied();
        const id = commentRepositories.push(grant.repository.full_name);
        return reply({ id, html_url: `https://example.com/comment/${id}` }, 201);
      }
      return denied();
    } else if (route === "POST /slack/oauth.v2.access") {
      const form = new URLSearchParams(body);
      if (
        auth ||
        form.size !== 4 ||
        form.get("client_id") !== slack.SLACK_CLIENT_ID ||
        form.get("client_secret") !== slack.SLACK_CLIENT_SECRET
      )
        return denied();
      if (slackGrants === 0) {
        if (
          form.get("code") !== "fixture-consent-code" ||
          form.get("redirect_uri") !== consentRedirect
        )
          return denied();
      } else if (
        form.get("grant_type") !== "refresh_token" ||
        form.get("refresh_token") !== `fixture-bot-refresh-${slackGrants}` ||
        form.has("code")
      ) {
        return denied();
      }
      slackGrants++;
      const token = `fixture-bot-access-${slackGrants}`;
      botTokens.set(`Bearer ${token}`, "active");
      return reply({
        ok: true,
        access_token: token,
        refresh_token: `fixture-bot-refresh-${slackGrants}`,
        // Only the first grant falls inside the host's renewal window.
        expires_in: slackGrants === 1 ? 180 : 43_200,
        scope: slackScope,
        token_type: "bot",
        app_id: "A01",
        team: { id: "T01" },
        bot_user_id: "U01",
      });
    } else if (resource.startsWith("/slack/")) {
      const status = botTokens.get(auth);
      if (!status) return denied();
      const current = auth === `Bearer fixture-bot-access-${slackGrants}`;
      if (route === "POST /slack/auth.revoke") {
        if (status === "revoked") return reply({ ok: false, error: "token_revoked" });
        botTokens.set(auth, "revoked");
        if (current) revokedAccounts.push("T01");
        return reply({ ok: true, revoked: true });
      }
      if (!current || status !== "active") return denied();
      if (route === "POST /slack/auth.test")
        return reply({
          ok: true,
          team_id: "T01",
          user_id: "U01",
          bot_id: "B01",
          team: "Acme",
          user: "yunta",
        });
      if (route === "GET /slack/conversations.list")
        return reply({
          ok: true,
          channels: [
            { id: "C01", name: "support" },
            { id: "C02", name: "company" },
          ],
        });
      if (route === "POST /slack/views.open" || route.startsWith("POST /slack/chat.")) {
        if (resource.endsWith("/views.open")) modals.push(JSON.parse(body));
        return reply({ ok: true, view: { id: `VROOT${modals.length}` }, ts: "100.001" });
      }
    } else if (route === "POST /jira/oauth/token") {
      const form = new URLSearchParams(body);
      if (
        auth ||
        form.size !== 3 ||
        form.get("client_id") !== jira.JIRA_CLIENT_ID ||
        form.get("client_secret") !== jira.JIRA_CLIENT_SECRET ||
        form.get("grant_type") !== "client_credentials"
      )
        return denied();
      return reply({
        access_token: "fixture-jira-access",
        expires_in: 3600,
        token_type: "Bearer",
        scope: "read:jira-user read:jira-work write:jira-work",
      });
    } else if (resource.startsWith("/jira/")) {
      if (auth !== "Bearer fixture-jira-access") return denied();
      const gateway = `GET /jira/ex/jira/${jira.JIRA_CLOUD_ID}/rest/api/3`;
      if (route === `${gateway}/serverInfo`) return reply({ baseUrl: jira.YUNTA_JIRA_URL });
      if (route === `${gateway}/myself`)
        return reply({ accountId: "bot", active: true, displayName: "Yunta Bot" });
      if (route === `${gateway}/project/search`)
        return reply({ isLast: true, values: [{ key: "WEB", name: "Website" }] });
    }
    reply({}, 404);
  }
  return {
    github,
    forge,
    githubScopes,
    commentRepositories,
    deniedRoutes,
    modals,
    revokedAccounts,
    slackGrants: () => slackGrants,
    activeBotTokens: () => Array.from(botTokens.values()).filter((s) => s === "active").length,
    handle,
  };
}
