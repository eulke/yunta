import { useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui";
import type { ConnectorAccess } from "../../protocol/generated";
import { FORM_FIELD_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";

const roles = [
  ["editors", "Edit links"],
  ["managers", "Manage this connection"],
  ["rotators", "Replace credentials"],
  ["approvers", "Approve changes"],
] as const;
const runAccess = "Who can start runs";
const anyUser = "Any linked person with project access";
const reviewRows = [["users", runAccess], ...roles] as const;

function members(access: ConnectorAccess, key: keyof ConnectorAccess) {
  const ids = access[key];
  if (ids == null) return anyUser;
  return ids.join(", ") || (key === "users" ? "Nobody" : "No delegates");
}

export function AccessReview({
  current,
  proposed,
}: {
  current: ConnectorAccess;
  proposed: ConnectorAccess;
}) {
  return (
    <table className="w-full table-fixed text-left text-label font-normal text-ink-body [&_td]:align-top [&_th]:text-ink-primary [&_th]:align-top [&_tr>*]:py-2 [&_tr>*:not(:last-child)]:pr-2">
      <caption className="pb-1 text-left text-title3 text-ink-primary">Access changes</caption>
      <thead>
        <tr>
          <th scope="col">Permission</th>
          <th scope="col">Current</th>
          <th scope="col">Proposed</th>
        </tr>
      </thead>
      <tbody>
        {reviewRows.map(([key, label]) => {
          const before = members(current, key);
          const after = members(proposed, key);
          return (
            <tr key={key} className="border-t border-border-subtle">
              <th scope="row" className="font-medium">
                {label}
              </th>
              <td>{before}</td>
              <td
                className={before === after ? "text-ink-muted" : "font-semibold text-ink-primary"}
              >
                {after}
              </td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}

function subjects(text: string) {
  return [...new Set(text.split(/[\s,]+/).filter(Boolean))];
}

export function Access({
  access,
  account,
  requiresApproval,
  changed,
  disabled,
  saving,
  onDirtyChange,
  onSave,
  onCancel,
}: {
  access: ConnectorAccess;
  account: string;
  requiresApproval: boolean;
  changed: boolean;
  disabled: boolean;
  saving: boolean;
  onDirtyChange: (dirty: boolean) => void;
  onSave: (access: ConnectorAccess) => void;
  onCancel: () => void;
}) {
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => heading.current?.focus(), []);
  const [mode, setMode] = useState(
    access.users == null ? "any" : access.users.length ? "selected" : "none",
  );
  const [users, setUsers] = useState(access.users?.join(", ") ?? "");
  const selected = subjects(users);
  const field = `${FORM_FIELD_CLASS} min-h-10 pointer-coarse:min-h-11 pointer-coarse:text-base`;
  return (
    <form
      onChange={() => onDirtyChange(true)}
      onSubmit={(event) => {
        event.preventDefault();
        const data = new FormData(event.currentTarget);
        const read = (key: string) => subjects(String(data.get(key) ?? ""));
        onSave({
          ...(mode === "any" ? {} : { users: mode === "none" ? [] : selected }),
          editors: read("editors"),
          managers: read("managers"),
          rotators: read("rotators"),
          approvers: read("approvers"),
        });
      }}
    >
      <fieldset disabled={disabled} className="min-w-0 space-y-4 [&_label>span]:block">
        <h2 ref={heading} tabIndex={-1} className="text-title3 text-ink-primary focus:outline-none">
          Connection access for {account}
        </h2>
        <p className="max-w-prose text-body text-ink-muted">
          Enter Yunta IDs separated by commas or new lines. Examples include alice, group:ops and
          team:checkout.
        </p>
        <label className={FORM_LABEL_CLASS}>
          <span>{runAccess}</span>
          <select className={field} value={mode} onChange={(event) => setMode(event.target.value)}>
            <option value="any">{anyUser}</option>
            <option value="selected">Only selected people, groups and teams</option>
            <option value="none">Nobody</option>
          </select>
        </label>
        {mode === "selected" ? (
          <label className={FORM_LABEL_CLASS}>
            <span>Allowed people, groups and teams</span>
            <textarea
              className={field}
              rows={2}
              required
              value={users}
              spellCheck={false}
              onChange={(event) => setUsers(event.target.value)}
            />
          </label>
        ) : null}
        <p className="text-label font-normal text-ink-muted">
          {mode === "none"
            ? "This blocks all requests through this connection."
            : "Each person still needs a linked account and permission to run the project."}
        </p>
        <div className="grid gap-4 border-t border-border-subtle pt-4 sm:grid-cols-2">
          {roles.map(([key, label]) => (
            <label key={key} className={FORM_LABEL_CLASS}>
              <span>{label}</span>
              <textarea
                className={field}
                rows={2}
                name={key}
                defaultValue={access[key].join(", ")}
                spellCheck={false}
              />
            </label>
          ))}
        </div>
        {requiresApproval ? (
          <p className="text-label font-normal text-ink-muted">
            Access changes take effect only after approval. Requests pause during review.
          </p>
        ) : null}
        <div className="flex flex-wrap gap-2">
          <Button
            variant="primary"
            type="submit"
            aria-busy={saving}
            disabled={!changed || (mode === "selected" && !selected.length)}
          >
            {saving ? "Saving…" : "Save access"}
          </Button>
          <Button variant="ghost" onClick={onCancel}>
            Cancel
          </Button>
        </div>
      </fieldset>
    </form>
  );
}
