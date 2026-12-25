use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use operit_model::MessagePart::MessagePart;
use operit_model::ToolPrompt::ToolPrompt;
use operit_tools::tools::AIToolHandler::AIToolHandler;
use operit_tools::tools::ToolPermissionSystem::AiPermissionMode;
use operit_tools::ToolExecutionManager::{
    AITool, RouteChangeIntent, ToolExecutionManager, ToolParameter, ToolRuntimeContext,
};
use operit_util::MediaLinkBuilder::MediaLinkBuilder;
use operit_util::MediaPoolManager::MediaPoolManager;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::chat::llmprovider::AIService::{AiResponseEvent, SharedAiResponseStream};
use crate::chat::llmprovider::MediaLinkParser::MediaLinkParser;
use crate::chat::llmprovider::ProviderResponse::native_tool_call;
use crate::chat::llmprovider::StructuredToolCallBridge::StructuredToolCallBridge;

pub(super) fn policies(mode: &AiPermissionMode) -> Value {
    // A failed PRoot sandbox must not promote a restricted turn to full access.
    let (approval, sandbox) = match mode {
        AiPermissionMode::Disabled | AiPermissionMode::ReadOnly => ("never", "read-only"),
        AiPermissionMode::WorkspaceWrite => ("untrusted", "workspace-write"),
        AiPermissionMode::Full => ("on-request", "danger-full-access"),
    };
    json!({"approvalPolicy": approval, "sandbox": sandbox})
}

pub(super) struct Tools {
    definitions: Value,
    names: HashMap<String, String>,
    calls: Mutex<HashSet<String>>,
    route_change: Mutex<Option<RouteChangeIntent>>,
}

fn wire_name(name: &str) -> String {
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if name.len() <= 57 && name.chars().all(valid) {
        return format!("operit_{name}");
    }
    let stem: String = name.chars().take(40).map(|c| if valid(c) { c } else { '_' }).collect();
    let digest = format!("{:x}", Sha256::digest(name.as_bytes()));
    format!("operit-{stem}-{}", &digest[..16])
}

fn text<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

impl Tools {
    pub(super) fn new(prompts: &[ToolPrompt]) -> Self {
        let mut names = HashMap::new();
        let mut definitions = Vec::new();
        let schemas = StructuredToolCallBridge::buildToolsArray(Some(prompts));
        for (prompt, schema) in prompts.iter().zip(schemas.as_array().expect("tool schema array")) {
            if prompt.name.trim().is_empty() || prompt.name.trim() != prompt.name {
                continue;
            }
            let name = wire_name(&prompt.name);
            if names.contains_key(&name) {
                continue;
            }
            let function = &schema["function"];
            let mut description = format!("Operit {}: {}", prompt.name, function["description"].as_str().unwrap_or_default());
            let mut input = function["parameters"].clone();
            if prompt.parametersStructured.is_none() && !prompt.parameters.is_empty() {
                match serde_json::from_str::<Value>(&prompt.parameters) {
                    Ok(schema) if schema["type"] == "object" => input = schema,
                    _ => description.push_str(&format!("\n{}", prompt.parameters)),
                }
            }
            if !prompt.notes.is_empty() {
                description.push('\n');
                description.push_str(&prompt.notes);
            }
            definitions.push(json!({
                "type": "function", "name": name, "description": description, "inputSchema": input,
            }));
            names.insert(name, prompt.name.clone());
        }
        Self {
            definitions: Value::Array(definitions),
            names,
            calls: Mutex::default(),
            route_change: Mutex::default(),
        }
    }

    pub(super) fn take_route_change(&self) -> Option<RouteChangeIntent> {
        self.route_change.lock().expect("Codex route change mutex poisoned").take()
    }

    pub(super) fn definitions(&self) -> Value {
        self.definitions.clone()
    }

    pub(super) async fn handle(
        &self,
        method: &str,
        params: &Value,
        handler: &AIToolHandler,
        context: &ToolRuntimeContext,
        stream: &SharedAiResponseStream,
    ) -> Result<Value, String> {
        match method {
            "item/tool/call" => self.call(params, handler, context, stream).await,
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                Ok(approval(method, params, handler, context).await)
            }
            "item/permissions/requestApproval" => Ok(json!({"permissions": {}, "scope": "turn"})),
            _ => Err(format!("Unsupported Codex server request: {method}")),
        }
    }

    fn call_part(&self, params: &Value) -> Result<MessagePart, String> {
        if !params["namespace"].is_null() || text(params, "threadId").is_none() || text(params, "turnId").is_none() {
            return Err("Invalid Codex tool scope".into());
        }
        let id = text(params, "callId").ok_or("Missing Codex callId")?;
        let name = text(params, "tool").and_then(|key| self.names.get(key)).ok_or("Unknown Codex tool")?;
        let event = native_tool_call(id, name, params["arguments"].clone()).map_err(|error| error.to_string())?;
        let AiResponseEvent::Part(part) = event else { return Err("Invalid Codex tool call".into()) };
        if !self.calls.lock().map_err(|_| "Codex call registry unavailable")?.insert(id.to_string()) {
            return Err("Duplicate Codex callId".into());
        }
        Ok(part)
    }

    async fn call(
        &self,
        params: &Value,
        handler: &AIToolHandler,
        context: &ToolRuntimeContext,
        stream: &SharedAiResponseStream,
    ) -> Result<Value, String> {
        context.validateExecutionContext()?;
        let part = self.call_part(params)?;
        let mut calls = ToolExecutionManager::invocationsFromParts(std::slice::from_ref(&part))?;
        let call = &mut calls[0];
        if call.tool.name == "read_file" {
            call.tool.parameters.retain(|p| !matches!(p.name.as_str(), "direct_image" | "direct_audio" | "direct_video" | "intent"));
            call.tool.parameters.push(ToolParameter { name: "direct_image".into(), value: "true".into() });
        }
        if !stream.try_emit(AiResponseEvent::Part(part)) {
            return Err("Codex tool stream closed".into());
        }
        let mut pending = PendingCall {
            stream, id: call.callId.clone(), name: call.tool.name.clone(), completed: false,
        };
        let batch = ToolExecutionManager::executeInvocations(
            &calls, handler, context.callerName.clone(), context.callerChatId.clone(),
            context.callerParticipantId.clone(), context.workspacePath.clone(), context.workspaceFolders.clone(),
            context.extensionOwner.clone(), context.executionData.clone(),
        ).await;
        let result = match batch {
            Ok(batch) => {
                if let Some(intent) = batch.routeChangeIntent {
                    *self.route_change.lock().expect("Codex route change mutex poisoned") = Some(intent);
                }
                batch.parts.into_iter().next().ok_or("Missing Operit tool result")?
            }
            Err(error) => {
                pending.failure("error", error.clone());
                return Err(error);
            }
        };
        let response = tool_response(&result);
        pending.completed = stream.try_emit(AiResponseEvent::Part(result));
        if !pending.completed {
            return Err("Codex tool stream closed".into());
        }
        Ok(response)
    }
}

// Cancellation can drop the future while the approval UI is still open.
struct PendingCall<'a> {
    stream: &'a SharedAiResponseStream,
    id: String,
    name: String,
    completed: bool,
}

impl PendingCall<'_> {
    fn failure(&mut self, status: &str, message: String) {
        self.completed = true;
        self.stream.emit(AiResponseEvent::Part(MessagePart::toolResult(
            format!("result-{}", self.id), 0, Some(self.id.clone()), self.name.clone(), status.into(), message,
        )));
    }
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.failure("interrupted", "Codex tool execution interrupted; outcome unknown.".into());
        }
    }
}

fn tool_response(result: &MessagePart) -> Value {
    let success = result.attributes.get("status").is_some_and(|s| s == "success");
    let content = result.attributes.get("model_content").unwrap_or(&result.content);
    let images = if success { MediaLinkParser::extract_image_links(content) } else { Vec::new() };
    let mut text = if images.is_empty() { content.clone() } else {
        MediaLinkParser::replace_image_links(content, |id| {
            if images.iter().any(|image| image.id == id) { String::new() } else { "[Image unavailable]".into() }
        })
    };
    let mut items = Vec::new();
    for image in images {
        items.push(json!({
            "type": "inputImage", "imageUrl": format!("data:{};base64,{}", image.mime_type, image.base64_data),
        }));
    }
    if success && text.contains("<link") {
        for tag in MediaLinkParser::extract_media_link_tags(&text) {
            if tag.link_type != "audio" { continue; }
            if let Some(audio) = MediaPoolManager::get_media(&tag.id).filter(|m| m.mime_type.starts_with("audio/")) {
                text = text.replace(&MediaLinkBuilder::audio(&tag.id), "");
                items.push(json!({
                    "type": "inputAudio", "audioUrl": format!("data:{};base64,{}", audio.mime_type, audio.base64),
                }));
            }
        }
    }
    if !text.trim().is_empty() || items.is_empty() {
        items.insert(0, json!({"type": "inputText", "text": text}));
    }
    let mut response = json!({"success": success});
    response["contentItems"] = Value::Array(items);
    response
}

fn approval_tool(method: &str, params: &Value) -> Option<AITool> {
    text(params, "threadId")?;
    text(params, "turnId")?;
    text(params, "itemId")?;
    let offered = &params["availableDecisions"];
    if !offered.is_null() && !offered.as_array()?.iter().any(|v| v == "accept") {
        return None;
    }
    let action = match method {
        "item/commandExecution/requestApproval" => {
            text(params, "command")?;
            "command"
        }
        "item/fileChange/requestApproval" => {
            if text(params, "grantRoot").is_none() {
                let changes = params["changes"].as_array()?;
                if changes.is_empty() || !changes.iter().all(|change| text(change, "path").is_some()) {
                    return None;
                }
            }
            "file_change"
        }
        _ => return None,
    };
    let parameters = [
        "command", "cwd", "kind", "environmentId", "changes", "grantRoot", "reason",
        "additionalPermissions", "networkApprovalContext", "itemId", "approvalId",
    ].into_iter().filter_map(|key| {
        let value = params.get(key).filter(|v| !v.is_null())?;
        Some(ToolParameter { name: key.into(), value: match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        } })
    }).collect();
    // Operit caches ALLOW_SESSION by tool name alone. Never share a grant with another request or retry.
    Some(AITool { name: format!("codex_{action}_{}", uuid::Uuid::new_v4().simple()), parameters })
}

async fn approval(method: &str, params: &Value, handler: &AIToolHandler, context: &ToolRuntimeContext) -> Value {
    let permissions = handler.getToolPermissionSystem();
    let mode_allows = || matches!(permissions.getAiPermissionMode(),
        Ok(AiPermissionMode::WorkspaceWrite | AiPermissionMode::Full));
    let allowed = match approval_tool(method, params) {
        Some(tool) if context.validateExecutionContext().is_ok() && context.callerChatId.is_some() && mode_allows() => {
            permissions.checkSandboxEscapeApprovalAsync(&tool, context.callerChatId.clone())
                .await.unwrap_or(false) && mode_allows()
        }
        _ => false,
    };
    let decision = if allowed {
        "accept"
    } else if params["availableDecisions"].as_array().is_some_and(|choices| {
        !choices.iter().any(|v| v == "decline") && choices.iter().any(|v| v == "cancel")
    }) {
        "cancel"
    } else {
        "decline"
    };
    json!({"decision": decision})
}

#[cfg(test)]
mod tests {
    use super::*;
    use operit_model::ToolPrompt::ToolParameterSchema;
    use operit_util::ImagePoolManager::ImagePoolManager;

    #[test]
    fn registers_stable_distinct_names_and_preserves_typed_calls() {
        let mut prompt = ToolPrompt::new("pkg:lookup".into(), "Lookup".into());
        prompt.parametersStructured = Some(vec![ToolParameterSchema {
            name: "params".into(), r#type: "object".into(), description: "Options".into(),
            required: true, default: None,
        }]);
        let other = ToolPrompt::new("pkg.lookup".into(), "Lookup".into());
        let tools = Tools::new(&[prompt.clone(), other, prompt]);
        let specs = tools.definitions();
        assert_eq!(specs.as_array().unwrap().len(), 2);
        assert_ne!(specs[0]["name"], specs[1]["name"]);
        assert_eq!(specs[0]["type"], "function");
        assert_eq!(specs[0]["inputSchema"]["properties"]["params"]["type"], "object");
        assert_eq!(specs[0]["inputSchema"]["required"], json!(["params"]));
        let long = wire_name(&"工具".repeat(100));
        assert!(long.len() <= 64 && long.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        let mut request = json!({
            "threadId": "thread", "turnId": "turn", "callId": "c", "tool": specs[0]["name"],
            "arguments": {"params": {"on": true, "ids": [1, 2]}},
        });
        let part = tools.call_part(&request).unwrap();
        assert_eq!(part.toolName.as_deref(), Some("pkg:lookup"));
        assert_eq!(part.arguments.unwrap().to_provider(), request["arguments"]);
        assert!(tools.call_part(&request).is_err());
        request["callId"] = json!("other");
        request["namespace"] = json!("foreign");
        assert!(tools.call_part(&request).is_err());
        request["namespace"] = Value::Null;
        request["tool"] = json!("pkg:lookup");
        assert!(tools.call_part(&request).is_err());
    }

    #[test]
    fn model_projection_and_media_do_not_replace_ui_content() {
        let id = ImagePoolManager::add_image_from_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DQAAAEgQGALFXOsAAAAABJRU5ErkJggg==",
            "image/png", None,
        );
        assert_ne!(id, "error");
        let mut part = MessagePart::toolResult(
            "result-c".into(), 0, Some("c".into()), "read_file".into(), "success".into(), "display".into(),
        );
        part.attributes.insert("model_content".into(), format!("model{}", MediaLinkBuilder::image(&id)));
        let response = tool_response(&part);
        ImagePoolManager::remove_image(&id);
        assert_eq!(part.content, "display");
        assert_eq!(response["success"], true);
        assert_eq!(response["contentItems"][0], json!({"type": "inputText", "text": "model"}));
        assert_eq!(response["contentItems"][1]["type"], "inputImage");
        assert!(response["contentItems"][1]["imageUrl"].as_str().unwrap().starts_with("data:image/"));
    }

    #[test]
    fn dropped_call_has_one_matching_unsuccessful_result() {
        let stream = SharedAiResponseStream::new();
        stream.emit(native_tool_call("c", "write_file", json!({})).unwrap());
        drop(PendingCall { stream: &stream, id: "c".into(), name: "write_file".into(), completed: false });
        let parts = stream.current_parts();
        let pair: Vec<_> = parts.iter().filter(|part| part.toolCallId.as_deref() == Some("c")).collect();
        assert_eq!(pair.len(), 2);
        assert_eq!(pair[1].attributes["status"], "interrupted");
        assert_eq!(tool_response(pair[1])["success"], false);
    }

    #[test]
    fn approval_requires_one_shot_decision_and_never_reuses_grants() {
        let method = "item/commandExecution/requestApproval";
        let mut params = json!({
            "threadId": "thread", "turnId": "turn", "itemId": "item", "startedAtMs": 1,
            "command": "pwd", "cwd": "/work", "availableDecisions": ["acceptForSession", "decline"],
        });
        assert!(approval_tool(method, &params).is_none());
        params["availableDecisions"] = json!(["accept", "decline"]);
        let tool = approval_tool(method, &params).unwrap();
        assert_ne!(tool.name, approval_tool(method, &params).unwrap().name);
        assert!(tool.parameters.iter().any(|p| p.name == "command" && p.value == "pwd"));
        params["command"] = Value::Null;
        assert!(approval_tool(method, &params).is_none());
        assert!(approval_tool("item/fileChange/requestApproval", &params).is_none());
        params["changes"] = json!([{"path": "/work/a", "diff": "-old\n+new"}]);
        assert!(approval_tool("item/fileChange/requestApproval", &params).is_some());
        params["grantRoot"] = json!("/work");
        let file = approval_tool("item/fileChange/requestApproval", &params).unwrap();
        assert!(file.parameters.iter().any(|p| p.name == "grantRoot" && p.value == "/work"));
    }

    #[test]
    fn full_access_requires_explicit_full_mode() {
        for mode in [AiPermissionMode::Disabled, AiPermissionMode::ReadOnly] {
            assert_eq!(policies(&mode), json!({"approvalPolicy": "never", "sandbox": "read-only"}));
        }
        assert_eq!(policies(&AiPermissionMode::WorkspaceWrite),
            json!({"approvalPolicy": "untrusted", "sandbox": "workspace-write"}));
        assert_eq!(policies(&AiPermissionMode::Full),
            json!({"approvalPolicy": "on-request", "sandbox": "danger-full-access"}));
    }
}
