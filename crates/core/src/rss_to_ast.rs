use crate::{
    ast::{Block, Document, Inline},
    document::{BrowsePage, ExtractedLink},
    markdown::escape_link_text,
    sanitize::{is_navigable_url, strip_control_chars},
};
use url::Url;

/// RSS 2.0 / RSS 1.0 (RDF) / Atom 1.0 XML を BrowsePage に変換する。
/// 判別不能な XML の場合は None を返す。
pub fn parse_rss_to_ast(xml: &str, base_url: &Url) -> Option<BrowsePage> {
    // RSS 0.91 は DOCTYPE 宣言付きで配信されることが多く、roxmltree の既定（DTD 拒否）では失敗する。
    // roxmltree は外部 DTD を取得せず、エンティティ展開の再帰・回数も制限しているので許可してよい
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let xml_doc = roxmltree::Document::parse_with_options(xml, options).ok()?;
    let root = xml_doc.root_element();
    match root.tag_name().name() {
        "rss" => parse_rss2(root, base_url),
        "RDF" => parse_rss1(root, base_url),
        "feed" => parse_atom(root, base_url),
        _ => None,
    }
}

/// フィードのバイト列を文字コード宣言に従って UTF-8 に変換してから変換する。
///
/// roxmltree は `&str` しか受け取れず、`from_utf8_lossy` で先に潰すと Shift_JIS や ISO-8859-1 の
/// フィードが U+FFFD だらけになる。XML 宣言（`<?xml encoding="...">`）を優先し、宣言がなければ
/// XML の既定である UTF-8 として読む。
pub fn parse_rss_to_ast_bytes(bytes: &[u8], base_url: &Url) -> Option<BrowsePage> {
    parse_rss_to_ast(&decode_xml_bytes(bytes), base_url)
}

/// BOM → XML 宣言の encoding → UTF-8 の順で文字コードを決めて UTF-8 に変換する。
fn decode_xml_bytes(bytes: &[u8]) -> String {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        return enc
            .decode_without_bom_handling(&bytes[bom_len..])
            .0
            .into_owned();
    }
    let enc = sniff_xml_encoding(bytes)
        .and_then(encoding_rs::Encoding::for_label)
        .unwrap_or(encoding_rs::UTF_8);
    enc.decode_without_bom_handling(bytes).0.into_owned()
}

/// 先頭の XML 宣言から `encoding="..."` の値を取り出す。宣言は ASCII のみなのでバイト列のまま走査できる。
fn sniff_xml_encoding(bytes: &[u8]) -> Option<&[u8]> {
    let head = &bytes[..bytes.len().min(256)];
    let head = head.strip_prefix(b"<?xml")?;
    let end = head.windows(2).position(|w| w == b"?>")?;
    let decl = &head[..end];
    let key = decl.windows(8).position(|w| w == b"encoding")?;
    let rest = decl[key + 8..].trim_ascii_start().strip_prefix(b"=")?;
    let rest = rest.trim_ascii_start();
    let quote = *rest.first().filter(|q| matches!(q, b'"' | b'\''))?;
    let value = &rest[1..];
    let close = value.iter().position(|&b| b == quote)?;
    Some(&value[..close])
}

/// 見出しに使う 1 項目分の変換結果。
struct ItemHeading {
    inlines: Vec<Inline>,
    /// `## ...` の Markdown 行（末尾改行付き）
    markdown: String,
}

/// 項目のタイトルとリンクから、AST の inline・Markdown 見出し・リンク一覧を組み立てる。
///
/// リンクは `http` / `https` / `mailto` に限る（`javascript:` や `data:` は HTML 本文・検索結果と同様に
/// 落とし、タイトルだけを平文で残す）。Markdown にはフィードの生の文字列ではなく解決済みの URL を
/// 使う。生の文字列だと括弧や空白で記法が崩れ、`javascript:` のような値も素通りしてしまう。
fn item_heading(
    title: &str,
    href: Option<&str>,
    base_url: &Url,
    links: &mut Vec<ExtractedLink>,
) -> ItemHeading {
    let resolved = href
        .and_then(|h| base_url.join(h).ok())
        .filter(is_navigable_url);
    let heading_text = escape_link_text(&strip_control_chars(title));
    match resolved {
        Some(url) => {
            links.push(ExtractedLink {
                text: title.to_owned(),
                href: url.clone(),
                rel: None,
            });
            ItemHeading {
                inlines: vec![Inline::Link {
                    text: title.to_owned(),
                    href: url.to_string(),
                }],
                // `)` が URL に含まれると Markdown のリンクが途中で閉じ、`\` は次の文字を
                // エスケープして閉じ括弧が効かなくなるため、どちらもパーセントエンコードする
                markdown: format!(
                    "## [{}]({})\n",
                    heading_text,
                    url.as_str()
                        .replace('\\', "%5C")
                        .replace('(', "%28")
                        .replace(')', "%29")
                ),
            }
        }
        None => ItemHeading {
            inlines: vec![Inline::Text(title.to_owned())],
            markdown: format!("## {}\n", heading_text),
        },
    }
}

/// Markdown に 1 行として埋め込む文字列にする。
/// 制御文字（ESC による端末操作など）を落とし、改行を空白に畳む。段落が割れて別の構文として
/// 解釈されるのを避けるため
fn markdown_line(s: &str) -> String {
    crate::html_to_ast::collapse_whitespace(&strip_control_chars(s))
        .trim()
        .to_owned()
}

/// 公開日と著者を 1 行のメタ情報にまとめる。どちらも無ければ空文字列。
fn meta_line(date: &str, author: &str) -> String {
    match (date.is_empty(), author.is_empty()) {
        (false, false) => format!("{} · {}", date, author),
        (false, true) => date.to_owned(),
        (true, false) => author.to_owned(),
        (true, true) => String::new(),
    }
}

/// フィード 1 件分（見出し・メタ情報・概要）を AST と Markdown に積む。
fn push_entry(
    blocks: &mut Vec<Block>,
    markdown_parts: &mut Vec<String>,
    heading: ItemHeading,
    meta: &str,
    description: &str,
) {
    blocks.push(Block::Heading {
        level: 2,
        inlines: heading.inlines,
    });
    if !meta.is_empty() {
        blocks.push(Block::Paragraph(vec![Inline::Text(meta.to_owned())]));
    }
    if !description.is_empty() {
        blocks.push(Block::Paragraph(vec![Inline::Text(description.to_owned())]));
    }
    blocks.push(Block::Rule);

    markdown_parts.push(heading.markdown);
    if !meta.is_empty() {
        markdown_parts.push(format!("\n{}\n", markdown_line(meta)));
    }
    if !description.is_empty() {
        markdown_parts.push(format!("\n{}\n", markdown_line(description)));
    }
    markdown_parts.push("\n---\n".to_string());
}

/// フィードタイトルを H1 として AST と Markdown に積み、各項目を積むための入れ物を返す。
fn begin_feed(feed_title: &str) -> (Vec<Block>, Vec<String>) {
    let blocks = vec![Block::Heading {
        level: 1,
        inlines: vec![Inline::Text(feed_title.to_owned())],
    }];
    let markdown_parts = vec![format!("# {}\n", markdown_line(feed_title))];
    (blocks, markdown_parts)
}

/// RSS 2.0 フィードを BrowsePage に変換する。
fn parse_rss2(root: roxmltree::Node, base_url: &Url) -> Option<BrowsePage> {
    let channel = root.children().find(|n| n.tag_name().name() == "channel")?;

    let feed_title = child_text(&channel, "title").unwrap_or_else(|| "RSS Feed".to_string());
    let (mut blocks, mut markdown_parts) = begin_feed(&feed_title);
    let mut links: Vec<ExtractedLink> = Vec::new();

    for item in channel.children().filter(|n| n.tag_name().name() == "item") {
        let title = child_text(&item, "title").unwrap_or_default();
        let link_str = child_text(&item, "link");
        let pub_date = child_text(&item, "pubDate").unwrap_or_default();
        let author = child_text(&item, "author").unwrap_or_default();
        let description = child_text(&item, "description")
            .map(|d| strip_html_tags(&d))
            .unwrap_or_default();

        let heading = item_heading(&title, link_str.as_deref(), base_url, &mut links);
        push_entry(
            &mut blocks,
            &mut markdown_parts,
            heading,
            &meta_line(&pub_date, &author),
            &description,
        );
    }

    Some(BrowsePage {
        title: feed_title,
        url: base_url.clone(),
        doc: Document { blocks },
        links,
        markdown: markdown_parts.join("\n"),
    })
}

/// RSS 1.0 (RDF形式) フィードを BrowsePage に変換する。
/// RSS 2.0 と異なり <item> は <channel> の子ではなく <rdf:RDF> 直下の兄弟要素として並ぶ。
fn parse_rss1(root: roxmltree::Node, base_url: &Url) -> Option<BrowsePage> {
    let channel = root.children().find(|n| n.tag_name().name() == "channel")?;
    let feed_title = child_text(&channel, "title").unwrap_or_else(|| "RSS Feed".to_string());
    let (mut blocks, mut markdown_parts) = begin_feed(&feed_title);
    let mut links: Vec<ExtractedLink> = Vec::new();

    for item in root.children().filter(|n| n.tag_name().name() == "item") {
        let title = child_text(&item, "title").unwrap_or_default();

        // <link> 子要素を優先し、なければ rdf:about 属性をフォールバックとして使う
        let link_str = child_text(&item, "link").or_else(|| {
            item.attribute(("http://www.w3.org/1999/02/22-rdf-syntax-ns#", "about"))
                .map(|s| s.to_string())
        });

        // Dublin Core の dc:date を取得する（名前空間に関わらずローカル名で照合できる）
        let pub_date = child_text(&item, "date").unwrap_or_default();

        let description = child_text(&item, "description")
            .map(|d| strip_html_tags(&d))
            .unwrap_or_default();

        let heading = item_heading(&title, link_str.as_deref(), base_url, &mut links);
        push_entry(
            &mut blocks,
            &mut markdown_parts,
            heading,
            &pub_date,
            &description,
        );
    }

    Some(BrowsePage {
        title: feed_title,
        url: base_url.clone(),
        doc: Document { blocks },
        links,
        markdown: markdown_parts.join("\n"),
    })
}

/// Atom 1.0 フィードを BrowsePage に変換する。
fn parse_atom(root: roxmltree::Node, base_url: &Url) -> Option<BrowsePage> {
    // Atom ではルート要素が <feed> なので直接子要素を参照する
    let feed_title = child_text(&root, "title").unwrap_or_else(|| "Atom Feed".to_string());
    let (mut blocks, mut markdown_parts) = begin_feed(&feed_title);
    let mut links: Vec<ExtractedLink> = Vec::new();

    for entry in root.children().filter(|n| n.tag_name().name() == "entry") {
        let title = child_text(&entry, "title").unwrap_or_default();

        let href_str = atom_entry_link(&entry);

        let published = child_text(&entry, "published")
            .or_else(|| child_text(&entry, "updated"))
            .unwrap_or_default();

        // <author><name> を取得する
        let author = entry
            .children()
            .find(|n| n.tag_name().name() == "author")
            .and_then(|a| child_text(&a, "name"))
            .unwrap_or_default();

        let summary = child_text(&entry, "summary")
            .or_else(|| child_text(&entry, "content"))
            .map(|s| strip_html_tags(&s))
            .unwrap_or_default();

        let heading = item_heading(&title, href_str.as_deref(), base_url, &mut links);
        push_entry(
            &mut blocks,
            &mut markdown_parts,
            heading,
            &meta_line(&published, &author),
            &summary,
        );
    }

    Some(BrowsePage {
        title: feed_title,
        url: base_url.clone(),
        doc: Document { blocks },
        links,
        markdown: markdown_parts.join("\n"),
    })
}

/// 指定した名前の直接子要素のテキストコンテンツを返す。
///
/// `Node::text()` は最初の子テキストしか返さず、`<title>Foo <b>bar</b></title>` のような
/// 混在コンテンツや XHTML の `<content>` が欠けるため、子孫のテキストを連結する。
/// ブロック要素の境界では空白を挟む（`<p>Hello</p><p>World</p>` を `HelloWorld` にしない）。
fn child_text(node: &roxmltree::Node, tag: &str) -> Option<String> {
    node.children()
        .find(|n| n.tag_name().name() == tag)
        .map(|n| {
            let mut text = String::new();
            collect_field_text(&n, &mut text);
            crate::html_to_ast::collapse_whitespace(&text)
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
}

/// 要素以下のテキストを、ブロック要素の前後で空白を挟みながら集める。
fn collect_field_text(node: &roxmltree::Node, out: &mut String) {
    for child in node.children() {
        if child.is_text() {
            if let Some(text) = child.text() {
                out.push_str(text);
            }
            continue;
        }
        if !child.is_element() {
            continue;
        }
        let tag = child.tag_name().name();
        let block = crate::html_to_ast::is_generic_block(tag)
            || matches!(
                tag,
                "p" | "li"
                    | "tr"
                    | "td"
                    | "th"
                    | "br"
                    | "pre"
                    | "blockquote"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "ul"
                    | "ol"
                    | "dl"
                    | "dt"
                    | "dd"
                    | "table"
            );
        if block {
            out.push(' ');
        }
        collect_field_text(&child, out);
        if block {
            out.push(' ');
        }
    }
}

/// Atom の entry から記事本体へのリンクを選ぶ。
///
/// rel 省略は alternate と同義（RFC 4287 4.2.7.2）。Blogger は rel="replies"（コメントフィード）を
/// alternate より前に置くため、先頭の link を採るとコメントフィードを指してしまう。
/// alternate がなければ、href を持つ最初の link にフォールバックする。
fn atom_entry_link(entry: &roxmltree::Node) -> Option<String> {
    let links: Vec<roxmltree::Node> = entry
        .children()
        .filter(|n| n.tag_name().name() == "link" && n.attribute("href").is_some())
        .collect();
    links
        .iter()
        .find(|n| n.attribute("rel").is_none_or(|r| r.trim() == "alternate"))
        .or(links.first())
        .and_then(|n| n.attribute("href"))
        .map(|s| s.to_string())
}

/// description / summary に混入する HTML をプレーンテキストにする。
///
/// 文字単位で `<`〜`>` を除去する方式では、`s &amp; t < u` のようなタグでない `<` 以降を飲み込み、
/// エンティティもデコードされない。HTML パーサーでテキスト化してブラウザと同じ解釈にする。
fn strip_html_tags(html: &str) -> String {
    let dom = crate::extractor::parse_html(html);
    let mut text = String::new();
    collect_visible_text(&dom.document, &mut text);
    crate::html_to_ast::collapse_whitespace(&text)
        .trim()
        .to_string()
}

fn collect_visible_text(handle: &markup5ever_rcdom::Handle, out: &mut String) {
    use markup5ever_rcdom::NodeData;
    match &handle.data {
        NodeData::Text { contents } => out.push_str(&contents.borrow()),
        NodeData::Element { name, .. } => {
            let tag = name.local.as_ref();
            if matches!(tag, "script" | "style" | "template") {
                return;
            }
            // ブロック要素の境界で語が連結しないよう空白を挟む（後で 1 つに畳む）
            let block = matches!(tag, "br" | "p" | "li" | "tr" | "td" | "th")
                || crate::html_to_ast::is_generic_block(tag);
            if block {
                out.push(' ');
            }
            for child in handle.children.borrow().iter() {
                collect_visible_text(child, out);
            }
            if block {
                out.push(' ');
            }
        }
        _ => {
            for child in handle.children.borrow().iter() {
                collect_visible_text(child, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://blog.example.com/feeds/posts/default").unwrap()
    }

    #[test]
    fn test_atom_prefers_alternate_link() {
        // Blogger は rel="replies" を rel="alternate" より前に置く
        let xml = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title>Blog</title>
<entry><title>Post</title>
<link rel="replies" type="application/atom+xml" href="https://blog.example.com/feeds/1/comments"/>
<link rel="edit" href="https://blog.example.com/edit/1"/>
<link rel="alternate" type="text/html" href="https://blog.example.com/2026/01/post.html"/>
</entry>
<entry><title>NoRel</title>
<link rel="replies" href="https://blog.example.com/feeds/2/comments"/>
<link href="https://blog.example.com/2026/02/norel.html"/>
</entry></feed>"#;
        let page = parse_rss_to_ast(xml, &base()).unwrap();
        let hrefs: Vec<&str> = page.links.iter().map(|l| l.href.as_str()).collect();
        assert_eq!(
            hrefs,
            [
                "https://blog.example.com/2026/01/post.html",
                "https://blog.example.com/2026/02/norel.html"
            ]
        );
    }

    #[test]
    fn test_rss091_with_doctype_parses() {
        let xml = r#"<?xml version="1.0"?>
<!DOCTYPE rss PUBLIC "-//Netscape Communications//DTD RSS 0.91//EN" "http://my.netscape.com/publish/formats/rss-0.91.dtd">
<rss version="0.91"><channel><title>Old Feed</title>
<item><title>Item</title><link>https://example.com/item</link></item>
</channel></rss>"#;
        let page = parse_rss_to_ast(xml, &base()).expect("DOCTYPE 付き RSS 0.91 をパースできる");
        assert_eq!(page.title, "Old Feed");
        assert_eq!(page.links.len(), 1);
    }

    #[test]
    fn test_strip_html_tags_handles_bare_lt_and_entities() {
        assert_eq!(strip_html_tags("s &amp; t < u"), "s & t < u");
        assert_eq!(
            strip_html_tags("<p>a&nbsp;b</p><p>c</p><script>x()</script>"),
            "a\u{a0}b c"
        );
    }

    /// `javascript:` / `data:` を指すリンクは 3 形式すべてで落とし、タイトルだけ平文で残す
    #[test]
    fn test_non_navigable_links_are_dropped_in_all_feed_formats() {
        let rss2 = r#"<rss version="2.0"><channel><title>T</title>
<item><title>Evil</title><link>javascript:alert(1)</link></item>
<item><title>Good</title><link>https://example.com/good</link></item>
</channel></rss>"#;
        let rss1 = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns="http://purl.org/rss/1.0/">
<channel><title>T</title></channel>
<item rdf:about="data:text/html,x"><title>Evil</title></item>
<item><title>Good</title><link>https://example.com/good</link></item>
</rdf:RDF>"#;
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>T</title>
<entry><title>Evil</title><link href="data:text/html,x"/></entry>
<entry><title>Good</title><link href="https://example.com/good"/></entry>
</feed>"#;
        for (name, xml) in [("rss2", rss2), ("rss1", rss1), ("atom", atom)] {
            let page = parse_rss_to_ast(xml, &base()).unwrap_or_else(|| panic!("{name}"));
            let hrefs: Vec<&str> = page.links.iter().map(|l| l.href.as_str()).collect();
            assert_eq!(hrefs, ["https://example.com/good"], "{name}");
            assert!(
                !page.markdown.contains("javascript:"),
                "{name}: {}",
                page.markdown
            );
            assert!(
                !page.markdown.contains("data:"),
                "{name}: {}",
                page.markdown
            );
            // 落としたリンクのタイトルは平文の見出しとして残る
            assert!(
                page.markdown.contains("## Evil\n"),
                "{name}: {}",
                page.markdown
            );
            assert!(
                page.markdown
                    .contains("## [Good](https://example.com/good)"),
                "{name}"
            );
            let evil = page
                .doc
                .blocks
                .iter()
                .find(|b| matches!(b, Block::Heading { level: 2, inlines } if matches!(&inlines[..], [Inline::Text(t)] if t == "Evil")));
            assert!(evil.is_some(), "{name}: {:?}", page.doc.blocks);
        }
    }

    /// Markdown にはフィードの生の文字列ではなく、解決済みの URL を使う
    #[test]
    fn test_markdown_uses_resolved_url_and_escapes_parens() {
        let xml = r#"<rss version="2.0"><channel><title>T</title>
<item><title>Rel</title><link>/posts/a_(b)</link></item></channel></rss>"#;
        let page = parse_rss_to_ast(xml, &base()).unwrap();
        assert!(
            page.markdown
                .contains("## [Rel](https://blog.example.com/posts/a_%28b%29)"),
            "{}",
            page.markdown
        );
        // AST/links 側は URL そのもの（Url::to_string）
        assert_eq!(
            page.links[0].href.as_str(),
            "https://blog.example.com/posts/a_(b)"
        );
    }

    /// 端末が解釈する制御文字（C1 の CSI など）と改行は Markdown に持ち込まない。
    /// ESC / BEL は XML 1.0 が文字として許可せず roxmltree が文書ごと拒否するため、ここでは検証できない
    /// （それ自体が安全側の挙動）。XML を通過できる C1 制御文字・DEL・bidi 制御で確認する
    #[test]
    fn test_markdown_strips_control_chars_and_newlines() {
        let xml = "<rss version=\"2.0\"><channel><title>Feed\u{9b}31m\u{7f}\u{202e}</title>\
<item><title>Line1\n# Injected</title><link>https://example.com/x</link>\
<description>a\u{9b}31m\nb</description></item></channel></rss>";
        let page = parse_rss_to_ast(xml, &base()).unwrap();
        for bad in ['\u{9b}', '\u{7f}', '\u{202e}'] {
            assert!(
                !page.markdown.contains(bad),
                "{bad:?} が残っている: {:?}",
                page.markdown
            );
        }
        // 見出しの途中で改行して別ブロック（# Injected）を作らせない
        assert!(
            page.markdown
                .contains("## [Line1 # Injected](https://example.com/x)"),
            "{:?}",
            page.markdown
        );
        assert!(page.markdown.contains("\na31m b\n"), "{:?}", page.markdown);
    }

    /// XML 宣言の encoding に従ってデコードする（from_utf8_lossy だと U+FFFD になる）
    #[test]
    fn test_bytes_api_honors_declared_encoding() {
        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode(
            "<?xml version=\"1.0\" encoding=\"Shift_JIS\"?>\
<rss version=\"2.0\"><channel><title>日本語フィード</title>\
<item><title>記事</title><link>https://example.com/a</link></item></channel></rss>",
        );
        let page =
            parse_rss_to_ast_bytes(&sjis, &base()).expect("Shift_JIS のフィードをパースできる");
        assert_eq!(page.title, "日本語フィード");
        assert!(
            page.markdown.contains("## [記事](https://example.com/a)"),
            "{}",
            page.markdown
        );

        // 宣言がなければ XML の既定の UTF-8
        let utf8 = "<rss version=\"2.0\"><channel><title>題名</title></channel></rss>";
        assert_eq!(
            parse_rss_to_ast_bytes(utf8.as_bytes(), &base())
                .unwrap()
                .title,
            "題名"
        );

        // BOM は宣言より優先する
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(utf8.as_bytes());
        assert_eq!(
            parse_rss_to_ast_bytes(&with_bom, &base()).unwrap().title,
            "題名"
        );
    }

    /// 混在コンテンツ（子要素を含むタイトル）が欠けない
    #[test]
    fn test_child_text_collects_all_descendant_text() {
        let xml =
            r#"<rss version="2.0"><channel><title>Foo <b>bar</b> baz</title></channel></rss>"#;
        assert_eq!(parse_rss_to_ast(xml, &base()).unwrap().title, "Foo bar baz");
    }

    /// ブロック要素の境界で語を連結しない（minify された XHTML の <p> 連結）
    #[test]
    fn test_block_boundaries_add_separator() {
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>T</title>
<entry><title>A</title><link href="https://example.com/a"/>
<content type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml"><p>Hello</p><p>World</p></div></content>
</entry></feed>"#;
        let page = parse_rss_to_ast(atom, &base()).unwrap();
        let text = format!("{:?}", page.doc.blocks);
        assert!(text.contains("Hello World"), "{text}");

        let rss = r#"<rss version="2.0"><channel><title>T</title>
<item><title>A</title><link>https://example.com/a</link>
<description>&lt;p&gt;Hello&lt;/p&gt;&lt;p&gt;World&lt;/p&gt;</description></item>
</channel></rss>"#;
        let page = parse_rss_to_ast(rss, &base()).unwrap();
        let text = format!("{:?}", page.doc.blocks);
        assert!(text.contains("Hello World"), "{text}");
    }

    /// Markdown のリンク先で `\` が閉じ括弧をエスケープしないよう、バックスラッシュも符号化する
    #[test]
    fn test_markdown_destination_escapes_backslash() {
        let xml = r#"<rss version="2.0"><channel><title>T</title>
<item><title>B</title><link>https://example.com/?q=a\b</link></item></channel></rss>"#;
        let page = parse_rss_to_ast(xml, &base()).unwrap();
        assert!(page.markdown.contains("%5C"), "{}", page.markdown);
        assert!(!page.markdown.contains("\\"), "{}", page.markdown);
    }
}
