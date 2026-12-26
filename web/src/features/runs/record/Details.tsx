import { memo } from "react";
import type { RunView } from "../../../protocol/generated";
import { CopyValue } from "../CopyValue";
import { detailsFacts } from "../recordWords";
import { useRunScreen } from "../runScreen";
import { useWindow } from "../useLiveRun";
import { Facts } from "./Facts";
import { Paths } from "./Receipt";

/** Where the run works, what it may touch, and who may control it. */
export const Details = memo(function Details({ run }: { run: RunView }) {
  const { live } = useRunScreen();
  const { target } = run;
  const box = useWindow(live).writingBox(Date.now());
  return (
    <>
      <Facts facts={detailsFacts(run, box.kind === "read_only")} />
      <div className="run-acts">
        <CopyValue label="Copy run id" value={run.id} />
      </div>
      <Paths title="Protected paths" paths={target?.protected_paths} />
      <Paths title="Delivery conditions" paths={target?.delivery_conditions} />
      <Paths title="Paths it audited" paths={target?.changed_paths} />
      <Paths title="Attempts it rejected" paths={target?.rejected_paths} />
    </>
  );
});
