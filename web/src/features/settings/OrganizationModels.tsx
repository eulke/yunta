import { useEffect, useId } from "react";
import {
  ALLOWANCES,
  type Allowance,
  type AllowedModels,
  type ProviderLimit,
} from "../models/allowedModels";
import type { Connected } from "../models/connected";
import { ProviderMark } from "../models/ProviderMark";
import "./organization-models.css";

type Choose = (step: (model: AllowedModels) => void) => void;

/** Which models an organization allows: all, some or none of each provider. */
export function OrganizationModels({
  allowed,
  disabled,
  onChoose,
}: {
  allowed: Connected<AllowedModels>;
  disabled: boolean;
  /** Takes a step, and puts what it writes in the policy. */
  onChoose: Choose;
}) {
  const id = useId();
  const { model } = allowed;
  useEffect(() => allowed.ask((each) => each.shown()), [allowed]);
  const providers = model.providers();
  const strays = model.strays();
  const problem = model.problem();
  const { providers_allow, models_allow } = model.limits();
  const entries = [...providers_allow, ...models_allow];
  return (
    <section className="allowed-models" aria-labelledby={`${id}-title`}>
      <h3 id={`${id}-title`}>Allowed models</h3>
      <p>Applies to every project. Under Some, a new model stays off until you allow it.</p>
      {providers.length > 0 ? null : (
        <p className="allowed-none" role="status">
          {model.isWaiting()
            ? "Reading the providers."
            : `Yunta could not read the providers here. The policy allows ${
                entries.length > 0 ? entries.join(", ") : "every model"
              }.`}
        </p>
      )}
      {providers.map((limit) => (
        <Provider key={limit.provider} limit={limit} disabled={disabled} onChoose={onChoose} />
      ))}
      {strays.length > 0 ? (
        <fieldset aria-labelledby={`${id}-others`} disabled={disabled}>
          <div className="allowed-head">
            <b id={`${id}-others`}>Not found here</b>
          </div>
          <p className="allowed-about">Another project can have the provider or the model.</p>
          <div className="allowed-rows">
            {strays.map((stray) => (
              <label key={`${stray.of} ${stray.text}`}>
                <input
                  type="checkbox"
                  checked={stray.on}
                  onChange={() => onChoose((each) => each.toggleStray(stray))}
                />
                <span>{stray.text}</span> <small>{stray.of}</small>
              </label>
            ))}
          </div>
        </fieldset>
      ) : null}
      {problem === null ? null : (
        <p role="alert" className="allowed-problem">
          {problem}
        </p>
      )}
    </section>
  );
}

function Provider({
  limit: { provider, name, cli, allowance, canChoose, about, rows },
  disabled,
  onChoose,
}: {
  limit: ProviderLimit;
  disabled: boolean;
  onChoose: Choose;
}) {
  const id = useId();
  return (
    <fieldset aria-labelledby={`${id}-name`} disabled={disabled}>
      <div className="allowed-head">
        <ProviderMark cli={cli} />
        <b id={`${id}-name`}>{name}</b>
        <div className="allowed-choice">
          {(Object.keys(ALLOWANCES) as Allowance[]).map((each) => (
            <label key={each}>
              <input
                type="radio"
                name={id}
                checked={each === allowance}
                disabled={each === "some" && !canChoose}
                onChange={() => onChoose((model) => model.allow(provider, each))}
              />
              <span>{ALLOWANCES[each]}</span>
            </label>
          ))}
        </div>
      </div>
      {about === null || allowance === "none" ? null : <p className="allowed-about">{about}</p>}
      {allowance === "some" ? (
        <div className="allowed-rows">
          {rows.map((row) => (
            <label key={row.text}>
              <input
                type="checkbox"
                checked={row.on}
                disabled={row.held}
                onChange={() => onChoose((model) => model.toggle(provider, row.text))}
              />
              <span>{row.name}</span> {row.detail === null ? null : <small>{row.detail}</small>}
            </label>
          ))}
        </div>
      ) : null}
    </fieldset>
  );
}
