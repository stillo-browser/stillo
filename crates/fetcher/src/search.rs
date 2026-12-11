//! Web検索のフェッチチェーン。
//!
//! バックエンドの優先順位は環境変数で決まる:
//! 1. `STILLO_SEARCH_BACKEND=ddg|searxng|brave` — 指定した1つだけを使う
//! 2. `SEARXNG_URL` が設定されていれば先頭に SearXNG を追加
//! 3. `BRAVE_API_KEY` が設定されていれば Brave Search API を追加
//! 4. DuckDuckGo HTML は常に末尾のフォールバック
//!
//! ブロックページは「空結果」ではなくエラーとして伝播させ、
//! 次のバックエンドへフォールバックする。全てブロックされた場合は
//! 何が起きたか（各バックエンドの失敗理由）をまとめて返す。

use std::time::Duration;
use thiserror::Error;
use url::Url;

use stillo_core::search::{
    detect_blocked_page, parse_brave_results, parse_ddg_results_checked, parse_searxng_results,
    render_results_markdown, searxng_unresponsive_engines, SearchResult,
};

use crate::{HttpConfig, HttpFetcher};

const DDG_HTML_ENDPOINT: &str = "https://html.duckduckgo.com/html/";

#[derive(Clone)]
pub enum SearchBackend {
    DuckDuckGo,
    Searxng { base_url: Url },
    Brave { api_key: String },
}

// Brave の API キーは Debug 出力で漏らさない。`DelegationTarget`（core）と同方針で伏せる
impl std::fmt::Debug for SearchBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const REDACTED: &str = "<redacted>";
        match self {
            Self::DuckDuckGo => f.debug_struct("DuckDuckGo").finish(),
            Self::Searxng { base_url } => f
                .debug_struct("Searxng")
                .field("base_url", &base_url.as_str())
                .finish(),
            Self::Brave { .. } => f.debug_struct("Brave").field("api_key", &REDACTED).finish(),
        }
    }
}

impl SearchBackend {
    /// 環境変数からバックエンドチェーンを構築する（優先順・重複なし）。
    ///
    /// `STILLO_SEARCH_BACKEND` で単独指定された場合はその1つのみ返す。
    pub fn from_env() -> Vec<SearchBackend> {
        if let Ok(single) = std::env::var("STILLO_SEARCH_BACKEND") {
            match single.trim().to_lowercase().as_str() {
                "ddg" | "duckduckgo" => return vec![SearchBackend::DuckDuckGo],
                "searxng" => {
                    if let Some(base_url) = searxng_base_url() {
                        return vec![SearchBackend::Searxng { base_url }];
                    }
                    tracing::warn!("STILLO_SEARCH_BACKEND=searxng だが SEARXNG_URL が未設定。デフォルトチェーンにフォールバック");
                }
                "brave" => {
                    if let Some(key) = std::env::var("BRAVE_API_KEY")
                        .ok()
                        .filter(|k| !k.is_empty())
                    {
                        return vec![SearchBackend::Brave { api_key: key }];
                    }
                    tracing::warn!("STILLO_SEARCH_BACKEND=brave だが BRAVE_API_KEY が未設定。デフォルトチェーンにフォールバック");
                }
                other => {
                    tracing::warn!(
                        "未知の STILLO_SEARCH_BACKEND={:?}。デフォルトチェーンを使用",
                        other
                    );
                }
            }
        }

        let mut backends = Vec::new();
        if let Some(base_url) = searxng_base_url() {
            backends.push(SearchBackend::Searxng { base_url });
        }
        if let Some(key) = std::env::var("BRAVE_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
        {
            backends.push(SearchBackend::Brave { api_key: key });
        }
        backends.push(SearchBackend::DuckDuckGo);
        backends
    }

    fn name(&self) -> &'static str {
        match self {
            SearchBackend::DuckDuckGo => "duckduckgo",
            SearchBackend::Searxng { .. } => "searxng",
            SearchBackend::Brave { .. } => "brave",
        }
    }
}

/// SEARXNG_URL の末尾スラッシュを正規化して返す。
fn searxng_base_url() -> Option<Url> {
    std::env::var("SEARXNG_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| {
            let normalized = if s.ends_with('/') {
                s
            } else {
                format!("{}/", s)
            };
            normalized.parse::<Url>().ok()
        })
}

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("all search backends failed: {0}")]
    AllBlocked(String),
    #[error("http error: {0}")]
    Http(String),
    #[error("invalid query URL")]
    InvalidQuery,
}

/// 検索チェーン全体の既定の期限（秒）。バックエンドを順に試すため、1つ分より長く取る
pub const DEFAULT_SEARCH_TIMEOUT_SECS: u64 = 25;

/// 1 バックエンドあたりの HTTP タイムアウト（秒）。
/// 全体の期限と同じ値にすると、先頭が固まった時点で残りを試さずに終わってしまうため、
/// 常に全体の期限より短い固定値にする
const PER_BACKEND_TIMEOUT_SECS: u64 = 20;

/// 検索クエリをバックエンドチェーンで実行し、最初の成功結果を返す。
pub async fn web_search(query: &str) -> Result<Vec<SearchResult>, SearchError> {
    web_search_with_timeout(query, DEFAULT_SEARCH_TIMEOUT_SECS).await
}

/// 全体の期限付き検索。期限を過ぎたら残りのバックエンドを諦めてエラーを返す。
/// 1 バックエンドあたりのタイムアウトは固定で、全体の期限とは独立に持つ。
pub async fn web_search_with_timeout(
    query: &str,
    timeout_secs: u64,
) -> Result<Vec<SearchResult>, SearchError> {
    let total = timeout_secs.max(1);
    match tokio::time::timeout(Duration::from_secs(total), web_search_inner(query)).await {
        Ok(result) => result,
        Err(_) => Err(SearchError::AllBlocked(format!(
            "timed out after {}s; later backends were not tried",
            total
        ))),
    }
}

/// 1 回の検索で返す結果の上限。バックエンドが数千件を返しても、MCP 経由で
/// クライアントのコンテキストを占有しないよう打ち切る
pub const MAX_SEARCH_RESULTS: usize = 100;

fn cap_results(mut results: Vec<SearchResult>) -> Vec<SearchResult> {
    results.truncate(MAX_SEARCH_RESULTS);
    results
}

async fn web_search_inner(query: &str) -> Result<Vec<SearchResult>, SearchError> {
    let backends = SearchBackend::from_env();
    let config = HttpConfig {
        timeout_secs: PER_BACKEND_TIMEOUT_SECS,
        ..Default::default()
    };
    let fetcher = HttpFetcher::new(config);

    let mut failures: Vec<String> = Vec::new();
    for backend in &backends {
        match search_with(&fetcher, backend, query).await {
            Ok(results) => {
                // 先行バックエンドがブロックされた後で成功した場合、経路をログに残す
                if !failures.is_empty() {
                    tracing::warn!(
                        "search backend fell back to {} after failures: {:?}",
                        backend.name(),
                        failures
                    );
                }
                return Ok(cap_results(results));
            }
            Err(e) => {
                tracing::debug!("search backend {} failed: {}", backend.name(), e);
                failures.push(format!("{}: {}", backend.name(), e));
            }
        }
    }

    // 代替バックエンドが設定されていない場合だけ、設定方法を案内する。
    // 既に設定済みの利用者に「設定せよ」と言うと誤った案内になる
    if backends.len() == 1 {
        failures.push(
            "no alternative backend configured; set SEARXNG_URL or BRAVE_API_KEY for a more reliable search"
                .to_owned(),
        );
    }

    Err(SearchError::AllBlocked(failures.join("; ")))
}

/// 単一バックエンドで検索を実行する。
///
/// ブロック検出・パース失敗は Err として返し、チェーン側のフォールバック判断に委ねる。
/// 「結果0件」は正当な Ok(vec![]) として返す（ブロックとは区別する）。
async fn search_with(
    fetcher: &HttpFetcher,
    backend: &SearchBackend,
    query: &str,
) -> Result<Vec<SearchResult>, SearchError> {
    match backend {
        SearchBackend::DuckDuckGo => {
            let mut url = Url::parse(DDG_HTML_ENDPOINT).map_err(|_| SearchError::InvalidQuery)?;
            url.query_pairs_mut().append_pair("q", query.trim());
            let raw = fetcher
                .fetch(&url)
                .await
                .map_err(|e| SearchError::Http(e.to_string()))?;
            let html = String::from_utf8_lossy(&raw.bytes);
            if detect_blocked_page(raw.status, &html) {
                return Err(SearchError::Http(format!(
                    "blocked (HTTP {} challenge page)",
                    raw.status
                )));
            }
            // 結果ブロックがあるのに 1 件も取り出せない場合は、マークアップ変更かブロックページの
            // 可能性が高い。「0 件」と誤認せず Err にして次のバックエンドへフォールバックさせる
            parse_ddg_results_checked(&html)
                .map_err(|e| SearchError::Http(format!("unrecognized DuckDuckGo markup: {}", e)))
        }
        SearchBackend::Searxng { base_url } => {
            let mut url = base_url
                .join("search")
                .map_err(|_| SearchError::InvalidQuery)?;
            url.query_pairs_mut()
                .append_pair("q", query.trim())
                .append_pair("format", "json");
            let raw = fetcher
                .fetch(&url)
                .await
                .map_err(|e| SearchError::Http(e.to_string()))?;
            let text = String::from_utf8_lossy(&raw.bytes);
            if detect_blocked_page(raw.status, &text) {
                return Err(SearchError::Http(format!(
                    "blocked (HTTP {} challenge page)",
                    raw.status
                )));
            }
            let results = parse_searxng_results(&text)
                .ok_or_else(|| SearchError::Http("invalid SearXNG JSON response".into()))?;
            // 上流エンジンが全て落ちた（CAPTCHA・タイムアウト等）場合も results は空で返る。
            // 「0件」と誤認せず次のバックエンドへフォールバックさせる
            if results.is_empty() {
                let unresponsive = searxng_unresponsive_engines(&text);
                if !unresponsive.is_empty() {
                    return Err(SearchError::Http(format!(
                        "no results; unresponsive engines: {}",
                        unresponsive.join(", ")
                    )));
                }
            }
            Ok(results)
        }
        SearchBackend::Brave { api_key } => {
            let mut url = Url::parse("https://api.search.brave.com/res/v1/web/search")
                .map_err(|_| SearchError::InvalidQuery)?;
            url.query_pairs_mut().append_pair("q", query.trim());
            let raw = fetcher
                .fetch_with_headers(
                    &url,
                    &[
                        ("Accept", "application/json"),
                        ("X-Subscription-Token", api_key),
                    ],
                )
                .await
                .map_err(|e| SearchError::Http(e.to_string()))?;
            let text = String::from_utf8_lossy(&raw.bytes);
            if detect_blocked_page(raw.status, &text) {
                return Err(SearchError::Http(format!("blocked (HTTP {})", raw.status)));
            }
            parse_brave_results(&text)
                .ok_or_else(|| SearchError::Http("invalid Brave Search JSON response".into()))
        }
    }
}

/// 検索結果をMarkdown文字列として返す（dump/TUI表示用）。
pub fn results_to_markdown(query: &str, results: &[SearchResult]) -> String {
    render_results_markdown(query, results)
}

/// テスト用にタイムアウトを短縮したフェッチャ構成を作る（未使用時はDurationのみ）。
#[allow(dead_code)]
fn short_timeout() -> Duration {
    Duration::from_secs(5)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn mock_searxng(body: &'static str) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).await.ok();
        });
        Url::parse(&format!("http://127.0.0.1:{}/", port)).unwrap()
    }

    #[tokio::test]
    async fn searxng_empty_results_with_unresponsive_engines_is_error() {
        let base_url =
            mock_searxng(r#"{"results": [], "unresponsive_engines": [["google", "CAPTCHA"]]}"#)
                .await;
        let fetcher = HttpFetcher::new(HttpConfig::default());
        let err = search_with(&fetcher, &SearchBackend::Searxng { base_url }, "rust")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("google"), "{err}");
    }

    #[tokio::test]
    async fn searxng_empty_results_without_unresponsive_engines_is_ok() {
        let base_url = mock_searxng(r#"{"results": [], "unresponsive_engines": []}"#).await;
        let fetcher = HttpFetcher::new(HttpConfig::default());
        let results = search_with(&fetcher, &SearchBackend::Searxng { base_url }, "rust")
            .await
            .unwrap();
        assert!(results.is_empty());
    }
}
