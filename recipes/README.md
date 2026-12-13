# Recipes

A recipe is a tinyhand setup kept outside the core: a config, the files it
names (prompts, a session-start script), any launcher, and how it performed.
Run one with `tinyhand --config recipes/<name>/config.json`; paths inside a
config resolve against its own folder. A recipe that only uses your default
config has no config of its own. A recipe's config layers on your
private config (`~/.config/tinyhand/config.json`), which is loaded first as
the base. Each recipe's README says whether it relies on the private config
for a model or a key, or carries everything itself.

Recipes use only what [SPEC.md](../SPEC.md) documents. The core never reads
this folder. When a recipe needs something the core lacks, that is a core
change of its own.

| Recipe | What it is | Benchmark |
|---|---|---|
| [freehand-parity](freehand-parity/) | Freehand's measured first message, for comparing with Freehand | 20/24 (30008ea), 21/24 (a5ce58c) |
| [sandbox](sandbox/) | the command sandbox with git under your identity, and the overlay: a copy-on-write view of the repository whose commits come out as a branch | none |
| [t3-acp](t3-acp/) | tinyhand as an ACP agent in T3 Code | none |
| [toad](toad/) | tinyhand in Toad, a terminal UI for ACP agents (untested) | none |

Each recipe's README says what it is for, how to run it, and its results.
Benchmark results go in `<recipe>/bench/results.jsonl`, one run per line,
with the tinyhand commit they ran against.
