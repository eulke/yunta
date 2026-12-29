import { Network, PanelsTopLeft } from "lucide-react";
import { useState } from "react";
import { ModalDialog } from "../../components/ui";
import type { WasmGraphEdge } from "../../lib/domainWasm";
import { counted } from "../../lib/words";

export function connectionsFor(edges: readonly WasmGraphEdge[], id: string) {
  const incident = edges.filter((e) => e.from === id || e.to === id);
  const incoming = new Set(incident.filter((e) => e.to === id).map((e) => e.from));
  const outgoing = new Set(incident.filter((e) => e.from === id).map((e) => e.to));
  const neighbors = new Set([...incoming, ...outgoing]);
  neighbors.delete(id);
  return { id, incident, incoming, outgoing, neighbors };
}
type Connections = ReturnType<typeof connectionsFor>;
type PickNode = (id: string) => void;
export type StudioMode = "split" | "canvas" | "inspector";

function LinkRows({ links, select }: { links: Connections; select: PickNode }) {
  return (
    <div className="studio-link-rows">
      {links.incident.map((edge) => {
        const inside = edge.to === links.id;
        const peer = inside ? edge.from : edge.to;
        const kind =
          edge.kind === "read" ? "reads" : edge.kind === "gate" ? "gate option" : edge.kind;
        return (
          <button type="button" key={edge.id} onClick={() => select(peer)}>
            <span>
              {inside ? "From" : "To"} · {kind}
              {edge.label && edge.label !== kind ? ` · ${edge.label}` : ""}
              {edge.role === "loop_back" ? " · loop" : ""}
            </span>{" "}
            <code>{peer}</code>
          </button>
        );
      })}
    </div>
  );
}

export function RelatedNodes({
  links,
  select,
  expanded,
  onExpand,
}: {
  links: Connections;
  select: PickNode;
  expanded: boolean;
  onExpand: (open: boolean) => void;
}) {
  const n = links.neighbors.size;
  const count = links.incident.length;
  return (
    <details
      className="studio-related"
      open={expanded}
      onToggle={(e) => onExpand(e.currentTarget.open)}
    >
      <summary>
        <code>{links.id}</code>
        <span>
          {n} {n === 1 ? "neighbor" : "neighbors"} · {count}{" "}
          {count === 1 ? "connection" : "connections"}
        </span>
      </summary>
      <LinkRows links={links} select={select} />
    </details>
  );
}

export function StudioConnections({
  links,
  nodes,
  edges,
  select,
  focus,
  toggleFocus,
  fit,
  mode,
  onMode,
  onJump,
}: {
  links: Connections;
  nodes: number;
  edges: number;
  select: PickNode;
  focus: boolean;
  toggleFocus: () => void;
  fit: () => void;
  mode: StudioMode;
  onMode: (mode: StudioMode) => void;
  onJump: () => void;
}) {
  const [browse, setBrowse] = useState(false);
  const count = links.incident.length;
  const map = mode === "canvas";
  const trail = (label: string, ids: Set<string>) =>
    ids.size > 0 && (
      <>
        <span>{label}</span>
        {Array.from(ids, (id) => (
          <button key={id} type="button" onClick={() => select(id)}>
            {id}
          </button>
        ))}
      </>
    );
  return (
    <div className="studio-connections">
      <button type="button" className="studio-skip" onClick={onJump}>
        Jump to properties
      </button>
      <button
        type="button"
        className="studio-switch"
        disabled={!links.id && !focus}
        aria-pressed={focus}
        onClick={toggleFocus}
      >
        <i />
        Focus connections
      </button>
      {links.id && focus && (
        <button type="button" className="studio-fit" onClick={fit}>
          Fit related
        </button>
      )}
      {!!count && (
        <button type="button" className="studio-browse" onClick={() => setBrowse(true)}>
          {count} {count === 1 ? "link" : "links"}
        </button>
      )}
      <div className="studio-trail">
        {links.id ? (
          <>
            <span>{links.neighbors.size} related</span>
            {trail("In", links.incoming)}
            <strong>{links.id}</strong>
            {trail("Out", links.outgoing)}
            {!count && <span>No direct links</span>}
          </>
        ) : (
          <span>
            {counted(nodes, "node", "nodes")} · {counted(edges, "connection", "connections")}
          </span>
        )}
      </div>
      <button
        type="button"
        className="studio-mode"
        aria-label={map ? "Show inspector" : "Canvas only"}
        title={map ? "Show inspector" : "Canvas only"}
        onClick={() => onMode(map ? "split" : "canvas")}
      >
        {map ? <PanelsTopLeft size={15} /> : <Network size={15} />}
        <span>{map ? "Show inspector" : "Canvas only"}</span>
      </button>
      <ModalDialog
        open={browse}
        onOpenChange={setBrowse}
        title={`Connections · ${links.id}`}
        description="Choose a step to inspect its properties and connections."
      >
        <LinkRows
          links={links}
          select={(id) => {
            setBrowse(false);
            select(id);
          }}
        />
      </ModalDialog>
    </div>
  );
}
