import { PROTOCOL_METHODS, SUBSCRIPTION_TOPICS } from "./protocol/generated";

export function App() {
  return (
    <main className="mx-auto max-w-3xl px-6 py-12 font-sans text-sm">
      <h1 className="text-xl font-semibold tracking-tight">Yunta</h1>
      <p className="mt-2 opacity-80">
        Connected workspace shell ({PROTOCOL_METHODS.length} RPC methods,{" "}
        {SUBSCRIPTION_TOPICS.length} live topics).
      </p>
    </main>
  );
}
