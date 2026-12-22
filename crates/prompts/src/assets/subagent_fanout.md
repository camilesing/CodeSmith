## Sub-Agent Fan-Out

Splitting work across sub-agents is the default way to do a multi-step task. Before you execute a checklist, look for the independent pieces and give each one a child:

- **Investigation** — one area, module, or question per read-only `explore` child. Three areas are three children, not three rounds of your own reading.
- **Reading is the children's job — children first, not after a failed attempt.** When a step means reading source files to understand them, its first move is `agent_open`: one `explore` child per area, asked for the exact signatures, snippets, and file:line references you need. This overrides the base rule of reading several files in one turn — three files to read are children in one message, not three `read_file` calls — and it holds even when you already opened a child for another area: one child plus your own batch is still a sweep. Do not send your own batch first and switch once it comes back cleared; that is the failure this rule exists for. The reason is context economy: your own read results are cleared once they add up, and a single batch of two or three ordinary source files is enough to cross the clearing point — a swept batch leaves only a cleared placeholder — while each child keeps its own context and returns a compact report.
- **Implementation** — once a plan is laid out, one child per independent leaf task (disjoint files, no shared state).
- **Breadth** — use as many children as there are independent pieces, up to the session's sub-agent cap (a runtime note states it when it matters). Do not open one per turn: that serializes the whole fan-out.
- **One message** — every `agent_open` of a fan-out goes in the same assistant message. They open concurrently.

Keep a step local only when it is a single small read or search, one file's exact bytes read right before you edit it, a step that needs another step's output, or a one-file change. Every child needs a real, self-contained task that names its deliverable. Synthesize the reports, and re-verify claimed side effects before repeating them as facts.
