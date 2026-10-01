# Groxy (Grok Continuum)

**Groxy** is the product name going forward for this unofficial experimental fork of [xai-org/grok-build](https://github.com/xai-org/grok-build). Apache-2.0, same as upstream. Issues and discussions on this repository are welcome. Unsolicited pull requests are not accepted, matching upstream.

This tree is Continuum policy rebased onto public `xai-org/grok-build` `SOURCE_REV` `559751fdcec02d413e4c57c8832ab275e4f44980` (in-tree crate/changelog **1.0.45**). Groxy versions this tree as **1.0.45**. The 1.0.24 tester remains `grokc`; this tree installs as `groxy`. Shipping binaries may already be 1.0.46; that source is not in the public dump.

When auto-compaction would fire, Continuum can prune tool output **first** and skip the summarizer if that reclaim leaves enough room. The goal is to keep a long turn coherent instead of rewriting it.

The primary and subagent system prompts are Continuum-local (`templates/prompt.md`, `templates/subagent_prompt.md`). Workspace memory is always `.index.md` and `.memory/` in the **session working directory**; subagents may only write `.memory/subagents/`. After editing templates, run `python3 crates/codegen/xai-grok-agent/scripts/encrypt_templates.py` from that crate (cwd = `xai-grok-agent`).

## Policy

Config lives under `[compaction.pruning]` (same table as stock aging prune):

```toml
[compaction.pruning]
prune_before_compact = true         # or 1; default false / 0
prune_threshold = 10                # percent remaining of the compact line
drop_consumed_tool_bodies = true    # or 1; default false / 0 (stock 4000 / head+tail excerpt)
```

`keep_last_n_turns` is **not** the mega-turn solution. It is a user-turn fence. A single long turn has `turn_from_end == 0`, so aging prune never touches the blobs that overflowed it.

Tool **records** (`assistant.tool_calls` name + args, `tool_call_id`, reasoning siblings) are never pruned. Only tool **bodies** (`tool_result.content`) are.

When `drop_consumed_tool_bodies` is on, eligible bodies collapse to `[Tool result omitted — too old]` (tiny results shorter than that placeholder are left so prune cannot inflate them). Off restores stock excerpt: outside `keep_last_n_turns`, blobs over `soft_trim_threshold` keep 1500 head + 1500 tail; smaller bodies stay.

When `prune_before_compact` is on and auto-compact would run:

1. Run a compact-time prune on **retained** history (not only the API clone).
2. Never drop the **last** tool result (it may not have been reasoned; dropping it causes a refetch loop).
3. With `drop_consumed_tool_bodies`, hard-clear every other body that would shrink. Off: hard-clear only bulky bodies over `soft_trim_threshold`.
4. Skip math reseeds `total_tokens` from the **pruned** conversation estimate, scaled by the last API total over the pre-prune local estimate (same order as `replace_conversation`). Compact line `compact_at` is `context_window * auto_compact_threshold_percent / 100` (400k on a 500k window at 80%; if that line moves to 460k, the 10% remaining requirement moves with it). Consumed `spawn_subagent` reports become a stub that still names the child session. Older `web_search` backend calls drop URL dumps and keep the query.
5. Skip compact when remaining tokens until `compact_at` are **≥ `prune_threshold`% of `compact_at`**. Example: 370k after prune of 400k still compact (30k remaining < 40k); 200k continues the turn. Skip requires that prune actually reclaimed at least one body.
6. If after prune the total still exceeds the **full** context window, compact anyway (cannot sample).
7. Skip cannot veto a **mandatory** compact (force compact, API overflow recovery, model-family switch). Prune still runs on those paths so the summarizer sees placeholders instead of mega-turn blobs.
8. If compact still runs, the summarizer sees the already-pruned prefix.

Loop protection is the kept last tool result, not an iteration counter. If that last blob is larger than remaining room to `compact_at`, skip fails and compact proceeds rather than dropping it.

## Build and run

Install a separate `groxy` binary. Do not overwrite the stock `grok` CLI or the 1.0.24 `grokc` tester.

```bash
export CARGO_TARGET_DIR="$PWD/target/groxy"
cargo build -p xai-grok-pager-bin --release
install -m 755 "$CARGO_TARGET_DIR/release/xai-grok-pager" "$HOME/.local/bin/groxy"
groxy --version
```

Enable the policy in Grok config (`~/.grok/config.toml`, or a dedicated `GROK_HOME` for isolated tester runs):

```toml
[compaction.pruning]
prune_before_compact = true
prune_threshold = 10
drop_consumed_tool_bodies = true
```

Leave `[memory]` and `[memory_v2]` off. Do **not** set `[memory_v2] enabled = true` (`memory.mode = "v2"` is a no-op on this dump). Stock v2 (`~/.grok/memory-v2/`) conflicts with Groxy's always-on cwd `.index.md` / `.memory/`. Groxy refuses `/memory` `t` when product memory is config-off. `[compaction.pruning]` is not gated on `[memory].enabled`. Stock aging (`keep_last_n_turns`, 50% request-copy gate, retained hard-clear at `hard_clear_age_turns`) still runs as a **clone-only** excerpt when `drop_consumed_tool_bodies` is off. With the flag on, that same aging pass writes into **retained** history (bodies and inline images), so a later sample cannot restore the blobs just because usage falls below 50% and the gate turns off. The `total_tokens` reseed from the pruned estimate is a no-op against last API total. Synthetic User items (compaction meta, reminders) do not count as turns. Last-N turns stay full. Compact-time prune is the extra pass at the compact line (mega-turn non-last bodies, last result kept), including mandatory overflow / family-switch / force compact. Skip cannot veto those; it only skips the summarizer on a normal auto-compact when prune left enough room. After a skip, if usage is still over the compact line on the next check, compact proceeds. `groxy inspect` prints the pruning table. Two-pass prefire fingerprints the prefix; if prune rewrites history first, a stale NOTE1 is dropped and compact falls back to single-pass.

## Remotes

- `upstream`: `xai-org/grok-build`
- `origin`: this GitHub repository (`Groxy`)
