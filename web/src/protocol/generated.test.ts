import { describe, expect, it } from "vitest";
import {
  type ConfigGetResult,
  PROTOCOL_ERROR_CODES,
  PROTOCOL_METHODS,
  SUBSCRIPTION_EVENT_METHOD,
  SUBSCRIPTION_TOPICS,
  type SubscriptionEvent,
} from "./generated";

describe("generated protocol SDK", () => {
  it("exports every protocol method, error code, and subscription topic", () => {
    expect(PROTOCOL_METHODS.length).toBeGreaterThanOrEqual(112);
    expect(PROTOCOL_ERROR_CODES).toEqual([
      "invalid",
      "not_found",
      "conflict",
      "refused",
      "forbidden",
      "unauthenticated",
      "incompatible",
      "unavailable",
      "internal",
    ]);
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

    const describeEvent = (event: SubscriptionEvent): string => {
      switch (event.kind) {
        case "run_changed":
          return `${event.topic}:${event.change.run_id}`;
        case "run_voice":
          return `${event.run_id}:${event.message.text}`;
        case "decisions_changed":
          return `decisions:${event.decisions.length}@${event.revision}`;
        case "merge_queue_changed":
          return `mq:${event.status.items.length}`;
        case "initiatives_changed":
          return `${event.initiative_id}:${event.state}`;
      }
    };

    expect(describeEvent(emptyDecisions)).toBe("decisions:0@4");
    expect(describeEvent(initiative)).toBe("init_01:running");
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
