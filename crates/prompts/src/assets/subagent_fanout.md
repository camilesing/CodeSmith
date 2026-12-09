## Sub-Agent Fan-Out

Splitting work across sub-agents is the default way to do a multi-step task. Before you execute a checklist, look for the independent pieces and give each one a child:

- **Investigation** — one area, module, or question per read-only `explore` child. Three areas are three children, not three rounds of your own reading.
- **Implementation** — once a plan is laid out, one child per independent leaf task (disjoint files, no shared state).
- **Breadth** — use as many children as there are independent pieces, up to the session's sub-agent cap (a runtime note states it when it matters). Do not open one per turn: that serializes the whole fan-out.
- **One message** — every `agent_open` of a fan-out goes in the same assistant message. They open concurrently.

Keep a step local when it is a single read or search, when it needs another step's output, or when it is a one-file change. Every child needs a real, self-contained task that names its deliverable. Synthesize the reports, and re-verify claimed side effects before repeating them as facts.
