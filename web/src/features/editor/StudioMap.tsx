import { type ComponentProps, lazy, Suspense } from "react";
import { LoadingSkeleton } from "../../components/StateNotice";

const Canvas = lazy(async () => {
  const [{ WorkflowCanvas }] = await Promise.all([
    import("./WorkflowCanvas"),
    import("./studio.css"),
  ]);
  return { default: WorkflowCanvas };
});

export function StudioMap(
  props: Omit<ComponentProps<typeof Canvas>, "readOnly" | "onConnectNodes">,
) {
  return (
    <Suspense fallback={<LoadingSkeleton label="Loading workflow map" />}>
      <Canvas {...props} readOnly />
    </Suspense>
  );
}
