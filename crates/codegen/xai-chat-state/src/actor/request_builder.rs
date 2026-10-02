//! ConversationRequest assembly — image compaction, pruning, repair, memory injection.

use xai_grok_sampling_types::{ConversationItem, ConversationRequest, ToolSpec, TraceContext};

use super::ChatStateActor;
use crate::events::ChatStateEvent;
use crate::image_budget::{
    ImageBudgetOutcome, apply_image_budget_with_limits, image_budget_limits,
};
use crate::types::PruningConfig;

/// Placeholder inserted when a tool result is hard-cleared.
/// `pub(super)` so `mutations.rs` can use the same string on the retained conversation.
pub(super) const HARD_CLEAR_PLACEHOLDER: &str = "[Tool result omitted — too old]";

/// Compact-time / aging stub for a consumed `spawn_subagent` report. Includes
/// the child session id so the parent can still open the full write-up.
fn subagent_omitted_placeholder(session_id: &str) -> String {
    format!("[Subagent report omitted — too old; session {session_id}]")
}

/// Separator inserted between head and tail in soft-trimmed results.
const SOFT_TRIM_SEPARATOR: &str = "\n\n[…trimmed…]\n\n";

impl ChatStateActor {
    /// Build a `ConversationRequest` from current actor state (image eviction, prune, memory reminder).
    /// The command handler already ran integrity repair on the actor conversation before this clone.
    /// Do not re-run dangling/dedup repair on the clone — those would be O(n) no-ops.
    pub(super) fn build_conversation_request(
        &mut self,
        tool_definitions: Vec<ToolSpec>,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> ConversationRequest {
        if should_prune(
            self.state.total_tokens,
            self.state.sampling_config.context_window,
        ) && self.pruning_config.drop_consumed_tool_bodies
        {
            self.persist_aging_prune();
        }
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
        let (trigger_bytes, reclaim_target_bytes) =
            image_budget_limits(self.state.sampling_config.max_request_bytes);
        let budgeted = apply_image_budget_with_limits(
            self.state.conversation.clone(),
            trigger_bytes,
            reclaim_target_bytes,
        );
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
                trigger_bytes,
                reclaim_target_bytes,
                inline_images,
                needs_image_compaction,
                evicted,
                body_bytes_after,
            });
        }
        items = self.prune_items_for_turn_request(items);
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
            traceparent: None,
            prompt_cache_key: None,
            reasoning_effort: self.state.sampling_config.reasoning_effort,
            json_schema: None,
            // Execute completed tool calls on a Length-truncated turn instead
            // of failing it; text-only salvage stays behind `CompletePartial`.
            length_policy: xai_grok_sampling_types::LengthPolicy::CompleteToolCalls,
        }
    }

    pub(super) fn prune_items_for_turn_request(
        &self,
        mut items: Vec<ConversationItem>,
    ) -> Vec<ConversationItem> {
        if should_prune(
            self.state.total_tokens,
            self.state.sampling_config.context_window,
        ) {
            prune_conversation(&mut items, &self.pruning_config);
        }
        items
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

/// Prune old tool results from the conversation in place.
/// Turn age is estimated by walking backward and counting `User` items.
///
/// `drop_consumed_tool_bodies`: eligible bodies (outside `keep_last_n_turns`)
/// become a placeholder. Otherwise stock excerpt — soft-trim blobs over
/// `soft_trim_threshold` when that shrinks them; leave smaller ones.
///
/// Returns how many tool results were rewritten.
pub(crate) fn prune_conversation(
    conversation: &mut [ConversationItem],
    config: &PruningConfig,
) -> usize {
    if !config.enabled {
        return 0;
    }

    let names = tool_call_names(conversation);
    let mut turn_from_end: usize = 0;
    let mut seen_first_user = false;
    let mut pruned = 0usize;

    for item in conversation.iter_mut().rev() {
        if let ConversationItem::User(user) = item {
            // Synthetic User items (compaction meta, reminders) are not real
            // turns. Counting them ages real tools too fast.
            if !user.synthetic_reason.is_human() {
                continue;
            }
            if seen_first_user {
                turn_from_end += 1;
            }
            seen_first_user = true;
            continue;
        }

        let ConversationItem::ToolResult(tool_result) = item else {
            continue;
        };

        // Never prune recent turns.
        if turn_from_end < config.keep_last_n_turns {
            continue;
        }

        // Hard clear: very old tool results → replace entirely.
        if turn_from_end >= config.hard_clear_age_turns {
            if hard_clear_tool_result(tool_result, names.get(tool_result.tool_call_id.as_str())) {
                pruned += 1;
            }
            continue;
        }

        if config.drop_consumed_tool_bodies {
            if hard_clear_tool_result(tool_result, names.get(tool_result.tool_call_id.as_str())) {
                pruned += 1;
            }
            continue;
        }

        // Stock excerpt: large results only, and only when trim shrinks them.
        if should_soft_trim(tool_result.content.chars().count(), config) {
            let head = safe_char_slice(&tool_result.content, 0, config.soft_trim_head);
            let tail = safe_char_slice_tail(&tool_result.content, config.soft_trim_tail);
            tool_result.content =
                std::sync::Arc::<str>::from(format!("{head}{SOFT_TRIM_SEPARATOR}{tail}"));
            pruned += 1;
        }
    }
    pruned
}

/// Compact-time prune: reclaim tool results **inside the live turn**, except
/// the last tool result (it may not have been reasoned yet; dropping it
/// makes the model re-fetch and loop). The newest subagent report and the
/// newest web search are kept even when a later tool of another kind exists.
///
/// `keep_last_n_turns` does not apply here — that fence is what makes a
/// mega-turn overflow. With `drop_consumed_tool_bodies`, every non-last
/// body that would shrink is hard-cleared; otherwise only blobs over
/// `soft_trim_threshold` (stock bulky-only).
///
/// Returns how many items were rewritten (tool bodies and backend searches).
pub(crate) fn prune_conversation_before_compact(
    conversation: &mut [ConversationItem],
    config: &PruningConfig,
) -> usize {
    if !config.enabled {
        return 0;
    }

    let names = tool_call_names(conversation);
    let last_tool_idx = conversation
        .iter()
        .rposition(|item| matches!(item, ConversationItem::ToolResult(_)));
    let last_subagent_idx = conversation.iter().rposition(|item| {
        let ConversationItem::ToolResult(tool_result) = item else {
            return false;
        };
        subagent_id_from_content(&tool_result.content).is_some()
            || names
                .get(tool_result.tool_call_id.as_str())
                .is_some_and(|name| is_subagent_tool_name(name))
    });
    let last_web_search_idx = conversation.iter().rposition(|item| {
        let ConversationItem::BackendToolCall(call) = item else {
            return false;
        };
        matches!(
            call.kind,
            xai_grok_sampling_types::BackendToolKind::WebSearch(_)
        )
    });

    let mut pruned = 0usize;
    for i in 0..conversation.len() {
        match &mut conversation[i] {
            ConversationItem::ToolResult(tool_result)
                if Some(i) != last_tool_idx && Some(i) != last_subagent_idx =>
            {
                let content_len = tool_result.content.chars().count();
                let eligible =
                    config.drop_consumed_tool_bodies || content_len > config.soft_trim_threshold;
                if eligible
                    && hard_clear_tool_result(
                        tool_result,
                        names.get(tool_result.tool_call_id.as_str()),
                    )
                {
                    pruned += 1;
                }
            }
            ConversationItem::BackendToolCall(call) if Some(i) != last_web_search_idx => {
                if trim_backend_tool_call(call) {
                    pruned += 1;
                }
            }
            _ => {}
        }
    }
    pruned
}

fn soft_trim_replacement_chars(config: &PruningConfig) -> usize {
    config
        .soft_trim_head
        .saturating_add(config.soft_trim_tail)
        .saturating_add(SOFT_TRIM_SEPARATOR.chars().count())
}

fn should_soft_trim(content_len: usize, config: &PruningConfig) -> bool {
    content_len > config.soft_trim_threshold && content_len > soft_trim_replacement_chars(config)
}

fn tool_call_names(conversation: &[ConversationItem]) -> std::collections::HashMap<String, String> {
    let mut names = std::collections::HashMap::new();
    for item in conversation {
        let ConversationItem::Assistant(asst) = item else {
            continue;
        };
        for call in &asst.tool_calls {
            names.insert(call.id.to_string(), call.name.clone());
        }
    }
    names
}

fn is_subagent_tool_name(name: &str) -> bool {
    matches!(name, "spawn_subagent" | "task" | "Task" | "Agent")
}

fn subagent_id_from_content(content: &str) -> Option<&str> {
    for line in content.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("subagent_id:") {
            let id = rest.trim();
            if !id.is_empty() {
                return Some(id);
            }
        }
        if let Some(rest) = line.strip_prefix("<subagent_meta>id=") {
            let id = rest.split(',').next().unwrap_or("").trim();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

fn omitted_placeholder_for(
    tool_result: &xai_grok_sampling_types::ToolResultItem,
    tool_name: Option<&String>,
) -> String {
    let is_sub = tool_name.is_some_and(|n| is_subagent_tool_name(n))
        || subagent_id_from_content(&tool_result.content).is_some();
    if is_sub {
        let id = subagent_id_from_content(&tool_result.content)
            .unwrap_or(tool_result.tool_call_id.as_str());
        subagent_omitted_placeholder(id)
    } else {
        HARD_CLEAR_PLACEHOLDER.to_string()
    }
}

/// Replace tool content with a shrinking placeholder. Subagent reports keep a
/// session id so the full write-up remains reachable. Returns `true` on change.
fn hard_clear_tool_result(
    tool_result: &mut xai_grok_sampling_types::ToolResultItem,
    tool_name: Option<&String>,
) -> bool {
    let stub = omitted_placeholder_for(tool_result, tool_name);
    let mut changed = false;
    if tool_result.content.as_ref() != stub
        && tool_result.content.chars().count() > stub.chars().count()
    {
        tool_result.content = std::sync::Arc::<str>::from(stub);
        changed = true;
    }
    if !tool_result.images.is_empty() {
        tool_result.images.clear();
        changed = true;
    }
    changed
}

/// Drop web_search URL dumps; keep the query. Last search is left to the caller.
fn trim_backend_tool_call(call: &mut xai_grok_sampling_types::BackendToolCallItem) -> bool {
    use xai_grok_sampling_types::{BackendToolKind, rs};
    match &mut call.kind {
        BackendToolKind::WebSearch(ws) => match &mut ws.action {
            rs::WebSearchToolCallAction::Search(search) => {
                let n = search.sources.as_ref().map(|s| s.len()).unwrap_or(0);
                if n == 0 {
                    return false;
                }
                search.sources = Some(Vec::new());
                true
            }
            _ => false,
        },
        _ => false,
    }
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
/// Replaces a prior reminder section in-place, or prepends a `System` item if none exists.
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
    let existing_start = system_prompt.find(MEMORY_CONTEXT_OPEN_TAG).map(|idx| {
        system_prompt
            .get(..idx)
            .unwrap_or("")
            .trim_end_matches('\n')
            .len()
    });

    let updated: String = if let Some(prefix_len) = existing_start {
        let prefix = system_prompt
            .get(..prefix_len)
            .unwrap_or("")
            .trim_end_matches('\n');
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
        let [ConversationItem::ToolResult(tr)] = conv.as_slice() else {
            panic!("expected one tool result: {conv:?}")
        };
        assert_eq!(tr.content.len(), 10_000);
    }

    #[test]
    fn inject_memory_into_existing_system() {
        let mut items = vec![
            ConversationItem::system("You are helpful."),
            ConversationItem::user("hi"),
        ];
        inject_memory_reminder(&mut items, "Remember: user likes rust");
        if let Some(ConversationItem::System(sys)) = items.first() {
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
        assert!(matches!(items.first(), Some(ConversationItem::System(_))));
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
    fn before_compact_clears_small_non_last_tools() {
        let small = "s".repeat(200);
        let mut conv = vec![
            ConversationItem::user("go"),
            ConversationItem::tool_result("c1", small.clone()),
            ConversationItem::tool_result("c2", "last"),
        ];
        let n = prune_conversation_before_compact(
            &mut conv,
            &PruningConfig {
                drop_consumed_tool_bodies: true,
                ..Default::default()
            },
        );
        assert_eq!(n, 1);
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert_eq!(tr.content.as_ref(), HARD_CLEAR_PLACEHOLDER);
        }
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(
                tr.content.as_ref(),
                "last",
                "last tool is kept even if small"
            );
        }
    }

    #[test]
    fn compact_stock_excerpt_leaves_small_non_last() {
        let small = "s".repeat(200);
        let mut conv = vec![
            ConversationItem::user("go"),
            ConversationItem::tool_result("c1", small.clone()),
            ConversationItem::tool_result("c2", "x".repeat(10_000)),
            ConversationItem::tool_result("c3", "last"),
        ];
        let n = prune_conversation_before_compact(&mut conv, &PruningConfig::default());
        assert_eq!(n, 1, "stock compact-time prune only drops bulky bodies");
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert_eq!(tr.content.as_ref(), small);
        }
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(tr.content.as_ref(), HARD_CLEAR_PLACEHOLDER);
        }
    }

    #[test]
    fn before_compact_does_not_inflate_tiny_tools() {
        let tiny = "ok";
        let mut conv = vec![
            ConversationItem::user("go"),
            ConversationItem::tool_result("c1", tiny),
            ConversationItem::tool_result("c2", "y".repeat(5_000)),
        ];
        let n = prune_conversation_before_compact(&mut conv, &PruningConfig::default());
        assert_eq!(n, 0);
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert_eq!(tr.content.as_ref(), tiny);
        }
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
    fn aging_and_compact_clear_small_old_tools_keep_last_turn() {
        let small = "s".repeat(200);
        // Aging counts User items backward, so tools of U0 are only age>=1
        // after a later User is seen: [U0, tools, U1, tools, U2, last].
        let mut conv = vec![
            ConversationItem::user("old"),
            ConversationItem::tool_result("small", small.clone()),
            ConversationItem::tool_result("big", "x".repeat(10_000)),
            ConversationItem::user("mid"),
            ConversationItem::tool_result("mid", "m".repeat(200)),
            ConversationItem::user("now"),
            ConversationItem::tool_result("last", "y".repeat(5_000)),
        ];
        let config = PruningConfig {
            keep_last_n_turns: 1,
            hard_clear_age_turns: 10,
            drop_consumed_tool_bodies: true,
            ..Default::default()
        };
        let n = prune_conversation_before_compact(&mut conv, &config);
        assert_eq!(
            n, 3,
            "compact-time prune clears every non-last tool that shrinks"
        );
        if let ConversationItem::ToolResult(tr) = &conv[6] {
            assert_eq!(tr.content.len(), 5_000);
        }

        let mut aging_only = vec![
            ConversationItem::user("old"),
            ConversationItem::tool_result("small", small),
            ConversationItem::tool_result("big", "x".repeat(10_000)),
            ConversationItem::user("mid"),
            ConversationItem::tool_result("mid", "m".repeat(200)),
            ConversationItem::user("now"),
            ConversationItem::tool_result("kept_small", "k".repeat(200)),
        ];
        prune_conversation(&mut aging_only, &config);
        if let ConversationItem::ToolResult(tr) = &aging_only[1] {
            assert_eq!(
                tr.content.as_ref(),
                HARD_CLEAR_PLACEHOLDER,
                "aging hard-clears small tools outside keep_last_n_turns"
            );
        }
        if let ConversationItem::ToolResult(tr) = &aging_only[2] {
            assert_eq!(
                tr.content.as_ref(),
                HARD_CLEAR_PLACEHOLDER,
                "drop_consumed_tool_bodies hard-clears large middle-band bodies too"
            );
        }
        if let ConversationItem::ToolResult(tr) = &aging_only[4] {
            assert_eq!(tr.content.len(), 200, "keep-window small tools stay");
        }
        if let ConversationItem::ToolResult(tr) = &aging_only[6] {
            assert_eq!(tr.content.len(), 200, "last-N small tools stay");
        }
    }

    #[test]
    fn aging_does_not_inflate_when_soft_trim_threshold_is_zero() {
        let short = "s".repeat(200);
        let mut conv = vec![
            ConversationItem::user("old"),
            ConversationItem::tool_result("short", short),
            ConversationItem::user("mid"),
            ConversationItem::tool_result("mid", "m".repeat(200)),
            ConversationItem::user("now"),
            ConversationItem::tool_result("keep", "k".repeat(200)),
        ];
        let config = PruningConfig {
            keep_last_n_turns: 1,
            hard_clear_age_turns: 10,
            soft_trim_threshold: 0,
            drop_consumed_tool_bodies: true,
            ..Default::default()
        };
        prune_conversation(&mut conv, &config);
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert_eq!(
                tr.content.as_ref(),
                HARD_CLEAR_PLACEHOLDER,
                "threshold 0 must hard-clear, not head+tail duplicate"
            );
            assert!(
                !tr.content.contains(SOFT_TRIM_SEPARATOR),
                "short tools must not be expanded by soft-trim"
            );
        }
        if let ConversationItem::ToolResult(tr) = &conv[5] {
            assert_eq!(tr.content.as_ref(), "k".repeat(200));
        }
    }

    #[test]
    fn stock_excerpt_keeps_small_and_soft_trims_large() {
        let small = "s".repeat(200);
        let mut conv = vec![
            ConversationItem::user("old"),
            ConversationItem::tool_result("small", small.clone()),
            ConversationItem::tool_result("big", "x".repeat(10_000)),
            ConversationItem::user("mid"),
            ConversationItem::tool_result("mid", "m".repeat(200)),
            ConversationItem::user("now"),
            ConversationItem::tool_result("keep", "k".repeat(200)),
        ];
        let config = PruningConfig {
            keep_last_n_turns: 1,
            hard_clear_age_turns: 10,
            drop_consumed_tool_bodies: false,
            ..Default::default()
        };
        prune_conversation(&mut conv, &config);
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert_eq!(
                tr.content.as_ref(),
                small,
                "stock aging leaves small bodies"
            );
        }
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert!(
                tr.content.contains(SOFT_TRIM_SEPARATOR),
                "stock aging still excerpts large bodies"
            );
        }
        if let ConversationItem::ToolResult(tr) = &conv[6] {
            assert_eq!(tr.content.len(), 200);
        }
    }

    #[test]
    fn hard_clear_strips_images() {
        let img = xai_grok_sampling_types::ContentPart::Image {
            url: std::sync::Arc::<str>::from("data:image/png;base64,xx"),
        };
        let mut conv = vec![
            ConversationItem::user("go"),
            ConversationItem::tool_result_with_images("c1", "s".repeat(200), vec![img]),
            ConversationItem::tool_result("c2", "last"),
        ];
        let n = prune_conversation_before_compact(
            &mut conv,
            &PruningConfig {
                drop_consumed_tool_bodies: true,
                ..Default::default()
            },
        );
        assert!(n >= 1);
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert!(tr.images.is_empty());
            assert_eq!(tr.content.as_ref(), HARD_CLEAR_PLACEHOLDER);
        }
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(tr.content.as_ref(), "last");
        }
    }

    #[test]
    fn aging_skips_synthetic_user_turns() {
        let mut conv = vec![
            ConversationItem::user("old"),
            ConversationItem::tool_result("old", "s".repeat(200)),
            ConversationItem::user("mid"),
            ConversationItem::tool_result("mid", "m".repeat(200)),
            ConversationItem::user("now"),
            ConversationItem::tool_result("now", "k".repeat(200)),
            ConversationItem::user_meta("compaction leftover"),
            ConversationItem::user_meta("another"),
        ];
        let config = PruningConfig {
            keep_last_n_turns: 1,
            drop_consumed_tool_bodies: true,
            ..Default::default()
        };
        prune_conversation(&mut conv, &config);
        if let ConversationItem::ToolResult(tr) = &conv[5] {
            assert_eq!(
                tr.content.len(),
                200,
                "last real turn must not age because of synthetic User items"
            );
        }
        if let ConversationItem::ToolResult(tr) = &conv[1] {
            assert_eq!(tr.content.as_ref(), HARD_CLEAR_PLACEHOLDER);
        }
    }

    fn spawn_call(id: &str) -> ConversationItem {
        ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
            id: std::sync::Arc::from(id),
            name: "spawn_subagent".into(),
            arguments: std::sync::Arc::from("{}"),
        }])
    }

    fn subagent_report(call_id: &str, session_id: &str, body_len: usize) -> ConversationItem {
        let body = "r".repeat(body_len);
        let content = format!(
            "{body}\n\n<subagent_result>\nsubagent_id: {session_id}\nsubagent_type: explore\nTo continue this subagent's conversation, use resume_from=\"{session_id}\".\n</subagent_result>"
        );
        ConversationItem::tool_result(call_id, content)
    }

    fn web_search_with_sources(id: &str, n_sources: usize) -> ConversationItem {
        use xai_grok_sampling_types::{BackendToolCallItem, BackendToolKind, rs};
        let sources: Vec<serde_json::Value> = (0..n_sources)
            .map(|i| serde_json::json!({"type": "url", "url": format!("https://ex.test/{i}")}))
            .collect();
        let v = serde_json::json!({
            "id": id,
            "status": "completed",
            "action": {
                "type": "search",
                "query": "khlb2 lcd cable",
                "sources": sources
            }
        });
        let ws: rs::WebSearchToolCall = serde_json::from_value(v).expect("web_search fixture");
        ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::WebSearch(ws),
        })
    }

    fn search_source_count(item: &ConversationItem) -> usize {
        use xai_grok_sampling_types::{BackendToolKind, rs};
        match item {
            ConversationItem::BackendToolCall(call) => match &call.kind {
                BackendToolKind::WebSearch(ws) => match &ws.action {
                    rs::WebSearchToolCallAction::Search(s) => {
                        s.sources.as_ref().map(|v| v.len()).unwrap_or(0)
                    }
                    _ => 0,
                },
                _ => 0,
            },
            _ => 0,
        }
    }

    #[test]
    fn before_compact_keeps_newest_subagent_and_stubs_an_older_one() {
        let mut conv = vec![
            ConversationItem::user("go"),
            spawn_call("c0"),
            subagent_report("c0", "01old-child", 5_000),
            spawn_call("c1"),
            subagent_report("c1", "01abc-child", 5_000),
            ConversationItem::tool_result("c2", "last-live"),
        ];
        let n = prune_conversation_before_compact(
            &mut conv,
            &PruningConfig {
                drop_consumed_tool_bodies: true,
                ..Default::default()
            },
        );
        assert_eq!(n, 1);
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(
                tr.content.as_ref(),
                "[Subagent report omitted — too old; session 01old-child]"
            );
        }
        if let ConversationItem::ToolResult(tr) = &conv[4] {
            assert!(
                tr.content.contains("01abc-child"),
                "newest subagent report stays, got {}",
                tr.content
            );
        }
        if let ConversationItem::ToolResult(tr) = &conv[5] {
            assert_eq!(tr.content.as_ref(), "last-live");
        }
    }

    #[test]
    fn before_compact_does_not_inflate_tiny_subagent() {
        let tiny = "ok\nsubagent_id: tiny-id\n";
        let mut conv = vec![
            ConversationItem::user("go"),
            spawn_call("c1"),
            ConversationItem::tool_result("c1", tiny),
            ConversationItem::tool_result("c2", "last"),
        ];
        let n = prune_conversation_before_compact(
            &mut conv,
            &PruningConfig {
                drop_consumed_tool_bodies: true,
                ..Default::default()
            },
        );
        assert_eq!(n, 0, "stub is longer than the tiny report");
        if let ConversationItem::ToolResult(tr) = &conv[2] {
            assert_eq!(tr.content.as_ref(), tiny);
        }
    }

    #[test]
    fn before_compact_trims_old_web_search_sources_keeps_last() {
        let mut conv = vec![
            ConversationItem::user("go"),
            web_search_with_sources("ws1", 40),
            web_search_with_sources("ws2", 40),
            ConversationItem::tool_result("c1", "last"),
        ];
        assert_eq!(search_source_count(&conv[1]), 40);
        let n = prune_conversation_before_compact(
            &mut conv,
            &PruningConfig {
                drop_consumed_tool_bodies: true,
                ..Default::default()
            },
        );
        assert!(n >= 1);
        assert_eq!(search_source_count(&conv[1]), 0, "old search URLs dropped");
        assert_eq!(search_source_count(&conv[2]), 40, "last search kept");
        if let ConversationItem::ToolResult(tr) = &conv[3] {
            assert_eq!(tr.content.as_ref(), "last");
        }
    }

    #[test]
    fn before_compact_keeps_last_web_search_after_a_later_backend_call() {
        use xai_grok_sampling_types::{BackendToolCallItem, BackendToolKind, rs};
        let later: rs::CustomToolCall = serde_json::from_value(serde_json::json!({
            "id": "x1",
            "call_id": "x1",
            "status": "completed",
            "name": "x_keyword_search",
            "input": ""
        }))
        .expect("x search fixture");
        let mut conv = vec![
            ConversationItem::user("go"),
            web_search_with_sources("ws1", 40),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::XSearch(later),
            }),
        ];
        let _ = prune_conversation_before_compact(
            &mut conv,
            &PruningConfig {
                drop_consumed_tool_bodies: true,
                ..Default::default()
            },
        );
        assert_eq!(
            search_source_count(&conv[1]),
            40,
            "a later non-search backend call must not strip the newest web search"
        );
    }
}
