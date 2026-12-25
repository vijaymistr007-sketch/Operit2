use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use operit_model::MessagePart::{MessagePart, MessagePartKind};
use regex::Regex;
use serde_json::Value;
use uuid::Uuid;

use crate::chat::llmprovider::AIService::{AiResponseEvent, SharedAiResponseStream};

#[derive(Default)]
pub(super) struct Events {
    completed: HashSet<String>,
    texts: HashMap<String, BTreeMap<u64, Text>>,
    tools: HashMap<String, Tool>,
    previous: Option<Counts>,
    usage: Counts,
    context: Option<i64>,
}

impl Events {
    pub(super) fn apply(
        &mut self,
        method: &str,
        params: &Value,
        stream: &SharedAiResponseStream,
    ) -> Result<(), String> {
        let item = &params["item"];
        let id = match method {
            "thread/tokenUsage/updated" => {
                self.update_usage(&params["tokenUsage"]);
                return Ok(());
            }
            "error" if params["willRetry"] == false => {
                // The server message and additionalDetails may include raw HTTP bodies.
                let reason = match params["error"]["codexErrorInfo"].as_str() {
                    Some("contextWindowExceeded") => "context window exceeded",
                    Some("unauthorized") => "authentication failed",
                    Some("rateLimitExceeded" | "usageLimitExceeded") => "usage limit exceeded",
                    Some("modelNotFound") => "model not found",
                    _ => "turn failed",
                };
                return Err(format!("Codex: {reason}"));
            }
            "item/started" | "item/completed" => item["id"].as_str(),
            _ => params["itemId"].as_str(),
        };
        let Some(id) = id.filter(|id| !id.trim().is_empty() && !self.completed.contains(*id)) else {
            return Ok(());
        };

        match method {
            "item/agentMessage/delta" | "item/plan/delta" => {
                if let Some(delta) = params["delta"].as_str() {
                    self.texts.entry(id.into()).or_default().entry(0).or_default()
                        .append(delta, MessagePartKind::Markdown, stream)?;
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/summaryPartAdded" => {
                let parts = self.texts.entry(id.into()).or_default();
                let index = params["summaryIndex"].as_u64().unwrap_or_else(|| {
                    let last = parts.last_key_value();
                    match last {
                        Some((&i, text)) if method.ends_with("PartAdded") && !text.sent.is_empty() => i.saturating_add(1),
                        Some((&i, _)) => i,
                        None => 0,
                    }
                });
                let text = parts.entry(index).or_default();
                if let Some(delta) = params["delta"].as_str() {
                    text.append(delta, MessagePartKind::Thinking, stream)?;
                }
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                if let Some(delta) = params["delta"].as_str() {
                    let tool = self.tools.entry(id.into()).or_default();
                    append_bounded(&mut tool.output, delta);
                }
            }
            "item/fileChange/patchUpdated" => {
                self.tools.entry(id.into()).or_default().changes = file_changes(params);
            }
            "item/started" | "item/completed" => {
                let done = method == "item/completed";
                match item["type"].as_str() {
                    Some("agentMessage" | "plan") if done => {
                        if let Some(full) = item["text"].as_str() {
                            self.texts.entry(id.into()).or_default().entry(0).or_default()
                                .finish(full, MessagePartKind::Markdown, stream)?;
                        }
                    }
                    Some("reasoning") if done => {
                        let parts = self.texts.entry(id.into()).or_default();
                        if let Some(summary) = item["summary"].as_array() {
                            for (index, value) in summary.iter().enumerate() {
                                if let Some(full) = value.as_str() {
                                    parts.entry(index as u64).or_default()
                                        .finish(full, MessagePartKind::Thinking, stream)?;
                                }
                            }
                        }
                    }
                    Some("dynamicToolCall") => return Ok(()),
                    Some(kind) => {
                        if let Some(name) = native_name(kind) {
                            let tool = self.tools.entry(id.into()).or_default();
                            tool.announce(name, item, stream)?;
                            if done {
                                tool.finish(name, item, stream)?;
                            }
                        }
                    }
                    None => return Ok(()),
                }
                if done {
                    self.completed.insert(id.into());
                    self.texts.remove(id);
                    self.tools.remove(id);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn usage(&self) -> (i64, i64, i64) {
        (self.usage.input, self.usage.output, self.usage.cached)
    }

    pub(super) fn context_tokens(&self) -> Option<i64> {
        self.context
    }

    fn update_usage(&mut self, usage: &Value) {
        let (Some(total), Some(last)) = (Counts::read(&usage["total"]), Counts::read(&usage["last"])) else {
            return;
        };
        // A resumed thread's first total includes earlier turns. Later snapshots can
        // cover several model calls; last alone would miss the intervening calls.
        let delta = match self.previous {
            None => last,
            Some(previous) => Counts {
                input: total.input - previous.input,
                output: total.output - previous.output,
                cached: total.cached - previous.cached,
            },
        };
        if !delta.valid() {
            return;
        }
        self.previous = Some(total);
        self.usage.input = self.usage.input.saturating_add(delta.input);
        self.usage.output = self.usage.output.saturating_add(delta.output);
        self.usage.cached = self.usage.cached.saturating_add(delta.cached);
        self.context = Some(usage["last"]["totalTokens"].as_i64()
            .filter(|&n| n >= 0).unwrap_or_else(|| last.input.saturating_add(last.output)));
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    input: i64,
    output: i64,
    cached: i64,
}

impl Counts {
    fn read(value: &Value) -> Option<Self> {
        let counts = Self {
            input: value["inputTokens"].as_i64()?,
            output: value["outputTokens"].as_i64()?,
            cached: value["cachedInputTokens"].as_i64()?,
        };
        counts.valid().then_some(counts)
    }

    fn valid(self) -> bool {
        self.output >= 0 && (0..=self.input).contains(&self.cached)
    }
}

fn emit(stream: &SharedAiResponseStream, event: AiResponseEvent) -> Result<(), String> {
    if stream.try_emit(event) {
        Ok(())
    } else {
        Err(stream.terminal_failure().unwrap_or_else(|| "Codex response stream closed".into()))
    }
}

static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?-u:\b)(?:sk-|gh[pousr]_|github_pat_|AKIA|AIza|eyJ[a-z0-9_-]{5}|bearer\s|basic\s+[a-z0-9+/]{8})"#,
        r#"|\$\{?\w*(?:api[_-]?key|token|password|secret|private[_-]?key)\b"#,
        r#"|-----BEGIN [A-Z ]*PRIVATE KEY|://[^/\s:@]+:[^/\s@]+@"#,
        r#"|(?:authorization|cookie|api[_-]?key|token|password|secret|private[_-]?key)["']?\s*[:=]"#,
        r#"|--(?:api-key|password|token|secret)\s"#,
    )).expect("valid Codex credential markers")
});

#[derive(Default)]
struct Text {
    part_id: String,
    sent: String,
}

impl Text {
    fn append(&mut self, delta: &str, kind: MessagePartKind, stream: &SharedAiResponseStream) -> Result<(), String> {
        if delta.is_empty() {
            return Ok(());
        }
        if self.part_id.is_empty() {
            self.part_id = format!("codex-text-{}", Uuid::new_v4());
        }
        self.sent.push_str(delta);
        emit(stream, AiResponseEvent::TextDelta {
            partId: self.part_id.clone(),
            kind,
            text: delta.to_owned(),
        })
    }

    fn finish(&mut self, full: &str, kind: MessagePartKind, stream: &SharedAiResponseStream) -> Result<(), String> {
        // TextDelta is append-only. A revised final plan cannot replace an emitted prefix.
        if let Some(tail) = full.strip_prefix(self.sent.as_str()) {
            self.append(tail, kind, stream)?;
        }
        Ok(())
    }
}

fn native_name(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "commandExecution" => "codex_command",
        "fileChange" => "codex_file_change",
        "mcpToolCall" => "codex_mcp",
        "collabAgentToolCall" => "codex_agent",
        "webSearch" => "codex_web_search",
        "imageView" => "codex_image_view",
        "imageGeneration" => "codex_image_generation",
        _ => return None,
    })
}

const MAX_TOOL_BYTES: usize = 16 * 1024;

fn append_bounded(target: &mut String, text: &str) {
    if target.len() >= MAX_TOOL_BYTES {
        return;
    }
    let mut n = text.len().min(MAX_TOOL_BYTES - target.len());
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    target.push_str(&text[..n]);
    if n < text.len() {
        target.push('…');
    }
}

fn display(text: &str) -> String {
    if SENSITIVE.is_match(text) {
        return "[redacted]".into();
    }
    let mut result = String::new();
    append_bounded(&mut result, text);
    result
}

fn file_changes(item: &Value) -> String {
    let mut result = String::new();
    if let Some(changes) = item["changes"].as_array() {
        for change in changes {
            let Some(path) = change["path"].as_str() else { continue };
            let action = match change["kind"]["type"].as_str() {
                Some("add") => "add",
                Some("delete") => "delete",
                _ => "update",
            };
            append_bounded(&mut result, &format!("{action} {}\n", display(path)));
            if result.len() >= MAX_TOOL_BYTES {
                break;
            }
        }
    }
    result
}

#[derive(Default)]
struct Tool {
    call_id: String,
    output: String,
    changes: String,
    sensitive: bool,
}

impl Tool {
    fn announce(&mut self, name: &str, item: &Value, stream: &SharedAiResponseStream) -> Result<(), String> {
        if !self.call_id.is_empty() {
            return Ok(());
        }
        let fields: &[&str] = match name {
            "codex_command" => &["command", "cwd"],
            "codex_mcp" => &["server", "tool"],
            "codex_agent" => &["tool"],
            "codex_web_search" => &["query"],
            "codex_image_view" => &["path"],
            _ => &[],
        };
        let mut args = BTreeMap::new();
        for &key in fields {
            if let Some(value) = item[key].as_str() {
                self.sensitive |= SENSITIVE.is_match(value);
                args.insert(key.into(), display(value));
            }
        }
        if name == "codex_file_change" {
            if self.changes.is_empty() {
                self.changes = file_changes(item);
            }
            if !self.changes.is_empty() {
                args.insert("changes".into(), self.changes.clone());
            }
        }
        self.call_id = format!("codex-native-{}", Uuid::new_v4());
        let call = MessagePart::toolCall(
            format!("{}-call", self.call_id), 0, self.call_id.clone(), name.into(), args,
        );
        emit(stream, AiResponseEvent::Part(call))
    }

    fn finish(&self, name: &str, item: &Value, stream: &SharedAiResponseStream) -> Result<(), String> {
        let exit = item["exitCode"].as_i64();
        let failed = matches!(item["status"].as_str(), Some("failed" | "declined" | "interrupted"))
            || exit.is_some_and(|code| code != 0) || !item["error"].is_null();
        let status = if failed { "error" } else { "success" };
        let mut content = if name == "codex_file_change" {
            let changes = file_changes(item);
            if changes.is_empty() { self.changes.clone() } else { changes }
        } else {
            String::new()
        };
        if let Some(code) = exit {
            content.push_str(&format!("exitCode: {code}\n"));
        }
        if name == "codex_command" || name == "codex_file_change" {
            let output = item["aggregatedOutput"].as_str().filter(|s| !s.is_empty()).unwrap_or(&self.output);
            if self.sensitive {
                content.push_str("[redacted]");
            } else {
                content.push_str(&display(output));
            }
        }
        if content.is_empty() {
            content.push_str(status);
        }
        let result = MessagePart::toolResult(
            format!("{}-result", self.call_id), 0, Some(self.call_id.clone()), name.into(), status.into(), content,
        );
        emit(stream, AiResponseEvent::Part(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interleaved_text_and_visible_summary_only_append_missing_suffixes() {
        let mut events = Events::default();
        let stream = SharedAiResponseStream::new();
        let first = json!({"itemId":"a", "delta":"哈"});
        let done = json!({"item":{"type":"agentMessage", "id":"a", "text":"哈哈！"}});
        for _ in 0..2 {
            events.apply("item/agentMessage/delta", &first, &stream).unwrap();
        }
        events.apply("item/reasoning/textDelta", &json!({"itemId":"r", "delta":"hidden"}), &stream).unwrap();
        events.apply("item/reasoning/summaryTextDelta", &json!({
            "itemId":"r", "summaryIndex":0, "delta":"检查"
        }), &stream).unwrap();
        events.apply("item/reasoning/summaryPartAdded", &json!({"itemId":"r", "summaryIndex":1}), &stream).unwrap();
        events.apply("item/completed", &json!({"item":{
            "type":"reasoning", "id":"r", "summary":["检查结果", "完成"], "content":["hidden"]
        }}), &stream).unwrap();
        events.apply("item/completed", &done, &stream).unwrap();
        events.apply("item/completed", &done, &stream).unwrap();
        events.apply("item/agentMessage/delta", &first, &stream).unwrap();
        let parts = stream.current_parts();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[1].kind, MessagePartKind::Markdown);
        assert_eq!(parts[1].content, "哈哈！");
        assert_eq!(parts[2].kind, MessagePartKind::Thinking);
        assert_eq!(parts[2].content, "检查结果");
        assert_eq!(parts[3].content, "完成");
    }

    #[test]
    fn native_calls_are_valid_paired_and_distinct_from_dynamic_calls() {
        let mut events = Events::default();
        let stream = SharedAiResponseStream::new();
        let dynamic = json!({"item":{"type":"dynamicToolCall", "id":"c", "tool":"codex_command"}});
        let command = json!({"item":{"type":"commandExecution", "id":"c", "command":"echo test"}});
        for method in ["item/started", "item/completed"] {
            events.apply(method, &dynamic, &stream).unwrap();
        }
        for _ in 0..2 {
            events.apply("item/started", &command, &stream).unwrap();
        }
        events.apply("item/commandExecution/outputDelta", &json!({"itemId":"c", "delta":"test"}), &stream).unwrap();
        for _ in 0..2 {
            events.apply("item/completed", &json!({"item":{
                "type":"commandExecution", "id":"c", "aggregatedOutput":"test", "exitCode":1
            }}), &stream).unwrap();
        }
        events.apply("item/fileChange/patchUpdated", &json!({
            "itemId":"f", "changes":[{"path":"a.rs", "kind":{"type":"add"}, "diff":"hidden"}]
        }), &stream).unwrap();
        events.apply("item/completed", &json!({"item":{
            "type":"fileChange", "id":"f", "status":"completed", "changes":[]
        }}), &stream).unwrap();
        let parts = stream.current_parts();
        assert_eq!(parts.len(), 5);
        for pair in parts[1..].chunks_exact(2) {
            assert!(pair[0].isValidatedToolCall());
            assert!(pair[0].toolCallId.as_deref().unwrap().starts_with("codex-native-"));
            assert_eq!(pair[1].kind, MessagePartKind::ToolResult);
            assert_eq!(pair[0].toolCallId, pair[1].toolCallId);
            assert!(!pair[1].incomplete);
        }
        assert_ne!(parts[1].toolCallId, parts[3].toolCallId);
        assert_eq!(parts[2].attributes["status"], "error");
        assert_eq!(parts[2].content.matches("test").count(), 1);
        assert_eq!(parts[4].content, "add a.rs\n");
        assert!(!serde_json::to_string(&parts).unwrap().contains("hidden"));
        assert!(stream.terminal_failure().is_none());
    }

    #[test]
    fn usage_excludes_history_duplicates_and_regressions() {
        let mut events = Events::default();
        let stream = SharedAiResponseStream::new();
        assert_eq!(events.context_tokens(), None);
        for (input, output, cached) in [(100, 20, 40), (100, 20, 40), (125, 26, 49), (100, 20, 40)] {
            events.apply("thread/tokenUsage/updated", &json!({"tokenUsage":{
                "total":{"inputTokens":input, "outputTokens":output, "cachedInputTokens":cached},
                "last":{"inputTokens":10, "outputTokens":2, "cachedInputTokens":4, "totalTokens":12},
                "modelContextWindow":100000
            }}), &stream).unwrap();
        }
        assert_eq!(events.usage(), (35, 8, 13));
        assert_eq!(events.context_tokens(), Some(12));
    }

    #[test]
    fn errors_and_split_credentials_stay_out_of_replay() {
        let mut events = Events::default();
        let stream = SharedAiResponseStream::new();
        for delta in ["token=", "value; password: string; sk-", " 是前缀"] {
            events.apply("item/agentMessage/delta", &json!({"itemId":"a", "delta":delta}), &stream).unwrap();
        }
        for delta in ["API_", "KEY=hidden"] {
            events.apply("item/commandExecution/outputDelta", &json!({"itemId":"c", "delta":delta}), &stream).unwrap();
        }
        events.apply("item/completed", &json!({"item":{"type":"commandExecution", "id":"c"}}), &stream).unwrap();
        let mut error = json!({"error":{"message":"hidden", "codexErrorInfo":"unauthorized"}, "willRetry":true});
        events.apply("error", &error, &stream).unwrap();
        error["willRetry"] = json!(false);
        assert_eq!(events.apply("error", &error, &stream).unwrap_err(), "Codex: authentication failed");
        let parts = stream.current_parts();
        assert!(!serde_json::to_string(&parts).unwrap().contains("hidden"));
        assert_eq!(parts[1].content, "token=value; password: string; sk- 是前缀");
        assert_eq!(parts[3].content, "[redacted]");
        assert!(stream.terminal_failure().is_none());
    }
}
