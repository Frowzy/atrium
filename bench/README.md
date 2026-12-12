# The Atrium benchmark

51 realistic tasks over a messy 500-file "USB stick", run through Atrium and
through a modelled folder-and-apps desktop, both scored against ground truth.

```
cargo xtask bench                 # host simulator, three import strategies → bench/results.md
cargo xtask bench --qemu          # the same tasks typed into Atrium in QEMU → bench/qemu.md
cargo xtask bench --qemu --nvme   # the same, with the Vault on QEMU's NVMe controller
cargo xtask bench --qemu --usb    # the same, typed on a USB keyboard, with a USB stick (xHCI)
cargo xtask bench --qemu --nic igb   # the same, over an Intel 82576 network card
cargo xtask bench --qemu --keyboard ps2   # the same, typed on the PS/2 keyboard (a laptop's i8042)
cargo xtask bench --qemu --usb --hub     # the same, with the USB keyboard and stick behind hubs
cargo xtask sim [PROGRAM|undo]... # try programs by hand on the simulator (--png, --import)
```

`results.md` and `qemu.md` are generated; don't edit them by hand.

## The corpus (xtask/src/corpus.rs)
500 files, deterministic, with an answer key in `target/media.truth.tsv`:

- **Receipts (220):**
  - 120 tidy, with `Merchant:`/`Date:`/`Total:` lines, in `Receipts/YYYY/MM`;
  - 40 till scans in local formats (`14/07/2026`, `TOTAL EUR 12,40`, `Summe`, `A PAGAR`);
  - 25 e-mailed receipts in `Downloads`;
  - 20 photographed receipts (text rendered into PNGs in `DCIM`);
  - 15 duplicate downloads.
- **Notes (120):** 90 titled, 20 `Untitled N.md`, and 10 loose `.txt` files on the Desktop.
- **Photos (100):** 60 sorted into trip folders, 40 unsorted in `DCIM`.
- **Documents (40) and bank statements (20):** 8 of the statements are `Downloads/statement(N).pdf`.
- **Trips:** four, with dates. Trip spending is defined as receipts from that trip's merchants during the trip.

## The tasks (bench/tasks.txt)
| Category | Tasks |
|---|---|
| Find | 8 |
| Gather | 10 |
| Aggregate | 8 |
| Organise | 8 |
| Lens (kept views) | 3 |
| Track | 3 |
| Workstreams | 2 |
| Reflex (learned phrasings) | 3 |
| Recover | 4 |
| Share | 2 |

Each task records:
- what the person says;
- what Claude does: the *oracle program* (below);
- the truth, as a query over the answer key;
- how it's scored;
- the folder-and-apps strategy.

## What is measured and what is modelled
**Measured: Atrium's behaviour.** The simulator runs the real shell code: the
query language, views, changesets, broker, journal and undo, over the real
Vault log, after a real import (`lib/media`). It measures:
- which objects a view shows (precision and recall against the truth);
- totals and counts;
- the state after a change;
- whether undo restores the exact prior state (a full snapshot comparison).

`--qemu` checks that Atrium in QEMU produces the same results line for line.
It uses the same programs and the same Vault engine, but goes through vaultd,
mediad (FAT, v2 import), the warden broker, glass, IPC and TLS to the mock.
Approvals are given with the real consent chord, sent over QMP. Setups are
typed as `/do PROGRAM`, and the editor is driven with Tab, typing and Esc.

**An oracle: Claude's part.** `atrium:` lines hold the program a competent model
would write, using only the Vault's schema (the variant `atrium[key]:` is
picked when the schema has that key) and the summaries of earlier calls.
`skill NAME` is a Weft skill, kept in `bench/skills/NAME.weft` and sent through
the `run_skill` tool; `tool NAME {json}` is any tool call with its input
(e.g. `app_save`); `@clock TIME` moves the machine's clock there, and due
Tasks run. So:
- Atrium's scores are **upper bounds**. They don't measure whether Claude
  actually writes these programs; that needs the real model (see below).
- Mock runs prove plumbing and bound interaction cost under a perfect model.
  They are not evidence for the bets in docs/redteam.md §3.

**Modelled: the baseline and all times.** The folder-and-apps side is an expert
using a file manager with full-text search (Spotlight-like), a text editor and
a spreadsheet. It follows a stated strategy per task (`base:`), costed with the
Keystroke-Level Model:

| Operator | Meaning | Time |
|---|---|---|
| K | keystroke | 0.28 s |
| P | point | 1.1 s |
| B | button press or release | 0.1 s |
| H | home between keyboard and mouse | 0.4 s |
| M | mental preparation | 1.35 s |

The baseline **never misjudges** a file it opens, and human slips aren't
modelled; both of these favour the baseline. Its errors are structural only:
files outside the places its strategy looks.

Atrium's time = M + typing the request + one M to read the result + model calls
× an **assumed** latency (default 3 s; `--latency`) + measured local
execution. The latency is a guess until there is an API key, so results.md
shows a sensitivity table.

## Metrics
- **Done right:** every score passed (exact set; total within 1 cent; exact
  count; the right object opened; the right state after a change).
- **P/R:** precision and recall of the objects shown, or of the objects
  changed, against the truth.
- **Steps:** discrete actions (a click, a typed string, an utterance, a Seal approval).
- **Keystrokes and time:** as described above.
- **Model calls:** tool calls before the result is on screen.
- **Undo restores exactly:** for change tasks, one `undo` returns every object
  to its prior type, properties and content.
- **Bytes to the model:** tool results Claude actually received, compared with
  returning every selected row as JSON (a conventional function-call API).

## Known limits
- The oracle sets the ceiling, not the floor. Model errors (wrong program,
  wrong date range, misread schema) aren't in these numbers.
- A synthetic corpus. Its mess is the kind we thought of; real stick contents
  will be messier in ways we didn't.
- KLM ignores learning, search latency, window management and fatigue, for both sides.
- The baseline strategies are ours. Change a `base:` line if you think it's
  unfair, and the report regenerates.
- "Delegation willingness" (the undo spike) needs people; nothing here measures it.

## With the real model
Once an API key exists:

```
cargo xtask bench --qemu --real
```

This sends each `say:` to Claude instead of the mock, in QEMU, over Atrium's
own TLS. Comparing its result lines with the simulator's oracle lines gives
*model agreement*. The `model` import strategy (`--import model`) measures
real enrichment; see docs/spikes/semantic-import.md.
