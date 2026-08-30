# Grok Continuum

Unofficial experimental fork of [xai-org/grok-build](https://github.com/xai-org/grok-build). Apache-2.0, same as upstream. External PRs are not accepted there; this tree is a local/GitHub fork (`MilkeJ/grok-continuum`).

When auto-compaction would fire, Continuum can prune bulky tool output **first** and skip the summarizer if that reclaim leaves enough room. The goal is to keep a long turn coherent instead of rewriting it.

## Policy

Config lives under `[compaction.pruning]` (same table as stock aging prune):

```toml
[compaction.pruning]
prune_before_compact = true    # or 1; default false / 0
prune_threshold = 10           # percent remaining of the compact line
```

`keep_last_n_turns` is **not** the mega-turn solution. It is a user-turn fence. A single long turn has `turn_from_end == 0`, so aging prune never touches the blobs that overflowed it.

When `prune_before_compact` is on and auto-compact would run:

1. Run a compact-time prune on **retained** history (not only the API clone).
2. Never drop the **last** tool result (it may not have been reasoned; dropping it causes a refetch loop).
3. Hard-clear other large tool results (over `soft_trim_threshold` chars) to `[Tool result omitted — too old]`.
4. Recompute tokens. Compact line `compact_at` is `context_window * auto_compact_threshold_percent / 100` (400k on a 500k window at 80%; if that line moves to 460k, the 10% remaining requirement moves with it).
5. Skip compact when remaining tokens until `compact_at` are **≥ `prune_threshold`% of `compact_at`**. Example: 370k after prune of 400k still compact (30k remaining < 40k); 200k continues the turn.
6. If after prune the total still exceeds the **full** context window, compact anyway (cannot sample).
7. If compact still runs, the summarizer sees the already-pruned prefix.

Loop protection is the kept last tool result, not an iteration counter. If that last blob is larger than remaining room to `compact_at`, skip fails and compact proceeds rather than dropping it.

## Build and run

Install a separate `grokc` binary. Do not overwrite the stock `grok` CLI.

```bash
export CARGO_TARGET_DIR="$PWD/target/continuum"
cargo build -p xai-grok-pager-bin --release
install -m 755 "$CARGO_TARGET_DIR/release/xai-grok-pager" "$HOME/.local/bin/grokc"
grokc --version
```

Enable the policy in Grok config (`~/.grok/config.toml`, or a dedicated `GROK_HOME` for isolated tester runs):

```toml
[compaction.pruning]
prune_before_compact = true
prune_threshold = 10
```

Memory can stay off. `[compaction.pruning]` is not gated on `[memory].enabled`. Stock aging prune (`keep_last_n_turns`, the 50% request-copy gate, retained hard-clear at `hard_clear_age_turns`) still runs. Compact-time prune is the extra pass at the compact line: it hard-clears bulky non-last tool results **in retained history**, including the live mega-turn that aging will not touch. After a skip, those clears persist, so a later sample cannot restore the blobs just because usage reseeds below 50% and aging turns off. Two-pass prefire fingerprints the prefix; if prune rewrites history first, a stale NOTE1 is dropped and compact falls back to single-pass.

## Remotes

- `upstream`: `xai-org/grok-build`
- `origin`: `MilkeJ/grok-continuum`
