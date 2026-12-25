use std::collections::BTreeMap;

use operit_model::ModelConfigData::ApiProviderType;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use url::{Host, Url};

use crate::chat::llmprovider::AIServiceFactory::AIServiceFactory;
use crate::chat::llmprovider::CodexOAuth::{
    account_id_from_tokens, ensure_fresh_tokens, CodexOAuthTokens,
};
use crate::chat::llmprovider::EndpointCompleter::EndpointCompleter;
use crate::chat::llmprovider::ThinkingDialect::{RequestThinking, ThinkingDialect};
use crate::runtime_support::ProviderRuntimeSupport;

const API_KEY_ENV: &str = "OPERIT_CODEX_API_KEY";
const CUSTOM_PROVIDER: &str = "operit_responses";

pub(super) struct Launch {
    pub(super) args: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
    pub(super) model: String,
    pub(super) effort: Option<String>,
    pub(super) login: Option<Value>,
    pub(super) provider: Option<String>,
}

pub(super) async fn resolve(
    runtime: &crate::chat::EnhancedAIService::SendMessageRuntime,
    options: &crate::chat::EnhancedAIService::SendMessageOptions,
    support: &dyn ProviderRuntimeSupport,
) -> Result<Launch, String> {
    let config = &runtime.modelConfig;
    let provider = provider_id(&config.apiProviderType, &config.apiProviderTypeId)?;
    let model = config.modelId.trim();
    if model.is_empty() || model.contains(char::is_control) {
        return Err("Codex requires a valid model ID".into());
    }
    let thinking = RequestThinking::for_model(
        &config.thinking,
        config.thinkingLevel,
        options.enableThinking,
    );
    let mut launch = Launch {
        args: vec![
            "-c".into(),
            r#"cli_auth_credentials_store="ephemeral""#.into(),
            "-c".into(),
            format!(r#"model_provider="{provider}""#),
        ],
        env: BTreeMap::from([("RUST_LOG".into(), "off".into())]),
        model: model.to_owned(),
        effort: reasoning_effort(&thinking)?,
        login: None,
        provider: Some(provider.to_owned()),
    };
    let headers = AIServiceFactory::parse_custom_headers(&config.customHeaders)
        .map_err(|_| "Invalid Codex provider headers")?;
    if provider == "openai" {
        if !headers.is_empty() {
            return Err("Codex ChatGPT login does not support custom headers".into());
        }
        launch.args.extend([
            "-c".into(),
            r#"openai_base_url="https://chatgpt.com/backend-api/codex""#.into(),
        ]);
        launch.login = Some(auth_params(support, None).await?);
    } else {
        let base = responses_base(&config.apiEndpoint)?;
        let key = if config.useMultipleApiKeys {
            support
                .reserveProviderApiKey(&config.providerId)
                .map_err(|_| "No available Codex provider API key")?
        } else {
            config.apiKey.clone()
        };
        configure_responses(&mut launch, &base, key, headers)?;
    }
    if config.context.maxContextTokens > 0 {
        launch.args.extend(["-c".into(), format!("model_context_window={}", config.context.maxContextTokens)]);
    }
    launch.args.extend(["app-server".into(), "--listen".into(), "stdio://".into()]);
    Ok(launch)
}

fn provider_id(kind: &ApiProviderType, id: &str) -> Result<&'static str, String> {
    if ApiProviderType::fromProviderTypeId(id).as_ref() != Some(kind) {
        return Err("Codex provider type does not match the selected protocol".into());
    }
    match kind {
        ApiProviderType::OPENAI_CODEX => Ok("openai"),
        ApiProviderType::OPENAI_RESPONSES | ApiProviderType::OPENAI_RESPONSES_GENERIC => {
            Ok(CUSTOM_PROVIDER)
        }
        _ => Err("Codex requires OPENAI_CODEX, OPENAI_RESPONSES or OPENAI_RESPONSES_GENERIC".into()),
    }
}

fn reasoning_effort(thinking: &RequestThinking) -> Result<Option<String>, String> {
    let mut request = json!({});
    ThinkingDialect::Responses
        .apply(&mut request, thinking)
        .map_err(|_| "Unsupported Codex reasoning level for this model")?;
    Ok(request.pointer("/reasoning/effort").and_then(Value::as_str).map(str::to_owned))
}

fn responses_base(endpoint: &str) -> Result<String, String> {
    let endpoint = endpoint.trim();
    let completed = EndpointCompleter::completeResponsesEndpoint(endpoint);
    let url = Url::parse(&completed).map_err(|_| "Invalid Codex Responses endpoint")?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => return Err("Codex Responses endpoint requires a host".into()),
    };
    if url.scheme() != "https" && !(local && url.scheme() == "http") {
        return Err("Codex requires HTTPS except on loopback".into());
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some()
        || url.fragment().is_some() || url.port() == Some(0) || endpoint.contains(char::is_control)
    {
        return Err("Invalid Codex endpoint; credentials and URL parameters are not supported".into());
    }
    let path = url.path().trim_end_matches('/');
    let base = url.as_str().trim_end_matches('/');
    if let Some(base) = base.strip_suffix("/responses") {
        return Ok(base.trim_end_matches('/').to_owned());
    }
    if endpoint.ends_with('#') || path.ends_with("/completions") || path.ends_with("/messages") {
        return Err("Codex requires a Responses API base URL or a /responses endpoint".into());
    }
    Ok(base.to_owned())
}

fn configure_responses(
    launch: &mut Launch,
    base: &str,
    key: String,
    headers: BTreeMap<String, String>,
) -> Result<(), String> {
    if key.trim().is_empty() || http::HeaderValue::try_from(key.as_str()).is_err() {
        return Err("Codex requires a valid Responses API key".into());
    }
    let prefix = format!("model_providers.{CUSTOM_PROVIDER}");
    launch.env.insert(API_KEY_ENV.into(), key);
    launch.args.extend([
        "-c".into(), format!(r#"{prefix}.name="Operit Responses""#),
        "-c".into(), format!("{prefix}.base_url={}", json!(base)),
        "-c".into(), format!(r#"{prefix}.wire_api="responses""#),
        "-c".into(), format!(r#"{prefix}.env_key="{API_KEY_ENV}""#),
        "-c".into(), r#"shell_environment_policy.exclude=["OPERIT_CODEX_*"]"#.into(),
    ]);
    let mut mappings = BTreeMap::new();
    for (index, (name, value)) in headers.into_iter().enumerate() {
        let name = http::HeaderName::try_from(name.as_str())
            .map_err(|_| "Invalid Codex header name")?;
        if matches!(name.as_str(), "authorization" | "proxy-authorization" | "host"
            | "content-length" | "transfer-encoding" | "connection" | "proxy-connection"
            | "keep-alive" | "te" | "trailer" | "upgrade" | "expect")
            || value.trim().is_empty() || http::HeaderValue::try_from(value.as_str()).is_err()
        {
            return Err("Invalid or reserved Codex provider header".into());
        }
        let variable = format!("OPERIT_CODEX_HEADER_{index}");
        if mappings.insert(name.as_str().to_owned(), variable.clone()).is_some() {
            return Err("Duplicate Codex provider header".into());
        }
        launch.env.insert(variable, value);
    }
    if !mappings.is_empty() {
        let table = mappings.into_iter()
            .map(|(name, variable)| format!(r#""{name}"="{variable}""#))
            .collect::<Vec<_>>()
            .join(", ");
        launch.args.extend(["-c".into(), format!("{prefix}.env_http_headers={{{table}}}")]);
    }
    Ok(())
}

pub(super) async fn refresh(support: &dyn ProviderRuntimeSupport, account: &str) -> Result<Value, String> {
    auth_params(support, Some(account)).await
}

async fn auth_params(support: &dyn ProviderRuntimeSupport, account: Option<&str>) -> Result<Value, String> {
    static ROTATION: Mutex<()> = Mutex::const_new(());
    let _rotation = ROTATION.lock().await;
    let saved = support.loadCodexTokens().map_err(|_| "Codex requires an active ChatGPT login in Operit")?;
    let mut tokens = saved.clone();
    if let Some(account) = account {
        if account_id_from_tokens(&tokens).ok().as_deref() != Some(account) {
            return Err("ChatGPT login changed during this turn".into());
        }
        // A rejected access token can still be inside its local validity window.
        tokens.expiresAtMillis = 0;
    }
    let fresh = ensure_fresh_tokens(tokens).await
        .map_err(|_| "ChatGPT token refresh failed; sign in again in Operit")?;
    let params = token_params(&fresh, account.is_some())?;
    if account.is_some_and(|id| params["chatgptAccountId"] != id) {
        return Err("ChatGPT account changed during token refresh".into());
    }
    if fresh != saved {
        if support.loadCodexTokens().as_ref().ok() != Some(&saved) {
            return Err("ChatGPT login changed during token refresh".into());
        }
        support.saveCodexTokens(fresh).map_err(|_| "Failed to refresh the Operit login")?;
    }
    Ok(params)
}

fn token_params(tokens: &CodexOAuthTokens, unauthorized: bool) -> Result<Value, String> {
    let account = account_id_from_tokens(tokens).map_err(|_| "Missing ChatGPT account ID")?;
    if tokens.accessToken.trim().is_empty() {
        return Err("Missing ChatGPT access token".into());
    }
    let mut params = json!({
        "accessToken": tokens.accessToken,
        "chatgptAccountId": account,
        "chatgptPlanType": null,
    });
    if !unauthorized {
        params["type"] = json!("chatgptAuthTokens");
    }
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use operit_model::ModelThinking::{ModelThinkingSpec, ThinkingLevel};

    #[test]
    fn only_explicit_responses_protocols_are_accepted() {
        use ApiProviderType::*;
        assert_eq!(provider_id(&OPENAI_CODEX, "OPENAI_CODEX").unwrap(), "openai");
        for kind in [OPENAI_RESPONSES, OPENAI_RESPONSES_GENERIC] {
            assert_eq!(provider_id(&kind, kind.name()).unwrap(), CUSTOM_PROVIDER);
        }
        assert!(provider_id(&OPENAI, "OPENAI").is_err());
        assert!(provider_id(&OPENAI_CODEX, "OPENAI_RESPONSES").is_err());
    }

    #[test]
    fn uses_operit_responses_thinking_controls() {
        use ThinkingLevel::*;
        let spec = ModelThinkingSpec {
            supported: true,
            efforts: vec![Off, Low, Xhigh],
            ..Default::default()
        };
        let effort = |level, enabled| reasoning_effort(&RequestThinking::for_model(&spec, level, enabled));
        assert_eq!(effort(Some(Xhigh), true).unwrap().as_deref(), Some("xhigh"));
        assert_eq!(effort(Some(Low), false).unwrap().as_deref(), Some("none"));
        assert_eq!(effort(None, true).unwrap(), None);
        assert!(effort(Some(High), true).is_err());
    }

    #[test]
    fn base_url_preserves_proxy_prefix_and_rejects_credentials() {
        for (input, expected) in [
            ("https://example.org", "https://example.org/v1"),
            ("https://example.org/proxy/v1/responses/", "https://example.org/proxy/v1"),
            ("http://127.0.0.1:9000/v1/", "http://127.0.0.1:9000/v1"),
            ("https://example.org/responses#", "https://example.org"),
        ] {
            assert_eq!(responses_base(input).unwrap(), expected);
        }
        for input in ["http://example.org", "https://user:fixture@example.org/v1",
            "https://example.org/v1?key=fixture", "https://example.org/v1/chat/completions"] {
            assert!(!responses_base(input).unwrap_err().contains("fixture"));
        }
    }

    #[test]
    fn api_key_and_header_values_stay_out_of_arguments() {
        let mut launch = Launch {
            args: vec![], env: BTreeMap::new(), model: "test-model".into(),
            effort: None, login: None, provider: Some(CUSTOM_PROVIDER.into()),
        };
        configure_responses(&mut launch, "https://example.org/v1", "fixture-key".into(),
            BTreeMap::from([("X-Test".into(), "fixture-header".into())])).unwrap();
        assert!(launch.args.iter().all(|arg| !arg.contains("fixture")));
        assert!(launch.args.iter().any(|arg| arg.ends_with(r#".env_key="OPERIT_CODEX_API_KEY""#)));
        assert_eq!(launch.env[API_KEY_ENV], "fixture-key");
        assert_eq!(launch.env["OPERIT_CODEX_HEADER_0"], "fixture-header");
        assert!(launch.login.is_none());
    }

    #[test]
    fn only_login_carries_the_auth_type() {
        let tokens = CodexOAuthTokens {
            accessToken: "fixture-access".into(), refreshToken: "fixture-refresh".into(),
            accountId: "test-account".into(), idToken: "test-id".into(),
            email: String::new(), expiresAtMillis: 0,
        };
        let mut expected = json!({"accessToken": "fixture-access", "chatgptAccountId": "test-account",
            "chatgptPlanType": null});
        assert_eq!(token_params(&tokens, true).unwrap(), expected);
        expected["type"] = json!("chatgptAuthTokens");
        assert_eq!(token_params(&tokens, false).unwrap(), expected);
    }
}
