# Coding rules

The owner's standing rules for all work in this repository, by people and
agents alike. [AGENTS.md](../AGENTS.md) points every agent session here.
Put these rules in every workflow brief and use them as a lens in every review.

1. **Plan first.** Work out the problem, its edge cases and the data flow
   before writing code.
2. **Clear names, no magic numbers.** Use descriptive names and give every
   constant a name.
3. **Small, focused functions and modules.** Keep it simple and build nothing
   nobody asked for (KISS, YAGNI).
4. **Don't repeat yourself.** Share helpers, but add no premature abstraction.
   See [Reuse](#reuse).
5. **Comments explain why, not what.**
6. **Handle errors and edge cases explicitly.** Fail with context; no silent
   bugs.
7. **Automated tests** for core logic, boundaries and regressions.
8. **Small, focused commits** with clear messages, on a branch, through
   review.
9. **Format and lint always:** `cargo fmt --check` and
   `cargo clippy --all-targets -- -D warnings`.
10. **Validate untrusted input and protect secrets. Profile before you
    optimize.**
11. **Doc comments** on public functions and types.
12. **One style across crates.** Follow the surrounding code.
13. **The simplest data structure** that fits.
14. **Test edge cases and error paths**, not just the happy path.
15. **Refactor as you go.** Remove duplication when you see it, not only at
    the end.
16. **Avoid globals** (statics, atomics). Pass state explicitly where
    practical.
17. **Record significant changes** in commit messages and pull request text.
18. **One responsibility** per function and type.
19. **Memory efficiency as well as speed:** guest heap and GPU memory too.
    Measure the guest heap before and after (see AGENTS.md).
20. **Learn from past mistakes.** Read the pitfalls in the handoff file in the
    local work folder (`XENON_WORK`, see
    [tools/agent/README.md](../tools/agent/README.md)) before you start.

## Reuse

Reuse existing code as much as possible. Never add a parallel copy of a path
(for example a second GPU resolve or upload path next to the existing one):
extend the shared helper instead. Every review looks for duplicated logic,
copied shaders or pipelines, and one-off helpers.

**Why:** the project has to stay easy to work on for the long term, not become
a pile of quick speed fixes.

## Before a pull request to main

Check the branch against these rules: split big commits, name constants, add
missing tests and fold duplicates into shared code. Keep that cleanup
behaviour-neutral, and say in the pull request how it was checked.
