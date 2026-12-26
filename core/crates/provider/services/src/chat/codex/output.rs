use std::collections::HashSet;

use operit_model::AiResponseStream::{AiResponseEvent, AiResponseState};
use operit_model::MessagePart::{MessagePart, MessagePartKind};
use serde_json::{json, Value};
use tokio::sync::mpsc::Sender;

pub(super) struct Output {
    tx: Sender<String>,
    id: String,
    model: String,
    state: AiResponseState,
    custom: HashSet<String>,
    text: String,
    created: bool,
}

impl Output {
    pub(super) fn new(body: &Value, tx: Sender<String>) -> Self {
        let custom = body["tools"].as_array().into_iter().flatten()
            .filter(|tool| tool["type"] == "custom")
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect();
        Self {
            tx, id: uuid::Uuid::new_v4().simple().to_string(),
            model: body["model"].as_str().unwrap_or_default().to_owned(),
            state: AiResponseState::default(), custom, text: String::new(), created: false,
        }
    }

    pub(super) fn parts(&self) -> &[MessagePart] { self.state.parts() }

    fn send(&self, mut data: Value) -> Result<(), String> {
        let event = data["type"].as_str().ok_or("缺少响应事件类型")?.to_owned();
        if let Some(response) = data.get_mut("response") {
            response["id"] = json!(format!("resp_{}", self.id));
            response["object"] = json!("response");
            response["model"] = json!(self.model);
        }
        self.tx.try_send(format!("event: {event}\ndata: {data}\n\n"))
            .map_err(|_| "Codex 响应通道已关闭或已满".to_owned())
    }

    pub(super) fn push(&mut self, event: AiResponseEvent) -> Result<(), String> {
        self.state.apply(&event)?;
        if !self.created {
            self.send(json!({"type":"response.created", "response":{"status":"in_progress", "output":[]}}))?;
            self.created = true;
        }
        match event {
            AiResponseEvent::Text { kind: MessagePartKind::Markdown, text }
            | AiResponseEvent::TextDelta { kind: MessagePartKind::Markdown, text, .. } => self.delta(&text),
            AiResponseEvent::Part(part) if part.kind == MessagePartKind::Markdown => self.sync_text(),
            AiResponseEvent::Restore(_) => self.sync_text(),
            _ => Ok(()),
        }
    }

    fn sync_text(&mut self) -> Result<(), String> {
        let full: String = self.parts().iter().filter(|p| p.kind == MessagePartKind::Markdown)
            .map(|p| p.content.as_str()).collect();
        let tail = full.strip_prefix(&self.text).ok_or("供应商撤回了已经发送的文本，请重新生成")?;
        self.delta(tail)
    }

    fn delta(&mut self, delta: &str) -> Result<(), String> {
        if delta.is_empty() { return Ok(()); }
        let id = format!("msg_{}", self.id);
        if self.text.is_empty() {
            self.send(json!({"type":"response.output_item.added", "output_index":0,
                "item":{"type":"message", "role":"assistant", "id":id, "status":"in_progress", "content":[]}}))?;
        }
        self.send(json!({"type":"response.output_text.delta", "item_id":id,
            "output_index":0, "content_index":0, "delta":delta}))?;
        self.text.push_str(delta);
        Ok(())
    }

    pub(super) fn finish(mut self, input: i64, output: i64, cached: i64, reasoning: i64) -> Result<(), String> {
        self.sync_text()?;
        let mut items = Vec::new();
        if !self.text.is_empty() {
            items.push(json!({"type":"message", "id":format!("msg_{}", self.id), "role":"assistant",
                "status":"completed", "content":[{"type":"output_text", "text":self.text, "annotations":[]}]}));
        }
        // Don't expose a tool to Codex until all arguments and the provider's final status were validated.
        for part in self.parts().iter().filter(|part| part.kind == MessagePartKind::ToolCall) {
            if !part.isValidatedToolCall() { return Err("模型返回了不完整的工具调用".into()); }
            let name = part.toolName.as_deref().unwrap();
            let args = part.arguments.as_ref().unwrap();
            let id = format!("fc_{}_{}", self.id, items.len());
            let item = if self.custom.contains(name) {
                let raw = args.string("input").ok_or("自定义工具缺少 input 文本")?;
                json!({"type":"custom_tool_call", "id":id, "name":name, "call_id":part.toolCallId,
                    "input":raw, "status":"completed"})
            } else {
                json!({"type":"function_call", "id":id, "name":name, "call_id":part.toolCallId,
                    "arguments":args.to_provider().to_string(), "status":"completed"})
            };
            items.push(item);
        }
        if items.is_empty() { return Err("模型未返回可显示的文本或工具调用".into()); }
        for (index, item) in items.iter().enumerate() {
            if item["type"] != "message" {
                let mut added = item.clone();
                added["status"] = json!("in_progress");
                added[if item["type"] == "function_call" { "arguments" } else { "input" }] = json!("");
                self.send(json!({"type":"response.output_item.added", "output_index":index, "item":added}))?;
            }
            self.send(json!({"type":"response.output_item.done", "output_index":index, "item":item}))?;
        }
        self.send(json!({"type":"response.completed", "response":{
            "status":"completed", "output":items, "usage":{
                "input_tokens":input, "input_tokens_details":{"cached_tokens":cached},
                "output_tokens":output, "output_tokens_details":{"reasoning_tokens":reasoning},
                "total_tokens":input.saturating_add(output)
            }
        }}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use operit_model::MessagePartData::ToolCallArguments;

    #[test]
    fn delivers_text_once_and_raw_custom_input_without_reasoning() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let mut output = Output::new(&json!({"tools":[{"type":"custom","name":"apply_patch"}]}), tx);
        output.push(AiResponseEvent::thinking("private")).unwrap();
        output.push(AiResponseEvent::text("hello")).unwrap();
        let call = MessagePart::nativeToolCall("part-call".into(), "call-1".into(), "apply_patch".into(),
            ToolCallArguments::from_provider(json!({"input":"abc\ndef"})).unwrap());
        output.push(AiResponseEvent::Part(call)).unwrap();
        output.finish(2, 1, 0, 1).unwrap();
        let frames: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(frames[0].contains("response.created"));
        assert_eq!(frames.iter().filter(|f| f.contains("response.output_text.delta")).count(), 1);
        assert!(frames.iter().any(|f| f.contains("custom_tool_call") && f.contains(r#""input":"abc\ndef""#)));
        assert!(frames.iter().all(|f| !f.contains("private") && f.ends_with("\n\n")));
        assert!(frames.last().unwrap().contains("response.completed"));
        assert!(frames.last().unwrap().contains(r#""reasoning_tokens":1"#));
    }
}
