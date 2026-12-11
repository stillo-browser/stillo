//! 端末へ出力する文字列から制御文字を取り除く（純粋関数）。
//!
//! 取得したページ由来の文字列に ESC（0x1B）や C1 の CSI（U+009B）が含まれていると、
//! 端末がエスケープシーケンスとして解釈する。OSC 52 によるクリップボード書き換えや
//! 画面内容の偽装が可能になるため、TUI 描画・stdout 出力の前に必ず通す。

use crate::ast::{Block, Document, Inline};
use crate::document::BrowsePage;

/// TUI でタブ 1 文字を置き換える空白数。
/// ratatui はタブを幅 1 のセルとして書き込むが、端末はタブストップまでカーソルを進めるため列がずれる
const TAB_SPACES: &str = "    ";

/// 改行とタブ以外の制御文字（C0・DEL・C1）を除去する。stdout へのパイプ出力向け。
pub fn strip_control_chars(s: &str) -> String {
    if !s.chars().any(is_unsafe_control) {
        return s.to_owned();
    }
    s.chars().filter(|&c| !is_unsafe_control(c)).collect()
}

/// strip_control_chars に加えてタブを空白に展開する。TUI のセル描画向け。
pub fn sanitize_for_tui(s: &str) -> String {
    strip_control_chars(s).replace('\t', TAB_SPACES)
}

fn is_unsafe_control(c: char) -> bool {
    // Bidi / zero-width formatting can spoof terminal rendering (Trojan Source style),
    // so treat them like control characters even though they are not Cc.
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(
            c,
            '\u{200b}'..='\u{200d}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// リンクとして扱ってよい URL か（http / https / mailto のみ許可）。
///
/// `javascript:` や `data:` をリンクとして残すと、MCP 経由で受け取った LLM や
/// リンクを開く外部ブラウザがスクリプトを実行しうる。ターミナルブラウザが辿れるのも
/// HTTP(S) だけなので、許可リスト方式で絞る。
pub fn is_navigable_url(url: &url::Url) -> bool {
    matches!(url.scheme(), "http" | "https" | "mailto")
}

impl BrowsePage {
    /// 端末表示用に、ページ内の表示文字列すべてから制御文字を除去する。
    ///
    /// `markdown` は 'd' キーで stdout にそのまま書き出されるため、タブは残して制御文字だけを除く。
    /// `url` / `links[].href` は url クレートが制御文字をパーセントエンコードするため対象外。
    pub fn sanitize_for_terminal(mut self) -> Self {
        self.title = sanitize_for_tui(&self.title);
        sanitize_document(&mut self.doc);
        for link in &mut self.links {
            link.text = sanitize_for_tui(&link.text);
            if let Some(rel) = &mut link.rel {
                *rel = sanitize_for_tui(rel);
            }
        }
        // Non-navigable hrefs (javascript:, data:, ...) must not reach LLM/browser link opening.
        self.links.retain(|l| is_navigable_url(&l.href));
        // `markdown` は 'd' キーや MCP 経由でそのまま LLM に渡るため、AST/links と同じ
        // 許可リストをここでも適用する（フィードの概要など、生テキスト由来のリンク記法が混入しうる）
        self.markdown = strip_control_chars(&strip_unsafe_markdown_links(&self.markdown));
        self
    }
}

/// Markdown 中の `[text](dest)` のうち、dest のスキームが非ナビゲートなものをリンク記法から外す。
///
/// リンク先だけを落とし、`[text]` としてテキストは残す（内容を消さない）。
/// 制御文字の除去と違い、ここは「リンクとして機能させない」ことが目的。
fn strip_unsafe_markdown_links(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(pos) = rest.find("](") {
        let dest_start = pos + 2;
        let Some(close_rel) = rest[dest_start..].find(')') else {
            break;
        };
        let close = dest_start + close_rel;
        let dest = rest[dest_start..close].trim_start();
        let scheme = dest
            .split_once(':')
            .map(|(scheme, _)| scheme.to_ascii_lowercase());
        if matches!(
            scheme.as_deref(),
            Some("javascript" | "data" | "vbscript" | "file")
        ) {
            // `]` まではそのまま残し、`(dest)` を落とす
            out.push_str(&rest[..pos + 1]);
        } else {
            out.push_str(&rest[..close + 1]);
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

fn sanitize_document(doc: &mut Document) {
    for block in &mut doc.blocks {
        match block {
            Block::Heading { inlines, .. }
            | Block::Paragraph(inlines)
            | Block::ListItem { inlines, .. }
            | Block::Blockquote(inlines) => sanitize_inlines(inlines),
            Block::CodeBlock { lang, content } => {
                *content = sanitize_for_tui(content);
                if let Some(lang) = lang {
                    *lang = sanitize_for_tui(lang);
                }
            }
            Block::Rule => {}
        }
    }
}

fn sanitize_inlines(inlines: &mut [Inline]) {
    for inline in inlines.iter_mut() {
        match inline {
            Inline::Text(s)
            | Inline::Bold(s)
            | Inline::Italic(s)
            | Inline::BoldItalic(s)
            | Inline::Code(s) => *s = sanitize_for_tui(s),
            Inline::Link { text, href } => {
                *text = sanitize_for_tui(text);
                *href = sanitize_for_tui(href);
            }
            Inline::SoftBreak => {}
        }
    }
    // Non-navigable Link href becomes plain Text (keep the text).
    for inline in inlines.iter_mut() {
        if let Inline::Link { text, href } = inline {
            if let Ok(u) = url::Url::parse(href) {
                if !is_navigable_url(&u) {
                    *inline = Inline::Text(std::mem::take(text));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    const OSC52: &str = "\x1b]52;c;SGVsbG8=\x07";

    #[test]
    fn strips_c0_c1_and_del_but_keeps_newline_and_tab() {
        let input = format!("A{OSC52}B\u{9b}31mC\x7fD\r\nE\tF");
        assert_eq!(strip_control_chars(&input), "A]52;c;SGVsbG8=B31mCD\nE\tF");
    }

    #[test]
    fn tui_variant_expands_tabs() {
        assert_eq!(sanitize_for_tui("a\tb"), "a    b");
    }

    #[test]
    fn keeps_non_control_unicode() {
        // U+00A0 (NBSP) is not a control/format char and must be preserved.
        // (ZWSP U+200B is now stripped as zero-width formatting.)
        let s = "日本語 emoji 😀 \u{a0}nbsp";
        assert_eq!(strip_control_chars(s), s);
    }

    #[test]
    fn browse_page_sanitizes_all_display_strings() {
        let url = Url::parse("https://example.com/").unwrap();
        let page = BrowsePage {
            title: format!("T{OSC52}"),
            url: url.clone(),
            doc: Document {
                blocks: vec![
                    Block::Paragraph(vec![
                        Inline::Text(format!("p{OSC52}")),
                        Inline::Link {
                            text: format!("l{OSC52}"),
                            href: "https://example.com/x".into(),
                        },
                    ]),
                    Block::CodeBlock {
                        lang: Some("rs".into()),
                        content: format!("\tfn x() {{}}{OSC52}"),
                    },
                ],
            },
            links: vec![crate::document::ExtractedLink {
                text: format!("lk{OSC52}"),
                href: url,
                rel: None,
            }],
            markdown: format!("# T{OSC52}\n\tcode"),
        }
        .sanitize_for_terminal();

        let dbg = format!("{:?}", page);
        assert!(!dbg.contains("\\u{1b}") && !dbg.contains("\\u{7}"), "{dbg}");
        assert_eq!(page.markdown, "# T]52;c;SGVsbG8=\n\tcode");
        let Block::CodeBlock { content, .. } = &page.doc.blocks[1] else {
            panic!()
        };
        assert!(content.starts_with("    fn x()"));
    }

    /// markdown 内に残ったリンク記法にも許可リストを適用する
    #[test]
    fn markdown_links_with_unsafe_schemes_are_defused() {
        let page = BrowsePage {
            title: "T".into(),
            url: Url::parse("https://example.com/").unwrap(),
            doc: Document::default(),
            links: vec![],
            markdown: "see [a](javascript:alert(1)) and [b](https://ok.example/) and [c](data:text/html,x)"
                .to_owned(),
        }
        .sanitize_for_terminal();
        assert!(!page.markdown.contains("javascript:"), "{}", page.markdown);
        assert!(!page.markdown.contains("data:text"), "{}", page.markdown);
        // リンク先だけを外し、テキストは残す
        assert!(page.markdown.contains("[a]"), "{}", page.markdown);
        assert!(page.markdown.contains("[c]"), "{}", page.markdown);
        // 安全なリンクはそのまま
        assert!(
            page.markdown.contains("[b](https://ok.example/)"),
            "{}",
            page.markdown
        );
    }
}
