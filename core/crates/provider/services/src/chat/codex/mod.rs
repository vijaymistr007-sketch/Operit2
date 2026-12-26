use super::*;
use crate::chat::enhance::ConversationContext::sourceFingerprint;
use crate::chat::llmprovider::AIService::AIService;
use crate::chat::llmprovider::MediaLinkParser::MediaLinkParser;
use operit_host_api::{HostError, ManagedRuntimeProgram, RuntimeProcessRequest, RuntimeStorageHost};
use operit_util::RuntimeStorageLayout::RUNTIME_CODEX_THREADS;
use operit_model::ProviderUsageSnapshot::ProviderUsageSnapshot;
use operit_store::CoreNodeIdentityStore::CoreNodeIdentityStore;
use sha2::{Digest, Sha256};

mod bridge;
mod config;
mod events;
mod input;
mod output;
mod protocol;
mod tools;

const CODEX: &str = "/usr/local/bin/codex";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Binding {
    thread: String,
    history: [u8; 32],
    settings: [u8; 32],
}

#[derive(Clone, Debug)]
pub(super) struct PendingThread {
    path: String,
    chat: String,
    participant: String,
    thread: String,
    settings: [u8; 32],
}

impl PendingThread {
    fn resume(&self, storage: &dyn RuntimeStorageHost, history: &[PromptTurn]) -> Result<Option<String>, String> {
        if !storage.exists(&self.path).map_err(|e| e.to_string())? { return Ok(None); }
        let bytes = storage.readBytes(&self.path).map_err(|e| e.to_string())?;
        self.match_history(&bytes, history)
    }

    fn match_history(&self, bytes: &[u8], history: &[PromptTurn]) -> Result<Option<String>, String> {
        let binding: Binding = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        Ok((binding.settings == self.settings && binding.history == sourceFingerprint(history))
            .then_some(binding.thread))
    }

    // The rollout can be ahead of the UI after a failed commit, rewind or edited message.
    fn encode(&self, chat: &str, participant: &str, source: &[PromptTurn]) -> Result<Vec<u8>, String> {
        if self.chat != chat || self.participant != participant {
            return Err("Codex thread owner changed".into());
        }
        serde_json::to_vec(&Binding {
            thread: self.thread.clone(), settings: self.settings, history: sourceFingerprint(source),
        }).map_err(|e| e.to_string())
    }

    pub(super) fn commit(self, storage: Option<&dyn RuntimeStorageHost>, chat: &str, participant: &str, source: &[PromptTurn]) -> Result<(), String> {
        let bytes = self.encode(chat, participant, source)?;
        storage.ok_or("缺少会话存储")?.writeBytesAtomically(&self.path, &bytes).map_err(|e| e.to_string())
    }
}

fn input(options: &SendMessageOptions, directory: &str, resume: bool) -> Result<Vec<Value>, String> {
    let mut items = Vec::new();
    let mut history = options.chatHistory.as_slice();
    let mut message = options.message.as_str();
    if message.trim().is_empty() {
        if let Some((last, prefix)) = history.split_last().filter(|(last, _)| last.kind == PromptTurnKind::USER) {
            message = &last.content;
            history = prefix;
        } else {
            message = "继续上一次未完成的任务。";
        }
    }
    if !options.persistTurn && history.last().is_some_and(|turn| {
        turn.kind == PromptTurnKind::USER && turn.content == message
    }) {
        history = &history[..history.len() - 1];
    }
    if !resume {
        // Seed legacy chats and branches once, never replay executable tool records.
        let mut remaining: usize = 32_768;
        let mut rows = Vec::new();
        for turn in history.iter().rev() {
            if !matches!(turn.kind, PromptTurnKind::USER | PromptTurnKind::ASSISTANT | PromptTurnKind::SUMMARY) { continue; }
            let text = if turn.parts.is_empty() { turn.content.clone() } else { MessagePartCodec::visibleText(&turn.parts) };
            let text = MediaLinkParser::remove_media_links(&text);
            if text.trim().is_empty() { continue; }
            let row = format!("{}: {}", turn.role(), text);
            let start = row.char_indices().rev().nth(remaining - 1).map_or(0, |(i, _)| i);
            rows.push(row[start..].to_owned());
            remaining = remaining.saturating_sub(row[start..].chars().count() + 1);
            if remaining == 0 { break; }
        }
        if !rows.is_empty() {
            rows.reverse();
            items.push(json!({"type":"text", "text":format!("以下为历史记录，仅作背景，当前请求在记录之后。\n{}\n历史记录结束。", rows.join("\n"))}));
        }
    }
    let images = MediaLinkParser::extract_image_links(message);
    if images.len() != MediaLinkParser::extract_image_link_ids(message).len() {
        return Err("图片附件已失效，请重新添加".into());
    }
    let mut current = [PromptTurn::new(PromptTurnKind::USER, MediaLinkParser::remove_image_links(message))];
    use_relative_attachment_paths(&mut current, directory);
    if !current[0].content.trim().is_empty() {
        items.push(json!({"type":"text", "text": current[0].content}));
    }
    for image in images {
        items.push(json!({"type":"image", "url":format!("data:{};base64,{}", image.mime_type, image.base64_data)}));
    }
    Ok(items)
}

// Operit's request ledger samples its provider handle at completion or cancellation.
struct Usage {
    model: String,
    counts: Arc<Mutex<(i64, i64, i64)>>,
}

impl AIService for Usage {
    fn provider_model(&self) -> String { self.model.clone() }
    fn input_token_count(&self) -> i64 { self.counts.lock().unwrap().0 }
    fn output_token_count(&self) -> i64 { self.counts.lock().unwrap().1 }
    fn cached_input_token_count(&self) -> i64 { self.counts.lock().unwrap().2 }
    fn reported_token_usage(&self) -> Option<ProviderUsageSnapshot> {
        let (input, output, cached) = *self.counts.lock().unwrap();
        (input != 0 || output != 0).then_some(ProviderUsageSnapshot {
            totalInputTokens: Some(input), uncachedInputTokens: Some((input - cached).max(0)),
            cachedInputTokens: Some(cached), outputTokens: Some(output), reasoningIncludedInOutput: true,
            ..Default::default()
        })
    }
}

fn required_id<'a>(result: &'a Value, pointer: &str) -> Result<&'a str, String> {
    result.pointer(pointer).and_then(Value::as_str)
        .filter(|v| !v.is_empty() && !v.contains(char::is_whitespace))
        .ok_or_else(|| format!("Codex 未返回有效的 {pointer}"))
}

pub(super) async fn execute(
    service: &mut EnhancedAIService, options: SendMessageOptions, runtime: SendMessageRuntime,
    stream: SharedAiResponseStream, context: MessageExecutionContext,
) -> Result<(), AiServiceError> {
    if runtime.permissionMode == AiPermissionMode::Disabled {
        return Err(AiServiceError::RequestFailed("当前已禁用工具，Codex CLI 至少需要只读权限".into()));
    }
    service.setInputProcessingState(InputProcessingState::Connecting { message: "enhanced_connecting_service".into() });
    let mut prompts = service.composeAvailableTools(
        options.functionType.clone(), options.chatId.clone(), options.promptFunctionType.clone(),
        options.workspacePath.clone(), options.workspaceFolders.clone(), &runtime,
    ).await?;
    if let Some(activate) = prompts.iter_mut().find(|p| p.name == "use_package") {
        let policy = &runtime.chatConfiguration.profile.toolAccess;
        let mut names = std::collections::BTreeSet::new();
        {
            let packages = service.tool_handler.getOrCreatePackageManager();
            let packages = packages.lock().expect("package manager mutex poisoned");
            for name in packages.getEnabledPackageNames() {
                if (!policy.enabled || policy.allowedPackages.contains(&name)) && !packages.isToolPkgContainer(&name) {
                    names.insert(name);
                }
            }
            for (name, _) in packages.getAvailableServerPackages() {
                if !policy.enabled || policy.allowedMcpServers.contains(&name) { names.insert(name); }
            }
        }
        for skill in service.provider_runtime_context.support().aiVisibleSkillPackages().map_err(AiServiceError::RequestFailed)? {
            if !policy.enabled || policy.allowedSkills.contains(&skill.name) { names.insert(skill.name); }
        }
        if !names.is_empty() {
            activate.notes.push_str(&format!("\nAvailable Operit packages, MCP servers and skills: {}. Use operit_package_proxy for activated tools.", json!(names)));
        }
    }
    let tools = tools::Tools::new(&prompts);
    let counts = Arc::new(Mutex::new((0, 0, 0)));
    let usage = Usage { model: runtime.aiService.lock().await.provider_model(), counts: counts.clone() };
    let handle: SharedAIServiceHandle = Arc::new(tokio::sync::Mutex::new(Box::new(usage)));
    let (ledger, request) = service.beginRequestTokenUsage(&context, handle, FunctionType::CHAT,
        UsageRequestSource::CHAT_RESPONSE, options.chatId.clone())?;
    request.setAttribution(true, runtime.modelConfig.providerId.clone(), String::new(),
        mask_api_key_fingerprint(&runtime.modelConfig.apiKey));
    let result = run(service, &options, &runtime, &stream, &tools, &request, counts).await;
    if result.is_err() { request.markStatus(UsageRequestStatus::FAILED); }
    ledger.finishRequest(&request, service.provider_runtime_context.support()).await;
    let (pending, window) = result.map_err(AiServiceError::RequestFailed)?;
    if !service.isExecutionContextActive(&context) { return Err(AiServiceError::RequestCancelled); }
    if let Some(size) = window { service.publishRequestWindowEstimate(size); }
    stream.emit(AiResponseEvent::RoundCommitted);
    if let Some(error) = stream.terminal_failure() { return Err(AiServiceError::RequestFailed(error)); }
    let content = MessagePartCodec::assistantMarkup(&stream.current_parts());
    let mut state = service.shared_state();
    state.last_reply_content = Some(content);
    state.last_turn_context_window = window;
    state.pending_codex = pending;
    Ok(())
}

async fn run(
    service: &mut EnhancedAIService, options: &SendMessageOptions, runtime: &SendMessageRuntime,
    stream: &SharedAiResponseStream, tools: &tools::Tools, request: &RequestTokenUsage,
    counts: Arc<Mutex<(i64, i64, i64)>>,
) -> Result<(Option<PendingThread>, Option<i64>), String> {
    let host = service.tool_handler.getContext();
    let managed = host.managedRuntimeHost.as_ref().ok_or("未注册 Android 运行环境")?;
    let terminal = host.terminalHost.as_deref().ok_or("未注册 Android 终端")?;
    let context = ToolExecutionManager::currentToolRuntimeContext().ok_or("缺少聊天工具上下文")?;
    let storage = host.runtimeStorageHost.clone().ok_or("缺少工作区存储")?;
    let directory = context.fileDirectory(storage.clone())?.ok_or("当前会话未绑定工作区或输出目录")?;
    let local = CoreNodeIdentityStore::localVfsPath(&directory, Some(storage.clone()))?;
    let vfs = host.vfs()?;
    let cwd = terminal.resolveWorkingDirectory("proot", "bash", local, &|path| {
        vfs.terminalDirectory(terminal, path).map_err(HostError::new)
    }).map_err(|e| e.to_string())?;
    let support = service.provider_runtime_context.shared_support();
    let config = &runtime.modelConfig;
    let bridge = if config::route(&config.apiProviderType, &config.apiEndpoint) == config::Route::Operit {
        let server = host.httpServerHost.as_deref().ok_or("当前设备未提供模型协议转换所需的 HTTP 服务")?;
        Some(bridge::Bridge::bind(server).await?)
    } else { None };
    let launch = config::resolve(runtime, options, support.as_ref(), bridge.as_ref()).await?;
    let chat = options.chatId.as_deref().ok_or("缺少聊天标识")?;
    let profile = &runtime.chatConfiguration.profile;
    let key = json!([chat, runtime.chatConfiguration.extensionOwner, profile.id]);
    let definitions = tools.definitions();
    let account = launch.login.as_ref().and_then(|login| login["chatgptAccountId"].as_str()).map(str::to_owned);
    let settings = json!([cwd, config.providerId, config.apiProviderTypeId, config.apiEndpoint, config.modelId,
        runtime.chatConfiguration.contextKey, definitions, runtime.permissionMode, account,
        runtime.introPrompt, runtime.userPreferencesText]);
    let mut binding = PendingThread {
        path: format!("{}/{:x}.json", RUNTIME_CODEX_THREADS.path, Sha256::digest(key.to_string().as_bytes())),
        chat: chat.into(), participant: profile.id.clone(), thread: String::new(),
        settings: Sha256::digest(settings.to_string().as_bytes()).into(),
    };
    let previous = if options.persistTurn { binding.resume(storage.as_ref(), &options.chatHistory)? } else { None };
    let mut items = input(options, &directory, previous.is_some())?;
    let process = managed.startRuntimeProcess(RuntimeProcessRequest {
        program: ManagedRuntimeProgram::Command(CODEX.into()), executablePath: None,
        cwd: Some(cwd.clone()), args: launch.args, env: launch.env,
    }).map_err(|e| format!("Codex CLI 启动失败：{e}"))?;
    let mut client = protocol::Client::new(process);
    client.initialize().await?;
    if let Some(login) = launch.login { client.request("account/login/start", login).await?; }
    let mut params = tools::policies(&runtime.permissionMode);
    params["cwd"] = json!(cwd);
    params["model"] = json!(launch.model);
    if let Some(provider) = &launch.provider { params["modelProvider"] = json!(provider); }
    let instructions = [runtime.introPrompt.trim(), runtime.userPreferencesText.trim()]
        .into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
    if let Some(callbacks) = options.callbacks.as_ref() {
        // Persist the device transition, without replacing Codex's instructions with the previous host prompt.
        if let Some(marker) = callbacks.onSystemPrompt(&mut instructions.clone())? {
            items.insert(0, json!({"type":"text", "text":marker.content}));
        }
    }
    if !instructions.is_empty() { params["developerInstructions"] = json!(instructions); }
    let result = if let Some(id) = &previous {
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
        client.request("thread/resume", params).await?
    } else {
        if !options.persistTurn { params["ephemeral"] = json!(true); }
        params["dynamicTools"] = definitions;
        client.request("thread/start", params).await?
    };
    let thread = required_id(&result, "/thread/id")?;
    if previous.as_deref().is_some_and(|id| id != thread)
        || result.get("cwd").and_then(Value::as_str) != Some(cwd.as_str())
        || launch.provider.as_deref().is_some_and(|id| result.get("modelProvider").and_then(Value::as_str) != Some(id)) {
        return Err("Codex 返回的会话、工作目录或供应商不匹配".into());
    }
    binding.thread = thread.to_owned();
    let mut params = json!({"threadId":thread,"input":items,"cwd":cwd,"model":launch.model});
    if let Some(effort) = launch.effort { params["effort"] = json!(effort); }
    let result = client.request("turn/start", params).await?;
    let turn = required_id(&result, "/turn/id")?;
    client.set_active_turn(thread, turn);
    let mut events = events::Events::default();
    let mut changes = HashMap::<String, Value>::new();
    service.shared_state().responseRound = 1;
    service.setInputProcessingState(InputProcessingState::Receiving { message: "enhanced_receiving_response".into() });
    // The same provider future must survive every app-server notification during streaming.
    let forwarding = async {
        match bridge {
            Some(proxy) => proxy.forward(runtime, options).await,
            None => std::future::pending::<String>().await,
        }
    };
    tokio::pin!(forwarding);
    loop {
        let packet = tokio::select! {
            biased;
            error = &mut forwarding => return Err(error),
            packet = client.next() => packet?,
        };
        let Some(method) = packet["method"].as_str() else { continue; };
        let params = &packet["params"];
        if let Some(id) = packet.get("id").cloned() {
            let reply = if method == "account/chatgptAuthTokens/refresh" {
                match account.as_deref() {
                    Some(id) => config::refresh(support.as_ref(), id).await,
                    None => Err("当前供应商未使用 ChatGPT 登录".into()),
                }
            } else if params["threadId"].as_str() == Some(thread) && params["turnId"].as_str() == Some(turn) {
                let mut call = params.clone();
                if let Some(diff) = params["itemId"].as_str().and_then(|key| changes.get(key)) {
                    call["changes"] = Value::clone(diff);
                }
                tools.handle(method, &call, &service.tool_handler, &context, stream).await
            } else {
                Err("Codex 请求与当前会话不匹配".into())
            };
            if let Some(route) = tools.take_route_change() {
                service.shared_state().pendingRouteChange = Some(route);
                return Ok((None, events.context_tokens()));
            }
            match reply {
                Ok(value) => client.respond(id, value)?,
                Err(error) => client.reject(id, &error)?,
            }
            continue;
        }
        if params["threadId"].as_str() != Some(thread) { continue; }
        if params["turnId"].as_str().or_else(|| params.pointer("/turn/id").and_then(Value::as_str)) != Some(turn) { continue; }
        if method == "turn/completed" {
            client.finish_turn();
            return match params["turn"]["status"].as_str() {
                Some("completed") => Ok((options.persistTurn.then_some(binding), events.context_tokens())),
                Some("interrupted") => Err("Codex 任务已中断".into()),
                _ => Err("Codex 任务执行失败".into()),
            };
        }
        if method == "item/started" && params["item"]["type"] == "fileChange" {
            if let Some(id) = params["item"]["id"].as_str() {
                changes.insert(id.to_owned(), params["item"]["changes"].clone());
            }
        }
        if method == "item/fileChange/patchUpdated" {
            if let Some(id) = params["itemId"].as_str() { changes.insert(id.to_owned(), params["changes"].clone()); }
        }
        if method == "item/completed" {
            if let Some(id) = params["item"]["id"].as_str() { changes.remove(id); }
        }
        if method.starts_with("item/") { request.markFirstOutput(); }
        events.apply(method, params, stream)?;
        if let Some(error) = stream.terminal_failure() { return Err(error); }
        *counts.lock().unwrap() = events.usage();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_does_not_resend_history_or_old_tools() {
        let mut options = SendMessageOptions::new();
        options.message = "new request".into();
        options.chatHistory = vec![
            PromptTurn::new(PromptTurnKind::SYSTEM, "old system"),
            PromptTurn::new(PromptTurnKind::USER, "old request"),
            PromptTurn::new(PromptTurnKind::TOOL_RESULT, "old tool"),
        ];
        let fresh = input(&options, "/workspace", false).unwrap();
        assert_eq!(fresh.len(), 2);
        let history = fresh[0]["text"].as_str().unwrap();
        assert!(history.contains("old request"));
        assert!(!history.contains("old system") && !history.contains("old tool"));
        assert_eq!(input(&options, "/workspace", true).unwrap(), vec![fresh[1].clone()]);
    }

    #[test]
    fn regeneration_sends_the_original_question_once() {
        let mut options = SendMessageOptions::new();
        options.message = "重新生成".into();
        options.chatHistory = vec![PromptTurn::new(PromptTurnKind::USER, options.message.clone())];
        let items = input(&options, "/workspace", false).unwrap();
        assert_eq!(items, vec![json!({"type":"text", "text":"重新生成"})]);
    }

    #[test]
    fn binding_requires_committed_history_and_identical_settings() {
        let pending = PendingThread {
            path: format!("{}/test.json", RUNTIME_CODEX_THREADS.path),
            chat: "c".into(), participant: "a".into(), thread: "thread-a".into(), settings: [0; 32],
        };
        let source = vec![PromptTurn::new(PromptTurnKind::USER, "first")];
        assert!(pending.encode("c", "b", &source).is_err());
        let bytes = pending.encode("c", "a", &source).unwrap();
        assert_eq!(pending.match_history(&bytes, &source).unwrap().as_deref(), Some("thread-a"));
        assert_eq!(pending.match_history(&bytes, &[]).unwrap(), None);
        let mut changed = pending.clone();
        changed.settings = [1; 32];
        assert_eq!(changed.match_history(&bytes, &source).unwrap(), None);
    }
}
