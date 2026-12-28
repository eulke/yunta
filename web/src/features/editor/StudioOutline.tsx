import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { ArrowUpRight } from "lucide-react";
import { useMemo, useState } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { loadDomainWasm } from "../../lib/domainWasm";
import { counted } from "../../lib/words";
import type { WorkflowPlace } from "../../protocol/generated";
import { useWorkflowSource } from "../../protocol/queries";
import { connectionsFor } from "./StudioConnections";
import { WorkflowCanvas } from "./WorkflowCanvas";

export function StudioOutline({
  name,
  place,
  search,
  onOpen,
}: {
  name: string;
  place: WorkflowPlace | undefined;
  search: { place?: string };
  onOpen: () => void;
}) {
  const source = useWorkflowSource(name, place);
  const engine = useQuery({
    queryKey: ["studio-preview-engine"],
    queryFn: loadDomainWasm,
    staleTime: Infinity,
    retry: false,
  });
  const [yaml, setYaml] = useState(false);
  const [selected, setSelected] = useState<string | null>(null);
  const result = useMemo(
    () => source.data && engine.data?.parseAndCheckWorkflow(source.data.source),
    [source.data, engine.data],
  );
  const graph = result?.graph;
  const node = graph?.nodes.find((n) => n.id === selected);
  const links = connectionsFor(graph?.edges ?? [], node?.id ?? "");
  const [focus, setFocus] = useState(false);
  const [request, requestFocus] = useState<{ ids: string[]; nonce: number } | null>(null);
  const choose = (id: string | null, fit = false) => {
    setSelected(id);
    if (!id) setFocus(false);
    if (fit || focus)
      requestFocus((prev) => ({
        ids: id
          ? [id, ...connectionsFor(graph?.edges ?? [], id).neighbors]
          : (graph?.nodes.map((n) => n.id) ?? []),
        nonce: (prev?.nonce ?? 0) + 1,
      }));
  };
  return (
    <section className="studio-outline" aria-label="Workflow preview">
      <div className="studio-catalog-row">
        <h2>{name}</h2>
        <Link
          className="studio-enter"
          to="/editor/$workflow"
          params={{ workflow: name }}
          search={search}
          onClick={onOpen}
        >
          Open in Studio <ArrowUpRight size={14} />
        </Link>
      </div>
      {source.isError ? (
        <ErrorBanner error={source.error} onRetry={() => void source.refetch()} />
      ) : source.isLoading ? (
        <LoadingSkeleton label="Loading workflow" rows={5} />
      ) : (
        <>
          <div className="studio-catalog-row">
            <fieldset aria-label="Workflow preview mode">
              <button type="button" aria-pressed={!yaml} onClick={() => setYaml(false)}>
                Map
              </button>
              <button type="button" aria-pressed={yaml} onClick={() => setYaml(true)}>
                YAML
              </button>
            </fieldset>
            {!yaml && graph && (
              <select
                aria-label="Preview step"
                value={selected ?? ""}
                onChange={(e) => choose(e.target.value || null, true)}
              >
                <option value="">
                  {graph.nodes.length === 1
                    ? "The only node"
                    : `All ${counted(graph.nodes.length, "node", "nodes")}`}
                </option>
                {graph.nodes.map((n) => (
                  <option key={n.id}>{n.id}</option>
                ))}
              </select>
            )}
          </div>
          {yaml ? (
            <textarea
              aria-label="Workflow source"
              readOnly
              wrap="off"
              spellCheck={false}
              value={source.data?.source ?? ""}
            />
          ) : engine.isError ? (
            <ErrorBanner error={engine.error} onRetry={() => void engine.refetch()} />
          ) : engine.isLoading ? (
            <LoadingSkeleton label="Loading workflow map" rows={5} />
          ) : !graph?.nodes.length ? (
            <p role="status">
              {result?.diagnostics[0]?.message ??
                "No steps to display. Open YAML to inspect the workflow source."}
            </p>
          ) : (
            <>
              <div className="studio-preview-map">
                <WorkflowCanvas
                  graph={graph}
                  diagnostics={result?.diagnostics.filter((d) => d.rule !== "known-names") ?? []}
                  selectedNodeId={selected}
                  focusEnabled={focus}
                  focusRequest={request}
                  readOnly
                  onShowYaml={() => setYaml(true)}
                  onSelectNode={(id) => choose(id)}
                />
              </div>
              {node ? (
                <div className="studio-summary">
                  <div className="studio-catalog-row">
                    <strong>
                      {node.id} · {node.kind}
                    </strong>
                    <button
                      type="button"
                      aria-pressed={focus}
                      onClick={() => {
                        setFocus(!focus);
                        requestFocus((prev) => ({
                          ids: focus ? graph.nodes.map((n) => n.id) : [node.id, ...links.neighbors],
                          nonce: (prev?.nonce ?? 0) + 1,
                        }));
                      }}
                    >
                      Focus connections
                    </button>
                  </div>
                  <p>{node.description ?? node.detail}</p>
                  {links.incident.map((edge) => (
                    <button
                      key={edge.id}
                      type="button"
                      onClick={() => choose(edge.from === node.id ? edge.to : edge.from, true)}
                    >
                      {edge.from} → {edge.to} · {edge.label || edge.kind}
                    </button>
                  ))}
                </div>
              ) : (
                <p>
                  Select a node to inspect its connections. Open Studio to check the project
                  configuration or trace a run.
                </p>
              )}
            </>
          )}
        </>
      )}
    </section>
  );
}
