declare module "../wasm/yunta_domain_wasm.js" {
  export function parse_and_check_workflow(yaml: string): string;
  export function parse_and_check_workflow_with_config(yaml: string, config_json: string): string;
  export function apply_workflow_edit(yaml: string, edit_json: string): string;
  export function preview_workspace_naming(template_json: string, fixture_json: string): string;
  export function initSync(module: { module: BufferSource | WebAssembly.Module }): unknown;
  export default function init(
    moduleOrPath?:
      | { module_or_path: RequestInfo | URL | Response | BufferSource | WebAssembly.Module }
      | RequestInfo
      | URL
      | Response
      | BufferSource
      | WebAssembly.Module,
  ): Promise<unknown>;
}
