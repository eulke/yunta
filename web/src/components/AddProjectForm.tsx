import { useMutation } from "@tanstack/react-query";
import { useEffect, useId, useRef } from "react";
import { presentInline } from "../lib/presentError";
import { yuntaClient } from "../protocol/client";
import { useProjects } from "../protocol/queries";
import { type ProjectTarget, registeredProjects } from "./projectTargets";
import { Button } from "./ui";

/** The checkout lives on the computer running Yunta, which may use a different OS. */
function absolute(path: string) {
  return /^(?:\/|[A-Za-z]:[\\/]|\\\\[^\\]+\\[^\\]+)/.test(path);
}

const field =
  "block min-h-11 w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 text-body text-ink-primary placeholder:text-ink-muted focus-visible:outline-2 focus-visible:outline-border-focus";

/** Register a checkout for the server. The caller decides whether to open it. */
export function AddProjectForm({
  onAdded,
  onCancel,
  submitLabel = "Register project",
}: {
  onAdded: (target: ProjectTarget) => void;
  onCancel?: () => void;
  submitLabel?: string;
}) {
  const projects = useProjects();
  const hint = useId();
  const first = useRef<HTMLInputElement>(null);
  useEffect(() => {
    first.current?.focus();
  }, []);
  const add = useMutation({
    mutationFn: async ({ name, path }: { name: string; path: string }) => {
      if (!name || name.includes("="))
        throw new Error("Enter a project name without an equals sign.");
      if (name === "default") throw new Error("Choose a name other than default.");
      if (!absolute(path)) throw new Error("Enter the absolute path to the checkout.");
      if (registeredProjects(projects.data?.items ?? []).some((project) => project.name === name))
        throw new Error("That project name is already in use. Choose another name.");
      const request = { name, path, create_only: true };
      const result = await yuntaClient.call("project.add", request);
      if (!result.ok)
        throw new Error("Yunta could not register the project. Check the name and path.");
      // The host resolves directory links. The name can change hands before the list arrives.
      const registration = result.detail ?? `${name}=${path}`;
      const listed = await projects.refetch();
      return listed.isSuccess &&
        registration.startsWith(`${name}=`) &&
        listed.data.items.includes(registration)
        ? name
        : null;
    },
  });
  if (add.isSuccess) {
    return (
      <div className="space-y-2">
        <p role="status" className="text-body text-ink-body">
          Project registered. Refresh the list to verify its checkout before opening it.
        </p>
        {onCancel ? <Button onClick={onCancel}>Close</Button> : null}
      </div>
    );
  }
  return (
    <form
      className="space-y-3 text-label text-ink-body"
      onChange={() => {
        if (add.isError) add.reset();
      }}
      onSubmit={(event) => {
        event.preventDefault();
        if (!projects.isSuccess || add.isPending) return;
        const form = new FormData(event.currentTarget);
        const name = String(form.get("name") ?? "").trim();
        const path = String(form.get("path") ?? "").trim();
        // A reply after dismissal still refreshes the list, but cannot change the selection.
        add.mutate(
          { name, path },
          {
            onSuccess: (project) => {
              if (project) onAdded({ project, workspace: null });
            },
          },
        );
      }}
    >
      <label className="block space-y-1">
        <span>Project name</span>
        <input
          ref={first}
          className={field}
          name="name"
          required
          disabled={add.isPending}
          placeholder="shop"
          autoCapitalize="none"
          spellCheck={false}
        />
      </label>
      <label className="block space-y-1">
        <span>Checkout path</span>
        <input
          className={field}
          name="path"
          required
          disabled={add.isPending}
          placeholder="/srv/shop"
          aria-describedby={hint}
          spellCheck={false}
          autoCapitalize="none"
        />
      </label>
      <p id={hint} className="text-caption text-ink-muted">
        Use the absolute path to an existing Git checkout on the computer running Yunta.
      </p>
      {add.isError ? (
        <p role="alert" className="text-body text-tone-danger-fg">
          {presentInline(add.error)}
        </p>
      ) : null}
      <div className="flex flex-wrap items-center justify-end gap-2">
        {onCancel ? (
          <Button variant="ghost" onClick={onCancel}>
            {add.isPending ? "Close" : "Cancel"}
          </Button>
        ) : null}
        <Button
          type="submit"
          variant="primary"
          aria-disabled={add.isPending || !projects.isSuccess}
        >
          {add.isPending ? "Registering…" : submitLabel}
        </Button>
      </div>
    </form>
  );
}
