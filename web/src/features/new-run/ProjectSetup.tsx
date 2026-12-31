import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import type { ProjectInitView } from "../../protocol/generated";
import { useProjectInitPreview } from "../../protocol/queries";

/** What setting `project` up writes, for a person to read before they confirm it. */
export function ProjectSetup({ project }: { project: string | null }) {
  const preview = useProjectInitPreview(true, project);
  if (preview.isError) {
    return <ErrorBanner error={preview.error} onRetry={() => void preview.refetch()} />;
  }
  if (!preview.data) {
    return <LoadingSkeleton rows={1} label="Loading project initialization preview" />;
  }
  return <Preview view={preview.data} />;
}

function Preview({ view }: { view: ProjectInitView }) {
  return (
    <div className="setup-preview">
      <dl>
        <dt>Detected providers</dt>
        <dd>{view.detected_providers.join(", ") || "none detected"}</dd>
        <dt>Test command</dt>
        <dd>
          {view.test_command === "true" ? (
            <>
              No tests detected. The placeholder <code>true</code> always passes. Replace it in
              Settings → Project → Commands before relying on this check.
            </>
          ) : (
            <code>{view.test_command}</code>
          )}
        </dd>
      </dl>
      <details>
        <summary>Preview .yunta/config.yaml</summary>
        <pre>{view.config_yaml}</pre>
      </details>
    </div>
  );
}
