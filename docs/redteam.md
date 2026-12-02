# Red-team of the foundations (after M1.2)

Written against DESIGN.md and the code on branch `m1` at commit 549273d. The goal is
to find where Atrium quietly rebuilt the operating systems it claims to replace.

## 1. Dated-thinking audit

Each item: where it shows up, the case for keeping it, the case against, and a
verdict. **★ marks the three to rethink before M1.3.**

### ★ Files in disguise (the Vault)
*Where:* `lib/vault` stores one blob plus string properties per object. mediad maps
one file to one object and copies `title`, `filename` and `path` from the stick.
The type is a single string, and a conversation turn is stored as a JSON blob.

*Keep:* this is legible and interoperable. Import/export round-trips cleanly, people
understand "a thing", and it was cheap to build and test.

*Against:* this is a file with extended attributes and a version history, which is
what BeOS's BFS and WinFS attempted. A person's data isn't a set of documents. It's
facts ("I paid €12.40 at Café Lisboa on 14 July"), relations ("this receipt belongs
to the Lisbon trip") and knowledge that changes over time. A receipt file is one
*source* of facts. Storing the file and treating its metadata as the truth means:
- nothing can disagree with it;
- nothing can be more or less certain;
- Claude's enrichment would overwrite or sit next to the person's own corrections
  with nothing to tell them apart.

*Verdict:* **rethink.** Separate immutable *sources* from *claims* about them (see §2).
M1.3 is when the data model gets baked into Claude's tools and prompts, so this has
to change first.

### ★ The chat transcript as the desktop
*Where:* M0/M1 render a scrolling conversation log as the main surface. Cards sit
underneath, and "workstreams" are tabs. DESIGN.md promised a canvas of Surfaces, but
what got built is a chat app: a teletype with nicer type.

*Keep:* transcripts are honest and auditable. They're easy to build, familiar, and
they show provenance ("I asked, it did").

*Against:* the transcript grows without limit and buries the current state. To see
my receipts table I scroll back to the turn that made it. What matters is the
current state of the work: the table, the draft, the tracker. The dialogue that
produced it is history. A transcript-first UI also makes every interaction feel
like a request to a remote service rather than direct work.

*Verdict:* **rethink.** The canvas shows state, not dialogue. The conversation becomes a
short-lived control channel (the Prompt plus the last exchange), and its history
lives in an inspectable timeline in the Seal strip. M1.3 decides where tool results
appear, so this must be settled first.

### ★ Processes as the unit of authority
*Where:* Keel hands capabilities to processes. The conductor holds the Vault, network
and UI handles for the whole session. Once Claude can call tools, every tool call
runs with the conductor's full authority, and the Seal would only be decoration.

*Keep:* process isolation is how the CPU enforces boundaries. Drivers and untrusted
code must stay in separate address spaces. As a *mechanism* it's right.

*Against:* a process says nothing about *why* something happens or *on whose
behalf*. The questions that matter in an AI OS are different:
- which intent is this effect serving?
- what did the agent read before proposing it?
- did the person ever grant this?

Unix asks "which uid", and capability systems ask "which handle". Neither answers
the question Atrium needs.

*Verdict:* **rethink.** Keep processes for isolation, but let authority flow from
*intents* through expiring, scoped delegations, with effects mediated by a small
trusted broker (see alternatives.md §3). This must land with M1.3, before Claude
gets write tools.

### Apps (now "generated Surfaces")
*Where:* DESIGN.md says "make me a habit tracker" yields a new type, a Surface and a
Weft program, "pinned" like an app.

*Keep:* people need stable places and muscle memory. A tracker you can return to is
valuable.

*Against:* that bundle of schema, UI and logic is an app, with the silo built in:
the tracker's `HabitEntry` is private to the tracker. Generating apps faster doesn't
make them less app-like.

*Verdict:* change. Persistent *lenses* (a saved query plus layout plus actions) over
shared data, not generated apps (alternatives.md §2).

### Windows and tabs
*Where:* workstreams are rendered as tabs, and Surfaces as cards in a column.

*Keep:* spatial memory is real. People remember *where* things are.

*Against:* tabs are windows with fewer pixels. The unit should be the goal
(workstream), with its *state* laid out. It shouldn't be a stack of containers.

*Verdict:* survives as a visual device only, never as a container that owns data.

### User accounts
*Where:* DESIGN.md says "one user per device". No login, uid or home directory.

*Keep:* simplicity. It's a personal device, as phones are.

*Against:* the multi-principal problem in an AI OS isn't between humans. It's
between the person and their agents (Claude in workstream A, a weekly task, a
connector). Accounts are the wrong primitive, and principals plus delegation are the
right one. Shared family devices will come up eventually.

*Verdict:* drop "accounts". Model *principals* explicitly: the person, agents,
services and content sources.

### Settings
*Where:* DESIGN.md says "no settings app; settings by conversation → Policy objects".

*Keep:* some things must be deterministic and inspectable (security policy).

*Against:* a registry of key/value toggles is still a settings registry. It mixes
two different things:
- *hard policy*: "never send email without asking";
- *soft preference*: "I like terse answers".

*Verdict:* split them. Policies are enforced by the broker and shown in the Seal.
Preferences are ordinary claims with provenance ("you said on 1 Dec…") that Claude
reads. There's no "settings" concept.

### Request/response turns
*Where:* the conductor handles one question at a time, and each turn is an RPC to the
model.

*Keep:* simple and predictable, with one cost per question.

*Against:* real intents outlive a turn ("keep my receipts organised"). Tasks are
already in the design but have no runtime.

*Verdict:* survives for now, with intents as the longer-lived unit (§2 of
alternatives.md).

### Hand-written IPC protocols
*Where:* `lib/proto` TLV constants for every service. This is Mach/L4-era RPC.

*Keep:* explicit, fast, already built and tested.

*Against:* every feature now costs protocol boilerplate on both sides. The policy
engine needs typed effects, not bytes.

*Verdict:* plumbing. Replace it with a small IDL when the broker arrives. Not a
priority beyond that.

### Monospace terminal text
*Verdict:* fine for M0, dated for a text-first OS. It's plumbing (fonts), so it's
deferred deliberately (see m1.md).

## 2. Vault ambition check

**Honest answer:** today the Vault is a versioned document store with provenance.
Its log, recovery and revert-by-cause are solid engineering, but they aren't a new
idea. Datomic, git, event-sourced systems, BeOS queries and WinFS all have pieces of
it. The one distinctive part is *revert by cause*: undoing a causal transaction
across many objects. That's worth keeping.

Three more radical models:

### A. Relation graph
Everything is a node: people, places, trips, purchases, notes, files. Typed edges
connect them, and files are attachments to nodes.
- *New capability:* navigation by relation ("everything from the Lisbon trip", "the
  meeting where we discussed the garden"). A Surface can bind to a neighbourhood
  instead of a query. Entities are deduplicated: one Café Lisboa, not 30 strings.
- *What breaks:* someone has to decide the ontology, and entity resolution will make
  mistakes (two Café Lisboas, or two different cafés merged). The semantic desktop
  projects of the 2000s (Haystack, Nepomuk) died of annotation burden. AI
  enrichment changes that economics, but resolution errors become silent data
  corruption.

### B. Event-sourced facts
The truth is an append-only log of events in the person's life ("paid", "photo
taken", "note edited", "arrived in Lisbon"). Everything else is a projection.
- *New capability:* time is first-class: "what changed since Friday", "where was I
  when I bought this". Undo and replay are exact, and a new view is just a new
  projection over existing history.
- *What breaks:* event schemas evolve, and projections cost compute. "Correcting" a
  fact means adding a compensating event, which people find confusing. True erasure
  (privacy) conflicts with immutability, so it needs per-subject encryption keys
  that can be destroyed (crypto-shredding).

### C. Claims with provenance and confidence
The atomic unit is a claim: *(subject, attribute, value)* asserted by a source (this
file, the person, Claude turn 7, an enrichment pass), with a confidence and a
validity time. Contradictory claims coexist, and reads resolve them by rules (the
person beats the receipt's text, which beats the model's guess).
- *New capability:*
  - Honest uncertainty: "amount €12.40 (from the receipt)" versus "trip: Lisbon
    (Claude's guess)".
  - Corrections stick and propagate ("that wasn't Lisbon" outranks the guess
    forever).
  - Claude's enrichment can never corrupt data, only add lower-ranked claims.
  - "Why do you think that?" has an answer.
- *What breaks:* queries need a resolution step. Storage grows. There's a predicate
  vocabulary to design, and showing uncertainty in the UI without noise is hard.

### Recommendation: sources + claims, event-sourced, with projections
- **Sources** are immutable byte artifacts (the imported file, a photo, a message),
  identified by content hash. They're never edited. A new revision is a new source.
- **Claims** are the only mutable layer, and they live in an append-only log. Every
  write by anyone (person, Claude, enrichment, import) is a claim or a retraction,
  stamped with its cause. Relations are claims whose value is another entity, so the
  graph emerges without an upfront ontology.
- **Projections** are what queries and Surfaces read: entities with resolved current
  values, plus the relation graph. Today's "object" becomes a projection.

Why this hybrid:
- It makes Claude's writes safe *by construction*: they're attributable, ranked below
  the person, and reversible by cause.
- It keeps the one thing the current Vault does well (the log plus revert-by-cause).
  M1.1's log, recovery and power-cut tests carry over; only the record payload and
  the index change.
- It gets the graph's navigation without committing to an ontology up front, and it
  costs less than a full event-sourcing redesign.

Risk: over-engineering before measurement. So it goes in as a time-boxed spike judged
by the benchmark (bench/tasks.txt retrieval and correction tasks), not as a rewrite.

## 3. Kill criteria

Each bet gets a hypothesis, how we'd measure it, and a result that makes us drop or
redesign it. "Baseline" means the folder-and-apps model in bench/. Every one of
these needs the **real model**. Mock runs only check the plumbing.

| Bet | Hypothesis | Measure | Drop / redesign if |
|---|---|---|---|
| No filesystem | People find, gather and move their things at least as well by description as by folders | Benchmark find/gather/export tasks: success, steps, time. "Lost item" rate. Export round-trips | Find+gather success below the folder baseline after enrichment; or >5% of export/interop tasks fail; or (with users) people rebuild folder trees by hand |
| Claude as navigator | Multi-step work is faster and less error-prone described than done by hand. Single steps are covered locally by Reflex | Time to done (including model latency), keystrokes, wrong-object rate on write tasks, correction rate | Median time to done worse than baseline on the 20 most frequent tasks even with Reflex; or wrong-object rate on writes above 2% after confirmation |
| Surfaces instead of apps | Data-bound lenses serve recurring tasks as well as purpose-built apps | Recurring-task success, view stability across sessions, edit speed versus a plain editor, lens reuse | Over 30% of recurring tasks need the person to regenerate or fix the view; layout drift in over 10% of sessions; text editing over 50% slower than a plain editor |
| The Seal | Compositor-owned consent stops injected and unwanted external effects without people rubber-stamping it | Injection red-team suite (attacks blocked); prompts per hour; approval rate and how long people look before approving | Any injected effect succeeds without a Seal prompt (a bug: fix it); more than 1 prompt per 10 minutes of normal use; approval above 98% with median look under 1 s (habituation, so redesign) |
| Undo by cause | People delegate more when every action can be undone by cause, and undo never touches unrelated changes | Fraction of agent actions reversible; revert conflict rate; unrelated changes undone (must be 0); delegation with and without the timeline (user study) | Revert conflicts above 10% in normal use; or the most valuable actions are external (email, payments) so undo covers little; or no measurable change in delegation |

### Where the bets stand after checkpoint 2.5
All numbers are from bench/results.md: **oracle programs** and **KLM times**,
so they are upper bounds for Atrium.

- **No filesystem.** Find + gather: baseline 12/18; Atrium 12/18 on v1 import,
  15/18 on v2, 18/18 with ideal enrichment. *Not yet decided.* It is only clearly
  ahead with enrichment, and the real model hasn't been run.
- **Claude as navigator.**
  - Median time: ~16 s against ~40 s at an assumed 3 s per call. Atrium is still
    ahead at 10 s per call (~23 s).
  - Steps: ~1 against ~28.
  - Wrong-object rate on writes: unmeasured until the real model runs.
  - Since M1.6, Reflex covers repeats and one-word variations locally (8 of 48
    tasks with no model call). It doesn't cover paraphrases, so "the 20 most
    frequent tasks" in the kill criterion depends on how people actually
    rephrase. That needs usage data.
- **Surfaces instead of apps** (as of M1.4).
  - Recurring tasks: a kept lens reopens with no model call and is live
    (L02 ✓ with ideal enrichment; ✗ on v1/v2 for import reasons).
  - Stability across sessions: lenses come back after a reboot with the same
    result (checked in QEMU).
  - Edit speed: in-place editing ~21 s against ~32 s for the baseline, KLM.
    Text editing itself is far weaker than a real editor: no wrap, no selection.
  - Kill criterion "text editing over 50% slower than a plain editor": not
    triggered on this one task. It needs a proper editing benchmark.
- **The Seal.** Policy holds in tests: deletes and tainted changes ask, and
  changes outside the delegation are refused. Since M1.3, only the broker can
  draw the Seal, and only the consent chord, which the conductor never sees,
  approves; a typed "approve" is refused (checked in QEMU). There is no
  injection suite with a real model yet, and no habituation data.
  - **USB (M2.4) weakened "physical chord".** Any USB device can say it is
    a keyboard and press Ctrl+Alt+Enter itself. Keyboards plugged in after
    startup can now type but not approve (checked in QEMU). That is a first
    step: a hostile device plugged in before boot is still trusted, and a
    late keyboard can still type commands. Pairing new keyboards from a
    trusted one is the fuller answer. A PS/2 keyboard counts as built in
    (laptops have no PS/2 port to plug into). A desktop's PS/2 port is
    the same case as a device plugged in before boot.
- **Undo by cause.** 6/6 change tasks undo exactly. The revert conflict rate in
  normal use isn't measured. Delegation with and without the timeline needs a
  user study.
