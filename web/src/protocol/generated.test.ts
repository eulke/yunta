import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  type ConfigGetResult,
  PROTOCOL_ERROR_CODES,
  PROTOCOL_METHODS,
  SUBSCRIPTION_EVENT_METHOD,
  SUBSCRIPTION_TOPICS,
  type SubscriptionEvent,
} from "./generated";

interface MethodsSchemaEntry {
  method: string;
  mcp_tool: string | null;
  internal: boolean;
}

interface MethodsSchema {
  protocol_version: number;
  error_codes: string[];
  methods: MethodsSchemaEntry[];
}

function loadMethodsSchema(): MethodsSchema {
  const here = dirname(fileURLToPath(import.meta.url));
  const schemaPath = resolve(here, "../../../crates/protocol/schemas/methods.json");
  return JSON.parse(readFileSync(schemaPath, "utf8")) as MethodsSchema;
}

describe("generated protocol SDK", () => {
  it("matches crates/protocol/schemas/methods.json 1:1 across methods, non-internal MCP tools, and error codes", () => {
    const schema = loadMethodsSchema();
    const schemaMethods = schema.methods.map((entry) => entry.method).sort();
    const sdkMethods = [...PROTOCOL_METHODS].sort();

    expect(new Set(PROTOCOL_METHODS).size).toBe(PROTOCOL_METHODS.length);
    expect(sdkMethods).toEqual(schemaMethods);
    expect(PROTOCOL_METHODS.length).toBeGreaterThanOrEqual(112);

    const nonInternal = schema.methods.filter((entry) => !entry.internal);
    expect(nonInternal.length).toBeGreaterThanOrEqual(100);
    for (const entry of nonInternal) {
      expect(entry.mcp_tool).toBeTruthy();
      expect(PROTOCOL_METHODS).toContain(entry.method);
    }

    expect([...PROTOCOL_ERROR_CODES]).toEqual(schema.error_codes);
    expect(SUBSCRIPTION_EVENT_METHOD).toBe("subscription.event");
    expect(SUBSCRIPTION_TOPICS).toEqual([
      "runs",
      "run:<run_id>",
      "run:<run_id>/voice",
      "decisions",
      "merge_queue",
      "initiatives",
    ]);
  });

  it("narrows unified SubscriptionEvent variants cleanly by kind", () => {
    const emptyDecisions: SubscriptionEvent = {
      kind: "decisions_changed",
      topic: "decisions",
      run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
      revision: 4,
      decisions: [],
    };
    const initiative: SubscriptionEvent = {
      kind: "initiatives_changed",
      topic: "initiatives",
      initiative_id: "init_01",
      state: "running",
    };

    const deleted: SubscriptionEvent = {
      kind: "run_deleted",
      topic: "runs",
      run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
    };
    const resync: SubscriptionEvent = {
      kind: "resync_required",
      topic: "*",
      reason: "broadcast_lagged",
    };

    const describeEvent = (event: SubscriptionEvent): string => {
      switch (event.kind) {
        case "run_changed":
          return `${event.topic}:${event.change.run_id}`;
        case "run_deleted":
          return `deleted:${event.run_id}`;
        case "run_voice":
          return `${event.run_id}:${event.message.text}`;
        case "decisions_changed":
          return `decisions:${event.decisions.length}@${event.revision}`;
        case "merge_queue_changed":
          return `mq:${event.status.items.length}`;
        case "initiatives_changed":
          return `${event.initiative_id}:${event.state}`;
        case "resync_required":
          return `resync:${event.topic}:${event.reason}`;
      }
    };

    expect(describeEvent(emptyDecisions)).toBe("decisions:0@4");
    expect(describeEvent(initiative)).toBe("init_01:running");
    expect(describeEvent(deleted)).toBe("deleted:01ARZ3NDEKTSV4RRFFQ69G5FAV");
    expect(describeEvent(resync)).toBe("resync:*:broadcast_lagged");
  });

  it("exposes typed ConfigGetResult union variants", () => {
    const rawSource: ConfigGetResult = {
      scope: "project",
      source: "version: 1\n",
      revision: "abc123",
    };
    expect("scope" in rawSource).toBe(true);
  });
});
