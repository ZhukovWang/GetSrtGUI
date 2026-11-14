use crate::settings::TranslationConfig;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One logical model request. The caller supplies the operation name for logs;
/// the prompt never contains credentials.
pub struct CompletionRequest<'a> {
    pub system: &'a str,
    pub user: &'a str,
    pub operation: &'a str,
    pub json_mode: bool,
    pub temperature: f32,
    pub max_tokens: u32,
    pub cancel: Option<&'a AtomicBool>,
}

/// A provider-neutral model interface. Unit tests use a scripted implementation
/// instead of making network requests.
pub trait Llm: Send + Sync {
    fn complete(&self, request: CompletionRequest<'_>) -> Result<String, LlmError>;
}

#[derive(Debug, Clone)]
pub struct LlmError {
    pub message: String,
    pub retryable: bool,
    pub truncated: bool,
    pub json_mode_unsupported: bool,
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
}

impl LlmError {
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            truncated: false,
            json_mode_unsupported: false,
            status: None,
            retry_after: None,
        }
    }

    pub fn cancelled() -> Self {
        Self::permanent("已取消")
    }

    pub fn is_cancelled(&self) -> bool {
        self.message == "已取消"
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LlmError {}

/// Blocking OpenAI-compatible Chat Completions client.
///
/// The app runs this on the existing background job thread, so no async runtime
/// is needed. A request can take up to the configured timeout; cancellation is
/// checked before each attempt and during retry backoff.
pub struct HttpLlm {
    agent: ureq::Agent,
    endpoint: String,
    models_endpoint: String,
    api_key: Option<String>,
    model: String,
    max_retries: u32,
    default_max_tokens: u32,
    default_temperature: f32,
    json_mode_supported: AtomicBool,
    max_tokens_rejected: AtomicBool,
}

impl HttpLlm {
    pub fn new(config: &TranslationConfig) -> Result<Self, LlmError> {
        config
            .validate_connection_fields()
            .map_err(|error| LlmError::permanent(format!("翻译设置无效：{error}")))?;
        let api_key = config.api_key_value();
        if api_key.is_none() && !config.is_local_provider() {
            return Err(LlmError::permanent(format!(
                "未找到 API Key：请填写 Key，或设置环境变量 {}",
                if config.api_key_env.trim().is_empty() {
                    "（当前未指定环境变量）"
                } else {
                    config.api_key_env.trim()
                }
            )));
        }

        let base_url = config.base_url.trim().trim_end_matches('/');
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(config.timeout_seconds)))
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Self {
            agent,
            endpoint: chat_completions_url(base_url),
            models_endpoint: models_url(base_url),
            api_key,
            model: config.model.trim().to_owned(),
            max_retries: config.max_retries,
            default_max_tokens: config.max_output_tokens,
            default_temperature: config.temperature,
            json_mode_supported: AtomicBool::new(true),
            max_tokens_rejected: AtomicBool::new(false),
        })
    }

    /// Read `GET /models`; used by the settings dialog to prove the key and
    /// endpoint work. This is a cheap request that does not consume tokens.
    pub fn list_models(&self) -> Result<Vec<String>, LlmError> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .build()
            .into();
        let mut request = agent.get(&self.models_endpoint);
        if let Some(key) = &self.api_key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let response = request.call().map_err(classify_transport_error)?;
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| LlmError {
                message: format!("读取模型列表失败：{error}"),
                retryable: true,
                truncated: false,
                json_mode_unsupported: false,
                status: Some(status),
                retry_after: None,
            })?;
        if !(200..300).contains(&status) {
            return Err(http_status_error(status, &body, None));
        }
        let value: Value = serde_json::from_str(&body)
            .map_err(|error| LlmError::permanent(format!("模型列表不是有效 JSON：{error}")))?;
        let models = value
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(models)
    }

    fn send_once(
        &self,
        system: &str,
        user: &str,
        json_mode: bool,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<String, LlmError> {
        let mut system_content = system.to_owned();
        if json_mode {
            system_content.push_str("\n\nReturn only valid JSON. Do not use Markdown fences.");
        }
        let mut body = json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": system_content},
                {"role": "user", "content": user},
            ],
            "stream": false,
            "temperature": temperature,
        });
        if max_tokens > 0 {
            body["max_tokens"] = json!(max_tokens);
        }
        if json_mode && self.json_mode_supported.load(Ordering::Relaxed) {
            body["response_format"] = json!({"type": "json_object"});
        }

        let mut request = self
            .agent
            .post(&self.endpoint)
            .header("Content-Type", "application/json");
        if let Some(key) = &self.api_key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let response = request.send_json(&body).map_err(classify_transport_error)?;
        let status = response.status().as_u16();
        let retry_after = parse_retry_after(response.headers().get("retry-after"));
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| LlmError {
                message: format!("读取模型响应失败：{error}"),
                retryable: true,
                truncated: false,
                json_mode_unsupported: false,
                status: Some(status),
                retry_after,
            })?;

        if !(200..300).contains(&status) {
            return Err(http_status_error(status, &body, retry_after));
        }

        let parsed: ChatCompletionResponse = serde_json::from_str(&body)
            .map_err(|error| LlmError::permanent(format!("模型响应不是有效 JSON：{error}")))?;
        if let Some(usage) = &parsed.usage {
            log::info!(
                "model usage: prompt={:?} completion={:?} total={:?}",
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens
            );
        }
        let Some(choice) = parsed.choices.into_iter().next() else {
            return Err(LlmError {
                message: "模型响应没有 choices".to_owned(),
                retryable: true,
                truncated: false,
                json_mode_unsupported: false,
                status: Some(status),
                retry_after: None,
            });
        };
        if choice
            .finish_reason
            .as_deref()
            .is_some_and(|reason| reason.eq_ignore_ascii_case("length"))
        {
            return Err(LlmError {
                message: "模型输出达到 token 上限，响应被截断".to_owned(),
                retryable: false,
                truncated: true,
                json_mode_unsupported: false,
                status: Some(status),
                retry_after: None,
            });
        }
        let content = choice
            .message
            .content
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if content.is_empty() {
            return Err(LlmError {
                message: "模型返回了空内容".to_owned(),
                retryable: true,
                truncated: false,
                json_mode_unsupported: false,
                status: Some(status),
                retry_after: None,
            });
        }
        Ok(content)
    }
}

impl Llm for HttpLlm {
    fn complete(&self, request: CompletionRequest<'_>) -> Result<String, LlmError> {
        let mut attempt = 0u32;
        let mut json_mode = request.json_mode && self.json_mode_supported.load(Ordering::Relaxed);
        let mut temperature = if request.temperature.is_finite() {
            request.temperature
        } else {
            self.default_temperature
        };
        let mut max_tokens = if self.max_tokens_rejected.load(Ordering::Relaxed) {
            0
        } else if request.max_tokens == 0 {
            self.default_max_tokens
        } else {
            request.max_tokens
        };

        loop {
            check_cancel(request.cancel)?;
            match self.send_once(
                request.system,
                request.user,
                json_mode,
                temperature,
                max_tokens,
            ) {
                Ok(text) => return Ok(text),
                Err(error) => {
                    if error.json_mode_unsupported && json_mode {
                        log::warn!(
                            "{}: provider rejected response_format; retrying without JSON mode",
                            request.operation
                        );
                        json_mode = false;
                        self.json_mode_supported.store(false, Ordering::Relaxed);
                        continue;
                    }
                    if error.status == Some(400)
                        && error.message.to_ascii_lowercase().contains("temperature")
                        && temperature != 1.0
                    {
                        log::warn!(
                            "{}: provider rejected temperature; retrying with 1.0",
                            request.operation
                        );
                        temperature = 1.0;
                        continue;
                    }
                    if error.status == Some(400)
                        && error.message.to_ascii_lowercase().contains("max_tokens")
                        && max_tokens != 0
                    {
                        log::warn!(
                            "{}: provider rejected max_tokens; retrying without it",
                            request.operation
                        );
                        max_tokens = 0;
                        self.max_tokens_rejected.store(true, Ordering::Relaxed);
                        continue;
                    }
                    if error.retryable && attempt < self.max_retries {
                        let delay = error.retry_after.unwrap_or_else(|| backoff(attempt));
                        log::warn!(
                            "{}: {}; retrying in {:?} (attempt {}/{})",
                            request.operation,
                            error.message,
                            delay,
                            attempt + 1,
                            self.max_retries
                        );
                        sleep_with_cancel(delay, request.cancel)?;
                        attempt += 1;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }
}

fn chat_completions_url(base_url: &str) -> String {
    if base_url.ends_with("/chat/completions") {
        base_url.to_owned()
    } else {
        format!("{base_url}/chat/completions")
    }
}

fn models_url(base_url: &str) -> String {
    let base = base_url
        .strip_suffix("/chat/completions")
        .unwrap_or(base_url);
    format!("{base}/models")
}

fn classify_transport_error(error: ureq::Error) -> LlmError {
    let retryable = matches!(
        error,
        ureq::Error::Timeout(_)
            | ureq::Error::Io(_)
            | ureq::Error::ConnectionFailed
            | ureq::Error::HostNotFound
            | ureq::Error::Protocol(_)
    );
    LlmError {
        message: safe_error_text(&error.to_string()),
        retryable,
        truncated: false,
        json_mode_unsupported: false,
        status: None,
        retry_after: None,
    }
}

fn http_status_error(status: u16, body: &str, retry_after: Option<Duration>) -> LlmError {
    let message = provider_error_message(body);
    let lower = body.to_ascii_lowercase();
    let json_mode_unsupported = matches!(status, 400 | 422)
        && lower.contains("response_format")
        && (lower.contains("unsupported")
            || lower.contains("not supported")
            || lower.contains("only")
            || lower.contains("must be"));
    LlmError {
        message: format!("模型服务返回 HTTP {status}：{message}"),
        retryable: matches!(status, 408 | 409 | 429) || status >= 500,
        truncated: false,
        json_mode_unsupported,
        status: Some(status),
        retry_after,
    }
}

fn provider_error_message(body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| value.get("message").and_then(Value::as_str))
                .or_else(|| value.pointer("/error").and_then(Value::as_str))
        })
        .unwrap_or_else(|| body.trim());
    safe_error_text(message)
}

fn safe_error_text(text: &str) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut result = String::new();
    for (index, character) in single_line.chars().enumerate() {
        if index >= 500 {
            result.push('…');
            break;
        }
        result.push(character);
    }
    if result.is_empty() {
        "未知错误".to_owned()
    } else {
        result
    }
}

fn parse_retry_after(value: Option<&ureq::http::HeaderValue>) -> Option<Duration> {
    let text = value?.to_str().ok()?.trim();
    let seconds = text.parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds.min(30)))
}

fn backoff(attempt: u32) -> Duration {
    let base = (1u64 << attempt.min(5)).min(20);
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_millis() as u64 % 400)
        .unwrap_or(0);
    Duration::from_millis(base * 1_000 + jitter)
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), LlmError> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(LlmError::cancelled());
    }
    Ok(())
}

fn sleep_with_cancel(duration: Duration, cancel: Option<&AtomicBool>) -> Result<(), LlmError> {
    let deadline = SystemTime::now() + duration;
    loop {
        check_cancel(cancel)?;
        let now = SystemTime::now();
        if now >= deadline {
            return Ok(());
        }
        let remaining = deadline.duration_since(now).unwrap_or_default();
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    total_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn builds_endpoints_without_duplicate_suffix() {
        assert_eq!(
            chat_completions_url("https://api.deepseek.com/v1"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://example.com/chat/completions"),
            "https://example.com/chat/completions"
        );
        assert_eq!(
            models_url("https://api.deepseek.com/v1"),
            "https://api.deepseek.com/v1/models"
        );
        assert_eq!(
            models_url("https://example.com/chat/completions"),
            "https://example.com/models"
        );
    }

    #[test]
    fn extracts_provider_error_message() {
        assert_eq!(
            provider_error_message(r#"{"error":{"message":"bad key"}}"#),
            "bad key"
        );
        assert_eq!(provider_error_message("plain failure"), "plain failure");
    }

    #[test]
    fn classifies_retryable_status_codes() {
        assert!(http_status_error(429, "busy", None).retryable);
        assert!(http_status_error(503, "down", None).retryable);
        assert!(!http_status_error(401, "bad key", None).retryable);
        assert!(!http_status_error(400, "bad request", None).retryable);
    }

    #[test]
    fn detects_unsupported_json_mode() {
        let error = http_status_error(
            400,
            r#"{"error":{"message":"response_format is not supported"}}"#,
            None,
        );

        assert!(error.json_mode_unsupported);
    }

    #[test]
    fn http_client_surfaces_non_retryable_auth_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).expect("read request");
            let body = r#"{"error":{"message":"invalid api key"}}"#;
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        });

        let config = TranslationConfig {
            base_url: format!("http://{address}/v1"),
            api_key: "bad-key".to_owned(),
            api_key_env: String::new(),
            ..TranslationConfig::default()
        };
        let client = HttpLlm::new(&config).expect("client");
        let error = client
            .complete(CompletionRequest {
                system: "test",
                user: "test",
                operation: "test",
                json_mode: true,
                temperature: 0.0,
                max_tokens: 100,
                cancel: None,
            })
            .expect_err("401 must fail");
        server.join().expect("server thread");

        assert_eq!(error.status, Some(401));
        assert!(!error.retryable);
        assert!(error.message.contains("invalid api key"));
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut data = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).expect("read request");
            if read == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..read]);
            if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&data[..position]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if data.len() >= position + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&data).into_owned()
    }

    #[test]
    fn http_client_remembers_rejected_max_tokens() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let server = std::thread::spawn(move || {
            for attempt in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let request = read_http_request(&mut stream);
                if attempt == 0 {
                    assert!(request.contains("\"max_tokens\""));
                } else {
                    assert!(!request.contains("\"max_tokens\""));
                }
                let (status, body) = if attempt == 0 {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"max_tokens is too large"}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"content":"{\"translations\":[\"你好\"]}"},"finish_reason":"stop"}]}"#,
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
            }
        });

        let config = TranslationConfig {
            base_url: format!("http://{address}/v1"),
            api_key: "test-key".to_owned(),
            api_key_env: String::new(),
            ..TranslationConfig::default()
        };
        let client = HttpLlm::new(&config).expect("client");
        let request = || CompletionRequest {
            system: "test",
            user: "test",
            operation: "test",
            json_mode: true,
            temperature: 0.0,
            max_tokens: 100,
            cancel: None,
        };
        let first = client.complete(request()).expect("first completion");
        let second = client.complete(request()).expect("second completion");
        server.join().expect("server thread");

        assert!(first.contains("你好"));
        assert!(second.contains("你好"));
    }

    #[test]
    fn http_client_reads_chat_completion_from_local_server() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).expect("read request");
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(request.contains("POST /v1/chat/completions"));
            assert!(request.contains("Bearer test-key"));
            let body = r#"{"choices":[{"message":{"content":"{\"translations\":[\"你好\"]}"},"finish_reason":"stop"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        });

        let config = TranslationConfig {
            base_url: format!("http://{address}/v1"),
            api_key: "test-key".to_owned(),
            api_key_env: String::new(),
            ..TranslationConfig::default()
        };
        let client = HttpLlm::new(&config).expect("client");
        let text = client
            .complete(CompletionRequest {
                system: "test",
                user: "test",
                operation: "test",
                json_mode: true,
                temperature: 0.0,
                max_tokens: 100,
                cancel: None,
            })
            .expect("completion");
        server.join().expect("server thread");

        assert!(text.contains("你好"));
    }
}
