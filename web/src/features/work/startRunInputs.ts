import type { RunRequest, WorkflowInputView } from "../../protocol/generated";

const I64_MIN = -9223372036854775808n;
const I64_MAX = 9223372036854775807n;
const INT_PATTERN = /^[+-]?\d+$/;
const DEFAULT_REQUEST_PLACEHOLDER = "Describe the change or issue for this run…";

export interface PartitionedStartInputs {
  requestInputs: WorkflowInputView[];
  customInputs: WorkflowInputView[];
  requiredCustomInputs: WorkflowInputView[];
  optionalCustomInputs: WorkflowInputView[];
  requestRequired: boolean;
  requestOptionalTag: boolean;
  requestPlaceholder: string;
}

export function partitionWorkflowInputs(
  inputs: ReadonlyArray<WorkflowInputView> | undefined,
): PartitionedStartInputs {
  const list = inputs ?? [];
  const requestInputs: WorkflowInputView[] = [];
  const customInputs: WorkflowInputView[] = [];
  const requiredCustomInputs: WorkflowInputView[] = [];
  const optionalCustomInputs: WorkflowInputView[] = [];

  for (const input of list) {
    if (input.is_request) {
      requestInputs.push(input);
    } else {
      customInputs.push(input);
      if (input.required && input.default == null) {
        requiredCustomInputs.push(input);
      } else {
        optionalCustomInputs.push(input);
      }
    }
  }

  const requestRequired = requestInputs.some((i) => i.required && i.default == null);
  const requestOptionalTag = customInputs.length > 0 && requestInputs.length === 0;
  const firstDesc = requestInputs
    .map((i) => i.description?.trim() ?? "")
    .find((desc) => desc.length > 0);

  return {
    requestInputs,
    customInputs,
    requiredCustomInputs,
    optionalCustomInputs,
    requestRequired,
    requestOptionalTag,
    requestPlaceholder: firstDesc ?? DEFAULT_REQUEST_PLACEHOLDER,
  };
}

export function effectiveInputValue(
  input: WorkflowInputView,
  overrides: Record<string, string> | undefined,
): string {
  const override = overrides?.[input.name];
  if (override !== undefined) {
    return override;
  }
  return input.default ?? "";
}

export function validateInputValue(input: WorkflowInputView, raw: string): string | null {
  const trimmed = raw.trim();
  if (trimmed.length === 0) {
    return input.required && input.default == null ? "Required" : null;
  }
  switch (input.kind.type) {
    case "text":
      return null;
    case "bool":
      return trimmed === "true" || trimmed === "false" ? null : "Must be true or false";
    case "int": {
      if (!INT_PATTERN.test(trimmed)) {
        return "Must be a 64-bit integer";
      }
      try {
        const parsed = BigInt(trimmed);
        if (parsed < I64_MIN || parsed > I64_MAX) {
          return "Must be a 64-bit integer";
        }
      } catch {
        return "Must be a 64-bit integer";
      }
      return null;
    }
    case "enum":
      return (input.values ?? []).includes(trimmed)
        ? null
        : "Must match one of the declared values";
    case "document": {
      if (input.kind.document === "tasks" || input.kind.document === "findings") {
        try {
          const parsed: unknown = JSON.parse(trimmed);
          if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
            return `Must be a ${input.kind.document} JSON object`;
          }
        } catch {
          return `Must be a ${input.kind.document} JSON object`;
        }
      }
      return null;
    }
  }
}

export interface EvaluatedStartForm {
  requestError: string | null;
  customErrors: Record<string, string>;
  missingRequiredNames: string[];
  invalidFieldNames: string[];
  hasFormErrors: boolean;
  hasOptionalErrors: boolean;
}

export function evaluateStartForm(
  partitioned: PartitionedStartInputs,
  request: string,
  overrides: Record<string, string> | undefined,
): EvaluatedStartForm {
  let requestError: string | null = null;
  const trimmedRequest = request.trim();
  if (trimmedRequest.length === 0) {
    if (partitioned.requestRequired) {
      requestError = "Required";
    }
  } else {
    for (const reqInput of partitioned.requestInputs) {
      const err = validateInputValue(reqInput, request);
      if (err) {
        requestError = err;
        break;
      }
    }
  }

  const customErrors: Record<string, string> = {};
  const missingRequiredNames: string[] = [];
  const invalidFieldNames: string[] = [];

  if (requestError === "Required") {
    const label = partitioned.requestInputs[0]?.name ?? "request";
    missingRequiredNames.push(label);
  } else if (requestError !== null) {
    const label = partitioned.requestInputs[0]?.name ?? "request";
    invalidFieldNames.push(label);
  }

  let hasOptionalErrors = false;
  for (const input of partitioned.customInputs) {
    const value = effectiveInputValue(input, overrides);
    const err = validateInputValue(input, value);
    if (err !== null) {
      customErrors[input.name] = err;
      if (err === "Required") {
        missingRequiredNames.push(input.name);
      } else {
        invalidFieldNames.push(input.name);
      }
      if (!input.required || input.default != null) {
        hasOptionalErrors = true;
      }
    }
  }

  return {
    requestError,
    customErrors,
    missingRequiredNames,
    invalidFieldNames,
    hasFormErrors: requestError !== null || Object.keys(customErrors).length > 0,
    hasOptionalErrors,
  };
}

export function buildRunStartPayload(params: {
  workflow: string;
  request: string;
  askAlways: boolean;
  project?: string | null;
  workspace?: string | null;
  customInputs: ReadonlyArray<WorkflowInputView>;
  inputOverrides: Record<string, string> | undefined;
}): RunRequest {
  const inputsMap: Record<string, string> = {};
  for (const input of params.customInputs) {
    const override = params.inputOverrides?.[input.name];
    const effective = (override ?? input.default ?? "").trim();
    if (effective.length > 0 && (override !== undefined || input.default == null)) {
      inputsMap[input.name] = effective;
    }
  }

  return {
    workflow: params.workflow,
    request: params.request.trim() || null,
    ask_always: params.askAlways,
    ...(Object.keys(inputsMap).length > 0 ? { inputs: inputsMap } : {}),
    ...(params.project ? { project: params.project } : {}),
    ...(params.workspace ? { workspace: params.workspace } : {}),
  };
}
