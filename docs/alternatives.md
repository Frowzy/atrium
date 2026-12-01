# Alternatives before building (M1.3, M1.4, trust model)

## 1. How Claude acts on the Vault (decide before M1.3)

The conventional design is a set of function calls such as `vault.query(json)`,
`vault.write(json)` and `surface.show(json)`, with every result JSON-encoded back
into Claude's context. That's the baseline. Three alternatives:

### A. A query language Claude writes
One tool takes a small program. Reads, transforms and views are one expression,
which the OS parses, checks against the known types and runs:
```
receipt where date in 2026-06-01..2026-08-31 sort amount desc | table date merchant amount | total amount
```
The key move: **results go to the screen, not through the model.** The OS binds the
view to the query and returns only a summary to Claude (count, totals, three sample
rows). Claude sees the full data only when it needs to reason over it.

### B. Declarative intents the OS plans
Claude states a goal from a closed vocabulary: `show(receipts(summer 2026), as:
table)`, `ensure(tag trip=Lisbon on receipts during trip Lisbon)`. An OS planner
turns that into steps, checks policy and runs them.

### C. Proposed transactions (changesets)
Claude never writes directly. It *proposes* a changeset: claims to add or retract,
written either explicitly or as predicates ("set trip=Lisbon where …"), with
`expect` versions for optimistic concurrency and a one-line summary. The OS expands
the predicates, classifies the effects, and either applies the changeset
automatically (local, reversible, within the delegation) or shows the diff in the
Seal. Each changeset is applied atomically as one cause, so one undo covers it.

### Comparison
Token estimates are for "last summer's receipts as a table" (~55 receipts) and "tag
the Lisbon receipts" (~25 objects). They're rough, and the benchmark will replace
them with measurements.

| | Function calls (baseline) | A. Query language | B. Intents | C. Changesets |
|---|---|---|---|---|
| Tokens, table task | ~6k (rows in, rows out) | ~0.5k (program + summary) | ~0.4k | n/a (reads) |
| Tokens, tag task | ~3k (ids in and out) | ~0.3k (`update … set`) | ~0.2k | ~0.3k (predicate form) |
| Expressiveness | High, but chatty | High: joins, aggregates, views | Only what the planner knows; the long tail falls back | Complete for writes |
| Safety | Each call has the conductor's full power | Writes are opaque bulk operations unless previewed | High: closed vocabulary, known effect classes | Highest: the exact diff is checked or shown before anything changes |
| Reversibility | Per call, causes get fragmented | Good if each program is one cause | Good: a plan is one transaction | Native: changeset = cause = one undo |
| Main risk | Context bloat, latency | Claude writes wrong programs, so errors must be clear | Building a planner that's weaker than the model | Large explicit diffs for big edits (fixed by predicates) |

**Recommendation: A for reads and views, C for writes. B comes later, built by
Reflex.**
- Reads are cheap and safe, so give them full expressiveness, and keep data out of
  the context by binding views to queries.
- Writes are where safety and reversibility matter, so make them explicit, atomic,
  attributable and previewable. A changeset maps one-to-one onto a Seal approval and
  onto undo by cause.
- Intents (B) aren't worth hand-building. Reflex should *learn* them: frequent
  phrasings compile to cached queries and changesets that run locally without the
  model.

## 2. Replacing apps (decide before M1.4)

### 1. Ephemeral views only (radical)
There's no persistent UI. Every view is generated for the moment from intent plus
data, and disappears when dismissed. Persistence lives only in the data (claims) and
in Reflex, which remembers phrasings ("my habits") so a view comes back instantly.

### 2. Lenses
A lens is a small declarative artifact: *query + layout + actions*. It's stored as
data, can be pinned, named and edited by conversation, and renders deterministically
with no model call. Lenses don't own data, so any lens can view anything. Primitive
types come with system lenses (text editor, table, image, map, timeline).

### 3. Generated mini-apps (conventional comparison)
Claude generates an app bundle (schema + UI + Weft logic) with an icon. It owns its
own data store, which is a familiar, encapsulated silo.

| Scenario | Ephemeral views | Lenses | Generated mini-apps |
|---|---|---|---|
| Last summer's receipts as a table | Ask, and a table bound to the query appears. Dismiss it and it's gone; asking again is instant via Reflex | The same view, then "keep this" pins *Summer receipts*: opens offline, live, no model call | Generates a "Receipts" app, which copies receipts into its own table |
| Edit a note | "Edit my garden note" opens the system text editor bound to the note. Each save is a new revision. Closing loses nothing | The note opens in the system text lens. The same lens is used for every note | A "Notes" app with its own storage and its own editor |
| Habit tracker | No tracker. Habits are claims ("did workout, 1 Dec"). "How are my habits?" draws a streak view; "did my workout" logs one | A *Habits* lens: query (habit claims, last 30 days) + layout (days × habits grid) + action (tap adds a claim) + computed streaks | A "Habits" app with a private `HabitEntry` schema and Weft code for streaks |
| Strength | Zero clutter, no silos, nothing to maintain | Stable places without silos; cheap to reopen; shareable | Familiar; can hold complex logic |
| Weakness | No stable places or muscle memory; regeneration cost and drift; hard to discover | The lens language must be expressive enough, and lenses could grow into apps if given too much logic | Silos again: duplicated data, upkeep, a code-security surface, cross-app questions are hard |

**Recommendation: lenses, with ephemeral views as the way they're created.** Every
view starts ephemeral, and "keep this" turns it into a lens. Mini-apps are
rejected because they bring the silo back. Computed fields (totals, streaks) are
declarative aggregates in the lens. Weft code is allowed only for logic that can't be
expressed declaratively, and that is the line that stops lenses becoming apps.

## 3. Rethinking the trust boundary

**Is user/kernel plus capabilities the right model?** It's necessary but not
sufficient. Hardware isolation and capabilities stop buggy or malicious *code*. They
can't express the case that matters most here: *the model, acting for the person in
the "taxes" workstream, after reading an untrusted email, proposes sending an
invoice to a stranger.* The boundary that counts runs between the person's **intent**
and the world-changing **effect**, and it's crossed by **agents** whose inputs may be
tainted.

### Model: intents, delegations, effects
- **Principals:** the person (root of authority), agents (Claude in a workstream,
  tasks), services (servers) and content sources (web, email, files).
- **Intents:** goals the person authored, with a scope (workstream, objects, time,
  budget). Authority comes *only* from intents.
- **Delegations:** expiring, narrowed grants derived from an intent. For example,
  "organise my receipts" may read receipts and add claims to `category`/`trip`, but
  may not retract, delete, egress or spend. A delegation ends when its intent does.
- **Effects:** every state change is a typed effect with a class:
  - read
  - local reversible write
  - local irreversible
  - external / egress
  - financial

  Each effect carries its intent, its agent and its *taint*: the sources that were
  in the agent's context when it proposed the effect.
- **Mediation:** an effect goes through if its delegation covers it and its class's
  policy allows it (automatically, via the Seal, or never). Tainted effects are
  escalated one class.
- **Journal:** every effect is recorded, and undo by cause becomes undo by intent.

### What Keel would have to change
1. **The conductor loses its effect capabilities.** Today it holds the Vault and
   network handles directly. The model-facing part (the "planner") gets only a
   handle to a small trusted **broker** (a "warden" server). The broker holds the
   real capabilities and mediates every effect.
2. **Attenuated, expiring, intent-stamped handles.** Handle rights gain:
   - scope predicates (which object types and attributes);
   - an expiry;
   - an intent id that's recorded on every use.

   Channel sends can mint narrowed copies.
3. **Taint labels on messages.** Messages carry provenance labels, and a process's
   label rises with what it reads (decentralised information-flow control, as in
   Flume and HiStar). The broker escalates effects proposed under external labels.
   Interim step: do taint inside the broker first, because it knows which sources
   were in the model's context. Kernel labels come in M2.
4. **A trusted input path.** The consent chord goes inputd → glass → broker directly,
   and the conductor never sees it. Keel enforces this with a dedicated channel
   capability that can't be delegated.
5. **One effects journal.** The broker writes it, and it subsumes the Ledger (egress
   is just one effect class).

**Plan:** points 1, 2 (in the broker, not yet in the kernel), 4 and 5 land with M1.3,
so Claude never gets a write tool without mediation. Point 3 at kernel level goes to
M2. This model is the 2000s DIFC research lineage applied to agents. That's worth
saying out loud; it isn't new, but it has never been the *central* abstraction of a
shipping OS.

### As built in M1.3
Points 1, 2 (broker-level), 4 and 5 are implemented. Two deviations from the plan:
- **The chord goes from inputd straight to the broker**, not through glass.
  The broker decides what the Seal shows, so it knows a prompt is on screen
  when the chord arrives.
- **glass enforces the Seal by channel identity.** Only the broker's channel
  may set the Seal, the timeline or the canvas. Keel hands that channel only to
  the broker, so no new kernel mechanism was needed.

Point 3 (taint) lives in the broker. The broker sees every read the model's
context could contain, so it can label the turn. Kernel labels remain M2.

## As built in M1.4 (apps → lenses)
- **Lenses are as described in §2:** a query plus a layout, stored as data,
  live, and reopened with no model call.
  - Every view starts temporary; "keep this [as NAME]" turns it into a lens.
  - The text editor is the "system lens" for text: a save is a revision.
- **Computed fields stay declarative.** Streaks are a `group` option, not code.
- **Actions are still spoken, not tapped.** "Did my workout" creates a habit
  entry through Claude or `/do`, and the habits lens updates itself. Lens
  buttons wait for pointer input.
- **The per-item path** that §1 left open is now explicit. `| read` is the
  only way item contents reach the model, and per-item changes are
  `;`-separated statements forming one changeset. The cost shows in the
  benchmark: Claude received 23× less data than a function-call API, down
  from 41× once one task reads 20 notes.
