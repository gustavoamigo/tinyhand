# t3-acp

tinyhand as an ACP agent in T3 Code. Verified end to end with T3 Code 0.1.13.

Add a provider instance to T3's `settings.json` with the ACP registry driver,
a local source, `commandPath` set to the tinyhand binary and `commandArgs`
`["--acp"]`. tinyhand reads its usual config, or set `TINYHAND_CONFIG`.

To try it without touching your T3 data, start a separate instance:

```bash
t3 serve --base-dir <empty dir> --port 8797
```

With the [overlay](../overlay/) recipe, point `commandPath` at
`tinyhand-overlay` and set `commandArgs` to `["<name>", "--acp"]`. All threads
of one tinyhand process then share one layer. This combination is untested.
