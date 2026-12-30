import { execFileSync } from "node:child_process";
import { isDeepStrictEqual } from "node:util";

const publish = { pull_requests: "write" };
const read = { pull_requests: "read" };
const check = { checks: "write" };
const observe = { ...read, contents: "read", checks: "read", statuses: "read" };

function page(nodes: unknown[]) {
  return { nodes, totalCount: nodes.length, pageInfo: { hasNextPage: false, endCursor: null } };
}

export class GitHubForge {
  private repo = "";
  private pull:
    | {
        head: string;
        base: string;
        title: string;
        body: string;
        draft: boolean;
      }
    | undefined;
  ci: "PENDING" | "SUCCESS" = "PENDING";
  observations = 0;
  changes: string[] = [];

  enable(repo: string) {
    this.repo = repo;
  }

  permissions(request: unknown) {
    if (!this.repo) return;
    return [publish, read, check, observe].find((permissions) =>
      isDeepStrictEqual(request, { repository_ids: [123], permissions }),
    );
  }

  reply(route: string, body: string, permissions: unknown) {
    const matches = (expected: unknown) => isDeepStrictEqual(permissions, expected);
    const payload = body ? JSON.parse(body) : {};
    const prefix = "/github/repos/acme/shop";
    if (
      route === `POST ${prefix}/pulls` &&
      matches(publish) &&
      payload.draft &&
      payload.base === "main"
    ) {
      this.changes.push("publish");
      this.pull = payload;
    }
    const pull = this.pull;
    if (!pull) return;
    const resolve = (ref: string) =>
      execFileSync("git", ["rev-parse", "--verify", ref], {
        cwd: this.repo,
        encoding: "utf8",
      }).trim();
    const head = resolve(pull.head);
    const base = resolve(pull.base);
    const url = "https://github.com/acme/shop/pull/42";
    const repo = { full_name: "acme/shop" };
    if (
      (route === `POST ${prefix}/pulls` && matches(publish)) ||
      (route === `GET ${prefix}/pulls/42` && matches(read))
    ) {
      return {
        number: 42,
        html_url: url,
        state: "open",
        title: pull.title,
        body: pull.body,
        draft: pull.draft,
        head: { ref: pull.head, sha: head, repo },
        base: { ref: pull.base, sha: base, repo },
      };
    }
    if (route === `GET ${prefix}/pulls/42/reviews` && matches(read)) return [];
    if (route === `POST ${prefix}/check-runs` && matches(check) && payload.head_sha === head) {
      this.changes.push("check");
      return { id: 9 };
    }
    if (route !== "POST /github/graphql") return;
    if (payload.query.startsWith("mutation")) {
      if (
        !matches(publish) ||
        !payload.query.includes("markPullRequestReadyForReview") ||
        payload.variables.input.pullRequestId !== "PR_42"
      )
        return;
      pull.draft = false;
      this.changes.push("ready");
      return { data: { markPullRequestReadyForReview: { clientMutationId: null } } };
    }
    if (payload.variables.number !== 42) return;
    if (payload.query.includes("statusCheckRollup")) {
      if (!matches(observe)) return;
      this.observations++;
    } else if (!matches(publish)) return;
    const repository = { nameWithOwner: repo.full_name };
    const pullRequest = {
      id: "PR_42",
      number: 42,
      url,
      state: "OPEN",
      updatedAt: "2026-01-01T00:00:00Z",
      title: pull.title,
      body: pull.body,
      isDraft: pull.draft,
      headRefName: pull.head,
      headRefOid: head,
      headRepository: repository,
      baseRefName: pull.base,
      baseRefOid: base,
      baseRepository: repository,
      baseRef: { branchProtectionRule: null, rules: page([]) },
      potentialMergeCommit: null,
      statusCheckRollup: {
        state: this.ci,
        contexts: page([
          { __typename: "StatusContext", id: "build", context: "build", state: this.ci },
        ]),
      },
    };
    return { data: { repository: { pullRequest } } };
  }
}
