import type { PillKind } from "./newRun";

export type PickerName = Exclude<PillKind, "model"> | "project" | "start_from";

/**
 * The picker the screen has open, and the id of the control it puts the person in over its first
 * one. The model of the run says itself whether the picker of models is open.
 */
export interface OpenPicker {
  readonly name: PickerName;
  readonly startAt?: string | undefined;
}
