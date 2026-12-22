import { Link } from "@tanstack/react-router";
import { Check, Copy, FlaskConical, FolderGit2, Users } from "lucide-react";
import { useState } from "react";
import { Button } from "../../components/ui";
import { useInitialize } from "../../protocol/queries";

const paths = [
  { id: "practice", label: "Try an example", icon: FlaskConical },
  { id: "repo", label: "My repository", icon: FolderGit2 },
  { id: "team", label: "Join a team", icon: Users },
] as const;

function Command({ text }: { text: string }) {
  const [feedback, setFeedback] = useState("");
  return (
    <div className="flex items-center justify-between gap-3 rounded-sm bg-surface-base border border-border-default pl-3 pr-1 py-1">
      <code className="select-all overflow-x-auto font-mono text-code text-ink-primary">
        {text}
      </code>
      <Button
        variant="ghost"
        aria-label={`Copy ${text}`}
        onClick={async () => {
          try {
            await navigator.clipboard.writeText(text);
            setFeedback("Copied");
          } catch {
            setFeedback("Select the command to copy");
          }
        }}
      >
        {feedback === "Copied" ? <Check className="size-4" /> : <Copy className="size-4" />}
        <span aria-live="polite" className="text-caption">
          {feedback}
        </span>
      </Button>
    </div>
  );
}

export function GettingStarted({ canRun, start }: { canRun: boolean; start: () => void }) {
  const { data: session } = useInitialize();
  const [path, setPath] = useState<(typeof paths)[number]["id"]>(canRun ? "practice" : "team");
  return (
    <section
      aria-label="Getting started"
      className="mt-7 grid gap-5 border-y border-border-subtle py-6 md:grid-cols-[12rem_1fr]"
    >
      <fieldset className="grid content-start gap-1" aria-label="Choose a starting point">
        {paths.map(({ id, label, icon: Icon }) => (
          <button
            key={id}
            type="button"
            aria-pressed={id === path}
            className="flex items-center gap-3 px-3 min-h-11 rounded-sm text-label text-ink-muted hover:bg-ctrl-highlight aria-pressed:bg-ctrl-selected aria-pressed:text-ink-primary"
            onClick={() => setPath(id)}
          >
            <Icon className="size-4" />
            {label}
          </button>
        ))}
      </fieldset>
      <div className="min-w-0 space-y-3 text-body text-ink-muted" aria-live="polite">
        {path === "practice" ? (
          <>
            <h2 className="text-title2 text-ink-primary">Check a file and make a decision</h2>
            <p>
              On a Mac or Linux computer with Git and Yunta, preview a disposable repository. No AI
              provider or remote repository is required.
            </p>
            <Command text="yunta practice --dry-run" />
            <p>
              Run the example and confirm the destination. The check looks for a README with
              content.
            </p>
            <Command text="yunta practice" />
            <p>
              Open Inbox on that computer with <code>yunta open</code>. Choose Check again or
              Accept, then open the receipt to verify the result.
            </p>
            <details>
              <summary className="cursor-pointer text-tone-accent-fg py-2">
                Practice recovering a failed check
              </summary>
              <p className="mb-2">
                This example expects receipt.txt. Inspect the failed attempts before stopping the
                run and adding the file.
              </p>
              <Command text="yunta practice --failure" />
            </details>
          </>
        ) : path === "repo" ? (
          <>
            <h2 className="text-title2 text-ink-primary">Check readiness before you start</h2>
            <p>
              Use a Git repository with a commit. Select a workflow to check its inputs, project
              configuration and required providers on the machine that runs it.
            </p>
            {canRun ? (
              <Button onClick={start}>Choose a workflow</Button>
            ) : (
              <p>Ask a project runner to start a workflow for you.</p>
            )}
            <p>
              For a local project, open a terminal in its folder. Preview setup with{" "}
              <code>yunta init --dry-run</code>.
            </p>
          </>
        ) : (
          <>
            <h2 className="text-title2 text-ink-primary">Check your team access</h2>
            <p>
              Open the server address your team shares and sign in there. Select an authorized
              project from the workspace menu.
            </p>
            <p className="text-ink-primary [overflow-wrap:anywhere]">
              Current identity · {session?.actor_id} · {session?.role}
            </p>
            <p>
              {canRun
                ? "You can start runs in your authorized projects."
                : "You can inspect runs. Ask your administrator for runner or approver access to take action."}
            </p>
            <Link
              to="/settings/$scope"
              params={{ scope: "person" }}
              className="inline-block py-2 text-tone-accent-fg hover:underline"
            >
              Open personal settings
            </Link>
          </>
        )}
      </div>
    </section>
  );
}
