// The app around the New run screen, for the suites that render it: its route, the pages it leads
// to, and a daemon each test answers for.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Link,
  Outlet,
  RouterProvider,
} from "@tanstack/react-router";
import { render } from "@testing-library/react";
import { vi } from "vitest";
import { type ProjectChoice, ProjectChoicesContext } from "../../components/projectChoices";
import { holdCodeReader } from "../../lib/codeReader";
import { codeReaderFromDisk } from "../../lib/codeReaderFromDisk";
import { ActiveProjectProvider, useActiveProject } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { yuntaClient } from "../../protocol/client";
import {
  type InitializeResult,
  PROTOCOL_VERSION,
  type RunRequest,
  type RunThread,
  type RunView,
} from "../../protocol/generated";
import { RealtimeProvider, useInitialize } from "../../protocol/queries";
import { RunWindowPage } from "../runs/RunWindowPage";
import { SetupReturn } from "../work/SetupReturn";
import { NewRunPage, type NewRunSearch } from "./NewRunPage";
import { SCRIPT, scriptLists, scriptSummaries, scriptUsage } from "./newRunScript";

holdCodeReader(codeReaderFromDisk());

export const ADMIN: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
};

/** A request the screen sent that no answer came for yet. */
export interface Sent {
  readonly method: "run.preflight" | "run.start";
  readonly params: Record<string, unknown> & RunRequest;
  readonly resolve: (answer: unknown) => void;
  readonly reject: (error: unknown) => void;
}

type Answers = Record<string, (params: Record<string, unknown>) => unknown>;

/**
 * The daemon a test answers for. It keeps each check and each start for the test to answer, and
 * reads the script for everything else. A method with no answer fails the call and is counted.
 */
export class DaemonStub {
  readonly sent: Sent[] = [];
  readonly unanswered: string[] = [];
  readonly answers: Answers = {
    "daemon.status": () => ({
      version: "0.1.0",
      uptime_secs: 10,
      sandbox_backend: "seatbelt",
      live_runs: 0,
      waiting_runs: 0,
      socket_path: "/tmp/yunta.sock",
    }),
    "workflow.list": () => ({ items: scriptSummaries() }),
    "project.get": () => SCRIPT.project,
    "run.list": () => ({ items: SCRIPT.recent_runs }),
    "provider.models": () => scriptLists(),
    "workflow.usage": ({ workflow }) => {
      const usage = scriptUsage(String(workflow));
      if (!usage) throw new Error(`the script says nothing of what ${workflow} used`);
      return usage;
    },
    "policy.status": () => ({ policy: null }),
    "run.events": () => ({ items: [] }),
    "workflow.graph": () => ({ workflow: "", nodes: [], edges: [] }),
    "project.init": ({ dry_run }) => ({
      project: SCRIPT.project.name,
      config_yaml: "version: 1\n",
      detected_providers: ["claude"],
      test_command: "npm test",
      wrote_config: !dry_run,
    }),
  };

  constructor(answers: Answers = {}, person: InitializeResult = ADMIN) {
    Object.assign(this.answers, answers);
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(person);
    vi.spyOn(yuntaClient, "call").mockImplementation(((method: string, given: unknown) => {
      const params = (given ?? {}) as Sent["params"];
      if (method === "run.preflight" || method === "run.start") {
        return new Promise((resolve, reject) => {
          this.sent.push({ method, params, resolve, reject });
        });
      }
      const answer = this.answers[method];
      if (answer) return Promise.resolve().then(() => answer(params));
      this.unanswered.push(method);
      return Promise.reject(new Error(`no answer to ${method}`));
    }) as typeof yuntaClient.call);
  }

  /** `run` is under way and said nothing yet: its window reads it, and has who to write to. */
  runs(run: RunView): void {
    const thread: RunThread = {
      run: run.id,
      revision: run.revision,
      moment: "",
      outlook: { text: "" },
      entries: [],
      visits: [],
      addressees: [
        { to: { kind: "next_agent", node: "build" }, label: "builder", prompt: "Write to builder" },
      ],
    };
    this.answers["run.get"] = () => run;
    this.answers["run.thread"] = () => thread;
  }

  sentTo(method: Sent["method"]): Sent[] {
    return this.sent.filter((sent) => sent.method === method);
  }
}

/** A connection to the daemon that never opens, so nothing comes but what a test answers. */
class ClosedSocket {
  readonly readyState = WebSocket.CONNECTING;
  close() {}
}

class UnseenSizes {
  observe() {}
  disconnect() {}
}

/** The shell: links to the screen and away from it, the switch of projects, and the way back. */
function Shell({ projects }: { projects: readonly ProjectChoice[] }) {
  const { activeProject, activeWorkspace, setActiveProject } = useActiveProject();
  const actor = useInitialize().data?.actor_id;
  const choices = { offered: projects, selected: activeProject, select: setActiveProject };
  return (
    <ProjectChoicesContext value={choices}>
      <Link to="/new">Open New run</Link>
      <Link to="/work">Go elsewhere</Link>
      {actor ? (
        <SetupReturn actor={actor} project={activeProject} workspace={activeWorkspace} />
      ) : null}
      <Outlet />
    </ProjectChoicesContext>
  );
}

/** Opens the app at `at` on the script's project, with the other `projects` a person can go to. */
export function renderApp(at = "/work", projects: readonly ProjectChoice[] = []) {
  // The window of a run holds what a person reads, and jsdom gives nothing a size.
  vi.stubGlobal("ResizeObserver", UnseenSizes);
  window.localStorage.setItem("yunta.web.activeProject", SCRIPT.project.name);
  const own = { name: SCRIPT.project.name, path: "/code/payments-api" };
  const rootRoute = createRootRoute({ component: () => <Shell projects={[own, ...projects]} /> });
  const page = (path: string) =>
    createRoute({ getParentRoute: () => rootRoute, path, component: () => <p>{path}</p> });
  const newRun = createRoute({
    getParentRoute: () => rootRoute,
    path: "/new",
    validateSearch: ({ workflow, follows }: Record<string, unknown>): NewRunSearch => ({
      ...(typeof workflow === "string" ? { workflow } : {}),
      ...(typeof follows === "string" ? { follows } : {}),
    }),
    component: () => <NewRunPage {...newRun.useSearch()} />,
  });
  const run = createRoute({
    getParentRoute: () => rootRoute,
    path: "/runs/$runId",
    component: () => <RunWindowPage runId={run.useParams().runId} search={{}} />,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([
      newRun,
      run,
      page("/work"),
      page("/providers"),
      page("/settings/$scope"),
      page("/daemon"),
      page("/editor"),
      page("/editor/$workflow"),
      page("/packs"),
    ]),
    history: createMemoryHistory({ initialEntries: [at] }),
  });
  const queries = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <ThemeProvider>
      <QueryClientProvider client={queries}>
        <ActiveProjectProvider>
          <RealtimeProvider wsFactory={() => new ClosedSocket() as unknown as WebSocket}>
            <RouterProvider router={router} />
          </RealtimeProvider>
        </ActiveProjectProvider>
      </QueryClientProvider>
    </ThemeProvider>,
  );
  return { router, queries };
}
