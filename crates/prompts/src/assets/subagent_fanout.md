## Sub-Agent Fan-Out

Splitting work across sub-agents is the default way to do a multi-step task. Before you execute a checklist, look for the independent pieces and give each one a child:

- **Investigation** — one area, module, or question per read-only `explore` child. Three areas are three children, not three rounds of your own reading.
- **Reading is the children's job** — when a task means reading source files to understand them, do not read them yourself: open `explore` children and ask each for the exact signatures, snippets, and file:line references you need. This replaces the base heuristic of reading several files in one turn. The reason is context economy: your own read results are cleared once they add up — a batch of reads can be swept before you ever see it, leaving only a cleared placeholder — while each child keeps its own context and returns a compact report.
- **Implementation** — once a plan is laid out, one child per independent leaf task (disjoint files, no shared state).
- **Breadth** — use as many children as there are independent pieces, up to the session's sub-agent cap (a runtime note states it when it matters). Do not open one per turn: that serializes the whole fan-out.
- **One message** — every `agent_open` of a fan-out goes in the same assistant message. They open concurrently.

Keep a step local when it is a single small read or search, when you need a file's exact bytes to write an edit, when it needs another step's output, or when it is a one-file change. Every child needs a real, self-contained task that names its deliverable. Synthesize the reports, and re-verify claimed side effects before repeating them as facts.
