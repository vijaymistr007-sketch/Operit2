use std::collections::HashMap;

use operit_model::MessagePart::MessagePart;
use operit_model::MessagePartData::ToolCallArguments;
use operit_model::PromptTurn::{PromptTurn, PromptTurnKind};
use operit_model::ToolPrompt::{ToolParameterSchema, ToolPrompt};
use operit_util::ImagePoolManager::ImagePoolManager;
use operit_util::MediaLinkBuilder::MediaLinkBuilder;
use serde_json::{json, Value};

use crate::chat::llmprovider::ProviderResponse::prepare_history;

#[derive(Default)]
pub(super) struct Input {
    pub(super) history: Vec<PromptTurn>,
    pub(super) tools: Vec<ToolPrompt>,
    images: Vec<String>,
}

impl Drop for Input {
    fn drop(&mut self) {
        for id in &self.images {
            ImagePoolManager::remove_image(id);
        }
    }
}

pub(super) fn parse(body: &Value, tools_enabled: bool, vision: bool) -> Result<Input, String> {
    let mut input = Input::default();
    let choice = &body["tool_choice"];
    let forced = field(choice, "name");
    if tools_enabled && choice != "none" {
        input.tools = body["tools"].as_array().into_iter().flatten().filter_map(tool_prompt)
            .filter(|tool| forced.is_none_or(|name| name == tool.name)).collect();
    }
    if (choice == "required" || forced.is_some()) && input.tools.is_empty() {
        return Err("当前模型未启用本次请求所需的工具，请检查模型能力设置".into());
    }
    if let Some(text) = body["instructions"].as_str().filter(|s| !s.trim().is_empty()) {
        input.history.push(PromptTurn::new(PromptTurnKind::SYSTEM, text));
    }
    let mut pending = HashMap::new();
    let items = match &body["input"] {
        Value::String(_) => std::slice::from_ref(&body["input"]),
        Value::Array(items) => items.as_slice(),
        _ => return Err("Codex 输入必须是文本或消息列表".into()),
    };
    for item in items {
        let kind = item["type"].as_str().unwrap_or_default();
        match kind {
            "function_call" | "custom_tool_call" => {
                let (Some(id), Some(name)) = (field(item, "call_id"), field(item, "name")) else { continue };
                let Some(arguments) = call_arguments(item, kind) else { continue };
                pending.insert(id, name);
                input.push_part(PromptTurnKind::ASSISTANT, MessagePart::nativeToolCall(
                    format!("tool-{id}"), id.into(), name.into(), arguments,
                ));
            }
            "function_call_output" | "custom_tool_call_output" => {
                let Some(id) = field(item, "call_id") else { continue };
                let Some(name) = pending.remove(id) else { continue };
                let Some(output) = item.get("output") else { continue };
                let content = input.content(output, vision)?;
                let status = if item["status"] == "failed" { "error" } else { "success" };
                input.push_part(PromptTurnKind::TOOL_RESULT, MessagePart::toolResult(
                    format!("result-{id}"), 0, Some(id.into()), name.into(), status.into(), content,
                ));
            }
            "message" | "" => {
                if item["channel"] == "analysis" || item["phase"] == "analysis" { continue; }
                let role = match item["role"].as_str() {
                    Some("system" | "developer") => PromptTurnKind::SYSTEM,
                    Some("user") => PromptTurnKind::USER,
                    Some("assistant") => PromptTurnKind::ASSISTANT,
                    None if item.is_string() => PromptTurnKind::USER,
                    _ => continue,
                };
                if role != PromptTurnKind::ASSISTANT { pending.clear(); }
                let content = input.content(item.get("content").unwrap_or(item), vision)?;
                if !content.trim().is_empty() {
                    if let Some(previous) = input.history.last_mut().filter(|turn| {
                        role == PromptTurnKind::SYSTEM && turn.kind == PromptTurnKind::SYSTEM
                    }) {
                        previous.content.push_str("\n\n");
                        previous.content.push_str(&content);
                    } else {
                        input.history.push(PromptTurn::new(role, content));
                    }
                }
            }
            _ => continue,
        }
    }
    input.finish_history(tools_enabled);
    if !input.history.iter().any(|turn| turn.kind != PromptTurnKind::SYSTEM) {
        return Err("未收到可发送给模型的对话内容".into());
    }
    Ok(input)
}

impl Input {
    fn push_part(&mut self, kind: PromptTurnKind, mut part: MessagePart) {
        if let Some(turn) = self.history.last_mut().filter(|t| t.kind == kind && !t.parts.is_empty()) {
            part.sequence = turn.parts.len() as i32;
            turn.parts.push(part);
        } else {
            self.history.push(PromptTurn::from_parts(kind, vec![part]));
        }
    }

    fn finish_history(&mut self, tools_enabled: bool) {
        // Resumed or compacted histories can start or end in the middle of a tool batch.
        prepare_history(&mut self.history);
        self.history.retain_mut(|turn| {
            if turn.parts.is_empty() { return true; }
            turn.parts.retain(|part| !part.incomplete);
            if tools_enabled { return !turn.parts.is_empty(); }
            if turn.kind != PromptTurnKind::TOOL_RESULT { return false; }
            turn.kind = PromptTurnKind::USER;
            turn.content = turn.parts.drain(..).map(|part| {
                format!("[Tool result: {}]\n{}", part.toolName.unwrap_or_default(), part.content)
            }).collect::<Vec<_>>().join("\n");
            !turn.content.is_empty()
        });
    }

    fn content(&mut self, value: &Value, vision: bool) -> Result<String, String> {
        if let Some(text) = value.as_str() { return Ok(text.into()); }
        let mut pieces = Vec::new();
        for part in value.as_array().into_iter().flatten() {
            if part["channel"] == "analysis" { continue; }
            match part["type"].as_str() {
                Some("input_text" | "output_text" | "text") => {
                    if let Some(text) = part["text"].as_str() { pieces.push(text.to_owned()); }
                }
                Some("input_image" | "image_url") => {
                    let url = part["image_url"].as_str().or_else(|| part["image_url"]["url"].as_str());
                    let Some(uri) = url.filter(|url| vision && url.starts_with("data:image/")) else {
                        pieces.push("[Image unavailable]".into());
                        continue;
                    };
                    let (mime, _) = uri.trim_start_matches("data:").split_once(';')
                        .ok_or("图片数据地址无效")?;
                    let id = ImagePoolManager::add_image_from_base64(uri, mime, None);
                    if id == "error" { return Err("模型请求的图片数据无效".into()); }
                    pieces.push(MediaLinkBuilder::image(&id));
                    self.images.push(id);
                }
                _ => continue,
            }
        }
        Ok(pieces.join("\n"))
    }
}

fn field<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key)?.as_str().filter(|text| !text.trim().is_empty())
}

fn call_arguments(item: &Value, kind: &str) -> Option<ToolCallArguments> {
    let arguments = if kind == "custom_tool_call" {
        json!({"input": item["input"].as_str()?})
    } else {
        match &item["arguments"] {
            Value::String(text) => serde_json::from_str(text).ok()?,
            value => value.clone(),
        }
    };
    ToolCallArguments::from_provider(arguments).ok()
}

fn tool_prompt(tool: &Value) -> Option<ToolPrompt> {
    let function = match tool["type"].as_str()? {
        "function" => tool.get("function").unwrap_or(tool),
        "custom" => tool,
        _ => return None,
    };
    let name = field(function, "name")?;
    let mut prompt = ToolPrompt::new(name.into(), function["description"].as_str().unwrap_or_default().into());
    let schema = if tool["type"] == "custom" {
        json!({
            "type": "object", "additionalProperties": false, "required": ["input"],
            "properties": {"input": {"type": "string", "description": "Complete raw tool input, including newlines."}}
        })
    } else if let Some(schema) = function.get("parameters").filter(|value| value.is_object()) {
        schema.clone()
    } else {
        json!({"type": "object", "properties": {}})
    };
    prompt.parameters = schema.to_string();
    let required = schema["required"].as_array();
    let mut parameters = Vec::new();
    for (name, property) in schema["properties"].as_object().into_iter().flatten() {
        let mut description = property["description"].as_str().unwrap_or_default().to_owned();
        if let Some(items) = property.get("items") {
            description.push_str(&format!("\nArray items: {items}"));
        }
        parameters.push(ToolParameterSchema {
            name: name.clone(),
            r#type: parameter_type(property).unwrap_or("string").into(),
            description,
            required: required.is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(name.as_str()))),
            default: property.get("default").map(|value| match value {
                Value::String(text) => text.clone(),
                _ => value.to_string(),
            }),
        });
    }
    prompt.parametersStructured = Some(parameters);
    Some(prompt)
}

fn parameter_type(schema: &Value) -> Option<&str> {
    let types = &schema["type"];
    types.as_str().into_iter().chain(types.as_array().into_iter().flatten().filter_map(Value::as_str))
        .find(|kind| matches!(*kind, "string" | "boolean" | "integer" | "number" | "array" | "object"))
        .or_else(|| schema["anyOf"].as_array()?.iter().find_map(parameter_type))
        .or_else(|| schema.get("items").map(|_| "array"))
        .or_else(|| schema.get("properties").map(|_| "object"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::llmprovider::ProviderResponse::validate_history;
    use crate::chat::llmprovider::StructuredToolCallBridge::StructuredToolCallBridge;

    #[test]
    fn visible_messages_only_and_plain_chat() {
        let body = json!({"instructions":"rules", "tools":[{"type":"function","name":"run"}], "input":[
            {"role":"developer","content":[{"type":"input_text","text":"context"}]},
            {"role":"user","content":"question"},
            {"type":"reasoning","summary":[{"text":"hidden"}],"encrypted_content":"opaque"},
            {"type":"message","role":"assistant","content":[{"type":"reasoning_text","text":"hidden"},
                {"type":"output_text","text":"answer"}]},
            {"role":"user","content":"next"}
        ]});
        let input = parse(&body, false, false).unwrap();
        assert!(input.tools.is_empty());
        assert_eq!(input.history.iter().map(|t| (t.role(), t.content.as_str())).collect::<Vec<_>>(), [
            ("system", "rules\n\ncontext"), ("user", "question"), ("assistant", "answer"), ("user", "next"),
        ]);
        assert_eq!(parse(&json!({"input":"hello"}), false, false).unwrap().history[0].content, "hello");
    }

    #[test]
    fn restricts_tool_choice_to_the_requested_function() {
        let body = json!({"input":"test", "tool_choice":{"type":"function", "name":"second"},
            "tools":[{"type":"function","name":"first"},{"type":"function","name":"second"}]});
        let parsed = parse(&body, true, false).unwrap();
        assert_eq!(parsed.tools.len(), 1);
        assert_eq!(parsed.tools[0].name, "second");
        assert!(parse(&body, false, false).is_err());
    }

    #[test]
    fn parallel_calls_pair_by_identity_and_retain_schema() {
        let body = json!({"tools":[
            {"type":"function","name":"run","parameters":{"type":"object","properties":{
                "args":{"type":["null","array"],"items":{"type":"string"}},"limit":{"type":"integer","default":3}
            },"required":["args"]}},
            {"type":"custom","name":"apply_patch"}
        ],"input":[
            {"type":"function_call_output","call_id":"old","output":"orphan"},
            {"type":"function_call","call_id":"a","name":"run","arguments":"{\"args\":[\"a\"]}"},
            {"type":"custom_tool_call","call_id":"b","name":"apply_patch","input":"line 1\nline 2"},
            {"type":"custom_tool_call_output","call_id":"b","output":"ok"},
            {"type":"function_call_output","call_id":"a","output":[{"type":"input_text","text":"done"}]},
            {"type":"function_call","call_id":"c","name":"run","arguments":{}}
        ]});
        let input = parse(&body, true, false).unwrap();
        validate_history(&input.history).unwrap();
        let messages = StructuredToolCallBridge::buildMessagesValueForProvider(&input.history, false, true);
        assert_eq!(messages.as_array().unwrap().len(), 3);
        assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[1]["tool_call_id"], "b");
        assert_eq!(messages[2]["content"], "done");
        assert_eq!(input.history[0].parts[0].arguments.as_ref().unwrap().to_provider(), json!({"args":["a"]}));
        assert_eq!(input.history[0].parts[1].arguments.as_ref().unwrap().string("input"), Some("line 1\nline 2"));
        assert_eq!(serde_json::from_str::<Value>(&input.tools[0].parameters).unwrap(), body["tools"][0]["parameters"]);
        let tools = StructuredToolCallBridge::buildToolsArray(Some(&input.tools));
        assert_eq!(tools[0]["function"]["parameters"]["properties"]["args"]["items"]["type"], "string");
        let params = input.tools[0].parametersStructured.as_ref().unwrap();
        assert!(params.iter().any(|p| p.name == "args" && p.required && p.r#type == "array"));
        assert!(params.iter().any(|p| p.name == "limit" && !p.required && p.default.as_deref() == Some("3")));
        assert_eq!(input.tools[1].parametersStructured.as_ref().unwrap()[0].name, "input");
        let plain = parse(&body, false, false).unwrap();
        assert!(plain.tools.is_empty() && plain.history.iter().all(|turn| turn.parts.is_empty()));
        assert!(plain.history[0].content.contains("done"));
    }

    #[test]
    fn request_owns_images_after_history_is_taken() {
        let body = json!({"input":[{"role":"user","content":[{"type":"input_image","image_url":
            "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DQAAAEgQGALFXOsAAAAABJRU5ErkJggg=="
        }]}]});
        assert!(parse(&body, false, false).unwrap().images.is_empty());
        let mut input = parse(&body, false, true).unwrap();
        let history = std::mem::take(&mut input.history);
        let id = input.images[0].clone();
        assert_eq!(history[0].content, MediaLinkBuilder::image(&id));
        assert!(ImagePoolManager::get_image(&id).is_some());
        drop(input);
        assert!(ImagePoolManager::get_image(&id).is_none());
    }
}
