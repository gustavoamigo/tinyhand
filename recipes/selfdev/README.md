# selfdev

The setup tinyhand uses to develop itself. A person writes a brief, tinyhand
implements it in its own repository and commits, and the person reviews,
tests and pushes.

```bash
cd ~/tinyhand
tinyhand --config recipes/selfdev/config.json --session ~/tinyhand-work/selfdev/session.jsonl "$(cat brief.md)"
```

The `config.json` here is the public part: it only names the model the run
uses, `m`. It does not define that model. Your private config
(`~/.config/tinyhand/config.json`) must define a model with alias `m` and the
provider it points at. Recipes layer on the private config: it is loaded first
as the base, and this file on top of it.

* The repository's `AGENTS.md` sets the rules: SPEC.md changes with the code,
  the three test suites stay green and warning-free, commits use the
  configured identity, and tinyhand never pushes.
* Keep the session outside the repository, so it is not committed.
* Reusing one session continues the conversation; compaction keeps it within
  the context window.
