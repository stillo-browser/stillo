//! LLM の JSON 出力の正規化。CLI (`extract --format json`) と MCP (`extract_structured`) で
//! 同じ検証を通すために 1 箇所にまとめる。

use crate::client::LlmError;

/// ```json ... ``` のフェンスを外す。外側の 1 組だけを取り除く。
/// "Return JSON only" と指示しても多くのモデルがフェンスで囲んで返すため。
pub fn strip_code_fence(s: &str) -> &str {
    let t = s.trim();
    let Some(rest) = t.strip_prefix("```") else {
        return t;
    };
    let Some(inner) = rest.strip_suffix("```") else {
        return t;
    };
    // 開始フェンスの言語指定（json 等）は最初の改行までなので読み飛ばす
    match inner.split_once('\n') {
        Some((_lang, body)) => body.trim(),
        None => inner.trim(),
    }
}

/// LLM の出力を JSON として検証し、整形した文字列を返す。
/// パースできない出力を成功として返すと、呼び出し側が壊れたデータを正しい抽出結果と誤認するためエラーにする。
/// エラー文には生出力の先頭を含める（原因調査用）が、端末へ流れる経路があるため制御文字は除去する。
pub fn normalize_json_output(output: &str) -> Result<String, LlmError> {
    let body = strip_code_fence(output);
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        return Ok(pretty(&value));
    }
    // フェンス剥離後も全体パースが失敗したら、本文中の平衡した {...} / [...] 断片を探す。
    // 「Here is the JSON: {...}」のような前置き付き応答を受け付けるためだが、
    // 有効な断片がなければ従来どおり拒否する（散文を成功として通さない）。
    // フェンスが閉じていない場合は strip_code_fence が剥がせないため、元の出力全体からも探す
    for candidate in [body, output] {
        if let Some((_span, value)) = best_json_span(&balanced_spans(candidate)) {
            return Ok(pretty(&value));
        }
    }
    let cleaned = stillo_core::strip_control_chars(output);
    let preview: String = cleaned.chars().take(500).collect();
    let reason = serde_json::from_str::<serde_json::Value>(body)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    Err(LlmError::Parse(format!(
        "LLM output is not valid JSON ({}). Raw output ({} chars):\n{}",
        reason,
        output.chars().count(),
        preview
    )))
}

/// 整形出力。pretty 化は失敗しない（Value は常にシリアライズ可能）が、unwrap を避けて compact にフォールバックする
fn pretty(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// 文字列リテラル内の括弧を数えない形で、トップレベルの平衡した `{...}` / `[...]` をすべて列挙する。
///
/// 対応の取れない閉じ括弧（文章中の `]` など）は無視して走査を続ける。以前は最初の不整合で
/// 諦めていたため、前置きに `]` があるだけで後続の有効な JSON を取り逃していた。
fn balanced_spans(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut spans = Vec::new();
    // (開き括弧, 開始位置)
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => {
                if !stack.is_empty() {
                    in_str = true;
                }
            }
            b'{' | b'[' => stack.push((b, i)),
            b'}' | b']' => {
                let Some((open, start)) = stack.pop() else {
                    continue;
                };
                let matched = (open == b'{' && b == b'}') || (open == b'[' && b == b']');
                if !matched {
                    continue;
                }
                if stack.is_empty() {
                    spans.push(&s[start..=i]);
                }
            }
            _ => {}
        }
    }
    spans
}

/// 平衡した断片のうち、抽出結果として採用するものを選ぶ。
///
/// オブジェクトを優先するのは、文章中の `[1]` や `[true]` のような引用・言及が配列として
/// 妥当な JSON になり、「先頭の断片を採用」だと引用を結果として返してしまうため。
/// 同じ種類なら長いもの（情報量が多い）、同じ長さなら後ろのものを採る。
fn best_json_span<'a>(candidates: &[&'a str]) -> Option<(&'a str, serde_json::Value)> {
    let mut best: Option<(&'a str, bool, usize)> = None;
    let mut best_value: Option<serde_json::Value> = None;
    for span in candidates {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(span) else {
            continue;
        };
        let is_object = span.trim_start().starts_with('{');
        let better = match best {
            None => true,
            Some((_, best_object, best_len)) => {
                (is_object && !best_object) || (is_object == best_object && span.len() >= best_len)
            }
        };
        if better {
            best = Some((span, is_object, span.len()));
            best_value = Some(value);
        }
    }
    best.map(|(span, _, _)| span).zip(best_value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_json_is_formatted() {
        let out = normalize_json_output(r#"{"title":"x"}"#).unwrap();
        assert_eq!(out, "{\n  \"title\": \"x\"\n}");
    }

    #[test]
    fn fenced_json_is_accepted() {
        let out = normalize_json_output("```json\n{\"a\": 1}\n```").unwrap();
        assert_eq!(out, "{\n  \"a\": 1\n}");
    }

    #[test]
    fn prose_is_rejected_with_raw_output() {
        let err = normalize_json_output("Here is the data: nope").unwrap_err();
        assert!(err.to_string().contains("not valid JSON"), "{err}");
        assert!(err.to_string().contains("Here is the data"), "{err}");
    }

    /// エラー文は端末に流れるため、生出力の制御文字は除去してから載せる。
    #[test]
    fn error_preview_strips_control_characters() {
        let err = normalize_json_output("bad\u{1b}[31mred\u{07}")
            .unwrap_err()
            .to_string();
        assert!(!err.contains('\u{1b}'), "{err:?}");
        assert!(!err.contains('\u{07}'), "{err:?}");
        assert!(err.contains("red"), "{err}");
    }

    #[test]
    fn fence_without_closing_extracts_balanced_span() {
        // 閉じフェンスがない場合は従来エラーだったが、バランス抽出により中の有効 JSON を受け付ける
        let out = normalize_json_output("```json\n{\"a\":1}").unwrap();
        assert_eq!(out, "{\n  \"a\": 1\n}");
    }

    #[test]
    fn prose_with_json_span_is_extracted() {
        let out =
            normalize_json_output("Here is the data: {\"a\": \"} not end\", \"b\": [1, 2]} done")
                .unwrap();
        assert!(out.contains("\"a\": \"} not end\""), "{out}");
    }

    #[test]
    fn prose_with_array_span_is_extracted() {
        let out = normalize_json_output("result: [1, {\"x\": 2}] end").unwrap();
        assert!(out.contains("\"x\": 2"), "{out}");
    }

    /// 文章中の引用 `[1]` は配列として妥当だが、抽出結果として返してはならない
    #[test]
    fn citation_before_the_payload_is_not_mistaken_for_the_result() {
        let out =
            normalize_json_output("Based on [1], here is the JSON: {\"title\":\"x\"}").unwrap();
        assert!(out.contains("\"title\": \"x\""), "{out}");

        // 配列の結果に引用が前置きされていても、長い方（本来の結果）を選ぶ
        let out = normalize_json_output("See [1]: [{\"a\": 1}, {\"b\": 2}]").unwrap();
        assert!(out.contains("\"b\": 2"), "{out}");
    }

    /// 前置きに閉じ括弧だけがある場合も、後続の有効な JSON を取り逃さない
    #[test]
    fn stray_closer_before_payload_does_not_abort_extraction() {
        let out = normalize_json_output("a ] b {\"a\": 1} c").unwrap();
        assert!(out.contains("\"a\": 1"), "{out}");
    }
}
