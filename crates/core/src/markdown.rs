use crate::document::{ExtractedContent, MarkdownDocument};
use crate::html_to_ast::{
    collapse_whitespace, extract_attr, find_tag_end, html_decode, is_generic_block, is_tag_start,
    language_from_class, parse_tag_inner as parse_tag,
};
use crate::sanitize::is_navigable_url;
use chrono::{DateTime, Utc};

#[derive(Debug, Clone)]
pub struct MarkdownConfig {
    /// 末尾にリンク一覧を付けるか
    pub include_links: bool,
}

impl Default for MarkdownConfig {
    fn default() -> Self {
        Self {
            include_links: true,
        }
    }
}

pub struct MarkdownSerializer {
    config: MarkdownConfig,
}

impl MarkdownSerializer {
    pub fn new(config: MarkdownConfig) -> Self {
        Self { config }
    }

    /// ExtractedContent → MarkdownDocument（純粋関数）
    ///
    /// 取得時刻は呼び出し側から受け取る。core 内で時計を読むと同じ入力から異なる出力になり、
    /// 純粋関数でなくなるため。
    pub fn serialize(
        &self,
        content: &ExtractedContent,
        extracted_at: DateTime<Utc>,
    ) -> MarkdownDocument {
        let mut out = String::new();

        out.push_str(&format!("# {}\n\n", content.title));
        if let Some(byline) = &content.byline {
            out.push_str(&format!("*{}*\n\n", byline));
        }
        out.push_str(&format!("> Source: {}\n\n", content.url));

        let body_md = self.html_to_markdown(&content.body_html, &content.url);
        out.push_str(&body_md);

        if self.config.include_links && !content.links.is_empty() {
            out.push_str("\n\n---\n\n## Links\n\n");
            for (i, link) in content.links.iter().enumerate() {
                out.push_str(&format!(
                    "{}. [{}]({})\n",
                    i + 1,
                    escape_link_text(&link.text),
                    link.href
                ));
            }
        }

        MarkdownDocument {
            content: out,
            source_url: content.url.clone(),
            extracted_at,
        }
    }

    fn html_to_markdown(&self, html: &str, base_url: &url::Url) -> String {
        let mut converter = HtmlToMarkdown::new(self.config.include_links, base_url.clone());
        converter.convert(html);
        normalize_blank_lines(&converter.finish())
    }
}

/// 出力先を切り替えるための入れ子のバッファ。
/// 引用は閉じたときに全行へ `> ` を付け、リンクは閉じたときに `[text](href)` へ整形するため、
/// 内容をいったん別バッファに溜める。
enum Frame {
    Quote(String),
    Link { href: String, text: String },
}

struct HtmlToMarkdown {
    output: String,
    include_links: bool,
    base_url: url::Url,
    frames: Vec<Frame>,
    /// 開いているリスト。None は ul、Some(n) は ol で直前に出力した番号
    lists: Vec<Option<usize>>,
    /// pre の内側では空白・改行をそのまま残す
    pre_depth: usize,
    /// 現在の表の行で開いたセルの数。2 つ目以降のセルの前に区切りを入れる
    cell_count: usize,
    /// 開いている `<pre>` の本文。内容に応じたフェンス長を決めるため、閉じるまで溜める
    pre_buf: Option<String>,
    /// 開いている `<pre>` の言語名。フェンスの直後に書く
    pre_lang: Option<String>,
    /// スキップ中の要素名（script / style）。中身は本文ではないので出力しない
    skip_tag: Option<String>,
    /// インラインコードの本文を溜める。閉じたときに内容に応じた長さのバッククォートで囲む
    inline_code: Option<String>,
    /// 上限で frame を積まなかった回数（対応する閉じタグで消費する）
    suppressed_quotes: usize,
    suppressed_links: usize,
}

impl HtmlToMarkdown {
    fn new(include_links: bool, base_url: url::Url) -> Self {
        Self {
            output: String::new(),
            include_links,
            base_url,
            frames: Vec::new(),
            lists: Vec::new(),
            pre_depth: 0,
            cell_count: 0,
            pre_buf: None,
            pre_lang: None,
            skip_tag: None,
            inline_code: None,
            suppressed_quotes: 0,
            suppressed_links: 0,
        }
    }

    fn convert(&mut self, html: &str) {
        let mut pos = 0;
        let bytes = html.as_bytes();

        while pos < html.len() {
            let is_lt = bytes[pos] == b'<';
            if is_lt && is_tag_start(bytes.get(pos + 1)) {
                let Some(close_offset) = find_tag_end(&html[pos..]) else {
                    // 閉じる `>` がないので以降はタグではない。テキストとして読んで終える
                    self.push_text(&html_decode(&html[pos..]));
                    break;
                };
                let inner = &html[pos + 1..pos + close_offset];
                let (tag, attrs_str, is_closing, is_self_closing) = parse_tag(inner);
                self.handle_tag(&tag, attrs_str, is_closing, is_self_closing);
                pos += close_offset + 1;
                continue;
            }

            // テキストノード。タグにならない `<` は文字として扱い、1 文字先から次の `<` を探す
            // （pos から探すと同じ位置に留まり無限ループになる）
            let search_from = if is_lt { pos + 1 } else { pos };
            let next = html[search_from..]
                .find('<')
                .map(|i| search_from + i)
                .unwrap_or(html.len());
            let text = html_decode(&html[pos..next]);
            if self.skip_tag.is_none() {
                self.push_text(&text);
            }
            pos = next;
        }
    }

    /// 閉じられなかった引用・リンク・インラインコードを外側へ畳み込んで最終出力を返す。
    ///
    /// 閉じタグの無い `<code>` をここで捨てると、その内容（本文の一部）がまるごと消える。
    /// 開いている frame へ書き戻してから frame を閉じる
    fn finish(mut self) -> String {
        self.flush_inline_code();
        self.flush_pre();
        while !self.frames.is_empty() {
            self.close_frame();
        }
        self.output
    }

    fn in_link(&self) -> bool {
        self.frames.iter().any(|f| matches!(f, Frame::Link { .. }))
    }

    fn handle_tag(&mut self, tag: &str, attrs: &str, is_closing: bool, is_self_closing: bool) {
        // スキップ中の要素の中は、対応する閉じタグまで何も出力しない
        if let Some(skip) = self.skip_tag.clone() {
            if is_closing && tag == skip {
                self.skip_tag = None;
            }
            return;
        }
        match (tag, is_closing, is_self_closing) {
            ("script" | "style" | "noscript", false, false) => {
                self.skip_tag = Some(tag.to_owned());
                return;
            }
            // 自己終了形は中身が続かないためスキップしない（以降の本文を捨てない）
            ("script" | "style" | "noscript", false, true) => return,
            _ => {}
        }

        // インラインコードの中のタグは記法を持たない。ここで `*` などを出力すると
        // コード本文より先に書かれてスパンの外へ出てしまうため、閉じタグ以外は無視する
        if self.inline_code.is_some() {
            if tag == "code" && is_closing {
                self.flush_inline_code();
            }
            return;
        }

        // リンク内のブロック要素（カード型リンクの見出しや段落）を Markdown 記法にすると
        // リンクテキストに `#` や改行が入り `[...](...)` が壊れるため、語の区切りだけ残す
        if self.in_link() && is_block_like(tag) {
            self.push_text(" ");
            return;
        }

        match (tag, is_closing) {
            ("h1", false) => self.push_str("\n# "),
            ("h2", false) => self.push_str("\n## "),
            ("h3", false) => self.push_str("\n### "),
            ("h4", false) => self.push_str("\n#### "),
            ("h5", false) => self.push_str("\n##### "),
            ("h6", false) => self.push_str("\n###### "),
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => self.push_str("\n\n"),

            ("p", false) => self.ensure_line_break(),
            ("p", true) => self.push_str("\n\n"),

            ("br", _) => self.push_str("\n"),
            // 前後を空行で囲まないと直前の行が setext 見出しになる
            ("hr", _) => self.push_str("\n\n---\n\n"),

            ("strong" | "b", _) => self.push_str("**"),
            ("em" | "i", _) => self.push_str("*"),
            // pre 内の code はフェンスで囲まれているのでバッククォートを足さない
            ("code", _) if self.pre_depth > 0 => {
                if let Some(class) = extract_attr(attrs, "class") {
                    if let Some(lang) = language_from_class(&class, &["language-", "lang-"]) {
                        self.pre_lang = Some(lang);
                    }
                }
            }
            ("code", false) => {
                // 本文は閉じタグまで溜め、内容にバッククォートが含まれていても壊れない
                // 長さの区切り文字を閉じるときに決める
                self.flush_inline_code();
                self.inline_code = Some(String::new());
            }
            ("code", true) if self.pre_depth == 0 => self.flush_inline_code(),

            ("pre", false) => {
                // 中身を溜めてから、内容（デコード済み）に現れる最長のバッククォート連続より
                // 長いフェンスで囲む。生の HTML から測ると `&#96;` を見落とし、script/style の
                // 中身まで数えて不要に長いフェンスを作ってしまう
                self.flush_inline_code();
                self.pre_depth += 1;
                self.pre_buf = Some(String::new());
            }
            ("pre", true) => {
                self.pre_depth = self.pre_depth.saturating_sub(1);
                self.flush_pre();
            }

            ("blockquote", false) => {
                self.ensure_line_break();
                // 極端な入れ子ではバッファのコピー（quote_lines）が二乗になるため上限を設ける
                if self.frames.len() >= MAX_FRAME_DEPTH {
                    self.suppressed_quotes += 1;
                } else {
                    self.frames.push(Frame::Quote(String::new()));
                }
            }
            ("blockquote", true) => {
                if self.suppressed_quotes > 0 {
                    self.suppressed_quotes -= 1;
                } else if self.frames.iter().any(|f| matches!(f, Frame::Quote(_))) {
                    while !matches!(self.frames.last(), Some(Frame::Quote(_))) {
                        self.close_frame();
                    }
                    self.close_frame();
                }
            }

            ("ul", false) => self.lists.push(None),
            ("ol", false) => self.lists.push(Some(0)),
            ("ul" | "ol", true) => {
                self.lists.pop();
                self.push_str("\n");
            }
            ("li", false) => {
                let indent = "  ".repeat(self.lists.len().saturating_sub(1));
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", n)
                    }
                    _ => "- ".to_owned(),
                };
                self.push_str(&format!("\n{}{}", indent, marker));
            }
            ("li", true) => {}

            ("tr", false) => {
                self.ensure_line_break();
                self.cell_count = 0;
            }
            ("tr", true) => self.ensure_line_break(),
            ("td" | "th", false) => {
                // 空セルの後に区切りだけが並ばないよう、行に内容があるときだけ区切る
                let line_has_content = !self
                    .buf()
                    .rsplit('\n')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .is_empty();
                if self.cell_count > 0 && line_has_content {
                    self.trim_line_end();
                    self.push_str(" | ");
                }
                self.cell_count += 1;
            }
            ("td" | "th", true) => {}

            (t, _) if is_generic_block(t) => self.ensure_line_break(),

            ("a", false) if self.include_links => {
                let raw_href = extract_attr(attrs, "href").unwrap_or_default();
                // 相対URLは base_url を基に絶対URLへ解決する。
                // javascript: / data: 等は空 href にして、閉じたときに平文として出す
                let href = match self.base_url.join(&raw_href) {
                    Ok(u) if !raw_href.is_empty() && is_navigable_url(&u) => u.to_string(),
                    _ => String::new(),
                };
                if self.frames.len() >= MAX_FRAME_DEPTH {
                    // 入れ子が上限に達したらリンク化せず、テキストとして通す
                    self.suppressed_links += 1;
                } else {
                    self.frames.push(Frame::Link {
                        href,
                        text: String::new(),
                    });
                }
            }
            ("a", true) if self.include_links => {
                if self.suppressed_links > 0 {
                    self.suppressed_links -= 1;
                } else if matches!(self.frames.last(), Some(Frame::Link { .. })) {
                    self.close_frame();
                }
            }

            _ => {}
        }
    }

    /// 最も内側のバッファを閉じ、整形した内容を外側へ書き出す
    fn close_frame(&mut self) {
        match self.frames.pop() {
            Some(Frame::Quote(content)) => {
                let quoted = quote_lines(&content);
                if !quoted.is_empty() {
                    self.push_str(&format!("\n{}\n\n", quoted));
                }
            }
            Some(Frame::Link { href, text }) => {
                let text = collapse_whitespace(&text);
                let text = text.trim();
                if text.is_empty() {
                    return;
                }
                if href.is_empty() {
                    self.push_text(text);
                } else {
                    // 角括弧は push_text で溜めるときにエスケープ済み
                    self.push_str(&format!("[{}]({})", text, href));
                }
            }
            None => {}
        }
    }

    fn buf(&mut self) -> &mut String {
        match self.frames.last_mut() {
            Some(Frame::Quote(s)) | Some(Frame::Link { text: s, .. }) => s,
            None => &mut self.output,
        }
    }

    fn push_str(&mut self, s: &str) {
        if s.starts_with('\n') {
            self.trim_line_end();
        }
        self.buf().push_str(s);
    }

    /// 行末の空白を除く。インライン要素間の空白を残した結果、行末に空白が付くため
    /// （pre 内では空白に意味があるので触らない）
    fn trim_line_end(&mut self) {
        if self.pre_depth > 0 {
            return;
        }
        let buf = self.buf();
        let len = buf.trim_end_matches(' ').len();
        buf.truncate(len);
    }

    fn push_text(&mut self, text: &str) {
        // インラインコードは内容をそのまま溜める（空白を畳むとコードが変わる）
        if let Some(buf) = self.inline_code.as_mut() {
            buf.push_str(text);
            return;
        }
        if self.pre_depth > 0 {
            match self.pre_buf.as_mut() {
                Some(buf) => buf.push_str(text),
                None => self.push_str(text),
            }
            return;
        }
        // HTML の空白の扱いに合わせて畳む。改行を残すと引用・リスト内で行が記法の外へはみ出す
        let mut collapsed = collapse_whitespace(text);
        // リンクを閉じるときにまとめてエスケープすると、コードスパン内の `[` にまで `\` が付き、
        // そのまま表示されてしまうため、地の文だけをここでエスケープする
        if matches!(self.frames.last(), Some(Frame::Link { href, .. }) if !href.is_empty()) {
            collapsed = escape_brackets(&collapsed);
        }
        let buf = self.buf();
        let text = if buf.is_empty() || buf.ends_with(char::is_whitespace) {
            collapsed.trim_start()
        } else {
            collapsed.as_str()
        };
        buf.push_str(text);
    }

    /// 溜めていたインラインコードを、内容に現れる最長のバッククォート連続より長い区切りで囲む。
    /// 単一のバッククォートで囲むと、内容に `` ` `` が含まれる場合にコードがそこで終わってしまう
    fn flush_inline_code(&mut self) {
        let Some(content) = self.inline_code.take() else {
            return;
        };
        // コードスパン内の改行は Markdown では空白と同じ意味になる。そのまま書くと
        // 見出しや表の行の中でスパンが途切れるため、空白にしておく
        let content = content.replace(['\r', '\n'], " ");
        if content.is_empty() {
            return;
        }
        let delim_len = longest_backtick_run(&content).saturating_add(1).max(1);
        let delim = "`".repeat(delim_len);
        // 内容がバッククォートで始まる/終わる場合は、区切りと内容が連結しないよう空白で挟む
        let pad = if content.starts_with('`') || content.ends_with('`') {
            " "
        } else {
            ""
        };
        let code = format!("{delim}{pad}{content}{pad}{delim}");
        self.push_str(&code);
    }

    /// 溜めていた `<pre>` の本文を、内容に応じた長さのフェンスで囲んで出力する。
    /// 閉じタグが来なかった場合も呼ぶ（本文を捨てない）
    fn flush_pre(&mut self) {
        let lang = self.pre_lang.take().unwrap_or_default();
        let Some(content) = self.pre_buf.take() else {
            return;
        };
        if content.is_empty() {
            return;
        }
        let content = if content.ends_with('\n') {
            content
        } else {
            format!("{content}\n")
        };
        let fence = "`".repeat(longest_backtick_run(&content).saturating_add(1).max(3));
        self.ensure_line_break();
        self.push_str(&format!("\n{fence}{lang}\n{content}{fence}\n\n"));
    }

    /// 現在行に内容があれば改行する。空行やリスト記号だけの行では改行しない
    /// （`<li><p>` で記号と本文が別の行に分かれるのを防ぐ）
    fn ensure_line_break(&mut self) {
        let buf = self.buf();
        let line = buf.rsplit('\n').next().unwrap_or("").trim();
        if line.is_empty() || is_list_marker(line) {
            return;
        }
        self.push_str("\n");
    }
}

/// ネストした frame（引用・リンク）の上限。超えた分は記法にせず本文だけ残す。
/// 引用は閉じるたびに内側の全行をコピーするため、深さを制限しないと入力サイズの二乗になる
const MAX_FRAME_DEPTH: usize = 512;

/// 文字列中で最も長く連続するバッククォートの長さ
fn longest_backtick_run(s: &str) -> usize {
    let mut longest = 0;
    let mut current = 0;
    for c in s.chars() {
        if c == '`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    longest
}

/// リンク内で Markdown 記法に変換しないブロック要素
fn is_block_like(tag: &str) -> bool {
    matches!(
        tag,
        "h1" | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "p"
            | "br"
            | "hr"
            | "pre"
            | "blockquote"
            | "ul"
            | "ol"
            | "li"
            | "tr"
            | "td"
            | "th"
    ) || is_generic_block(tag)
}

fn is_list_marker(line: &str) -> bool {
    line == "-"
        || line
            .strip_suffix('.')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// 引用の内容の各行に `> ` を付ける。連続する空行は 1 行にまとめ、前後の空行は除く
fn quote_lines(content: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in content.lines() {
        let blank = line.trim().is_empty();
        if blank && lines.last().is_none_or(|l| l.trim().is_empty()) {
            continue;
        }
        lines.push(line);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ">".to_owned()
            } else {
                format!("> {}", l.trim_end())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// リンクテキストを `[...]` の中に置けるようにする。
/// `]` や改行がそのままだとリンク記法が途中で閉じたり段落が分かれたりする。
/// RSS・検索結果の Markdown 生成からも使う
pub(crate) fn escape_link_text(text: &str) -> String {
    escape_brackets(collapse_whitespace(text).trim())
}

fn escape_brackets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn normalize_blank_lines(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut blank_count = 0u32;

    for line in s.lines() {
        if line.trim().is_empty() {
            blank_count += 1;
            if blank_count <= 2 {
                result.push('\n');
            }
        } else {
            blank_count = 0;
            result.push_str(line);
            result.push('\n');
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{ExtractedLink, PageMetadata};
    use crate::Block;
    use std::sync::mpsc;
    use std::time::Duration;

    fn content(body_html: &str, links: Vec<ExtractedLink>) -> ExtractedContent {
        ExtractedContent {
            url: url::Url::parse("https://example.com/page").unwrap(),
            title: "T".into(),
            byline: None,
            body_text: String::new(),
            body_html: body_html.into(),
            links,
            metadata: PageMetadata {
                description: None,
                og_title: None,
                og_image: None,
                canonical: None,
                published_at: None,
                author: None,
                date_modified: None,
            },
        }
    }

    fn fixed_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn md_doc(body_html: &str, links: Vec<ExtractedLink>) -> MarkdownDocument {
        MarkdownSerializer::new(MarkdownConfig::default())
            .serialize(&content(body_html, links), fixed_time())
    }

    /// core は時計を読まない。同じ入力からは同じ出力になる
    #[test]
    fn test_serialize_is_deterministic() {
        let a = md_doc("<p>x</p>", vec![]);
        let b = md_doc("<p>x</p>", vec![]);
        assert_eq!(a.extracted_at, fixed_time());
        assert_eq!(a.extracted_at, b.extracted_at);
        assert_eq!(a.content, b.content);
    }

    /// 本文部分だけを返す（タイトル・Source 行は除く）
    fn body_md(body_html: &str) -> String {
        let md = md_doc(body_html, vec![]).content;
        md.split_once("> Source: https://example.com/page\n\n")
            .unwrap()
            .1
            .to_owned()
    }

    #[test]
    fn test_unordered_list_uses_bullets() {
        let md = body_md("<ul><li>a</li><li>b</li></ul><ol><li>c</li></ol>");
        assert!(md.contains("- a\n- b\n"), "{md}");
        assert!(md.contains("1. c"), "{md}");
        assert!(!md.contains("1. a"), "{md}");
    }

    #[test]
    fn test_blockquote_prefixes_every_paragraph() {
        let md = body_md("<blockquote><p>first</p><p>second</p></blockquote><p>after</p>");
        assert!(md.contains("> first\n>\n> second"), "{md}");
        assert!(md.contains("\nafter"), "{md}");
        assert!(!md.contains("> after"), "{md}");
    }

    #[test]
    fn test_link_with_block_children_is_single_line() {
        let md = body_md(r#"<a href="/post"><h2>Title</h2><p>Lead</p></a>"#);
        assert!(
            md.contains("[Title Lead](https://example.com/post)"),
            "{md}"
        );
        assert!(!md.contains("##"), "{md}");
    }

    #[test]
    fn test_link_text_brackets_are_escaped() {
        let link = ExtractedLink {
            text: "a [b]\nc".into(),
            href: url::Url::parse("https://example.com/x").unwrap(),
            rel: None,
        };
        let md = md_doc(r#"<p><a href="/x">see [1]</a></p>"#, vec![link]).content;
        assert!(md.contains(r"[see \[1\]](https://example.com/x)"), "{md}");
        assert!(
            md.contains(r"1. [a \[b\] c](https://example.com/x)"),
            "{md}"
        );
    }

    #[test]
    fn test_unclosed_lt_terminates() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(body_md("a < b"));
        });
        let md = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("html_to_markdown が 5 秒以内に終わらない");
        assert!(md.contains("a < b"), "{md}");
    }

    #[test]
    fn test_div_and_table_cells_are_separated() {
        let md = body_md(
            "<div>alpha</div><div>beta</div><table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>",
        );
        assert!(!md.contains("alphabeta"), "{md}");
        assert!(md.contains("a | b\nc | d"), "{md}");
    }

    #[test]
    fn test_whitespace_between_inline_elements_is_kept() {
        let md = body_md("<p><b>foo</b> <i>bar</i></p>");
        assert!(md.contains("**foo** *bar*"), "{md}");
    }

    #[test]
    fn test_unsafe_scheme_link_is_plain_text() {
        let md = body_md(r#"<p><a href="javascript:alert(1)">click</a></p>"#);
        assert!(!md.contains("javascript:"), "{md}");
        assert!(md.contains("click"), "{md}");
    }

    /// script / style の中身を本文として出力しない（自己終了形でも以降を捨てない）
    #[test]
    fn test_script_and_style_content_is_not_emitted() {
        let md = body_md("<p>before</p><script>alert(1)</script><style>.x{}</style><p>after</p>");
        assert!(!md.contains("alert(1)"), "{md}");
        assert!(!md.contains(".x{}"), "{md}");
        assert!(md.contains("before") && md.contains("after"), "{md}");

        // 自己終了形の後ろの本文は残る
        let md = body_md(r#"<p>a</p><script src="x.js"/><p>b</p>"#);
        assert!(md.contains("b"), "{md}");
    }

    /// コードブロックの本文に ``` が含まれてもフェンスが途中で閉じない
    #[test]
    fn test_code_fence_adapts_to_content_backticks() {
        let md = body_md("<pre><code>line1\n```\nline2</code></pre>");
        assert!(md.contains("````"), "フェンスを長くしていない: {md}");
        // 出力を再度 Markdown として解釈しても、コードブロックが 1 つに収まる
        let page =
            crate::parse_markdown_to_ast(&md, &url::Url::parse("https://example.com/").unwrap());
        let code_blocks: Vec<&String> = page
            .doc
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::CodeBlock { content, .. } => Some(content),
                _ => None,
            })
            .collect();
        assert_eq!(code_blocks.len(), 1, "{md}");
        assert!(code_blocks[0].contains("```"), "{md}");
        assert!(code_blocks[0].contains("line2"), "{md}");
    }

    /// インラインコードにバッククォートが含まれてもコードが途切れない
    #[test]
    fn test_inline_code_with_backtick_uses_longer_delimiter() {
        let md = body_md("<p>use <code>a`b</code> here</p>");
        let page =
            crate::parse_markdown_to_ast(&md, &url::Url::parse("https://example.com/").unwrap());
        let text = format!("{:?}", page.doc.blocks);
        assert!(text.contains("a`b"), "{md} / {text}");
    }

    /// 深い引用の入れ子でも処理が終わり、内容も失われない
    #[test]
    fn test_deeply_nested_blockquotes_terminate() {
        let depth = 600;
        let mut html = "<p>core</p>".to_owned();
        for _ in 0..depth {
            html = format!("<blockquote>{html}</blockquote>");
        }
        let md = body_md(&html);
        assert!(md.contains("core"), "{md}");
    }

    /// 閉じられていない `<code>` の内容を捨てない（本文の一部が消える回帰の防止）
    #[test]
    fn test_unclosed_inline_code_keeps_its_text() {
        let md = body_md("<p>before <code>unclosed</p>");
        assert!(md.contains("before"), "{md}");
        assert!(md.contains("unclosed"), "{md}");
    }

    /// フェンス長はデコード後の内容から測る（`&#96;` をバッククォートとして数える）
    #[test]
    fn test_fence_length_counts_decoded_backticks() {
        let md = body_md("<pre><code>&#96;&#96;&#96;x</code></pre>");
        assert!(md.contains("````"), "フェンスが短すぎる: {md}");
        assert!(!md.contains("```\nx"), "3 連で閉じている: {md}");
    }

    /// 閉じられていない `<pre>` の本文も捨てない
    #[test]
    fn test_unclosed_pre_keeps_content() {
        let md = body_md("<p>intro</p><pre>code here");
        assert!(md.contains("code here"), "{md}");
    }

    /// インラインコード内の装飾タグがコードスパンの外へ出ない
    #[test]
    fn test_markup_inside_inline_code_stays_inside() {
        let md = body_md("<p><code>a<i>b</i></code></p>");
        assert!(md.contains("`ab`"), "{md}");
        assert!(!md.contains("`a*b`"), "{md}");
    }
}
