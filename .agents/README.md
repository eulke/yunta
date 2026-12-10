# Agent Knowledge Index

Each file under `.agents/` holds one kind of cross-cutting knowledge that no single type, module `//!`, or test can own alone. Keep entries concise, present-tense, and rewritten in place when behavior changes.

- `.agents/architecture.md`: Workspace crate map, dependency direction, and tagged product and cross-cutting rules.
- `.agents/choices.md`: Durable design choices, rejected alternatives, and explicit non-goals.
- `.agents/open.md`: Active engineering gaps and deferred improvements tied to concrete paths.
- `.agents/traps.md`: Non-obvious repository traps that are not yet enforced by an automated check (maximum 8 entries).
