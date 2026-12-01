# Spike: undo everywhere

**Time-box:** one checkpoint (2.5, alongside the benchmark).

**Hypothesis:** if every action Claude takes is one reversible, inspectable
transaction, shown in the Seal as a timeline the person can scrub, then:
1. undo is exact: it restores precisely the prior state and never touches
   unrelated work;
2. it is cheap: one step, independent of how big the change was;
3. people delegate more (larger changes, fewer confirmations).

**Smallest test.** Built:
- **Changesets as the only write path for Claude** (`lib/shell/src/change.rs`).
  A write program is planned into explicit operations, each carrying the object
  version it read. It is applied atomically under one cause, or refused whole
  if anything moved (optimistic concurrency).
- **The journal** (`lib/shell/src/broker.rs`). Every effect is recorded with its
  cause, intent, agent, summary, object count and policy decision. The import,
  the person's own edits and undos are recorded too. It replaces the planned
  Ledger.
- **The timeline in the Seal** (`lib/ui`, `glass`, `SET_TIMELINE`): the last
  effects, newest on the right, with undone ones struck through. Picking an
  entry undoes that entry's cause (`@undo-entry` in the benchmark).
- **Conflict-aware revert** (`lib/vault`). An entry is reverted only on objects
  whose current state equals the state that entry left. Objects someone changed
  since are left alone and reported as conflicts. *This spike found and fixed a
  bug:* a change that had been cancelled out (a delete that was itself undone)
  used to count as a conflict, so "undo the earlier tagging" silently skipped
  objects. Revert now compares states instead of asking who wrote last.

![The Seal timeline in the simulator](undo-timeline.png)

Deliberately left out:
- a per-entry diff preview ("what exactly will this undo change");
- scrubbing to *preview* the past state before committing;
- redo as its own gesture (undoing an undo works, as an ordinary entry);
- external effects (e-mail, payments): M1 has none.

**Measure.**
- **Benchmark change tasks** (W01–W05, T01): after each, one `undo` must make a
  full snapshot (type, properties and content of every object) equal the
  snapshot from before.
- **U01–U03:** undo right away; undo the import; and pick an *earlier* entry in
  the timeline after a later unrelated change, which must survive.
- **Cost:** steps, keystrokes and KLM time, compared with reversing the change
  by hand in the folder-and-apps baseline.

## Results (host simulator, oracle programs; bench/results.md)
| | Atrium | Folder-and-apps baseline |
|---|---|---|
| Change tasks that undo exactly | **6 / 6**, under every import strategy | Not defined. The editor's undo is gone after save and close; Finder's undo covers one operation |
| U03: undo an earlier change, keep a later one | ✓ (the later change survives) | By hand, from memory: reopen the note and delete the line |
| Steps to undo | 1 utterance ("undo"), or 3 actions in the timeline | Repeats the change's steps: 5–54 actions in these tasks |
| Time to undo (KLM) | ~4 s ("undo"), ~6 s (timeline) | ~10–90 s, plus *remembering* what was changed |

Vault tests also cover the edges:
- undo of an undo;
- revert after power cuts;
- a later edit by someone else becoming a reported conflict, not a silent clobber;
- a cancelled-out later change no longer blocking undo.

**What worked.**
- Changeset = cause = one undo is a clean, exact, testable contract, and it is
  what made the broker cheap to write.
- The journal gives a single answer to "what happened and who did it" for
  imports, Claude's changes, the person's changes and undos. There is no
  separate Ledger to keep in sync.
- Optimistic concurrency caught the stale-changeset case in tests (`stale_changesets_are_refused`).

**What didn't, or is unproven.**
- **Delegation willingness, the actual question, was not measured.** It needs
  people. Proposed protocol: within-subject, 8–12 participants, the same
  organise tasks with and without the timeline. Measure:
  - how large a change people let Claude apply without confirmation;
  - how often they open the timeline;
  - time spent checking the result.

  Until then, the claim stands at "cheap, exact, and in the right place".
- **Undo covers only local effects.** M1 has nothing else, so the case that
  matters most for trust (sent e-mail, payments) is untested. There, the timeline
  can only *record*, not reverse, and the Seal must say so before the effect,
  not after.
- **The timeline is 6 entries wide** and shows summaries only. Scrubbing
  without a diff preview means choosing blind. That is the first thing a person
  would ask for.
- **Atomicity in QEMU was weaker than in the simulator.** That is fixed in
  M1.3 and the claim now holds:
  - change sets are one vaultd request;
  - the Vault log has commit records;
  - a commit survives a power cut whole or not at all (tested);
  - the journal entry is written in the same commit as the change;
  - the timeline and undo survive a reboot (checked in QEMU).

**Verdict: keep.** Make the timeline the default way to inspect Claude's work.
Add a diff preview before any claim that it raises delegation.

**Follow-ups.**
1. ~~A changeset request in vaultd, for true atomicity.~~ Done in M1.3.
2. ~~A diff preview per entry.~~ Done in M1.5: History card per entry, Proposed card before approval, plus keyboard scrubbing with undo and redo.
3. The human study above.
4. ~~External effects shown as "irreversible" in the timeline.~~ Done in M2.1 with export:
   - always through the Seal, with each file listed;
   - journaled as external and marked "→" in the timeline;
   - skipped by "undo" and refused in "history". This is the first case where
     undo *cannot* help, and the Seal is the only safeguard.
