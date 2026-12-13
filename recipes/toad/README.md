# toad

tinyhand in [Toad](https://github.com/batrachianai/toad), a terminal UI for
ACP agents (AGPL-3.0, by Will McGugan). Written against Toad 0.6.20.

## Install Toad

Toad needs Python 3.14:

```bash
uv tool install -U batrachian-toad --python 3.14
```

## Run

From the project folder:

```bash
toad acp --title tinyhand "tinyhand --acp" .
```

Toad starts the command with the project folder as its working directory and
talks ACP to it over stdin and stdout. tinyhand reads its usual config; set
`TINYHAND_CONFIG` before the command to pick another. Toad's bundled agent
list cannot be extended from outside, so `toad acp` is the way in.

With the [overlay](../overlay/) recipe, tinyhand works on a copy-on-write view
and its commits come out as branch `tinyhand/<name>`:

```bash
toad acp --title tinyhand "<recipes>/overlay/bin/tinyhand-overlay <name> --acp" .
```

## What works and what doesn't

| Feature | In Toad |
|---|---|
| prompts, streamed replies, tool calls | yes |
| resuming a session (`session/load`) | Toad has it; tinyhand supports it |
| choosing the model (`configOptions`) | no: Toad does not show config options yet (on its roadmap); tinyhand uses its default model, or pick one with `-m` in the command |
| `ask_user` (form elicitation) | no: Toad does not offer elicitation, so tinyhand does not register `ask_user` |
| Toad's file and terminal services | offered by Toad, unused: tinyhand runs its own `bash` |

## Tested

Not yet.
