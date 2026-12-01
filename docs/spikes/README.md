# Spikes

A spike tests one idea in the smallest form that can falsify it, within one
checkpoint, and is judged by the benchmark (bench/). A negative result is a
valid outcome and gets written up like any other.

## Template

```
# Spike: [idea]
Time-box: one checkpoint (state which).
Hypothesis: what would be true if the idea is good, in measurable terms.
Smallest test: what was built, and what was deliberately left out.
Measure: which benchmark tasks and metrics, with which comparison.
Results: numbers, with how they were obtained (measured / modelled / oracle).
What worked:
What didn't:
Verdict: keep | change | drop, and why.
Follow-ups: what would change the verdict.
```

## Spikes so far
| Spike | Verdict |
|---|---|
| [Semantic import](semantic-import.md) | **Keep and change:** enrichment is where most of the benefit is, but measured only as a ceiling so far |
| [Undo everywhere](undo-everywhere.md) | **Keep:** exact and cheap. The question it was meant to answer (does it increase delegation?) is still open |
