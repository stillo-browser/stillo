use anyhow::{anyhow, Result};
use serde_json::Value;
use stillo_fetcher::web_search;

/// search_web MCP ツール: Web検索して結果をMarkdownまたはJSONで返す。
///
/// バックエンドは環境変数で切替（SEARXNG_URL / BRAVE_API_KEY / STILLO_SEARCH_BACKEND）。
/// ブロックページは空結果ではなくエラーとして返し、LLM 側の誤認を防ぐ。
pub const MAX_RESULTS: usize = 50;

pub async fn run(args: &Value) -> Result<String> {
    let query = args["query"]
        .as_str()
        .ok_or_else(|| anyhow!("missing 'query'"))?;
    if query.trim().is_empty() {
        return Err(anyhow!("'query' must not be empty"));
    }
    let format = args["format"].as_str().unwrap_or("markdown");
    if !matches!(format, "markdown" | "links") {
        return Err(anyhow!(
            "unsupported 'format' '{}': expected one of markdown, links",
            format
        ));
    }

    let results = web_search(query).await.map_err(|e| anyhow!("{}", e))?;
    let results: Vec<_> = results.into_iter().take(MAX_RESULTS).collect();

    match format {
        "links" => {
            let json: Vec<_> = results
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "title": r.title,
                        "url": r.url.as_str(),
                        "snippet": r.snippet,
                        "display_url": r.display_url,
                    })
                })
                .collect();
            Ok(serde_json::to_string_pretty(&json)?)
        }
        _ => Ok(stillo_fetcher::results_to_markdown(query, &results)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn empty_query_rejected_before_fetch() {
        let err = run(&json!({"query": "  "})).await.unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[tokio::test]
    async fn unknown_format_rejected_before_fetch() {
        let err = run(&json!({"query": "x", "format": "yaml"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unsupported 'format'"), "{err}");
    }
}
