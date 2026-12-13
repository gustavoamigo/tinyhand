# freehand-parity

Makes tinyhand's first message byte-identical to the one Freehand sent in its
measured runs, so the two harnesses can be compared on the same tasks.

* `environment.md` replaces the first-message template with Freehand's
  adapter text (its `ENV_NOTE`) plus the task.
* The model is Qwen4 35B-A3B (IQ4_XS) behind an OpenAI-compatible server. The
  URL is port 8095, the counting proxy in front of the server on 8094.
* Compaction triggers at 222,800 tokens.

This config is complete and does not layer on a user config. The benchmark rig
runs without one, and the config records exactly what the benchmark measured.
The rig writes it itself for each trial; this folder records what it used. To
run it by hand:

```bash
tinyhand --config recipes/freehand-parity/config.json "<task>"
```

## Results

Terminal-bench part 1: eight tasks, each three times, one trial at a time.

| Date | tinyhand | Passed | Model seconds |
|---|---|---|---|
| 2026-12-12 | 30008ea | 20/24 | 8,226 |
| 2026-12-12 | a5ce58c | 21/24 | 9,764 |

Freehand on the same tasks: 22/24, 13,033 model seconds. Every tinyhand
failure was traced to the model's solution, not the harness.
