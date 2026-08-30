//! ConversationRequest assembly — image compaction, pruning, repair, memory injection.

use xai_grok_sampling_types::{ConversationItem, ConversationRequest, ToolSpec, TraceContext};

use super::ChatStateActor;
use crate::events::ChatStateEvent;
use crate::image_budget::{ImageBudgetOutcome, apply_image_budget};
use crate::types::PruningConfig;

/// Placeholder inserted when a tool result is hard-cleared.
///
/// `pub(super)` so that `mutations.rs` can use the same string when it
/// hard-clears tool results in the retained in-memory conversation.
pub(super) const HARD_CLEAR_PLACEHOLDER: &str = "[Tool result omitted — too old]";

/// Separator inserted between head and tail in soft-trimmed results.
const SOFT_TRIM_SEPARATOR: &str = "\n\n[…trimmed…]\n\n";

impl ChatStateActor {
    /// Build a `ConversationRequest` from the current actor state.
    ///
    /// 1. Evict oldest inline images when the inline-image bytes near 50 MB
    /// 2. Prune old tool results if over 50% context utilization
    /// 3. Optionally persist the memory reminder into actor state
    /// 4. Inject memory reminder into the request clone (if needed)
    /// 5. Assemble and return the `ConversationRequest`
    ///
    /// # Repair invariant
    ///
    /// The `BuildConversationRequest` command handler calls
    /// `ensure_conversation_integrity()` on the actor's own conversation
    /// **before** this function runs. The clone therefore starts from an
    /// already-repaired state, so there is no need to run
    /// `dedup_duplicate_tool_results` / `repair_dangling_tool_calls` on the
    /// clone — those would be O(n) no-ops.
    pub(super) fn build_conversation_request(
        &mut self,
        tool_definitions: Vec<ToolSpec>,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> ConversationRequest {
        let needs_prune = should_prune(
            self.state.total_tokens,
            self.state.sampling_config.context_window,
        );
        let mut memory_reminder = memory_reminder;
        if let Some(reminder) = memory_reminder.as_deref()
            && persist_memory_reminder
        {
            // A live in-place inject can prepend a `System` item, shifting indices
            // under an active capture; snapshot + rebase like the other mutators.
            self.snapshot_turn_slice();
            let injected = inject_memory_reminder(&mut self.state.conversation, reminder);
            if injected {
                self.persistence.replace_history(&self.state.conversation);
                memory_reminder = None;
            }
            self.rebase_turn_capture_offset();
        }
        let budgeted = apply_image_budget(self.state.conversation.clone());
        let ImageBudgetOutcome {
            body_bytes,
            body_bytes_after,
            inline_images,
            needs_image_compaction,
            evicted,
        } = budgeted.outcome;
        let mut items = budgeted.items;
        if inline_images > 0 {
            self.send_event(ChatStateEvent::ImageBudget {
                body_bytes,
                trigger_bytes: crate::image_budget::IMAGE_COMPACT_TRIGGER_BYTES,
                reclaim_target_bytes: crate::image_budget::IMAGE_COMPACT_RECLAIM_TARGET_BYTES,
                inline_images,
                needs_image_compaction,
                evicted,
                body_bytes_after,
            });
        }
        if needs_prune {
            prune_conversation(&mut items, &self.pruning_config);
        }
        if let Some(reminder) = memory_reminder {
            inject_memory_reminder(&mut items, &reminder);
        }
        items = crate::compaction_utils::ModelRequestHistory::from_raw(items).into_items();

        // Step 4: Assemble request
        ConversationRequest {
            items,
            tools: tool_definitions,
            hosted_tools: vec![],
            tool_choice: None,
            model: Some(self.state.sampling_config.model.clone()),
            temperature: self.state.sampling_config.temperature,
            max_output_tokens: self.state.sampling_config.max_completion_tokens,
            top_p: self.state.sampling_config.top_p,
            x_grok_conv_id: Some(conv_id),
            x_grok_req_id: Some(req_id),
            x_grok_session_id: None,
            x_grok_turn_idx: None,
            x_grok_transient_retry: None,
            x_grok_agent_id: None,
            x_grok_deployment_id: None,
            x_grok_user_id: None,
            trace,
            prompt_cache_key: None,
            reasoning_effort: self.state.sampling_config.reasoning_effort,
            json_schema: None,
            // Execute completed tool calls on a Length-truncated turn instead
            // of failing it; text-only salvage stays behind `CompletePartial`.
            length_policy: xai_grok_sampling_types::LengthPolicy::CompleteToolCalls,
        }
    }
}

// ============================================================================
// Pruning (standalone functions, no actor state needed)
// ============================================================================

/// Check whether pruning should run based on context utilization.
///
/// Returns `true` when `total_tokens` exceeds 50% of `context_window`.
pub(crate) fn should_prune(total_tokens: u64, context_window: std::num::NonZeroU64) -> bool {
    total_tokens > context_window.get() / 2
}

/// Prune old, large tool results from the conversation in place.
///
/// Turn age is estimated by walking backward through the conversation and
/// counting `User` items to determine which "turn" each tool result belongs to.
pub(crate) fn prune_conversation(conversation: &mut [ConversationItem], config: &PruningConfig) {
    if !config.enabled {
        return;
    }

    let mut turn_from_end: usize = 0;
    let mut seen_first_user = false;

    for i in (0..conversation.len()).rev() {
        if matches!(&conversation[i], ConversationItem::User(_)) {
            if seen_first_user {
                turn_from_end += 1;
            }
            seen_first_user = true;
            continue;
        }

        let ConversationItem::ToolResult(tool_result) = &mut conversation[i] else {
            continue;
        };

        // Never prune recent turns.
        if turn_from_end < config.keep_last_n_turns {
            continue;
        }

        // Hard clear: very old tool results → replace entirely.
        if turn_from_end >= config.hard_clear_age_turns {
            if tool_result.content.as_ref() != HARD_CLEAR_PLACEHOLDER {
                tool_result.content = std::sync::Arc::<str>::from(HARD_CLEAR_PLACEHOLDER);
            }
            continue;
        }

        // Soft trim: large tool results → keep head + tail.
        let content_len = tool_result.content.chars().count();
        if content_len > config.soft_trim_threshold {
            let head = safe_char_slice(&tool_result.content, 0, config.soft_trim_head);
            let tail = safe_char_slice_tail(&tool_result.content, config.soft_trim_tail);
            tool_result.content =
                std::sync::Arc::<str>::from(format!("{head}{SOFT_TRIM_SEPARATOR}{tail}"));
        }
    }
}

/// Compact-time prune: reclaim bulky tool results **inside the live turn**,
/// except the last tool result (it may not have been reasoned yet; dropping
/// it makes the model re-fetch and loop).
///
/// `keep_last_n_turns` does not apply here — that fence is what makes a
/// mega-turn overflow. Large non-last results are hard-cleared to the same
/// placeholder as age-based prune so the summarizer (if compact still runs)
/// sees a smaller prefix.
///
/// Returns how many tool results were rewritten.
pub(crate) fn prune_conversation_before_compact(
    conversation: &mut [ConversationItem],
    config: &PruningConfig,
) -> usize {
    if !config.enabled {
        return 0;
    }

    let last_tool_idx = conversation
        .iter()
        .rposition(|item| matches!(item, ConversationItem::ToolResult(_)));

    let mut pruned = 0usize;
    for i in 0..conversation.len() {
        if Some(i) == last_tool_idx {
            continue;
        }
        let ConversationItem::ToolResult(tool_result) = &mut conversation[i] else {
            continue;
        };
        if tool_result.content.as_ref() == HARD_CLEAR_PLACEHOLDER {
            continue;
        }
        let content_len = tool_result.content.chars().count();
        if content_len > config.soft_trim_threshold {
            tool_result.content = std::sync::Arc::<str>::from(HARD_CLEAR_PLACEHOLDER);
            pruned += 1;
        }
    }
    pruned
}

/// Estimated tokens of the last `ToolResult`, or 0 if none exists.
pub(crate) fn last_tool_result_tokens(conversation: &[ConversationItem]) -> u64 {
    conversation
        .iter()
        .rev()
        .find_map(|item| match item {
            ConversationItem::ToolResult(tr) => {
                Some(xai_token_estimation::estimate_tokens(&tr.content))
            }
            _ => None,
        })
        .unwrap_or(0)
}

// ============================================================================
// Memory reminder injection
// ============================================================================

use crate::types::MEMORY_CONTEXT_OPEN_TAG;

/// Upsert a memory reminder into the conversation's system message.
///
/// If the first item is a `System` message, any previously injected memory
/// reminder section is replaced in-place; otherwise the reminder is appended.
/// If no system message exists, a new `System` item is prepended.
///
/// Returns `true` when the conversation was changed.
pub(super) fn inject_memory_reminder(items: &mut Vec<ConversationItem>, reminder: &str) -> bool {
    let reminder = reminder.trim();
    if reminder.is_empty() {
        return false;
    }

    if let Some(ConversationItem::System(sys)) = items.first_mut() {
        upsert_memory_reminder_text(&mut sys.content, reminder)
    } else {
        items.insert(0, ConversationItem::system(reminder));
        true
    }
}

fn upsert_memory_reminder_text(system_prompt: &mut std::sync::Arc<str>, reminder: &str) -> bool {
    let existing_start = system_prompt
        .find(MEMORY_CONTEXT_OPEN_TAG)
        .map(|idx| system_prompt[..idx].trim_end_matches('\n').len());

    let updated: String = if let Some(prefix_len) = existing_start {
        let prefix = system_prompt[..prefix_len].trim_end_matches('\n');
        if prefix.is_empty() {
            reminder.to_string()
        } else {
            format!("{prefix}\n\n{reminder}")
        }
    } else if system_prompt.trim_end() == reminder {
        system_prompt.as_ref().to_owned()
    } else if system_prompt.is_empty() {
        reminder.to_string()
    } else {
        format!("{}\n\n{reminder}", system_prompt.trim_end_matches('\n'))
    };

    if system_prompt.as_ref() == updated.as_str() {
        false
    } else {
        *system_prompt = std::sync::Arc::<str>::from(updated);
        true
    }
}

// ============================================================================
// String helpers
// ============================================================================

fn safe_char_slice(s: &str, start: usize, count: usize) -> String {
    s.chars().skip(start).take(count).collect()
}

fn safe_char_slice_tail(s: &str, count: usize) -> String {
    let total = s.chars().count();
    if count >= total {
        return s.to_string();
    }
    s.chars().skip(total - count).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_prune_gating() {
        use std::num::NonZeroU64;
        let cw = NonZeroU64::new(10000).unwrap();
        assert!(!should_prune(1000, cw)); // 10%
        assert!(should_prune(6000, cw)); // 60%
        assert!(!should_prune(5000, cw)); // 50% exact (> not >=)
    }

    #[test]
    fn prune_disabled_is_noop() {
        let mut conv = vec![ConversationItem::tool_result("c1", "x".repeat(10_000))];
        let config = PruningConfig {
            enabled: false,
            ..Default::default()
        };
        prune_conversation(&mut conv, &config);
        if let ConversationItem::ToolResult(ref tr) = conv[0] {
            assert_eq!(tr.content.len(), 10_000);
        }
    }

    #[test]
    fn inject_memory_into_existing_system() {
        let mut items = vec![
            ConversationItem::system("You are helpful."),
            ConversationItem::user("hi"),
        ];
        inject_memory_reminder(&mut items, "Remember: user likes rust");
        if let ConversationItem::System(ref sys) = items[0] {
            assert!(sys.content.contains("Remember: user likes rust"));
            assert!(sys.content.starts_with("You are helpful."));
        }
        assert_eq!(items.len(), 2); // no new item added
    }

    #[test]
    fn inject_memory_prepends_when_no_system() {
        let mut items = vec![ConversationItem::user("hi")];
        inject_memory_reminder(&mut items, "Remember: user likes rust");
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0], ConversationItem::System(_)));
    }

    #[test]
    fn before_compact_keeps_last_tool_and_clears_prior_large_results() {
        let mut conv = vec![
            ConversationItem::user("go"),
            ConversationItem::assistant("calling"),
            ConversationItem::tool_result("c1", "x".repeat(10_000)),
            ConversationItem::assistant("calling again"),
            ConversationItem::tool_result("c2", "y".repeat(10_000)),
        ];
        let config = PruningConfig {
            keep_last_n_turns: 3,
            ..Default::default()
        };
        // Aging prune would skip both (same current turn). Compact-time prune
        // must still reclaim the first blob.
        prune_conversation(&mut conv, &config);
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(tr.content.len(), 10_000, "aging prune protects this turn");
        }

        let n = prune_conversation_before_compact(&mut conv, &config);
        assert_eq!(n, 1);
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(tr.content.as_ref(), HARD_CLEAR_PLACEHOLDER);
        }
        if let ConversationItem::ToolResult(tr) = &conv[4] {
            assert_eq!(tr.content.len(), 10_000, "last tool result is kept");
        }
        assert!(last_tool_result_tokens(&conv) > 0);
    }

    #[test]
    fn before_compact_is_noop_when_pruning_disabled() {
        let mut conv = vec![ConversationItem::tool_result("c1", "x".repeat(10_000))];
        let config = PruningConfig {
            enabled: false,
            ..Default::default()
        };
        assert_eq!(prune_conversation_before_compact(&mut conv, &config), 0);
        if let ConversationItem::ToolResult(tr) = &conv[0] {
            assert_eq!(tr.content.len(), 10_000);
        }
    }

    #[test]
    fn aging_prune_does_not_restore_compact_pruned_placeholders() {
        let mut conv = vec![
            ConversationItem::user("t0"),
            ConversationItem::tool_result("old", "x".repeat(10_000)),
            ConversationItem::user("t1"),
            ConversationItem::tool_result("mid", "y".repeat(8_000)),
            ConversationItem::user("t2"),
            ConversationItem::tool_result("keep", "z".repeat(6_000)),
        ];
        let config = PruningConfig {
            keep_last_n_turns: 3,
            prune_before_compact: true,
            ..Default::default()
        };
        assert_eq!(prune_conversation_before_compact(&mut conv, &config), 2);
        prune_conversation(&mut conv, &config);
        let tools: Vec<_> = conv
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(tr) => Some(tr.content.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(tools[0], HARD_CLEAR_PLACEHOLDER);
        assert_eq!(tools[1], HARD_CLEAR_PLACEHOLDER);
        assert_eq!(tools[2].len(), 6_000);
    }

    #[test]
    fn aging_keeps_small_old_results_compact_clears_only_bulky() {
        let small = "tiny result";
        let mut conv = vec![
            ConversationItem::user("old"),
            ConversationItem::tool_result("small", small),
            ConversationItem::tool_result("big", "x".repeat(10_000)),
            ConversationItem::user("now"),
            ConversationItem::tool_result("last", "y".repeat(5_000)),
        ];
        let config = PruningConfig {
            keep_last_n_turns: 1,
            hard_clear_age_turns: 10,
            ..Default::default()
        };
        let n = prune_conversation_before_compact(&mut conv, &config);
        assert_eq!(n, 1, "only the bulky non-last result is compact-cleared");
        prune_conversation(&mut conv, &config);
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert_eq!(tr.content.as_ref(), small, "small old tools survive both prunes");
        }
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(tr.content.as_ref(), HARD_CLEAR_PLACEHOLDER);
        }
        if let ConversationItem::ToolResult(tr) = &conv[4] {
            assert_eq!(tr.content.len(), 5_000);
        }
    }
}
