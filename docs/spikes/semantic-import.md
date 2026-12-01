# Spike: semantic import

**Time-box:** one checkpoint (2.5, alongside the benchmark).

**Hypothesis:** if import writes *meaning*, not just file metadata, then
retrieval tasks ("last summer's receipts", "how much did the trip cost", "my
garden notes") go from worse than folders to clearly better. Meaning here is
type, date, merchant, amount, topic and duplicates, written by a model reading
each file. Without it, the no-filesystem bet fails on its own kill criterion
(docs/redteam.md §3).

**Smallest test.** Four import strategies behind one interface (`lib/media`),
run over the same messy corpus and scored by the same 40 tasks:

| Strategy | What it is | Status |
|---|---|---|
| v1 heuristics | What mediad ships: `Key: value` lines, file extensions | Measured |
| v2 tolerant heuristics | A forgiving local parser: European dates and amounts, e-mail receipts, statements inside PDFs, byte-identical duplicates. No model | Measured |
| Model enrichment | `lib/media::enrich`: batches of 20 files (text excerpts, images as images) to Haiku 5.5. Answers arrive as JSON lines, merged *under* values parsed from the file, with `enriched_by_model` provenance | Pipeline built and unit-tested; **not run: no API key** |
| Oracle enrichment | The answer key written as if a model had read every file perfectly | The ceiling, not a result |

Deliberately left out:
- OCR without a model;
- embeddings and vector search;
- re-enriching after the person corrects something;
- trip inference: a relation, left to programs and to the claims spike.

**Measure.** Done-right, precision/recall and total error on the benchmark,
host simulator, oracle programs (so differences come from the import alone).

## Results (bench/results.md)
| | Done right (of 40) | Gather | Aggregate | "Last summer's receipts" (G01) recall / total error |
|---|---|---|---|---|
| Folder-and-apps baseline (modelled) | 26 | 4/10 | 4/8 | 83% / €0 for the files it found (it misses Downloads and DCIM) |
| Atrium + v1 heuristics | **20** | 4/10 | **0/8** | 65% / €775.53 off |
| Atrium + v2 tolerant heuristics | 25 | 7/10 | 2/8 | 83% / €554.30 off |
| Atrium + oracle enrichment | **35** | 10/10 | 7/8 | 100% / €0 |
| Atrium + model enrichment | not run | | | |

Speed and effort are the same in all three Atrium rows (median ~16 s, ~1
step and 34 keystrokes per task, against ~40 s, ~28 steps and 117 keystrokes
for the baseline). This spike is about whether the answers are *right*.

Cost of the real thing, from the actual request bodies:
- 25 calls of 20 files each;
- ~25k input tokens of text, plus ~1.8k for 120 images;
- ~30k output tokens.

Our test images are small. Real phone photos are larger and cost more per
image, so budget per image at the model's resize limit.

**What worked.**
- **The measurement itself.** The messy corpus showed clearly what the tidy one
  hid: with today's heuristics Atrium is *worse* than folders. It gets 20 of 40
  right against 26, and 0 of 8 sums, because scans, e-mailed receipts and
  photographed receipts don't become receipts and duplicates are counted twice.
  A perfect model on top can't fix data that isn't there.
- **v2 local heuristics recover a lot for free.** They take Atrium from 20 to 25
  tasks: e-mailed and scanned receipts become receipts, and duplicates are found
  by digest. They found two real UTF-8 slicing bugs ("Hütte", "Ánimo") that
  would have crashed mediad; those are fixed and covered by tests.
- **The oracle ceiling is high, at 35 of 40**, and the remaining failures are
  not about import:
  - A02 and W01: trip boundaries. A date window catches home purchases made
    during the trip.
  - W06: needs a different value per object.
  - E01 and E02: export and e-mail don't exist yet.

**What didn't.**
- **The hypothesis is only half tested.** The ceiling shows enrichment *could*
  carry the bet; it doesn't show Haiku 5.5 gets there. The model's accuracy on
  photographed receipts and on topics is exactly what's unmeasured.
- **Even v2 + perfect programs can't sum correctly** (2 of 8 aggregates): one
  missing receipt photo breaks a total. Aggregates are all-or-nothing, which
  is unforgiving for any enrichment error rate above zero.
- **The baseline gets photographed receipts right by looking at them.** For
  people, a receipt photo is just a receipt; for Atrium without vision it's a
  photo. That's a fair point in the folder model's favour.

**Verdict: keep, and change.**
- Keep: ship v2 heuristics in mediad now (local, free, +5 tasks).
- Run model enrichment on top as soon as a key exists, and measure it against
  the ceiling with `cargo xtask bench --import model`.
- Change: store enrichment as **claims with provenance**, not as properties
  (docs/redteam.md §2). Under the claims model, a wrong model guess is a
  lower-ranked claim the person can override, which fits the all-or-nothing
  totals better than silently written properties.
- Show "N items have no amount" on totals (already in the view summary) so a
  partial sum is never presented as complete.

**Kill-criterion check** (no filesystem: "find + gather success below the
folder baseline after enrichment"):
- Find + gather: v1 12/18, v2 15/18, oracle 18/18, baseline 12/18.
- So v1 merely ties the baseline, and the bet is only clearly ahead with
  enrichment. The model run decides it.

**Follow-ups.**
1. Run `--import model`. Report precision per field, and the 20 photographed
   receipts separately.
2. Port v2 into mediad.
3. Prototype enrichment as claims.
4. A corpus with real scans and photos, and a second, independently written
   task set to guard against tuning to ours.
