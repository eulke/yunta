import { Link, useNavigate } from "@tanstack/react-router";
import {
  ArrowRight,
  Check,
  Copy,
  Diamond,
  FileCheck,
  FileText,
  FlaskConical,
  FolderGit2,
  Play,
  ScrollText,
  ShieldCheck,
  Terminal,
  Users,
} from "lucide-react";
import { useState } from "react";
import { Button } from "../../components/ui";
import { useInitialize } from "../../protocol/queries";

const paths = [
  { id: "practice", label: "Try an example", detail: "No AI provider", icon: Play },
  { id: "repo", label: "My repository", detail: "Local setup", icon: FolderGit2 },
  { id: "team", label: "Join a team", detail: "Shared server", icon: Users },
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

const stages = [
  { label: "Check a file", owner: "Yunta", icon: FileCheck },
  { label: "Make a choice", owner: "You", icon: Diamond },
  { label: "Verify the run", owner: "Yunta", icon: ScrollText },
] as const;

function Practice() {
  const [step, setStep] = useState(0);
  const [commands, setCommands] = useState(false);
  return (
    <>
      <h2 className="intro-heading">Run your first workflow</h2>
      <p>
        A workflow is a list of steps. Yunta checks that a sample README has content, then waits for
        you to decide.
      </p>
      <fieldset
        className="my-7 flex items-center justify-between gap-1"
        aria-label="Practice steps"
      >
        {stages.map(({ label, owner, icon: Icon }, i) => (
          <button
            type="button"
            key={label}
            onClick={() => setStep(i)}
            aria-pressed={step === i}
            className="group flex flex-1 flex-col items-center gap-2 rounded-md text-center cursor-pointer text-caption hover:text-tone-accent-fg aria-pressed:text-tone-accent-fg sm:flex-row sm:text-left sm:text-label sm:after:mx-2 sm:after:h-px sm:after:flex-1 sm:after:bg-border-default sm:last:flex-none last:after:hidden"
          >
            <span className="inline-flex size-9 shrink-0 items-center justify-center rounded-lg border border-border-subtle bg-surface-canvas group-aria-pressed:border-tone-accent-border group-aria-pressed:bg-tone-accent-bg">
              <Icon className="size-[18px]" />
            </span>
            <span className="font-medium">
              {label}
              <span className="block text-caption text-ink-muted font-normal">{owner}</span>
            </span>
          </button>
        ))}
      </fieldset>
      <div
        aria-live="polite"
        className="rounded-lg border border-border-default overflow-hidden text-label"
      >
        {step === 0 ? (
          <>
            <div className="flex items-center gap-2 border-b border-border-subtle bg-surface-canvas px-4 py-3">
              <FileText className="size-4" />
              <b className="text-ink-primary">README.md</b>
              <span className="ml-auto font-mono text-caption">Sample file</span>
            </div>
            <pre className="p-5 text-ink-primary">
              <span className="mr-5 text-ink-muted">1</span># My shop
            </pre>
          </>
        ) : (
          <div className="p-5 space-y-2">
            <h3 className="text-title3 text-ink-primary">
              {step === 1 ? "Why does it pause?" : "What does the receipt prove?"}
            </h3>
            <p>
              {step === 1
                ? "When the file passes, open Inbox. Check again repeats the check on the same commit. Accept completes the introduction."
                : "After acceptance, open the finished run and select Receipt. Yunta checks the recorded result. A finished run alone does not mean the receipt is verified."}
            </p>
          </div>
        )}
        <div className="flex flex-wrap items-center gap-2 border-t border-border-subtle bg-surface-canvas px-4 py-3">
          <Terminal className="size-4" />
          <code className="text-caption">
            {step === 0 ? "test -s README.md" : step === 1 ? "yunta open" : "yunta verify <run-id>"}
          </code>
          <button
            type="button"
            className="ml-auto cursor-pointer text-tone-accent-fg hover:underline"
            onClick={() => setStep((step + 1) % stages.length)}
          >
            {step === 2 ? "Back to file" : "Next step"} →
          </button>
        </div>
      </div>
      <p className="mt-4 text-label">
        This is a preview. Copy the commands to run the exercise in a terminal on your computer.
      </p>
      <div className="mt-3 flex items-center gap-4 flex-wrap">
        <Button
          variant="primary"
          aria-expanded={commands}
          onClick={() => setCommands(!commands)}
          className="min-h-10"
        >
          <Terminal className="size-4" />
          {commands ? "Hide commands" : "Show terminal commands"}
        </Button>
        <Link className="text-tone-accent-fg hover:underline" to="/work" search={{ status: "all" }}>
          Browse all runs <ArrowRight className="inline size-3.5" />
        </Link>
      </div>
      {commands && (
        <section className="space-y-3" aria-label="Local commands">
          <p>
            In a terminal on a Mac or Linux computer with Git and Yunta installed, preview the
            destination.
          </p>
          <Command text="yunta practice --dry-run" />
          <p>Confirm the location to create a disposable Git repository and run the check.</p>
          <Command text="yunta practice" />
          <p>
            Open Inbox on that computer. Review the result and choose Check again or Accept. Then
            open the receipt.
          </p>
          <Command text="yunta open" />
        </section>
      )}
      <p className="flex items-start gap-2 text-caption">
        <ShieldCheck className="size-4 shrink-0" />
        No AI provider or remote repository required. The browser only previews the steps.
      </p>
      <details className="text-label">
        <summary className="cursor-pointer py-2 text-tone-accent-fg">
          Practice recovering a failed check
        </summary>
        <p className="mb-3">
          Run this command in a terminal. The check expects receipt.txt. Review both attempts, stop
          the run and commit the missing file before starting a correction.
        </p>
        <Command text="yunta practice --failure" />
      </details>
    </>
  );
}

export function GettingStarted({ firstVisit, canRun }: { firstVisit: boolean; canRun: boolean }) {
  const navigate = useNavigate();
  const { data: session } = useInitialize();
  const [path, setPath] = useState<(typeof paths)[number]["id"]>(canRun ? "practice" : "team");
  const current = paths.find((choice) => choice.id === path);
  const Icon = path === "practice" ? FlaskConical : (current?.icon ?? FolderGit2);
  return (
    <section
      aria-label="Getting started"
      className="mx-auto grid max-w-[870px] gap-8 md:grid-cols-[minmax(164px,0.36fr)_1fr] md:gap-14 lg:gap-[68px] md:pt-12 lg:pt-16"
    >
      <fieldset
        className="grid grid-cols-3 gap-1.5 content-start min-w-0 md:grid-cols-1"
        aria-label="Choose a starting point"
      >
        <legend className="mb-4 px-2 text-[11px] tracking-[.15em] uppercase font-semibold text-ink-muted">
          Getting started
        </legend>
        {paths.map(({ id, label, detail, icon: ItemIcon }) => (
          <button
            key={id}
            type="button"
            aria-pressed={id === path}
            className="flex cursor-pointer flex-col gap-2 rounded-md px-1 py-3 text-caption font-medium text-ink-primary hover:bg-ctrl-highlight aria-pressed:bg-tone-accent-bg md:flex-row md:text-left md:text-label md:px-3"
            onClick={() => setPath(id)}
          >
            <ItemIcon className="mx-auto size-4 shrink-0 md:mx-0 mt-0.5" />
            <span className="mx-auto md:mx-0">
              {label}
              <span className="mt-1 hidden md:block font-normal text-caption text-ink-muted">
                {detail}
              </span>
            </span>
          </button>
        ))}
        {canRun && (
          <Link
            className="col-span-full mt-2 inline-flex min-h-11 items-center justify-center gap-2 text-label font-medium text-tone-accent-fg hover:underline md:justify-start md:px-3"
            to="/editor"
            search={{ create: true }}
          >
            Create your first workflow <ArrowRight className="size-3.5 shrink-0" />
          </Link>
        )}
        <Link
          className="col-span-full mt-3 hidden border-t border-border-subtle p-3 pt-5 text-label text-ink-muted hover:text-tone-accent-fg md:block"
          to={firstVisit ? "/work" : "/inbox"}
          search={firstVisit ? { status: "active" } : {}}
        >
          {firstVisit ? "View unfinished runs" : "Back to Inbox"}{" "}
          <ArrowRight className="inline size-3.5" />
        </Link>
      </fieldset>
      <div className="min-w-0 space-y-4 text-body text-ink-muted">
        <div className="flex gap-2 items-center text-[11px] tracking-[.15em] uppercase font-semibold text-tone-accent-fg">
          <Icon className="size-4" />
          {path === "practice" ? "Practice project" : current?.detail}
        </div>
        {path === "practice" ? (
          <Practice />
        ) : path === "repo" ? (
          <>
            <h2 className="intro-heading">Check readiness before you start</h2>
            <p>
              Use a Git repository with a commit. Select a workflow to check its inputs, project
              configuration and required providers on the machine that runs it.
            </p>
            {canRun ? (
              <Button variant="primary" onClick={() => void navigate({ to: "/new" })}>
                Choose a workflow
              </Button>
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
            <h2 className="intro-heading">Check your team access</h2>
            <p>
              Open the server address your team shares and sign in there. Select an authorized
              project in the project switcher.
            </p>
            <p className="text-ink-primary [overflow-wrap:anywhere]">
              Current identity · {session?.actor_id} · {session?.role}
            </p>
            <p>
              {canRun
                ? "You can start runs in your authorized projects."
                : "You can inspect runs. Ask your administrator for runner or approver access to take action."}
            </p>
            <Link to="/workspace" className="block text-tone-accent-fg hover:underline">
              Check workspace access →
            </Link>
            <Link
              to="/settings/$scope"
              params={{ scope: "project" }}
              className="inline-block py-2 text-tone-accent-fg hover:underline"
            >
              Open project settings
            </Link>
          </>
        )}
      </div>
    </section>
  );
}
