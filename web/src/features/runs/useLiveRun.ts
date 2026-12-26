import { focusManager, onlineManager } from "@tanstack/react-query";
import { useEffect, useLayoutEffect, useState, useSyncExternalStore } from "react";
import { useMaintenanceState, useRealtime } from "../../protocol/queries";
import type { LiveRun } from "./liveRun";
import type { RunWindow } from "./runWindow";

/** Paints the caller each time the window changes, but for what a session says and the clock. */
export function useWindow(live: LiveRun): RunWindow {
  useSyncExternalStore(live.window.subscribe, live.window.version);
  return live.model;
}

/** One thing of the window. The caller paints when `read` gives another value. */
export function useOfWindow<T extends string | number | boolean | null>(
  live: LiveRun,
  read: (model: RunWindow) => T,
): T {
  return useSyncExternalStore(live.window.subscribe, () => read(live.model));
}

/** Paints the caller once a second, and gives it the time. */
export function useClock(live: LiveRun): number {
  useSyncExternalStore(live.clock.subscribe, live.clock.version);
  return Date.now();
}

/** Reads and hears `session` while the caller is on screen, and paints it as the session goes on. */
export function useSaid(live: LiveRun, session: string): void {
  const voice = live.voice(session);
  useSyncExternalStore(voice.subscribe, voice.version);
  useEffect(() => live.listen(session), [live, session]);
}

/**
 * Keeps the window of the run on screen: what the daemon pushes reaches it, and it knows how the
 * screen reaches the daemon.
 */
export function useOnScreen(live: LiveRun): void {
  const run = live.model.id;
  const { connectionState, subscribeTopic, onEvent } = useRealtime();
  const { maintenanceReason } = useMaintenanceState();
  const browserIsOnline = useSyncExternalStore(onlineManager.subscribe, () =>
    onlineManager.isOnline(),
  );
  // Until the first connection the daemon answers requests all the same, so only one that was lost
  // says that the screen is out of touch.
  const [met, setMet] = useState(false);
  if (connectionState === "connected" && !met) setMet(true);
  const lost = connectionState === "reconnecting" || (met && connectionState !== "connected");
  const offline = lost || !browserIsOnline;

  useLayoutEffect(() => live.show(), [live]);
  useEffect(() => {
    if (maintenanceReason) live.linked({ kind: "maintenance", reason: maintenanceReason });
    else if (offline) live.linked({ kind: "offline" });
    else void live.online();
  }, [live, maintenanceReason, offline]);
  useEffect(() => {
    const leaves = [
      subscribeTopic(`run:${run}`, live.model.run?.revision),
      subscribeTopic(`run:${run}/voice`),
    ];
    return () => {
      for (const leave of leaves) leave();
    };
  }, [live, run, subscribeTopic]);
  useEffect(
    () =>
      onEvent((event) => {
        switch (event.kind) {
          case "run_changed":
            if (event.change.run_id === run) live.runChanged(event.change.snapshot);
            break;
          case "run_voice":
            if (event.run_id === run) live.heard(event.message);
            break;
          case "decisions_changed":
            if (event.run_id === run) live.readAgain();
            break;
          case "run_deleted":
            // Reading it says that it is gone.
            if (event.run_id === run) live.readAgain();
            break;
          case "resync_required":
            if (event.topic.endsWith("/voice")) live.lagged();
            else live.readAgain();
            break;
          default:
        }
      }),
    [live, run, onEvent],
  );
  // What a person edits in another window, like the configuration, moves no run.
  useEffect(
    () =>
      focusManager.subscribe((focused) => {
        if (focused) live.readAgain();
      }),
    [live],
  );
}
