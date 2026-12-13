# overlay

Runs tinyhand on a private copy-on-write view of the repository. tinyhand sees
every file, uncommitted and ignored ones included, at the usual paths, but its
writes land in a layer outside the repository. When it exits, its commits are
fetched into the real repository as branch `tinyhand/<name>`.

```bash
cd <repo>
recipes/overlay/bin/tinyhand-overlay <name> [tinyhand args...]
```

* The same `<name>` again resumes the same layer.
* Layers live in `~/.local/share/tinyhand-overlay/<name>/`
  (`$TINYHAND_OVERLAY_HOME` moves them). Transcripts are kept there too and
  mounted at `<repo>/.tinyhand/sessions`, so ACP `session/list` works.
* Nothing inside can unmount the overlay; combine with `TINYHAND_SANDBOX=1`
  to also deny the home folder.
* The branch is only fast-forwarded, never forced. Uncommitted changes stay
  in the layer.
* `TINYHAND_BIN` picks the binary.

Requirements: Linux, unprivileged user namespaces, overlayfs (kernel 5.11 or
newer) and util-linux. Some systems block user namespaces (Ubuntu's AppArmor
setting, Docker's default seccomp profile); the launcher then stops with an
error and tinyhand does not run.

Delete a layer with `chmod -R u+rwx <dir> && rm -rf <dir>`: overlay leaves a
`work/work` folder with no permissions.

## Tested

On Fedora 43, kernel 7.2: writes, deletes, commits, resume, the lock against a
second run, stdin, exit codes and SIGTERM forwarding with a stand-in program,
then one sandboxed tinyhand session whose commit arrived as the branch while
the real repository stayed unchanged. Not yet tested under ACP.
