# t3-acp

tinyhand as an agent in [T3 Code](https://t3.codes), a desktop and web app
for coding agents (MIT). T3 talks to tinyhand over ACP.

## You need

* tinyhand built and a model configured: see
  [Before you start](../README.md#before-you-start).
* T3 Code. On macOS and Linux, `curl -fsSL https://t3.codes/install.sh | sh`
  installs the `t3` command; desktop apps are on
  [t3.codes/download](https://t3.codes/download).

## Add tinyhand to T3

1. Start T3: `t3` opens it in your browser, or open the desktop app.
2. Go to **Settings → Providers → Add provider → Show more → Local ACP
   command**.
3. Fill in the executable, the full path to tinyhand (for example
   `/home/you/.local/bin/tinyhand`), and one argument, `--acp`. Click
   **Next**.
4. Give it a label, `tinyhand`, and an instance ID, `tinyhand`. Click
   **Add instance**. The provider list then shows tinyhand as *Available*.
5. Start a thread in a project. In the model picker, choose tinyhand's icon:
   it lists the models in your config.

Arguments are passed literally, one per row, without a shell: write full
paths, not `~`. To use another config than your default, add `--config` and
the config's full path as two rows before `--acp`. The form's **Variables**
section sets environment variables for tinyhand, such as an API key.

To try T3 without touching an existing setup, run a separate instance with
its own data folder, then open the pairing URL it prints:

```bash
t3 serve --base-dir /tmp/t3-try --port 8797
```

## What works

| Feature | In T3 |
|---|---|
| prompts, streamed replies, tool calls | yes |
| choosing the model | yes, in T3's model picker |
| `ask_user` (form elicitation) | only if T3 offers form elicitation, which its docs do not mention; otherwise tinyhand does not register the tool |
| importing earlier sessions | T3's **List sessions** uses the agent's session list, which tinyhand provides; untested |

## Tested

T3 Code 0.1.13, in a separate instance: tinyhand was added through the
**Local ACP command** form exactly as above and showed as *Available*. The
model picker listed the model from the private config, and a thread with it
appended a line to a file and committed it.
