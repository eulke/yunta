import { Link } from "@tanstack/react-router";
import { ArrowRight, ArrowUpRight, CheckCircle2, GitPullRequest } from "lucide-react";
import { useId } from "react";
import { useActiveProject } from "../../lib/project";
import { encodeSavePlace } from "../editor/workflowCatalog";
import type { Builder } from "./WorkflowBuilder";

export function WorkflowName({ builder, disabled }: { builder: Builder; disabled: boolean }) {
  const { name, setName, nameError, project, remote } = builder;
  const field = useId();
  const hint = useId();
  return (
    <div className="builder-name">
      <label htmlFor={field}>Workflow name</label>
      <input
        id={field}
        placeholder="my-workflow"
        spellCheck={false}
        autoCapitalize="none"
        value={name}
        onChange={(event) => setName(event.target.value)}
        aria-describedby={hint}
        aria-invalid={!!nameError}
        disabled={disabled}
      />
      <p id={hint} className="run-line" data-tone={nameError ? "bad" : undefined}>
        {nameError ??
          (remote ? (
            "Saving on a remote server opens a draft pull request."
          ) : (
            <>
              Save to <code>.yunta/workflows/{name.trim() || "my-workflow"}.yaml</code>
              {project ? ` in ${project}` : ""}. Saving does not start a run.
            </>
          ))}
      </p>
    </div>
  );
}

export function WorkflowResult({ builder }: { builder: Builder }) {
  const { draft, maySubmit, saved, saving, submit, run, error, canSave } = builder;
  const { setActiveProject } = useActiveProject();
  const selectProject = () =>
    setActiveProject(run.target?.project_id ?? run.project ?? null, builder.workspace);
  if (saved) {
    const pr = /^draft-pr#(\d+):/.exec(saved.revision);
    if (pr)
      return (
        <p className="builder-saved" role="status">
          <GitPullRequest aria-hidden /> Draft pull request #{pr[1]} is open for {saved.name}.
        </p>
      );
    return (
      <div className="builder-result">
        <p className="builder-saved" role="status">
          <CheckCircle2 aria-hidden /> Saved {saved.name} in {builder.project ?? "this project"}.
        </p>
        <div>
          <Link
            className="run-button"
            data-main
            to="/new"
            search={{ workflow: saved.name }}
            onClick={selectProject}
          >
            Use this workflow <ArrowRight aria-hidden />
          </Link>
          <Link
            className="run-button"
            to="/editor/$workflow"
            params={{ workflow: saved.name }}
            search={{ place: encodeSavePlace(saved.place) }}
            onClick={selectProject}
          >
            Open in Studio <ArrowUpRight aria-hidden />
          </Link>
        </div>
      </div>
    );
  }
  if (saving) return <p role="status">Verifying and saving the workflow…</p>;
  return (
    <div className="builder-result">
      {error && (
        <p role="alert" className="run-line" data-tone="bad">
          {error}
        </p>
      )}
      {canSave && builder.accepted && draft?.check.ok ? (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            submit(run);
          }}
        >
          <WorkflowName builder={builder} disabled={false} />
          <button className="run-button" type="submit" data-main disabled={!maySubmit}>
            {builder.remote ? "Save for review" : "Save workflow"}
          </button>
        </form>
      ) : null}
    </div>
  );
}
