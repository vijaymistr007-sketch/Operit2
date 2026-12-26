use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use http::StatusCode;
use http_body::Frame;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use operit_host_api::HttpServer::{HttpServerHandler, HttpServerHost, HttpServerListener, ServerRequest, ServerResponse};
use operit_host_api::HostError;
use operit_model::MessagePart::{MessagePart, MessagePartKind};
use operit_model::PromptTurn::{PromptTurn, PromptTurnKind};
use operit_util::stream::Stream::Stream;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{input, output::Output, AiServiceError, SendMessageOptions, SendMessageRuntime};
use crate::chat::llmprovider::AIService::ensure_response_completed;

pub(super) struct Bridge {
    listener: Arc<dyn HttpServerListener>,
    pub(super) base: String,
    pub(super) key: String,
}

struct Request {
    body: Value,
    frames: mpsc::Sender<String>,
}

impl Bridge {
    pub(super) async fn bind(host: &dyn HttpServerHost) -> Result<Self, String> {
        let listener = host.bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let address = listener.localAddress().map_err(|e| e.to_string())?;
        if !address.ip().is_loopback() { return Err("模型适配服务必须绑定本机地址".into()); }
        Ok(Self {
            listener,
            base: format!("http://{address}/v1"),
            key: uuid::Uuid::new_v4().simple().to_string(),
        })
    }

    pub(super) async fn forward(self, runtime: &SendMessageRuntime, options: &SendMessageOptions) -> String {
        let (tx, mut rx) = mpsc::channel(1);
        let expected = format!("Bearer {}", self.key);
        let handler: HttpServerHandler = Arc::new(move |request| {
            let incoming = accept(request, expected.clone(), tx.clone());
            Box::pin(async move {
                let scheduler = operit_host_api::HostManager::defaultHostRuntimeTaskSchedulerHost();
                tokio::select! {
                    response = incoming => response,
                    _ = scheduler.waitForHostRuntimeDelay(30_000) => reject(StatusCode::REQUEST_TIMEOUT),
                }
            })
        });
        // Collect on the originating chat task: provider streams are not Send and use task-local context.
        let worker = async {
            let mut continuations = HashMap::new();
            while let Some(Request { body, frames }) = rx.recv().await {
                let call = complete(&body, &frames, runtime, options, &mut continuations);
                tokio::select! {
                    biased;
                    _ = frames.closed() => return "Codex 已断开本轮模型请求".to_string(),
                    result = call => if let Err(error) = result {
                        let failure = json!({"type":"response.failed", "response":{
                            "id":format!("resp_{}", uuid::Uuid::new_v4().simple()), "status":"failed",
                            "error":{"code":"server_error", "message":error}
                        }});
                        if frames.try_send(format!("event: response.failed\ndata: {failure}\n\n")).is_ok() {
                            let scheduler = operit_host_api::HostManager::defaultHostRuntimeTaskSchedulerHost();
                            tokio::select! {
                                _ = frames.closed() => {},
                                _ = scheduler.waitForHostRuntimeDelay(1000) => {},
                            }
                        }
                        return error;
                    },
                }
            }
            "本机模型请求通道已关闭".to_string()
        };
        tokio::select! {
            result = self.listener.serve(handler, Box::pin(std::future::pending())) => {
                result.err().map(|e| e.to_string()).unwrap_or_else(|| "模型适配服务已关闭".into())
            }
            error = worker => error,
        }
    }
}

fn reject(status: StatusCode) -> ServerResponse {
    let mut response = ServerResponse::new(Full::new(Bytes::new()).map_err(|never| match never {}).boxed_unsync());
    *response.status_mut() = status;
    response
}

async fn accept(request: ServerRequest, expected: String, tx: mpsc::Sender<Request>) -> ServerResponse {
    if request.method() != http::Method::POST || request.uri().path() != "/v1/responses" {
        return reject(StatusCode::NOT_FOUND);
    }
    if request.headers().get(http::header::AUTHORIZATION).map(|v| v.as_bytes()) != Some(expected.as_bytes()) {
        return reject(StatusCode::UNAUTHORIZED);
    }
    let Ok(bytes) = Limited::new(request.into_body(), 64 * 1024 * 1024).collect().await else {
        return reject(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let Ok(body) = serde_json::from_slice::<Value>(&bytes.to_bytes()) else {
        return reject(StatusCode::BAD_REQUEST);
    };
    let (frames, rx) = mpsc::channel(4096);
    if tx.try_send(Request { body, frames }).is_err() { return reject(StatusCode::SERVICE_UNAVAILABLE); }
    let data = futures_util::stream::unfold(rx, |mut rx| async move {
        let text = rx.recv().await?;
        if text.starts_with("event: response.failed\n") { rx.close(); }
        Some((Ok::<_, HostError>(Frame::data(Bytes::from(text))), rx))
    });
    let mut response = ServerResponse::new(StreamBody::new(data).boxed_unsync());
    response.headers_mut().insert(http::header::CONTENT_TYPE, http::HeaderValue::from_static("text/event-stream"));
    response.headers_mut().insert(http::header::CACHE_CONTROL, http::HeaderValue::from_static("no-store"));
    response
}

// Only the originating provider sees continuation data (e.g. signed tool calls), never the CLI.
fn restore(history: &mut [PromptTurn], continuations: &HashMap<String, Vec<MessagePart>>) {
    for turn in history.iter_mut().filter(|turn| turn.kind == PromptTurnKind::ASSISTANT) {
        let Some(id) = turn.parts.iter().find_map(|part| part.toolCallId.as_ref()) else { continue };
        let Some(previous) = continuations.get(id) else { continue };
        let ids = |parts: &[MessagePart]| parts.iter().filter_map(|part| part.toolCallId.clone()).collect::<Vec<_>>();
        if ids(&turn.parts) == ids(previous) { turn.parts.clone_from(previous); }
    }
}

async fn complete(
    body: &Value, frames: &mpsc::Sender<String>, runtime: &SendMessageRuntime,
    options: &SendMessageOptions, continuations: &mut HashMap<String, Vec<MessagePart>>,
) -> Result<(), String> {
    let config = &runtime.modelConfig;
    let mut input = input::parse(body, config.capabilities.toolCall, config.capabilities.directImage)?;
    restore(&mut input.history, continuations);
    let required = body["tool_choice"] == "required" || body["tool_choice"]["name"].is_string();
    let mut request = options.provider_request(runtime, &[], &[]);
    request.chat_history = std::mem::take(&mut input.history);
    let allowed: Vec<_> = input.tools.iter().map(|tool| tool.name.clone()).collect();
    request.available_tools = std::mem::take(&mut input.tools);
    let mut provider = runtime.aiService.lock().await;
    provider.reset_token_counts();
    let mut stream = provider.send_message(request).await.map_err(provider_error)?;
    let mut output = Output::new(body, frames.clone());
    {
        let (failed, failure) = tokio::sync::oneshot::channel();
        let mut failed = Some(failed);
        let mut emit = |event| {
            if failed.is_some() && output.push(event).is_err() {
                if let Some(signal) = failed.take() { let _ = signal.send(()); }
            }
        };
        tokio::select! {
            _ = stream.collect(&mut emit) => {},
            _ = failure => {
                provider.cancel_streaming();
                return Err("模型流式响应转换失败，请检查返回内容后重试".into());
            }
        }
        drop(emit);
        if failed.is_none() { return Err("模型流式响应转换失败，请检查返回内容后重试".into()); }
    }
    ensure_response_completed(stream.as_ref()).map_err(provider_error)?;
    let mut calls = output.parts().iter().filter(|part| part.kind == MessagePartKind::ToolCall).peekable();
    if required && calls.peek().is_none() { return Err("模型没有返回本轮必须调用的工具".into()); }
    if calls.any(|part| part.toolName.as_ref().is_none_or(|name| !allowed.contains(name))) {
        return Err("模型请求了本轮未开放的工具".into());
    }
    let parts: Vec<_> = output.parts().iter().filter(|part| {
        matches!(part.kind, MessagePartKind::Thinking | MessagePartKind::ToolCall)
    }).cloned().collect();
    if let Some(id) = parts.iter().find_map(|part| part.toolCallId.clone()) {
        continuations.insert(id, parts);
    }
    output.finish(provider.input_token_count(), provider.output_token_count(),
        provider.cached_input_token_count(), provider.reasoning_token_count())
}

fn provider_error(error: AiServiceError) -> String {
    let message = error.to_string().to_ascii_lowercase();
    let reason = if message.contains("401") || message.contains("403") {
        "鉴权失败，请检查供应商密钥和访问权限"
    } else if message.contains("404") || message.contains("model not found") {
        "接口或模型不存在，请核对 API 地址、协议和模型 ID"
    } else if message.contains("429") {
        "请求频率或额度超限"
    } else if message.contains("timeout") || message.contains("timed out") {
        "等待模型响应超时"
    } else if message.contains("context") {
        "模型上下文长度不足，请检查模型设置或新建对话"
    } else if message.contains("tool") {
        "模型工具调用失败，请检查该模型的工具支持设置"
    } else {
        "模型请求失败，请在供应商设置中测试当前模型的连接及协议"
    };
    reason.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_failure_never_exposes_response_body() {
        let error = provider_error(AiServiceError::RequestFailed("401 fixture-secret".into()));
        assert!(error.contains("鉴权失败"));
        assert!(!error.contains("fixture-secret"));
    }

    #[tokio::test]
    async fn only_authenticated_responses_requests_can_reach_the_provider() {
        let (tx, mut rx) = mpsc::channel(1);
        for (path, auth, status) in [
            ("/v1/models", "Bearer fixture", 404), ("/v1/responses", "Bearer wrong", 401),
            ("/v1/responses", "Bearer fixture", 200),
        ] {
            let req = http::Request::post(path).header("authorization", auth)
                .body(Full::new(Bytes::from_static(br#"{"input":"test"}"#)).map_err(|never| match never {}).boxed_unsync()).unwrap();
            let response = accept(req, "Bearer fixture".into(), tx.clone()).await;
            assert_eq!(response.status().as_u16(), status);
            if status != 200 { assert!(rx.try_recv().is_err()); continue; }
            let request = rx.try_recv().unwrap();
            assert_eq!(request.body["input"], "test");
            request.frames.try_send("data: test\n\n".into()).unwrap();
            drop(request);
            assert_eq!(response.into_body().collect().await.unwrap().to_bytes(), "data: test\n\n");
        }
    }
}
