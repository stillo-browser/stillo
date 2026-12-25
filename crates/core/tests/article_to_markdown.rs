//! 記事 HTML を本文抽出から最終出力（Markdown と TUI 用 AST）まで通して比べる。
//!
//! 本文抽出と Markdown 化は簡約 HTML を介してつながっており、片方だけのテストでは
//! 「抽出の段階で消えた書式」に気付けないため、公開 API だけを使って端から端まで確かめる。

use stillo_core::{
    parse_html_to_ast, Block, ContentExtractor, ExtractedContent, ExtractorConfig, Inline,
    MarkdownConfig, MarkdownSerializer, RawHtml,
};
use url::Url;

fn extract(html: &str) -> ExtractedContent {
    let raw = RawHtml {
        bytes: html.as_bytes().to_vec(),
        url: Url::parse("https://example.com/posts/1").unwrap(),
        content_type: "text/html; charset=utf-8".to_owned(),
        status: 200,
    };
    ContentExtractor::new(ExtractorConfig::default())
        .extract(&raw)
        .unwrap()
}

fn to_markdown(content: &ExtractedContent) -> String {
    MarkdownSerializer::new(MarkdownConfig {
        include_links: true,
    })
    .serialize(content, chrono::DateTime::<chrono::Utc>::default())
    .content
}

/// `<article>` の中身だけを渡して、本文部分の Markdown を得る（末尾の Links 節は除く）
fn article_markdown(body: &str) -> String {
    let md = to_markdown(&extract(&format!(
        "<html><head><title>T</title></head><body><article>{body}</article></body></html>"
    )));
    let (_, body) = md
        .split_once("> Source: https://example.com/posts/1")
        .unwrap();
    body.split("\n---\n\n## Links")
        .next()
        .unwrap()
        .trim()
        .to_owned()
}

fn article_blocks(body: &str) -> Vec<Block> {
    let content = extract(&format!(
        "<html><head><title>T</title></head><body><article>{body}</article></body></html>"
    ));
    parse_html_to_ast(&content.body_html, &content.url).blocks
}

#[test]
fn tech_article_keeps_code_and_formatting() {
    let content = extract(include_str!("fixtures/tech_article.html"));
    let expected = r#"# 設定ファイルの読み込み | Example Blog

*山田太郎*

> Source: https://example.com/posts/1


# 設定ファイルの読み込み

設定は `Config::load()` で読みます。**注意:** 戻り値は*必ず*確認します。


## `highlight.js` の例


```rust
// 設定を読む
let config = Config::load()?;
```


## Prism の例


```python
# 設定を読む
config = load("app.toml")
```

型は `Vec<`[`Item`](https://example.com/api/Item)`>` です。



---

## Links

1. [Item](https://example.com/api/Item)
"#;
    assert_eq!(to_markdown(&content), expected);
}

/// TUI は Markdown ではなく AST を描画するため、同じ記事で書式が残ることを別に確かめる
#[test]
fn tech_article_keeps_code_and_formatting_in_ast() {
    let content = extract(include_str!("fixtures/tech_article.html"));
    let blocks = parse_html_to_ast(&content.body_html, &content.url).blocks;

    let code: Vec<(Option<&str>, &str)> = blocks
        .iter()
        .filter_map(|b| match b {
            Block::CodeBlock { lang, content } => Some((lang.as_deref(), content.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        code,
        [
            (
                Some("rust"),
                "// 設定を読む\nlet config = Config::load()?;\n"
            ),
            (
                Some("python"),
                "# 設定を読む\nconfig = load(\"app.toml\")\n"
            ),
        ]
    );

    let inlines: Vec<&Inline> = blocks
        .iter()
        .filter_map(|b| match b {
            Block::Paragraph(inlines) => Some(inlines),
            _ => None,
        })
        .flatten()
        .collect();
    let has = |f: &dyn Fn(&Inline) -> bool| inlines.iter().any(|i| f(i));
    assert!(
        has(&|i| matches!(i, Inline::Code(s) if s == "Config::load()")),
        "{inlines:?}"
    );
    assert!(
        has(&|i| matches!(i, Inline::Bold(s) if s == "注意:")),
        "{inlines:?}"
    );
    assert!(
        has(&|i| matches!(i, Inline::Italic(s) if s == "必ず")),
        "{inlines:?}"
    );
    assert!(
        has(&|i| matches!(i, Inline::Link { text, .. } if text == "Item")),
        "{inlines:?}"
    );
}

/// コード内のクラス名は免除しても、コード以外のコメント欄は本文に混ぜない
#[test]
fn comment_sections_are_still_removed() {
    let md = article_markdown(
        r#"<p>本文</p><pre><code><span class="nav ad comment">/* c */</span> x</code></pre>
<div class="comment"><p>読者の声</p><pre>quoted</pre></div>"#,
    );
    assert!(md.contains("/* c */ x"), "{md}");
    assert!(!md.contains("読者の声"), "{md}");
    assert!(!md.contains("quoted"), "{md}");
}

/// 言語名の書き場所はサイトの生成ツールごとに違う
#[test]
fn code_language_is_read_from_common_markups() {
    for (name, html) in [
        (
            "code の class",
            r#"<pre><code class="lang-rust">x</code></pre>"#,
        ),
        (
            "code の data-lang",
            r#"<pre><code data-lang="rust">x</code></pre>"#,
        ),
        (
            "pre の data-language",
            r#"<pre data-language="rust"><code>x</code></pre>"#,
        ),
        (
            "Jekyll",
            r#"<div class="language-rust highlighter-rouge"><div class="highlight"><pre class="highlight"><code>x</code></pre></div></div>"#,
        ),
        (
            "Qiita",
            r#"<div class="code-frame" data-lang="rust"><div class="highlight"><pre><code>x</code></pre></div></div>"#,
        ),
        ("code なし", r#"<pre class="code lang-rust">x</pre>"#),
    ] {
        let md = article_markdown(html);
        assert_eq!(md, "```rust\nx\n```", "{name}");
    }
}

/// ページ由来の値で HTML の属性やフェンス行を壊せない。自然言語の指定も言語名にしない
#[test]
fn invalid_code_language_is_ignored() {
    for html in [
        r#"<pre><code class='language-"><h1>x'>x</code></pre>"#,
        r#"<pre><code class="language-```">x</code></pre>"#,
        "<pre><code data-lang=\"a\n# injected\">x</code></pre>",
        r#"<div class="lang-ja"><pre><code>x</code></pre></div>"#,
    ] {
        assert_eq!(article_markdown(html), "```\nx\n```", "{html}");
    }
}

/// そのまま記法にすると `**` や `` ` `` だけが残って崩れる書き方
#[test]
fn inline_markup_never_leaves_stray_markers() {
    for (html, expected) in [
        // アイコン用の空要素
        (r#"<p>a<i class="fa fa-x"></i><b> </b>b</p>"#, "a b"),
        // 同じ装飾の入れ子
        ("<p><b>a <strong>b</strong></b></p>", "**a b**"),
        // ブロックを丸ごと囲む装飾（Google ドキュメントからの貼り付けなど）
        ("<b><p>a</p><p>b</p></b>", "a\n\nb"),
        // br を含むコードは改行を優先する
        ("<p><code>a<br>b</code></p>", "a\nb"),
        // コード内の装飾と、ソース上の折り返し
        ("<h2><code>a\n<b>b</b></code></h2>", "## `a b`"),
        // pre 内の装飾はコードの文字ではない
        ("<pre>a <b>b</b></pre>", "```\na b\n```"),
    ] {
        assert_eq!(article_markdown(html), expected, "{html}");
    }
}

/// リンク文字列のコードには Markdown のエスケープを付けない（コードスパン内では `\` が見えてしまう）
#[test]
fn code_in_link_text_is_not_escaped() {
    assert_eq!(
        article_markdown(r#"<p><a href="/d"><code>#[derive]</code> [doc]</a></p>"#),
        r"[`#[derive]` \[doc\]](https://example.com/d)"
    );
}

#[test]
fn inline_code_keeps_nested_link_navigable_in_ast() {
    let blocks = article_blocks(r#"<p><code>f(<a href="/t">T</a>)</code></p>"#);
    let Some(Block::Paragraph(inlines)) = blocks.first() else {
        panic!("{blocks:?}");
    };
    assert!(
        matches!(
            inlines.as_slice(),
            [Inline::Code(a), Inline::Link { text, href }, Inline::Code(b)]
                if a == "f(" && text == "T" && href == "https://example.com/t" && b == ")"
        ),
        "{inlines:?}"
    );
}

#[test]
fn byline_is_author_and_never_the_page_title() {
    let page = |head: &str| {
        extract(&format!(
            r#"<html><head><meta property="og:title" content="記事の題名">{head}</head><body><p>本文</p></body></html>"#
        ))
        .byline
    };
    let json_ld = r#"<script type="application/ld+json">{"author": "鈴木花子"}</script>"#;

    assert_eq!(page(""), None);
    assert_eq!(page(json_ld).as_deref(), Some("鈴木花子"));
    assert_eq!(
        page("<meta name=\"author\" content=\" 山田\n太郎 \">").as_deref(),
        Some("山田 太郎")
    );
    // 空の meta は JSON-LD で補う
    assert_eq!(
        page(&format!(r#"<meta name="author" content="">{json_ld}"#)).as_deref(),
        Some("鈴木花子")
    );
}

/// 改行文字ではなくタグで行を分けるコードブロックでも、行がつながらない。
/// Markdown と TUI 用 AST は別々に pre を解釈するため、両方を確かめる。
#[test]
fn code_lines_split_by_tags_are_kept() {
    for (name, html, expected) in [
        ("br", "<pre><code>a<br>  b<br/>c</code></pre>", "a\n  b\nc"),
        (
            "行ごとの div",
            r#"<pre><code><div class="line">a</div><div class="line">  b</div></code></pre>"#,
            "a\n  b",
        ),
        (
            "空行は br だけの div",
            "<pre><div>a</div><div><br></div><div>b</div></pre>",
            "a\n\nb",
        ),
        (
            "行末に br がある span（Docusaurus）",
            r#"<pre><code><span class="token-line">a<br></span><span class="token-line"><br></span><span class="token-line">b<br></span></code></pre>"#,
            "a\n\nb",
        ),
        (
            "行ごとの div を字下げして並べたソース",
            "<pre><code>\n  <div>a</div>\n  <div>b</div>\n</code></pre>",
            "a\nb",
        ),
        (
            "div の中に改行文字もある",
            "<pre><div>a\n</div><div>b\n</div></pre>",
            "a\nb",
        ),
        (
            "行番号の表",
            "<pre><table><tr><td>1</td><td>a</td></tr><tr><td>2</td><td>b</td></tr></table></pre>",
            "1 a\n2 b",
        ),
        (
            "表の空の行番号セルの後の字下げ",
            r#"<pre><table><tr><td data-n="1"></td><td>a</td></tr><tr><td data-n="2"></td><td>  b</td></tr></table></pre>"#,
            "a\n  b",
        ),
        ("リスト", "<pre><ol><li>a</li><li>b</li></ol></pre>", "a\nb"),
        (
            "リンクで終わる行",
            r#"<pre><div><a href="/x">a</a></div><div>b</div></pre>"#,
            "a\nb",
        ),
        // 改行文字だけのコードは、空行や行末の空白も含めて変えない
        (
            "改行文字",
            "<pre>\n\na\n\n\n  b  \nc</pre>",
            "\na\n\n\n  b  \nc",
        ),
    ] {
        let blocks = article_blocks(html);
        let [Block::CodeBlock { content, .. }] = blocks.as_slice() else {
            panic!("{name}: {blocks:?}");
        };
        assert_eq!(content.trim_end_matches('\n'), expected, "{name}: AST");

        let content = extract(&format!(
            "<html><head><title>T</title></head><body><article><p>x</p>{html}</article></body></html>"
        ));
        let md = to_markdown(&content);
        let fenced = md
            .split_once("```\n")
            .and_then(|(_, rest)| rest.split_once("\n```"))
            .unwrap_or_else(|| panic!("{name}: {md}"))
            .0;
        assert_eq!(fenced, expected, "{name}: Markdown");
        assert!(
            content.body_text.contains(expected.trim()),
            "{name}: body_text {:?}",
            content.body_text
        );
    }
}
