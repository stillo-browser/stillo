use reqwest::Client;
use serde::Deserialize;
use url::Url;

/// LLM API 呼び出し全体の上限（Anthropic は `ANTHROPIC_REQUEST_TIMEOUT` を使う）。
/// 無期限に待つと応答しない LLM 1 件で CLI や MCP の該当リクエストが永久に返らなくなる。
/// max_tokens 分の生成が完了する程度の余裕を持たせた値にしている
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Anthropic 呼び出しの上限。
/// 思考トークンの分だけ生成量の上限が増えており（`ANTHROPIC_THINKING_ALLOWANCE`）、120 秒のままだと
/// 上限に達する前にタイムアウトして、部分出力も残らないまま失敗しうるため長めに取る
const ANTHROPIC_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// 思考（thinking）のために max_tokens へ上乗せするトークン数。
/// 現行の Claude は常に思考し、その消費も max_tokens に数えられる。本文用の上限だけを送ると
/// 思考で使い切り、本文が空のまま打ち切られることがある。
/// 値は Anthropic の移行ガイドが文書処理向けに示す目安に合わせた
const ANTHROPIC_THINKING_ALLOWANCE: u32 = 16_000;
/// ANTHROPIC_MODEL 未設定時のモデル
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-5-6";
/// Ollama 等のローカルエンドポイントが起動していない場合に早く失敗させるための接続上限
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// レスポンス本文の読み取り上限。エラーメッセージやデバッグ出力へ無制限の本文を載せると
/// 応答が巨大な場合にメモリを圧迫し、秘密情報を含む可能性のある本文がそのままログへ流れるため
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// レスポンス本文を上限バイト数まで読み取る。超過分は読み捨てる。
/// 成功時の JSON パースもこの上限内で行う（1MiB で十分）ため、巨大応答でもメモリを圧迫しない。
async fn read_capped(mut resp: reqwest::Response, limit: usize) -> Result<String, LlmError> {
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < limit {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = limit - buf.len();
                let take = remaining.min(chunk.len());
                buf.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return Err(LlmError::Http(e.to_string())),
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// エラー文へ載せる本文のプレビュー。制御文字を除去してから上限文字数で切り詰める。
/// 生の応答本文（秘密情報を含みうる）をそのままエラーに埋め込むと端末やログへ流れるため。
fn preview_truncated(s: &str, max_chars: usize) -> String {
    stillo_core::strip_control_chars(s)
        .chars()
        .take(max_chars)
        .collect()
}

fn preview(s: &str) -> String {
    preview_truncated(s, 2000)
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("API error ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("Parse error: {0}")]
    Parse(String),
    #[error("No LLM provider configured. Set one of ANTHROPIC_API_KEY, ANTHROPIC_BASE_URL, OPENAI_API_KEY, LLAMA_CPP_BASE_URL or OLLAMA_BASE_URL.")]
    NoApiKey,
    /// 生成が max_tokens に達して打ち切られた。
    /// 抽出用途では途中で切れた JSON を正常結果として扱うと壊れたデータが下流に流れるため成功と区別する。
    /// 要約等で部分出力を使いたい呼び出し側のために `partial` を保持する
    #[error("LLM output was truncated at max_tokens={max_tokens}")]
    Truncated { max_tokens: u32, partial: String },
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompletionConfig {
    /// 本文に使える出力トークン数の上限。思考の分は含めない（Anthropic 経路では送信時に上乗せする）
    pub max_tokens: u32,
    /// OpenAI 互換 API にだけ送る。現行の Claude は既定値以外の temperature を 400 で拒否するため
    pub temperature: f32,
}

impl Default for CompletionConfig {
    fn default() -> Self {
        Self {
            max_tokens: 1024,
            temperature: 0.3,
        }
    }
}

impl CompletionConfig {
    /// 構造化抽出用の設定。
    /// フィールド数が多いと JSON が 1024 トークンを超えて途中で切れるため上限を広げ、
    /// 同じ入力に対して同じ JSON を返すよう temperature を 0 にする
    pub fn extraction() -> Self {
        Self {
            max_tokens: 4096,
            temperature: 0.0,
        }
    }
}

/// 利用可能な LLM プロバイダーを保持する enum。
/// enum ディスパッチにより async trait の複雑さを回避する。
pub enum LlmProvider {
    Anthropic(AnthropicClient),
    OpenAiCompat(OpenAiCompatClient),
}

impl LlmProvider {
    /// 環境変数から自動的にプロバイダーを選択する（上から優先）。
    /// ANTHROPIC_API_KEY  → Anthropic
    /// ANTHROPIC_BASE_URL → Anthropic（カスタムエンドポイント、プロキシ経由の場合はキー不要）
    /// OPENAI_API_KEY     → OpenAI 互換
    /// LLAMA_CPP_BASE_URL → llama.cpp サーバー（OpenAI 互換、API キー不要）
    /// OLLAMA_BASE_URL    → Ollama（OpenAI 互換、API キー不要）
    /// いずれも未設定     → `LlmError::NoApiKey`
    pub fn from_env() -> Result<Self, LlmError> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// `from_env` の本体。環境変数の参照を引数で受けるのは、
    /// テストでプロセス全体の環境変数を書き換えると並列実行される他テストと競合するため
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, LlmError> {
        // 空文字列・空白のみの環境変数を未設定として扱う。
        // `ANTHROPIC_API_KEY=""` のような設定漏れで空キーを送ったり、
        // 空の URL をパースエラーにしたりしないため。
        fn non_blank(var: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
            var(name).filter(|v| !v.trim().is_empty())
        }
        fn model_or(var: &dyn Fn(&str) -> Option<String>, name: &str, default: &str) -> String {
            non_blank(var, name).unwrap_or_else(|| default.to_owned())
        }
        /// キー付きプロバイダの base URL を決める。
        ///
        /// 「未設定」と「設定されているが空白」を区別する。後者を黙って既定エンドポイントに
        /// 置き換えると、自前プロバイダ向けのキーがベンダー宛てに送られてしまう
        /// （テンプレート変数が未展開のまま空で渡される構成で起こりうる）。
        fn keyed_base_url(
            var: &dyn Fn(&str) -> Option<String>,
            name: &str,
            default: &str,
        ) -> Result<Url, LlmError> {
            match var(name) {
                None => Ok(default.parse().expect("default URL is valid")),
                Some(value) if value.trim().is_empty() => {
                    Err(LlmError::Http(format!("invalid {name}: set but empty")))
                }
                Some(value) => parse_base_url(name, value.trim()),
            }
        }

        let anthropic_base = non_blank(&var, "ANTHROPIC_BASE_URL");
        let anthropic_key = non_blank(&var, "ANTHROPIC_API_KEY");

        // キーも base URL も無ければ Anthropic を選ばない。キーが無く base URL だけ空文字で
        // 設定されている場合も「未設定」と同義に扱う（プロキシ構成のテンプレート対策）
        if anthropic_key.is_some() || anthropic_base.is_some() {
            // ANTHROPIC_BASE_URL で Anthropic 互換 API のカスタムプロバイダを指定し、API キーを設定しない構成向けのフォールバック。
            // 認証が不要なプロバイダでも x-api-key フィールド自体は必須のものがあるため、ヘッダを省かずダミー値を送る。
            // プロバイダ側で無視される前提の値であり、秘密情報ではない
            let key = anthropic_key.unwrap_or_else(|| "proxy-managed".to_owned());
            let model = model_or(&var, "ANTHROPIC_MODEL", DEFAULT_ANTHROPIC_MODEL);
            let url = match anthropic_base {
                Some(u) => parse_base_url("ANTHROPIC_BASE_URL", &u)?,
                None => keyed_base_url(&var, "ANTHROPIC_BASE_URL", "https://api.anthropic.com")?,
            };
            return Ok(Self::Anthropic(AnthropicClient::new(key, model, url)));
        }

        if let Some(api_key) = non_blank(&var, "OPENAI_API_KEY") {
            // 不正な OPENAI_BASE_URL を黙って api.openai.com に置き換えると、
            // 別プロバイダー向けのキーを OpenAI へ送ってしまうためエラーにする。
            // 「設定されているが空」も同じ理由でエラーにする
            let base_url = keyed_base_url(&var, "OPENAI_BASE_URL", "https://api.openai.com/")?;
            let model = model_or(&var, "OPENAI_MODEL", "gpt-4o-mini");
            return Ok(Self::OpenAiCompat(OpenAiCompatClient::new(
                base_url,
                Some(api_key),
                model,
            )));
        }

        // llama.cpp サーバー: OpenAI 互換 API を持つがキー不要
        if let Some(url_str) = non_blank(&var, "LLAMA_CPP_BASE_URL") {
            let base_url = parse_base_url("LLAMA_CPP_BASE_URL", &url_str)?;
            let model = model_or(&var, "LLAMA_CPP_MODEL", "default");
            return Ok(Self::OpenAiCompat(OpenAiCompatClient::new(
                base_url, None, model,
            )));
        }

        // 何も設定がないときに localhost:11434 へ暗黙に接続すると、
        // 設定漏れが「接続失敗」として報告され原因が分かりにくい。明示設定時のみ使う
        if let Some(url_str) = non_blank(&var, "OLLAMA_BASE_URL") {
            let base_url = parse_base_url("OLLAMA_BASE_URL", &url_str)?;
            let model = model_or(&var, "OLLAMA_MODEL", "llama3");
            return Ok(Self::OpenAiCompat(OpenAiCompatClient::new(
                base_url, None, model,
            )));
        }

        Err(LlmError::NoApiKey)
    }

    pub async fn complete(
        &self,
        messages: Vec<Message>,
        config: &CompletionConfig,
    ) -> Result<String, LlmError> {
        match self {
            Self::Anthropic(c) => c.complete(messages, config).await,
            Self::OpenAiCompat(c) => c.complete(messages, config).await,
        }
    }
}

/// base URL の末尾に API パス（`/v1` を含む形と含まない形の両方を受け付ける）を連結する。
///
/// `Url::join` は末尾スラッシュのない base URL の最後のセグメントを置き換えるため、
/// `http://proxy/llm` が `http://proxy/v1/...` になりパスが落ちる。常にパスを連結する。
/// OpenAI SDK の慣習（`https://api.openai.com/v1` のように /v1 まで含める）と、
/// 本ツールの従来の書き方（/v1 を含めない）の両方を受け付けるため、末尾が /v1 なら /v1 を重ねない。
/// base は `parse_base_url` で http(s) かつ cannot-be-a-base でないことを確認済みのため、
/// `set_path` は失敗しない（失敗しうる URL は呼び出し前に弾いている）
fn api_endpoint(base: &Url, tail: &str) -> Url {
    let mut url = base.clone();
    let path = base.path().trim_end_matches('/');
    let prefix = if path.ends_with("/v1") { "" } else { "/v1" };
    url.set_path(&format!("{}{}/{}", path, prefix, tail));
    url
}

/// OpenAI 互換 API の chat completions エンドポイントを組み立てる。
fn chat_completions_endpoint(base: &Url) -> Url {
    api_endpoint(base, "chat/completions")
}

/// Anthropic の /v1/messages エンドポイントを組み立てる。
fn anthropic_messages_endpoint(base: &Url) -> Url {
    api_endpoint(base, "messages")
}

/// 環境変数で与えられたベース URL を解釈する。
/// エラー文に生の値を含めないのは、値に認証情報（userinfo）が含まれる場合に
/// エラーメッセージ経由で漏れるため。変数名のみで設定箇所を特定できるようにする。
fn parse_base_url(name: &str, value: &str) -> Result<Url, LlmError> {
    let url: Url = value
        .parse()
        .map_err(|_| LlmError::Http(format!("invalid {name}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.cannot_be_a_base() {
        return Err(LlmError::Http(format!("invalid {name}")));
    }
    Ok(url)
}

// ── Anthropic ────────────────────────────────────────────────────────────────

pub struct AnthropicClient {
    api_key: String,
    model: String,
    base_url: Url,
    http: Client,
}

impl AnthropicClient {
    pub fn new(api_key: String, model: String, base_url: Url) -> Self {
        Self {
            api_key,
            model,
            base_url,
            http: Client::builder()
                .timeout(ANTHROPIC_REQUEST_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .build()
                .expect("failed to build HTTP client"),
        }
    }

    pub async fn complete(
        &self,
        messages: Vec<Message>,
        config: &CompletionConfig,
    ) -> Result<String, LlmError> {
        // Anthropic は system メッセージをトップレベルに分離する。
        // 複数の system メッセージがある場合は全て連結し、情報が欠落しないようにする。
        let system_messages: Vec<&str> = messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_str())
            .collect();
        let system = system_messages.join("\n");
        let user_messages: Vec<_> = messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
            .collect();

        let max_tokens = config
            .max_tokens
            .saturating_add(ANTHROPIC_THINKING_ALLOWANCE);

        // temperature は送らない。現行モデルは既定値以外を 400 で拒否する。古いモデルにだけ送る形にしないのは、
        // ANTHROPIC_MODEL にはプロキシ独自の名前も入り、モデル名から対応可否を判定できないため。
        // effort も、未対応のモデル（Haiku 4.5 等）を指定した利用者の呼び出しが失敗しうるので、モデルの既定に任せる
        let body = serde_json::json!({
            "model": self.model,
            "max_tokens": max_tokens,
            "system": system,
            "messages": user_messages,
        });

        let endpoint = anthropic_messages_endpoint(&self.base_url);
        let resp = self
            .http
            .post(endpoint.as_str())
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .map_err(|e| LlmError::Http(e.to_string()))?;

        let status = resp.status().as_u16();
        let text = read_capped(resp, MAX_RESPONSE_BYTES).await?;

        if status >= 400 {
            return Err(LlmError::Api {
                status,
                message: preview(&text),
            });
        }

        parse_anthropic_response(&text, max_tokens)
    }
}

fn parse_anthropic_response(text: &str, max_tokens: u32) -> Result<String, LlmError> {
    #[derive(Deserialize)]
    struct Resp {
        content: Vec<ContentBlock>,
        stop_reason: Option<String>,
        // stop_reason が refusal のときだけ入る。その場合でも null のことがある
        stop_details: Option<StopDetails>,
    }
    #[derive(Deserialize)]
    struct StopDetails {
        category: Option<String>,
    }
    #[derive(Deserialize)]
    struct ContentBlock {
        #[serde(rename = "type")]
        kind: String,
        text: Option<String>,
    }

    let resp: Resp = serde_json::from_str(text)
        .map_err(|e| LlmError::Parse(format!("{}: {}", e, preview_truncated(text, 500))))?;
    // 安全性の分類器による拒否は HTTP 200 で返り、途中までの本文が付くこともある。
    // そのまま返すと、打ち切られた文章を正常な要約や回答として扱ってしまう
    if resp.stop_reason.as_deref() == Some("refusal") {
        let category = resp
            .stop_details
            .and_then(|d| d.category)
            .unwrap_or_else(|| "unspecified".to_owned());
        return Err(LlmError::Parse(format!(
            "model refused (category: {})",
            preview(&category)
        )));
    }
    let truncated = resp.stop_reason.as_deref() == Some("max_tokens");
    let mut acc: Option<String> = None;
    for block in resp.content {
        if block.kind == "text" {
            if let Some(t) = block.text {
                match &mut acc {
                    Some(s) => s.push_str(&t),
                    None => acc = Some(t),
                }
            }
        }
    }
    let output = acc;
    match (output, truncated) {
        (output, true) => Err(LlmError::Truncated {
            max_tokens,
            partial: output.unwrap_or_default(),
        }),
        (Some(output), false) => Ok(output),
        (None, false) => Err(LlmError::Parse("no text content in response".into())),
    }
}

// ── OpenAI 互換（OpenAI / Ollama / LM Studio）────────────────────────────────

pub struct OpenAiCompatClient {
    base_url: Url,
    api_key: Option<String>,
    model: String,
    http: Client,
}

impl OpenAiCompatClient {
    pub fn new(base_url: Url, api_key: Option<String>, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
            http: Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .connect_timeout(CONNECT_TIMEOUT)
                .use_rustls_tls()
                .build()
                .expect("failed to build HTTP client"),
        }
    }

    pub async fn complete(
        &self,
        messages: Vec<Message>,
        config: &CompletionConfig,
    ) -> Result<String, LlmError> {
        let msgs: Vec<_> = messages
            .iter()
            .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
            .collect();

        let body = serde_json::json!({
            "model": self.model,
            "max_tokens": config.max_tokens,
            "temperature": config.temperature,
            "messages": msgs,
        });

        let endpoint = chat_completions_endpoint(&self.base_url);

        let mut req = self.http.post(endpoint.as_str()).json(&body);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| LlmError::Http(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = read_capped(resp, MAX_RESPONSE_BYTES).await?;

        if status >= 400 {
            return Err(LlmError::Api {
                status,
                message: preview(&text),
            });
        }

        parse_openai_response(&text, config.max_tokens)
    }
}

fn parse_openai_response(text: &str, max_tokens: u32) -> Result<String, LlmError> {
    #[derive(Deserialize)]
    struct Resp {
        choices: Vec<Choice>,
    }
    #[derive(Deserialize)]
    struct Choice {
        message: MsgContent,
        finish_reason: Option<String>,
    }
    #[derive(Deserialize)]
    struct MsgContent {
        // tool_calls のみの応答や拒否応答では content が null になる
        content: Option<String>,
        refusal: Option<String>,
    }

    let resp: Resp = serde_json::from_str(text)
        .map_err(|e| LlmError::Parse(format!("{}: {}", e, preview_truncated(text, 500))))?;
    let choice = resp
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| LlmError::Parse("no choices in response".into()))?;
    let finish_reason = choice.finish_reason.as_deref();
    match (choice.message.content, choice.message.refusal) {
        (content, _) if finish_reason == Some("length") => Err(LlmError::Truncated {
            max_tokens,
            partial: content.unwrap_or_default(),
        }),
        (Some(content), _) => Ok(content),
        (None, Some(refusal)) => Err(LlmError::Parse(format!(
            "model refused: {}",
            preview(&refusal)
        ))),
        (None, None) => Err(LlmError::Parse(format!(
            "no text content in response (finish_reason={})",
            finish_reason.unwrap_or("none")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn chat_completions_endpoint_keeps_base_path() {
        for (base, expected) in [
            (
                "https://api.openai.com/",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://api.openai.com",
                "https://api.openai.com/v1/chat/completions",
            ),
            // 末尾スラッシュなしのパスが Url::join で落ちていたケース
            (
                "http://proxy.local/llm",
                "http://proxy.local/llm/v1/chat/completions",
            ),
            (
                "http://proxy.local/llm/",
                "http://proxy.local/llm/v1/chat/completions",
            ),
            // OpenAI SDK の慣習どおり /v1 まで含めた base URL
            (
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://api.groq.com/openai/v1/",
                "https://api.groq.com/openai/v1/chat/completions",
            ),
            (
                "http://localhost:11434/",
                "http://localhost:11434/v1/chat/completions",
            ),
        ] {
            let url: Url = base.parse().unwrap();
            assert_eq!(chat_completions_endpoint(&url).as_str(), expected, "{base}");
        }
    }

    /// 1 リクエストだけ受けて固定レスポンスを返すローカル HTTP サーバー。
    /// 外部ネットワークに依存せずクライアントの送受信を検証するために使う。
    /// 戻り値の JoinHandle は受信したリクエストボディ（JSON）を返す
    async fn mock_server(
        status: u16,
        body: impl Into<String>,
    ) -> (String, tokio::task::JoinHandle<serde_json::Value>) {
        // spawn したタスクへ所有権ごと渡す（'static 参照を作るために leak しない）
        let body: String = body.into();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let (header_end, content_length) = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "connection closed before headers");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                    let len = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map(|v| v.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    break (pos + 4, len);
                }
            };
            while buf.len() < header_end + content_length {
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "connection closed before body");
                buf.extend_from_slice(&chunk[..n]);
            }
            let resp = format!(
                "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            serde_json::from_slice(&buf[header_end..header_end + content_length]).unwrap()
        });
        (format!("http://{}/", addr), handle)
    }

    fn anthropic(base: String) -> AnthropicClient {
        AnthropicClient::new("k".into(), "m".into(), Url::parse(&base).unwrap())
    }

    fn openai(base: String) -> OpenAiCompatClient {
        OpenAiCompatClient::new(base.parse().unwrap(), None, "m".into())
    }

    fn msgs() -> Vec<Message> {
        vec![Message::system("sys"), Message::user("hi")]
    }

    /// 巨大な HTML エラーページ（captive portal / 誤設定プロキシ）がそのままエラーに載らない。
    /// ESC シーケンスは端末に渡る前に除去され、長さは上限で切られる
    #[tokio::test]
    async fn huge_error_body_is_capped_and_stripped_for_both_providers() {
        // 先頭に ESC シーケンス、続いて上限（1MiB）を超える本文
        let huge = format!(
            "\u{1b}]52;c;AAAA\u{7}\u{9b}31mpwned{}",
            "x".repeat(MAX_RESPONSE_BYTES * 2)
        );
        let (base, _req) = mock_server(502, huge.clone()).await;
        let err = anthropic(base)
            .complete(msgs(), &CompletionConfig::default())
            .await
            .unwrap_err();
        let LlmError::Api { status, message } = err else {
            panic!("expected Api, got {err:?}")
        };
        assert_eq!(status, 502);
        assert!(
            message.chars().count() <= 2000,
            "{} chars",
            message.chars().count()
        );
        for bad in ['\u{1b}', '\u{7}', '\u{9b}'] {
            assert!(!message.contains(bad), "{bad:?} が残っている");
        }
        assert!(
            message.contains("pwned"),
            "制御文字を除いた本文の先頭は残る: {message}"
        );

        let (base, _req) = mock_server(502, huge).await;
        let err = openai(base)
            .complete(msgs(), &CompletionConfig::default())
            .await
            .unwrap_err();
        let LlmError::Api { message, .. } = err else {
            panic!("expected Api, got {err:?}")
        };
        assert!(message.chars().count() <= 2000);
        assert!(!message.contains('\u{1b}'));
    }

    /// 成功ステータスでも JSON として壊れていれば、本文の先頭だけを制御文字なしで載せる
    #[tokio::test]
    async fn unparsable_success_body_is_previewed_not_dumped() {
        let junk = format!("\u{1b}[2J{}", "y".repeat(100_000));
        let (base, _req) = mock_server(200, junk).await;
        let err = openai(base)
            .complete(msgs(), &CompletionConfig::default())
            .await
            .unwrap_err();
        let LlmError::Parse(message) = err else {
            panic!("expected Parse, got {err:?}")
        };
        assert!(
            message.chars().count() < 1000,
            "{} chars",
            message.chars().count()
        );
        assert!(!message.contains('\u{1b}'));
    }

    /// 現行の Claude が拒否する temperature を送らず、思考の分を max_tokens に上乗せすること
    #[tokio::test]
    async fn anthropic_omits_temperature_and_reserves_thinking_tokens() {
        let (base, req) = mock_server(
            200,
            r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#,
        )
        .await;
        let out = anthropic(base)
            .complete(msgs(), &CompletionConfig::extraction())
            .await
            .unwrap();
        assert_eq!(out, "ok");
        let body = req.await.unwrap();
        assert!(body.get("temperature").is_none(), "{body}");
        assert_eq!(body["max_tokens"], 4096 + ANTHROPIC_THINKING_ALLOWANCE);
        assert_eq!(body["system"], "sys");
    }

    #[tokio::test]
    async fn anthropic_max_tokens_stop_is_truncated() {
        let (base, _req) = mock_server(
            200,
            r#"{"content":[{"type":"text","text":"{\"a\": "}],"stop_reason":"max_tokens"}"#,
        )
        .await;
        let err = anthropic(base)
            .complete(msgs(), &CompletionConfig::default())
            .await
            .unwrap_err();
        match err {
            LlmError::Truncated {
                max_tokens,
                partial,
            } => {
                // 利用者に見せる値は、実際に送った上限と一致させる
                assert_eq!(max_tokens, 1024 + ANTHROPIC_THINKING_ALLOWANCE);
                assert_eq!(partial, "{\"a\": ");
            }
            other => panic!("expected Truncated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn openai_length_finish_is_truncated() {
        let (base, req) = mock_server(
            200,
            r#"{"choices":[{"message":{"content":"{\"a\""},"finish_reason":"length"}]}"#,
        )
        .await;
        let err = openai(base)
            .complete(msgs(), &CompletionConfig::extraction())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                LlmError::Truncated {
                    max_tokens: 4096,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(req.await.unwrap()["temperature"], 0.0);
    }

    #[tokio::test]
    async fn openai_null_content_is_parse_error_not_panic() {
        let (base, _req) = mock_server(
            200,
            r#"{"choices":[{"message":{"content":null,"tool_calls":[]},"finish_reason":"tool_calls"}]}"#,
        )
        .await;
        let err = openai(base)
            .complete(msgs(), &CompletionConfig::default())
            .await
            .unwrap_err();
        match err {
            LlmError::Parse(m) => assert!(m.contains("tool_calls"), "{m}"),
            other => panic!("expected Parse, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn openai_refusal_is_reported() {
        let (base, _req) = mock_server(
            200,
            r#"{"choices":[{"message":{"content":null,"refusal":"no"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let err = openai(base)
            .complete(msgs(), &CompletionConfig::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("refused"), "{err}");
    }

    #[tokio::test]
    async fn openai_normal_response() {
        let (base, _req) = mock_server(
            200,
            r#"{"choices":[{"message":{"content":"hello"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let out = openai(base)
            .complete(msgs(), &CompletionConfig::default())
            .await
            .unwrap();
        assert_eq!(out, "hello");
    }

    fn provider_from(pairs: &[(&str, &str)]) -> Result<LlmProvider, LlmError> {
        let vars: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        LlmProvider::from_vars(|k| vars.get(k).cloned())
    }

    #[test]
    fn from_env_without_any_config_is_no_api_key() {
        assert!(matches!(provider_from(&[]), Err(LlmError::NoApiKey)));
        // モデル名だけでは接続先が決まらないので選択しない
        assert!(matches!(
            provider_from(&[("OLLAMA_MODEL", "llama3")]),
            Err(LlmError::NoApiKey)
        ));
    }

    #[test]
    fn from_env_uses_ollama_only_when_base_url_set() {
        let p = provider_from(&[("OLLAMA_BASE_URL", "http://localhost:11434/")]).unwrap();
        match p {
            LlmProvider::OpenAiCompat(c) => {
                assert_eq!(c.base_url.as_str(), "http://localhost:11434/");
                assert!(c.api_key.is_none());
            }
            LlmProvider::Anthropic(_) => panic!("expected OpenAI compat"),
        }
    }

    #[test]
    fn from_env_rejects_invalid_base_urls() {
        assert!(matches!(
            provider_from(&[("OLLAMA_BASE_URL", "not a url")]),
            Err(LlmError::Http(_))
        ));
        assert!(matches!(
            provider_from(&[("OPENAI_API_KEY", "k"), ("OPENAI_BASE_URL", "::bad")]),
            Err(LlmError::Http(_))
        ));
    }

    /// base URL が「設定されているが空」のとき、キー付きプロバイダでは黙って既定エンドポイントへ
    /// 送らずエラーにする（未展開のテンプレート変数で別ベンダーへキーが飛ぶのを防ぐ）
    #[test]
    fn blank_base_url_with_key_is_an_error_not_the_vendor_default() {
        for (key, base) in [
            ("OPENAI_API_KEY", "OPENAI_BASE_URL"),
            ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"),
        ] {
            for blank in ["", "   "] {
                let err = match provider_from(&[(key, "k"), (base, blank)]) {
                    Err(e) => e,
                    Ok(_) => panic!("{key}/{base}: expected an error, got a provider"),
                };
                assert!(
                    matches!(&err, LlmError::Http(m) if m.contains(base)),
                    "{key}/{base}: {err:?}"
                );
            }
        }

        // キーが無く base URL だけ空文字の場合は「未設定」として扱い、プロバイダを選ばない
        assert!(matches!(
            provider_from(&[("ANTHROPIC_BASE_URL", "")]),
            Err(LlmError::NoApiKey)
        ));
    }

    #[test]
    fn from_env_anthropic_base_url_only_uses_placeholder_key() {
        let p = provider_from(&[("ANTHROPIC_BASE_URL", "http://proxy.local")]).unwrap();
        match p {
            LlmProvider::Anthropic(c) => {
                assert_eq!(c.api_key, "proxy-managed");
                assert_eq!(c.base_url.as_str(), "http://proxy.local/");
            }
            LlmProvider::OpenAiCompat(_) => panic!("expected Anthropic"),
        }
    }

    #[test]
    fn from_env_priority_prefers_anthropic_then_openai() {
        let p = provider_from(&[
            ("OPENAI_API_KEY", "o"),
            ("OLLAMA_BASE_URL", "http://localhost:11434/"),
        ])
        .unwrap();
        match p {
            LlmProvider::OpenAiCompat(c) => assert_eq!(c.api_key.as_deref(), Some("o")),
            LlmProvider::Anthropic(_) => panic!("expected OpenAI"),
        }
        let p = provider_from(&[("ANTHROPIC_API_KEY", "a"), ("OPENAI_API_KEY", "o")]).unwrap();
        assert!(matches!(p, LlmProvider::Anthropic(_)));
    }

    /// 複数の system メッセージが実際に送信本文で連結されること。
    /// テスト内で join を再実装すると、実装が `.find()` に戻っても通ってしまうため、
    /// モックサーバーで受信したリクエスト本文を検証する
    #[tokio::test]
    async fn anthropic_joins_all_system_and_text_blocks() {
        let (base, req) = mock_server(
            200,
            r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#,
        )
        .await;
        let msgs = [
            Message::system("sys1"),
            Message::system("sys2"),
            Message::user("hi"),
        ];
        let out = anthropic(base)
            .complete(msgs.to_vec(), &CompletionConfig::default())
            .await
            .unwrap();
        assert_eq!(out, "ok");
        let body = req.await.unwrap();
        assert_eq!(body["system"], "sys1\nsys2");
        // system はトップレベルへ分離され、messages には user だけが残る
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn parse_anthropic_concatenates_all_text_blocks() {
        let out = parse_anthropic_response(
            r#"{"content":[{"type":"text","text":"a"},{"type":"tool_use"},{"type":"text","text":"b"}],"stop_reason":"end_turn"}"#,
            1024,
        )
        .unwrap();
        assert_eq!(out, "ab");
    }

    /// 現行モデルは本文の前に thinking ブロックを返す（既定では中身が空）
    #[test]
    fn parse_anthropic_skips_thinking_blocks() {
        let out = parse_anthropic_response(
            r#"{"content":[{"type":"thinking","thinking":"","signature":"s"},{"type":"text","text":"a"}],"stop_reason":"end_turn","stop_details":null}"#,
            1024,
        )
        .unwrap();
        assert_eq!(out, "a");
    }

    /// 思考だけで上限を使い切った応答は、本文なしの Truncated になる
    #[test]
    fn parse_anthropic_thinking_only_max_tokens_is_truncated_with_empty_partial() {
        let err = parse_anthropic_response(
            r#"{"content":[{"type":"thinking","thinking":"","signature":"s"}],"stop_reason":"max_tokens"}"#,
            1024,
        )
        .unwrap_err();
        assert!(
            matches!(&err, LlmError::Truncated { partial, .. } if partial.is_empty()),
            "{err:?}"
        );
    }

    /// 拒否は HTTP 200 で返る。途中までの本文があっても成功として返さない
    #[test]
    fn parse_anthropic_refusal_is_an_error_even_with_partial_text() {
        for (json, expected) in [
            (
                r#"{"content":[],"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber"}}"#,
                "cyber",
            ),
            (
                r#"{"content":[{"type":"text","text":"half"}],"stop_reason":"refusal","stop_details":null}"#,
                "unspecified",
            ),
        ] {
            let err = parse_anthropic_response(json, 1024)
                .unwrap_err()
                .to_string();
            assert!(err.contains("refused"), "{err}");
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn from_vars_treats_blank_values_as_unset() {
        assert!(matches!(
            provider_from(&[("ANTHROPIC_API_KEY", "  ")]),
            Err(LlmError::NoApiKey)
        ));
        assert!(matches!(
            provider_from(&[("OLLAMA_BASE_URL", "   ")]),
            Err(LlmError::NoApiKey)
        ));
        let p = provider_from(&[("ANTHROPIC_API_KEY", "k"), ("ANTHROPIC_MODEL", "  ")]).unwrap();
        match p {
            LlmProvider::Anthropic(c) => assert_eq!(c.model, DEFAULT_ANTHROPIC_MODEL),
            _ => panic!("expected Anthropic"),
        }
    }

    #[test]
    fn parse_base_url_rejects_non_http_and_opaque() {
        assert!(matches!(
            parse_base_url("X", "ftp://host/"),
            Err(LlmError::Http(_))
        ));
        assert!(matches!(
            parse_base_url("X", "mailto:a@b.c"),
            Err(LlmError::Http(_))
        ));
        assert!(parse_base_url("X", "https://api.example.com/").is_ok());
    }
}
