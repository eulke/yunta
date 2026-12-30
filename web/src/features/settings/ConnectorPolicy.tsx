import { useQuery } from "@tanstack/react-query";
import { ChevronRight } from "lucide-react";
import { type ReactNode, useId, useState } from "react";
import { LoadingSkeleton } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { yuntaClient } from "../../protocol/client";
import type { ConnectorLimits } from "../../protocol/generated";
import { inputStyle } from "./SettingsValues";
import { integerError } from "./settingsQuantities";

const stores = {
  keychain: "macOS Keychain",
  secret_service: "Linux Secret Service",
  aws_kms: "AWS KMS",
  aws_secrets_manager: "AWS Secrets Manager",
  azure_key_vault: "Azure Key Vault",
  google_secret_manager: "Google Secret Manager",
  vault: "HashiCorp Vault",
};

/** Only an explicit All can write an empty list to the signed policy. */
type Selection = "all" | string[];

export type ConnectorEdits = {
  providers?: Selection;
  stores?: Selection;
  days?: string;
};

function selection(allowed: string[] | undefined): Selection {
  return allowed?.length ? allowed : "all";
}

function daysError(days = "") {
  return days === "" ? undefined : integerError(days, { min: 1, max: 4_294_967_295 });
}

export function connectorLimits({
  providers,
  stores,
  days,
}: ConnectorEdits): ConnectorLimits | null {
  if (providers?.length === 0 || stores?.length === 0 || daysError(days)) return null;
  const limits: ConnectorLimits = {};
  if (providers) limits.providers_allow = providers === "all" ? [] : providers;
  if (stores) limits.stores_allow = stores === "all" ? [] : stores;
  if (days !== undefined) limits.max_credential_age_days = days === "" ? null : Number(days);
  return limits;
}

function Allowed({
  label,
  choices,
  value,
  disabled,
  onChange,
}: {
  label: string;
  choices: Record<string, string>;
  value: Selection;
  disabled: boolean;
  onChange: (next: Selection) => void;
}) {
  const id = useId();
  const all = value === "all";
  return (
    <fieldset className="min-w-0 py-3" aria-labelledby={id} disabled={disabled}>
      <div className="allowed-head">
        <b id={id}>{label}</b>
        <div className="allowed-choice text-label">
          <label>
            <input type="radio" name={id} checked={all} onChange={() => onChange("all")} />
            <span>All</span>
          </label>
          <label>
            <input type="radio" name={id} checked={!all} onChange={() => onChange([])} />
            <span>Selected</span>
          </label>
        </div>
      </div>
      {all ? null : (
        <>
          <div className="allowed-rows text-label">
            {[...new Set([...Object.keys(choices), ...value])].map((key) => (
              <label key={key}>
                <input
                  type="checkbox"
                  checked={value.includes(key)}
                  onChange={(event) =>
                    onChange(
                      event.target.checked ? [...value, key] : value.filter((k) => k !== key),
                    )
                  }
                />
                <span>{Object.hasOwn(choices, key) ? choices[key] : "Unrecognized option"}</span>
              </label>
            ))}
          </div>
          {value.length === 0 ? (
            <p role="alert" className="text-caption text-tone-danger-fg">
              Choose at least one option or select All.
            </p>
          ) : null}
        </>
      )}
    </fieldset>
  );
}

export function ConnectorPolicy({
  limits,
  edits,
  invalid,
  disabled,
  onChange,
  children,
}: {
  limits: ConnectorLimits;
  edits: ConnectorEdits;
  invalid: boolean;
  disabled: boolean;
  onChange: (next: ConnectorEdits) => void;
  children: ReactNode;
}) {
  const id = useId();
  const error = daysError(edits.days);
  const [open, setOpen] = useState(false);
  const providers = useQuery({
    queryKey: ["connectorPolicyProviders"],
    enabled: open,
    queryFn: async ({ signal }) => {
      const { items } = await yuntaClient.call("connector.list", {}, { signal });
      return Object.fromEntries(
        items.map(({ description }) => [description.name, description.title]),
      );
    },
  });
  const selected = edits.providers ?? selection(limits.providers_allow);
  return (
    <details className="group" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="flex min-h-11 cursor-pointer items-center gap-2 text-body font-medium text-ink-primary hover:text-tone-accent-fg">
        <ChevronRight aria-hidden className="size-4 shrink-0 group-open:rotate-90" />
        <span>Connector policy</span>
        {invalid ? (
          <span className="text-caption text-tone-danger-fg">Check the connector limits</span>
        ) : null}
      </summary>
      <div className="@container/allowed min-w-0 divide-y divide-border-subtle">
        {children}
        <div className="flex flex-wrap items-start justify-between gap-3 py-3">
          <div className="min-w-0 flex-1 basis-64 space-y-0.5">
            <label htmlFor={id} className="block text-body font-medium text-ink-primary">
              Reconnect after (days)
            </label>
            <p id={`${id}-help`} className="max-w-prose text-caption text-ink-muted">
              Access tokens always expire. Leave this blank to skip scheduled reconnection.
            </p>
          </div>
          <div className="w-40 max-w-full space-y-1">
            <input
              id={id}
              disabled={disabled}
              inputMode="numeric"
              autoComplete="off"
              placeholder="No extra limit"
              className={`${inputStyle} tabular-nums pointer-coarse:text-base`}
              value={edits.days ?? String(limits.max_credential_age_days ?? "")}
              aria-invalid={!!error}
              aria-describedby={error ? `${id}-help ${id}-error` : `${id}-help`}
              onChange={(event) => onChange({ ...edits, days: event.target.value })}
            />
            {error ? (
              <p role="alert" id={`${id}-error`} className="text-caption text-tone-danger-fg">
                {error}
              </p>
            ) : null}
          </div>
        </div>
        {providers.data ? (
          Object.keys(providers.data).length || selected !== "all" ? (
            <Allowed
              label="Allowed connectors"
              choices={providers.data}
              value={selected}
              disabled={disabled}
              onChange={(providers) => onChange({ ...edits, providers })}
            />
          ) : (
            <p className="py-3 text-caption text-ink-muted">This host has no connectors.</p>
          )
        ) : providers.isError ? (
          <div role="alert" className="flex flex-wrap items-center justify-between gap-2 py-3">
            <p className="text-label text-tone-danger-fg">
              Yunta could not load the connector list.
            </p>
            <Button variant="secondary" size="sm" onClick={() => void providers.refetch()}>
              Retry loading connectors
            </Button>
          </div>
        ) : (
          <LoadingSkeleton rows={1} label="Loading connectors" />
        )}
        <Allowed
          label="Allowed credential stores"
          choices={stores}
          value={edits.stores ?? selection(limits.stores_allow)}
          disabled={disabled}
          onChange={(stores) => onChange({ ...edits, stores })}
        />
      </div>
    </details>
  );
}
