import { useProviders } from "../protocol/queries";

/** The runner a stopped run goes on with, typed or taken from the ones this machine has. */
export function RunnerField({
  value,
  onChange,
}: {
  value: string;
  onChange: (runner: string) => void;
}) {
  const { data: providers = [] } = useProviders();
  return (
    <>
      <label className="block">
        <span className="text-label text-ink-primary">Runner / provider</span>
        <input
          type="text"
          value={value}
          onChange={({ target }) => onChange(target.value)}
          placeholder="claude / codex / acp"
          className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary focus:border-border-focus focus:outline-none"
        />
      </label>
      {providers.length > 0 ? (
        <div className="mt-2 flex flex-wrap gap-1.5">
          {providers.map(({ id }) => (
            <button
              key={id}
              type="button"
              onClick={() => onChange(id)}
              className="rounded-full border border-border-subtle bg-surface-subtle px-2.5 py-0.5 text-caption text-ink-body hover:bg-ctrl-highlight cursor-pointer"
            >
              {id}
            </button>
          ))}
        </div>
      ) : null}
    </>
  );
}
