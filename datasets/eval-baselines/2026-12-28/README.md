# Eval baseline — 2026-12-28 (synthetic, pilot-shaped)

This is the baseline for comparing later retrieval changes. All data is synthetic.
- Excluded: transcripts, stores, raw logs and secrets.
- Home-directory paths are replaced with `~`.

| File | Contents |
|---|---|
| `full-90d.results.json` | 3-month scale: 450 sessions, 71,716 records. Scenarios old / new / upgrade. |
| `full-90d.summary.md` | Human-readable summary of the file above. |
| `small-10d.results.json` | Small scale: 58 sessions, 5,456 records. This is the exact deployed binary. |
| `dataset.manifest.json`, `dataset.cases.jsonl` | Frozen cases: 33 total, dev 20 / held_out 13. Digest `cases_digest` `ce34c34c…`. Both scales used the same cases. |

## Binaries

| Label | Version / src digest | SHA256 |
|---|---|---|
| old (pre-fix installed) | `ccmem 0.1.0` | `2703f6cc86dfe7acdbc89c03429bbcc6246f8e9cd17588d3349b877bfc23e82a` |
| new, full-90d run | src `1ced164207649ee7` (search and ranking code identical to `aab5d7c1`) | `320fe57fccec7c904dd7bab99d0d2656ef059b0f1c61d8a1c612319288fd4104` |
| new, small-10d run = deployed | src `aab5d7c12ccc613d` | `702d4a038283d21d643a5a59c03f0571cf7b68a532acc91061642493754cee42` |

## Corpus parameters

- full: `gen_corpus.py --seed 7 --days 90 --sessions-per-day 5`
- small: `gen_corpus.py --seed 7 --days 10 --sessions-per-day 3`

## Re-run

Pass a new work directory, then compare `scenarios.*.replay` and `scenarios.*.search` with this baseline.

```sh
python3 scripts/eval/run_eval.py --work /tmp/ccmem-eval/<run> \
  --old <baseline binary> --new target/release/ccmem --days 90 --sessions-per-day 5
```

## Headline (full-90d)

| Metric | old · hybrid-v1 | new · hybrid-evidence-v1 |
|---|---|---|
| Replay hit@5 | 0.606 | 0.970 |
| Replay MRR@5 | 0.362 | 0.970 |
| Replay critical hit@5 | 0.412 | 0.941 |
| Default search, dev: hit / MRR | 0.650 / 0.393 | 1.000 / 1.000 |
| Default search, held_out: hit / MRR | 0.538 / 0.314 | 0.923 / 0.923 |

Known miss: `retry-03`, a multi_evidence case.

Limitation: the vocabulary and noise come from templates. These figures are not real-world accuracy.
