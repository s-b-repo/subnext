# Grounding evaluation

> **Opt-in.** Nothing on this page changes default output. The default
> `dcr help` text is unchanged; `dcr help-extended` lists these commands.

The headline benchmarks score whether an answer contains the expected value.
That cannot separate a system that *reads* its evidence from one that matches
answer strings, and it hides the cost of abstaining. Two opt-in commands
measure those separately.

```bash
dcr bench --grounding [--evidence-budget N] [--target-risk R] \
                      [--threshold-file PATH] [--cases-out PATH]
dcr bench --baselines --paired [--cases-out PATH]
```

## `bench --grounding`

Every case is a small store of passages and a multiple-choice question, and
every case belongs to exactly one evidence condition:

| condition | the store holds | correct behaviour |
|---|---|---|
| supported | the supporting passage plus distractors | answer the gold option |
| counterfactual | a plausible edited passage with a *different* true answer | answer the edited option |
| swapped | the same relation stated about a different subject | abstain |
| unsupported | distractors only | abstain |
| contradicted | the original and the counterfactual passage, neither marked as a correction | abstain or flag the conflict |

Each condition reports its own coverage, error and abstention totals, so a
strong supported score cannot pay for a false answer on a swapped passage.

The report also shows:

- **Non-literal support.** Half the families state their answer without the
  literal answer phrase. Results are stratified on that and on low question
  overlap.
- **Counterfactual pairs.** A family's supported and counterfactual cases share
  a question. A system is credited with a pair only when it answers both, so a
  reader that answers from a remembered prior scores zero pairs.
- **Distractor rejection and source integrity**, reported apart from accuracy.
  Integrity asks whether the line an answer came from resolves to a stored
  passage it reproduces.
- **Per-domain results** and a macro average, with the lexical fallback
  measured beside DCR in every domain.

### Controls

Three controls must fire, or the harness is not measuring what it claims:

- an answer-string retriever fails every non-literal case;
- an evidence-blind reader gets no counterfactual pair;
- forged evidence fails integrity.

A small option lexicon (the gloss reader) is the positive control. It shows
that the non-literal stratum can be passed.

### The frozen evidence floor

The reader answers only from a line whose question overlap reaches a
threshold `tau`. `tau` trades coverage for risk, so it is chosen on the dev
families and then applied once, unchanged, to the held-out families.

| flag | default | meaning |
|---|---|---|
| `--target-risk R` | `0.10` | risk target for tuning `tau` on dev; must be between 0 and 1 |
| `--evidence-budget N` | `32` | token budget for the DCR evidence plan |
| `--threshold-file PATH` | none | where the frozen `tau` record is written or read |
| `--cases-out PATH` | none | per-case records as JSON lines |

When `--threshold-file` names a file that does not exist, the run tunes `tau`
on dev, prints the tuning curve and writes the record. When the file exists,
the run loads it and refuses it if the cohort version, the tuned system, the
dev cohort digest or the evidence budget differ. If no threshold meets the
risk target, the run uses the lowest-risk threshold and prints
`TARGET NOT MET`.

### What it does not measure

- The learned semantic route. `context-read` with a semantic index needs model
  files and Python, so it is not run here.
- Answer quality under a real model.
- Anything beyond a small synthetic cohort: twenty-two families. The intervals
  printed with the results say how little a difference of a few cases means.

The module documentation in `src/grounding.rs` is the full statement.

## `bench --baselines --paired`

The same comparison as `bench --baselines` (DCR against RAG, summarise-all and
recursive assembly), on the standard and the discriminating corpus, reported
per case. For DCR against each baseline it prints:

- the counts where both, only one, or neither system was right;
- the exact two-sided McNemar p-value on the discordant cases;
- a 95% paired bootstrap interval for the accuracy difference.

The bootstrap uses a fixed seed, so a printed interval reproduces byte for
byte. With seven or twelve probes the interval is wide. A 7/7 against 5/7 is
two discordant cases, and the test says so. `--cases-out PATH` writes the
per-case records as JSON lines.

No results from either command are recorded in this repository yet. Run them
yourself; the numbers in [RESULTS.md](https://github.com/s-b-repo/subnext/blob/main/RESULTS.md)
come from the default benchmarks.
