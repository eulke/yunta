// The CLIs of a test, so no real one of the machine runs: the protocol doubles that the drivers of
// `crates/providers` are proven against, each under the name the daemon looks for on its `PATH`.

import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { YUNTA_BIN } from "./daemon";

const BIN_DIR = path.dirname(YUNTA_BIN);

/** A model as `DoubleModel` of `crates/testkit/src/models.rs` reads it. */
interface DoubleModel {
  id: string;
  name: string;
  about?: string;
  efforts?: string[];
  default_effort?: string;
  /** Whether Claude Code's alias of its family leads to it. */
  newest?: boolean;
  /** Whether a session runs it when none is asked for. */
  default?: boolean;
}

const LEVELS = ["low", "medium", "high"];

const CLAUDE_MODELS: DoubleModel[] = [
  {
    id: "claude-opus-5-6",
    name: "Opus 5.6",
    about: "Most capable for long work",
    efforts: LEVELS,
    default_effort: "high",
    newest: true,
    default: true,
  },
  { id: "claude-haiku-5-5", name: "Haiku 5.5", efforts: LEVELS, newest: true },
  { id: "claude-opus-5-5", name: "Opus 5.5", efforts: LEVELS },
];

const CODEX_MODELS: DoubleModel[] = [
  {
    id: "gpt-6.3-astra",
    name: "GPT-6.3-Astra",
    efforts: LEVELS,
    default_effort: "medium",
    default: true,
  },
  { id: "gpt-6.2-sol", name: "GPT-6.2-Sol", efforts: LEVELS, default_effort: "medium" },
];

/** What a session does: hands in `summary`, or ends because the quota is spent. */
type Session = "hands in" | "out of quota";

export const calls = (tool: string, args: unknown) => ({
  action: "call_bridge_tool",
  tool,
  arg: JSON.stringify(args),
});
export const handsIn = (output: string, value: unknown) => calls("submit", { output, value });
const HANDS_IN = handsIn("summary", "Done.");

const TURNS: Record<Session, unknown[]> = {
  "hands in": [HANDS_IN],
  "out of quota": [{ action: "fail_turn", message: "You've hit your limit" }],
};

/** One that hands in and goes on with the model `to`, as Claude Code does after a flagged request. */
const goesOnWith = (to: string): unknown[] => [
  { action: "voice", text: "I read the request." },
  HANDS_IN,
  { action: "swap_model", to, trigger: "refusal" },
  { action: "voice", text: "The summary is in." },
];

const DOUBLES = ["fake-claude", "fake-codex"].map((name) => path.join(BIN_DIR, name));

/** Whether the doubles are built. `cargo build` puts them beside the daemon. */
export const HAS_DOUBLES = DOUBLES.every((double) => fs.existsSync(double));

export interface Clis {
  /** An ID of Claude Code whose every session ends without quota. Any other one hands in its output. */
  spent?: string;
  /** An ID of Claude Code whose every session goes on with `standIn`. */
  flagged?: string;
  /** The ID of the model that goes on. Haiku 5.5 when none is said. */
  standIn?: string;
  /** The plan every session of Claude Code hands in, for a workflow that plans and no more. */
  plan?: unknown;
  /**
   * What the sessions of Claude Code's own model do, one after the other. Each one works in a tree
   * where the `until` of the ones before it, a command, already passes.
   */
  builds?: { until: string; turn: unknown[] }[];
  /** The tokens each session of Claude Code uses, which says that a million of them cost $10. */
  uses?: number;
  /** How much of its week the plan of Claude Code has used, in percent. It says nothing when absent. */
  weekUsed?: number;
  /** Leaves Claude Code out, as on a machine that does not have it. */
  codexAlone?: boolean;
  /**
   * What Codex answers to a question about a run. `{marker}` stands for the first mark of a place
   * in the message it gets, whose key is another one for each question.
   */
  answers?: string;
}

/**
 * Installs in `homeDir` a `claude` and a `codex` signed in to an invented account, and returns the
 * directory that holds them. A launch opens that one whole in its box, and a question about a run
 * sees nothing else of the machine, so the doubles and the scripts they read are in it.
 */
export function plantClis(homeDir: string, clis: Clis = {}): string {
  const dir = path.join(homeDir, ".local/bin");
  fs.mkdirSync(dir, { recursive: true });
  for (const double of DOUBLES) {
    const own = path.join(dir, path.basename(double));
    try {
      fs.linkSync(double, own);
    } catch {
      // The home is on another disk.
      fs.copyFileSync(double, own);
    }
    // As in `plant`: a page would wait for the first start of each.
    spawnSync(own);
  }
  if (!clis.codexAlone) plantClaude(dir, clis);
  plantCodex(dir, homeDir, clis.answers);
  return dir;
}

function plantClaude(
  dir: string,
  { spent, flagged, standIn = "claude-haiku-5-5", plan, builds = [], uses, weekUsed }: Clis,
): void {
  const quota = weekUsed === undefined ? [] : [{ lasts: "week", used_percent: weekUsed }];
  const sessionOf = (id: string | undefined): Session | unknown[] => {
    if (plan) return [handsIn("tasks", plan)];
    if (id && id === spent) return "out of quota";
    if (id && id === flagged) return goesOnWith(standIn);
    return uses ? [{ action: "usage", input: uses, output: 0, cached: 0 }, HANDS_IN] : "hands in";
  };
  const of = (id: string | null, session: Session | unknown[]) => ({
    models: CLAUDE_MODELS,
    resolved_model: id,
    quota,
    session,
  });
  for (const model of [null, ...CLAUDE_MODELS]) {
    const name = model ? `claude.${model.id}` : "claude";
    writeScript(path.join(dir, `${name}.json`), of(model?.id ?? null, sessionOf(model?.id)));
  }
  builds.forEach(({ until, turn }, i) => {
    const own = path.join(dir, `claude.claude-opus-5-6.${i + 1}`);
    fs.writeFileSync(`${own}.sh`, until);
    writeScript(`${own}.json`, of("claude-opus-5-6", turn));
  });
  plant(
    path.join(dir, "claude"),
    `[ "$1 $2" = "auth status" ] && echo '{"loggedIn":true,"authMethod":"claude.ai"}' && exit 0
[ "$1" = --version ] && echo '2.1.0 (Claude Code)' && exit 0
script='${dir}/claude.json'
for each in "$@"; do
  [ "$before" = --model ] && [ -f "${dir}/claude.$each.json" ] && script="${dir}/claude.$each.json"
  before=$each
done
for until in "\${script%.json}".[0-9].sh; do
  [ -f "$until" ] || break
  sh "$until" || { script="\${until%.sh}.json"; break; }
done
exec '${dir}/fake-claude' --script "$script" "$@"`,
  );
}

function plantCodex(dir: string, homeDir: string, answers: string | undefined): void {
  const codex = { models: CODEX_MODELS, resolved_model: null };
  writeScript(path.join(dir, "codex.json"), { ...codex, session: "hands in" });
  writeScript(path.join(dir, "codex.question.json"), {
    ...codex,
    session: [
      { action: "voice", text: answers ?? "I do not know." },
      { action: "usage", input: 900, output: 30, cached: 0 },
    ],
  });
  plant(
    path.join(dir, "codex"),
    `[ "$1 $2" = "login status" ] && echo 'Logged in using ChatGPT' && exit 0
[ "$1" = --version ] && echo 'codex-cli 0.150.0' && exit 0
script='${dir}/codex.json'
# A question about a run is asked in a directory of this name.
case "$PWD" in */desk) script='${dir}/codex.question.json' ;; esac
exec '${dir}/fake-codex' --script "$script" "$@"`,
  );
  const codexHome = path.join(homeDir, ".codex");
  fs.mkdirSync(codexHome, { recursive: true });
  fs.writeFileSync(
    path.join(codexHome, "auth.json"),
    JSON.stringify({
      auth_mode: "chatgpt",
      tokens: {
        id_token: "test.fixture.fake",
        access_token: "fixture-only",
        refresh_token: "fixture-only",
        account_id: "fixture",
      },
    }),
  );
  // As a person on Linux has to: a session with a home of its own cannot use that login there.
  const yuntaHome = path.join(homeDir, ".yunta");
  fs.mkdirSync(yuntaHome, { recursive: true });
  fs.writeFileSync(
    path.join(yuntaHome, "config.yaml"),
    `secrets: { KEY: { exec: [echo, sk-double] } }
providers: { codex: { cli: codex, secrets: [{ OPENAI_API_KEY: KEY }] } }
prices: { source: off }
`,
  );
}

function writeScript(
  file: string,
  {
    session,
    ...script
  }: {
    models: DoubleModel[];
    resolved_model: string | null;
    /** `DoubleWindow` of `crates/testkit/src/quota.rs`. */
    quota?: { lasts: string; used_percent: number }[];
    session: Session | unknown[];
  },
): void {
  const turn = Array.isArray(session) ? session : TURNS[session];
  fs.writeFileSync(file, JSON.stringify({ session_id: "double", ...script, turns: [turn] }));
}

/** Writes a shell program and starts it once: macOS takes seconds over the first start of one. */
function plant(file: string, body: string): void {
  fs.writeFileSync(file, `#!/bin/sh\n${body}\n`, { mode: 0o755 });
  execFileSync(file, ["--version"], { stdio: "pipe" });
}
