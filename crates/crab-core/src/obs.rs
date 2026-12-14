//! Observability events (obs) — measurement-only facts appended to the session
//! log. NEVER part of the model-visible history (spec: 日志即真相).

use serde::{Deserialize, Serialize};

/// Usage reported by the provider, four-way split (DSH tokenUsage shape).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
pub struct LlmUsage {
    pub prompt: u32,
    pub completion: u32,
    pub cache_read: u32,
    pub cache_write: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ObsOutcome {
    Ok,
    /// Truncated to 128 chars; full detail lives in the message log.
    Error(String),
    Aborted,
}

/// One observability record. `run_id` identifies one `Agent::run` call
/// (one user message = one trace).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObsEvent {
    pub run_id: u64,
    pub ts: u64, // unix epoch millis
    #[serde(flatten)]
    pub body: ObsBody,
}

/// How a compaction condensed the prefix (spec §2).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStrategy {
    /// Deterministic: tool results shed, long text truncated (spec §5).
    Shed,
    /// Prefix replaced by an LLM-written summary (spec §6).
    Summarize,
}

/// Lesson memory: one distilled, human-confirmed takeaway. The library is a
/// derived view replayed from Lesson events across sessions
/// (crate::lesson::resolve / load_library); the log itself is never
/// rewritten — a correction appends a new event whose `supersedes`
/// retires the earlier one.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LessonKind {
    /// Project-bound workspace fact. Injected only into same-project
    /// sessions; wording must carry a project anchor (path/dir reference).
    Fact,
    /// Portable know-how, safe to reuse across projects.
    Procedure,
}

impl std::fmt::Display for LessonKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LessonKind::Fact => "fact",
            LessonKind::Procedure => "procedure",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "obs", rename_all = "snake_case")]
pub enum ObsBody {
    TurnStart,
    McpDiscovery {
        servers: usize,
        connected: usize,
        catalog_tools: usize,
        advertised: usize,
        schema_bytes: usize,
        skipped: usize,
        connect_ms: u64,
    },
    TurnEnd {
        stop_reason: crate::types::StopReason,
        interrupted: bool,
        llm_calls: u32,
        tool_calls: u32,
    },
    LlmCall {
        provider: String,
        model: String,
        duration_ms: u64,
        usage: Option<LlmUsage>,
        outcome: ObsOutcome,
    },
    ToolCall {
        tool: String,
        call_seq: u32,
        args_digest: String,
        result_digest: String,
        bytes_in: u64,
        bytes_out: u64,
        duration_ms: u64,
        outcome: ObsOutcome,
    },
    /// One compaction pass. `up_to` is the EntryId of the last message folded
    /// into the compressed view; the durable log itself is never modified
    /// (日志即真相，视图可重建 — replay this event to rebuild the view).
    Compacted {
        up_to: crate::types::EntryId,
        strategy: CompactionStrategy,
        shed_tool_results: u32,
        turns_affected: u32,
        /// `Some` iff strategy == Summarize. Inline, 单文件原则.
        summary: Option<String>,
    },
    /// A confirmed lesson from `/reflect` (design:
    /// docs/notes/2026-11-03-crab-memory-minimal-design.md).
    Lesson {
        kind: LessonKind,
        /// 一条一课；≤ 200 chars by convention (enforced at /reflect time).
        text: String,
        /// EntryId of the triggering entry in the SAME session.
        evidence: crate::types::EntryId,
        /// Some(older lesson's EntryId, same session) — this event retires it.
        supersedes: Option<crate::types::EntryId>,
    },
}

/// Canonical-json digest (blake3, first 8 hex chars): object keys are sorted
/// so logically-equal args hash equal regardless of map order.
pub fn digest(v: &serde_json::Value) -> String {
    let canonical = crate::util::canonical_json(v);
    let mut h = blake3::Hasher::new();
    h.update(canonical.as_bytes());
    h.finalize().to_hex()[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_roundtrips_with_cache_fields() {
        let u = LlmUsage {
            prompt: 10,
            completion: 5,
            cache_read: 3,
            cache_write: 7,
        };
        let s = serde_json::to_string(&u).unwrap();
        assert_eq!(serde_json::from_str::<LlmUsage>(&s).unwrap(), u);
    }

    #[test]
    fn compacted_event_roundtrips() {
        let e = ObsEvent {
            run_id: 3,
            ts: 42,
            body: ObsBody::Compacted {
                up_to: 17,
                strategy: CompactionStrategy::Summarize,
                shed_tool_results: 12,
                turns_affected: 6,
                summary: Some("we decided X".into()),
            },
        };
        let s = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["obs"], "compacted");
        assert_eq!(v["up_to"], 17);
        assert_eq!(v["strategy"], "summarize");
        assert_eq!(serde_json::from_str::<ObsEvent>(&s).unwrap(), e);
    }

    #[test]
    fn obs_event_uses_obs_tag() {
        let e = ObsEvent {
            run_id: 0,
            ts: 1,
            body: ObsBody::TurnStart,
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["obs"], "turn_start");
    }

    #[test]
    fn lesson_event_roundtrips() {
        let e = ObsEvent {
            run_id: 7,
            ts: 99,
            body: ObsBody::Lesson {
                kind: LessonKind::Procedure,
                text: "run cargo insta review after snapshot tests".into(),
                evidence: 42,
                supersedes: Some(13),
            },
        };
        let s = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["obs"], "lesson");
        assert_eq!(v["kind"], "procedure");
        assert_eq!(v["evidence"], 42);
        assert_eq!(v["supersedes"], 13);
        assert_eq!(serde_json::from_str::<ObsEvent>(&s).unwrap(), e);
    }

    #[test]
    fn digest_is_key_order_independent() {
        let a = serde_json::json!({"path": "x", "limit": 1});
        let b = serde_json::json!({"limit": 1, "path": "x"});
        assert_eq!(digest(&a), digest(&b));
        assert_ne!(
            digest(&a),
            digest(&serde_json::json!({"path": "y", "limit": 1}))
        );
        assert_eq!(digest(&a).len(), 8);
    }
}
