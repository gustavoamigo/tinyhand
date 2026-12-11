# Third-Party Notices

This repository incorporates or derives from the following third-party open-source works, whose licenses and notices
are reproduced below. Runtime dependencies installed separately via crates.io are governed by their own licenses.

---

## 1. pi-mono (`@earendil-works/pi-coding-agent`, `@earendil-works/pi-ai`)

- **Used in:** `tinyhand/prompts/compaction/` (the summary system prompt, FORMAT, SPLIT_FORMAT, and the summary
  prefix/suffix) and the compaction port in `tinyhand/src/agent.rs` (automatic context compaction, on by default),
  adapted from Freehand's `src/freehand/runtime/compaction.py`.
- **Source:** https://github.com/badlogic/pi-mono — `packages/coding-agent/src/core/compaction/compaction.ts`,
  `packages/coding-agent/src/core/compaction/utils.ts`, `packages/coding-agent/src/core/messages.ts` and
  `packages/ai/src/utils/overflow.ts`
- **Changes:** Ported to Rust for tinyhand's normalized context messages. Derived parts include the summary
  prefix and suffix, the default reserve and keep-recent token budgets, the cut-point selection, the character-based
  token estimate, the conversation serialization and summarization prompts.
- **License:** MIT License

```text
MIT License

Copyright (c) 2026 Earendil Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
