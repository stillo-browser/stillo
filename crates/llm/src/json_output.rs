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
    // フェンス剥離後も全体パースが失敗したら、本文中の最初のバランスした {...} / [...] 断片を試す。
    // 「Here is the JSON: {...}」のような前置き付き応答を受け付けるためだが、
    // 有効な断片がなければ従来どおり拒否する（散文を成功として通さない）。
    // フェンスが閉じていない場合は strip_code_fence が剥がせないため、元の出力全体からも探す
    for candidate in [body, output] {
        if let Some(span) = extract_balanced_span(candidate) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(span) {
                return Ok(pretty(&value));
            }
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

/// 文字列リテラル内の括弧を数えない形で、最初に現れる `{` / `[` から対応する閉じまでを切り出す。
/// エスケープされた引用符も文字列内として扱う。
fn extract_balanced_span(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut start: Option<usize> = None;
    let mut stack: Vec<u8> = Vec::new();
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
                if start.is_some() {
                    in_str = true;
                }
            }
            b'{' | b'[' => {
                if start.is_none() {
                    start = Some(i);
                }
                stack.push(b);
            }
            b'}' | b']' => {
                if let Some(top) = stack.pop() {
                    let matched = (top == b'{' && b == b'}') || (top == b'[' && b == b']');
                    if !matched {
                        return None;
                    }
                    if stack.is_empty() {
                        let st = start?;
                        return Some(&s[st..=i]);
                    }
                } else {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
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
}
