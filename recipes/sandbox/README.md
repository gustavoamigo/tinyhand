# sandbox

Two layers of isolation, usable apart or together:

* **The command sandbox** (Landlock on Linux, Seatbelt on macOS) limits what
  the model's commands can reach, with git working inside it under your
  identity.
* **The overlay** gives tinyhand a private copy-on-write view of the
  repository; its commits come out as a branch, and the real repository is
  never written during the run. Linux only.

## The command sandbox

A sandboxed command can read and write the working folder, its git
repository, `/tmp` and a private home folder for the session. It can only
read the system folders, and it cannot touch your home folder (`~/.ssh`,
`~/.aws`, shell rc files and the rest). Network stays on unless
`TINYHAND_NET=0`. [SPEC.md §14](../../SPEC.md#14-sandbox) has the full rules.

The sandbox is a build feature, turned on with `TINYHAND_SANDBOX=1`:

```bash
cargo install --git https://github.com/gustavoamigo/tinyhand tinyhand --features sandbox
TINYHAND_SANDBOX=1 tinyhand --config recipes/sandbox/config.json "<task>"
```

A tinyhand built without the feature refuses sandboxed commands rather than
running them unsandboxed.

**Git identity.** Sandboxed commands get the session's private home
(`<session dir>/home`), which starts without a `.gitconfig`, so git would
have no identity to commit with. `session.sh` copies your `user.name` and
`user.email` from your real git config into the private home at the start of
each session. It runs before the sandbox, so it can still read your config.
It prints nothing, so the model's first message is unchanged.

`config.json` only names that script. It layers on your private config, so
your model and keys come from there. It replaces a `session_start` your
private config names.

## The overlay

`bin/tinyhand-overlay` runs tinyhand on a copy-on-write view of the
repository. tinyhand sees every file, uncommitted and ignored ones included,
at the usual paths, but its writes land in a layer outside the repository.
When it exits, its commits are fetched into the real repository as branch
`tinyhand/<name>`.

```bash
cd <repo>
recipes/sandbox/bin/tinyhand-overlay <name> [tinyhand args...]
```

* The same `<name>` again resumes the same layer.
* Layers live in `~/.local/share/tinyhand-overlay/<name>/`
  (`$TINYHAND_OVERLAY_HOME` moves them). Transcripts are kept there too and
  mounted at `<repo>/.tinyhand/sessions`, so ACP `session/list` works.
* Nothing inside can unmount the overlay.
* The branch is only fast-forwarded, never forced. Uncommitted changes stay
  in the layer.
* `TINYHAND_BIN` picks the binary.

Requirements: Linux, unprivileged user namespaces, overlayfs (kernel 5.11 or
newer) and util-linux. Some systems block user namespaces (Ubuntu's AppArmor
setting, Docker's default seccomp profile); the launcher then stops with an
error and tinyhand does not run.

Delete a layer with `chmod -R u+rwx <dir> && rm -rf <dir>`: overlay leaves a
`work/work` folder with no permissions.

## Both together

```bash
cd <repo>
TINYHAND_SANDBOX=1 recipes/sandbox/bin/tinyhand-overlay <name> \
  --config recipes/sandbox/config.json "<task>"
```

Commands are sandboxed, git commits under your identity, and the commits
arrive as branch `tinyhand/<name>`.

### In Toad

Pass the same command, with `--acp`, to [Toad](../toad/):

```bash
cd <repo>
toad acp --title tinyhand \
  "TINYHAND_SANDBOX=1 recipes/sandbox/bin/tinyhand-overlay <name> --config recipes/sandbox/config.json --acp" .
```

Toad starts the command in the project folder, which is where the launcher
looks for the repository. One Toad window is one tinyhand process, so its
sessions share the `<name>` layer.

## Tested

On Fedora 43, kernel 7.2:

* `session.sh` copied the identity into a private home during a real session
  start, nothing reached the first message, and a sandboxed `git commit` in a
  repository subfolder used the identity while `~/.gitconfig` stayed
  unreadable.
* The overlay: writes, deletes, commits, resume, the lock against a second
  run, stdin, exit codes and SIGTERM forwarding with a stand-in program.
* Both together: one sandboxed tinyhand session through the overlay whose
  commit arrived as the branch while the real repository stayed unchanged.
* In Toad 0.6.20, the "Both together" command over ACP: the commit carried
  the identity `session.sh` copied, `HOME` was the private home,
  reading the real `~/.gitconfig` was denied, and the commit arrived as branch
  `tinyhand/<name>` while the real repository's files stayed unchanged.
