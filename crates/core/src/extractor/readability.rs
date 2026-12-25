use crate::document::{ExtractedContent, ExtractedLink, PageMetadata};
use crate::html_to_ast::{collapse_whitespace, is_valid_language, language_from_class};
use crate::sanitize::{is_navigable_url, strip_control_chars};
use crate::search::resolve_ddg_redirect;
use chrono::{DateTime, Utc};
use markup5ever_rcdom::{Handle, NodeData};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use url::Url;

// `header` / `footer` は `NOISE_CLASS_PATTERNS` に入れない。タグ（<header> / <footer>）は NOISE_TAGS で
// 扱い済みで、クラス名の構成要素としての `header` は `entry-header` / `post-header` のように
// 本文側の見出しブロックにも付くため、記事内のタイトルごと消してしまう。
const NOISE_TAGS: &[&str] = &[
    "nav", "header", "footer", "aside", "script", "style", "noscript", "iframe", "form",
];
const NOISE_CLASS_PATTERNS: &[&str] = &[
    "nav", "sidebar", "menu", "ad", "banner", "comment", "widget",
];
// `text` は Tailwind の `text-sm` / `text-base` のようなフォントサイズ指定にも現れ、
// ほぼ全要素に内容スコアを加えて候補選択を歪めるため入れない。
const CONTENT_CLASS_PATTERNS: &[&str] = &["article", "content", "main", "post", "entry", "body"];

/// 複数の article のうち 1 件がテキスト総量のこの割合を超えたら、その 1 件を本文とみなす。
/// 記事本文 + 小さな関連記事カードという構造で、共通の親まで広げてノイズを拾わないため。
const DOMINANT_ARTICLE_RATIO: f64 = 2.0 / 3.0;

/// pre の言語名を探すときに遡る親要素の段数。
/// Jekyll や Qiita は `div > div.highlight > pre` の外側の div に言語名を書くため 2 段まで見る。
/// それより上はページ全体の言語設定（`lang-ja` など）を拾いやすいので見ない。
const LANGUAGE_WRAPPER_LEVELS: usize = 2;

pub struct ReadabilityExtractor {
    pub preserve_links: bool,
}

impl ReadabilityExtractor {
    /// ページ URL を基準に本文・メタデータ・リンクを抽出する。
    ///
    /// 相対 URL はブラウザ同様 `<base href>` を優先して解決する。ただし `ExtractedContent.url`
    /// は取得したページ自身の URL のままにする（表示・履歴・再取得の基準になるため）。
    pub fn extract(&self, root: &Handle, page_url: &Url) -> ExtractedContent {
        // 直接 API を呼ぶ利用者が深さ制限なしでパースした DOM を渡しても、再帰走査で
        // スタックを溢れさせないよう、ここでも打ち切る（`ContentExtractor` 経由なら冪等）
        crate::extractor::truncate_deep_nodes(root, crate::extractor::MAX_DOM_DEPTH);
        let base_url = &crate::extractor::document_base_url(root, page_url);
        let title = extract_title(root);
        let metadata = extract_metadata(root, base_url);
        let index = DomIndex::build(root);
        let body = find_body(root);

        let main_node = body
            .as_ref()
            .and_then(|b| find_main_content(b, &index))
            .or(body.clone());

        let (mh, mt, ml) = main_node
            .as_ref()
            .map(|n| self.serialize_content(n, base_url, &index))
            .unwrap_or_else(|| (String::new(), String::new(), Vec::new()));

        // 選択されたノードのコンテンツが極端に少ない場合は body 全体を試みる。
        // ニュース一覧など「全てがリンク」な構造ではスコアリングが個別カードを選びがちなため。
        let (body_html, body_text, links) = if mt.trim().chars().count() < 200 {
            if let Some(b) = body.as_ref() {
                let (bh, bt, bl) = self.serialize_content(b, base_url, &index);
                if bt.trim().chars().count() > mt.trim().chars().count() {
                    (bh, bt, bl)
                } else {
                    (mh, mt, ml)
                }
            } else {
                (mh, mt, ml)
            }
        } else {
            (mh, mt, ml)
        };

        ExtractedContent {
            url: page_url.clone(),
            title: title.unwrap_or_else(|| page_url.to_string()),
            byline: metadata.author.clone(),
            body_text: body_text.trim().to_owned(),
            body_html,
            links,
            metadata,
        }
    }

    fn serialize_content(
        &self,
        handle: &Handle,
        base_url: &Url,
        index: &DomIndex,
    ) -> (String, String, Vec<ExtractedLink>) {
        let mut s = Serializer {
            index,
            base_url,
            preserve_links: self.preserve_links,
            html: String::new(),
            text: String::new(),
            links: Vec::new(),
            seen_links: HashSet::new(),
            pre_depth: 0,
            pre_text_start: 0,
            pre_line_ended: false,
            in_strong: false,
            in_em: false,
            code_start: None,
        };
        s.node(handle);
        (s.html, s.text, s.links)
    }
}

/// ノードを Rc のアドレスで識別するキー。抽出中は DOM を変更しないのでアドレスは安定する。
fn node_key(handle: &Handle) -> usize {
    Rc::as_ptr(handle) as usize
}

/// 部分木のテキスト量（script/style を除き、前後の空白を除いたバイト数）と構造
#[derive(Debug, Clone, Copy, Default)]
struct TextStats {
    text: usize,
    link: usize,
    /// 子孫に、直列化でブロックとして書き出す要素があるか
    has_block: bool,
}

/// 抽出 1 回分の DOM の事前解析結果。
///
/// ノイズ判定は祖先の情報（article 内か、main/article を含むか）を必要とし、
/// スコアリングは各ノードの部分木テキスト量を必要とする。
/// 候補ノードごとに部分木を再走査すると「ノード数 × 深さ」の計算量になるため、1 パスで集計しておく。
struct DomIndex {
    /// クラス/ID によるノイズ判定を適用しないノード（html/body/main/article とその祖先）。
    /// WordPress の `<body class="has-sidebar">` のように、本文を含む祖先要素にも
    /// レイアウト用のクラスが付くため。
    class_exempt: HashSet<usize>,
    /// article 内の header 要素。記事タイトルを含むのでタグ・クラスによるノイズ判定をしない。
    article_headers: HashSet<usize>,
    /// pre / code の子孫。シンタックスハイライトは `hljs-comment` や `token comment` のように
    /// コメント欄と同じ語をクラス名に使うため、クラス/ID によるノイズ判定をしない。
    /// `class_exempt` は「登録済みなら祖先も登録済み」を前提に走査を打ち切るので、混ぜずに分ける。
    code_descendants: HashSet<usize>,
    text_stats: HashMap<usize, TextStats>,
}

impl DomIndex {
    fn build(root: &Handle) -> Self {
        let mut index = DomIndex {
            class_exempt: HashSet::new(),
            article_headers: HashSet::new(),
            code_descendants: HashSet::new(),
            text_stats: HashMap::new(),
        };
        let mut ancestors = Vec::new();
        index.visit(root, false, false, false, &mut ancestors);
        index
    }

    fn visit(
        &mut self,
        handle: &Handle,
        in_article: bool,
        in_link: bool,
        in_code: bool,
        ancestors: &mut Vec<usize>,
    ) -> TextStats {
        let key = node_key(handle);
        let (in_article, in_link, in_code) = match &handle.data {
            NodeData::Text { contents } => {
                let n = contents.borrow().trim().len();
                return TextStats {
                    text: n,
                    link: if in_link { n } else { 0 },
                    has_block: false,
                };
            }
            NodeData::Element { name, .. } => {
                let tag = name.local.as_ref();
                if tag == "script" || tag == "style" {
                    return TextStats::default();
                }
                if matches!(tag, "html" | "body" | "main" | "article") {
                    self.class_exempt.insert(key);
                }
                if matches!(tag, "main" | "article") {
                    // 祖先は根に近い側から登録済みのことが多いので、既登録に当たったら打ち切る
                    for &a in ancestors.iter().rev() {
                        if !self.class_exempt.insert(a) {
                            break;
                        }
                    }
                }
                if tag == "header" && in_article {
                    self.article_headers.insert(key);
                }
                if in_code {
                    self.code_descendants.insert(key);
                }
                (
                    in_article || tag == "article",
                    in_link || tag == "a",
                    in_code || matches!(tag, "pre" | "code"),
                )
            }
            _ => (in_article, in_link, in_code),
        };

        let mut stats = TextStats::default();
        ancestors.push(key);
        for child in handle.children.borrow().iter() {
            let c = self.visit(child, in_article, in_link, in_code, ancestors);
            stats.text += c.text;
            stats.link += c.link;
            stats.has_block |= c.has_block || is_block_element(child);
        }
        ancestors.pop();
        self.text_stats.insert(key, stats);
        stats
    }

    fn stats(&self, handle: &Handle) -> TextStats {
        self.text_stats
            .get(&node_key(handle))
            .copied()
            .unwrap_or_default()
    }

    fn is_noise(&self, handle: &Handle) -> bool {
        let NodeData::Element { name, attrs, .. } = &handle.data else {
            return false;
        };
        let key = node_key(handle);
        if self.article_headers.contains(&key) {
            return false;
        }
        if NOISE_TAGS.contains(&name.local.as_ref()) {
            return true;
        }
        if self.class_exempt.contains(&key) || self.code_descendants.contains(&key) {
            return false;
        }
        attrs.borrow().iter().any(|attr| {
            let aname = attr.name.local.as_ref();
            if aname != "class" && aname != "id" {
                return false;
            }
            let val = attr.value.as_ref().to_lowercase();
            NOISE_CLASS_PATTERNS
                .iter()
                .any(|pattern| class_contains_pattern(&val, pattern))
        })
    }
}

fn find_body(root: &Handle) -> Option<Handle> {
    find_tag(root, "body")
}

fn find_tag(handle: &Handle, tag_name: &str) -> Option<Handle> {
    if let NodeData::Element { name, .. } = &handle.data {
        if name.local.as_ref() == tag_name {
            return Some(handle.clone());
        }
    }
    for child in handle.children.borrow().iter() {
        if let Some(found) = find_tag(child, tag_name) {
            return Some(found);
        }
    }
    None
}

fn find_main_content(body: &Handle, index: &DomIndex) -> Option<Handle> {
    // <main>, <article> を優先
    for tag in ["main", "article"] {
        let mut found = Vec::new();
        collect_outermost(body, tag, index, &mut found);
        if let Some(node) = choose_semantic_container(&found, index) {
            return Some(node);
        }
    }

    // Readability.js 方式: リーフノードのスコアを祖先コンテナへ伝播し、
    // コンテンツが豊富な大きなブロックが選ばれるようにする。
    let mut candidates: HashMap<usize, (Handle, f64)> = HashMap::new();
    let mut ancestors: Vec<Handle> = Vec::new();
    collect_candidate_scores(body, &mut ancestors, &mut candidates, index);

    let best = candidates
        .into_values()
        .map(|(h, raw)| {
            let stats = index.stats(&h);
            let text_len = stats.text as f64;
            let link_len = stats.link as f64;
            let density = if text_len > 0.0 {
                link_len / text_len
            } else {
                1.0
            };
            let bonus = class_score(&h);
            let score = (raw + bonus) * (1.0 - density);
            (h, score)
        })
        .filter(|(_, s)| *s > 0.0)
        .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(node, _)| node);

    // シブリング展開: ベスト候補が「繰り返しパターンの1ユニット」であれば
    // その親コンテナへ展開する（例: ul>li>a>div → ul を返す）
    if let Some(ref node) = best {
        if let Some(expanded) = try_sibling_expand(node) {
            return Some(expanded);
        }
    }
    best
}

/// ノイズ部分木を除き、指定タグの要素のうち同じタグの祖先を持たないものを文書順に集める。
fn collect_outermost(handle: &Handle, tag_name: &str, index: &DomIndex, out: &mut Vec<Handle>) {
    if index.is_noise(handle) {
        return;
    }
    if let NodeData::Element { name, .. } = &handle.data {
        if name.local.as_ref() == tag_name {
            out.push(handle.clone());
            return;
        }
    }
    for child in handle.children.borrow().iter() {
        collect_outermost(child, tag_name, index, out);
    }
}

/// main/article の候補から本文コンテナを決める。
///
/// 一覧ページでは article が複数並ぶため、最初の 1 件だけを採ると 2 件目以降が消える。
/// 1 件がテキストの大半を占める場合（記事 + 関連記事カード）はその 1 件、
/// そうでなければ全件を含む最も近い共通の祖先を返す。
fn choose_semantic_container(nodes: &[Handle], index: &DomIndex) -> Option<Handle> {
    match nodes {
        [] => None,
        [only] => Some(only.clone()),
        _ => {
            let total: usize = nodes.iter().map(|n| index.stats(n).text).sum();
            let largest = nodes.iter().max_by_key(|n| index.stats(n).text)?;
            if total > 0 && index.stats(largest).text as f64 > total as f64 * DOMINANT_ARTICLE_RATIO
            {
                return Some(largest.clone());
            }
            lowest_common_ancestor(nodes)
        }
    }
}

fn parent_of(handle: &Handle) -> Option<Handle> {
    // rcdom の parent は Cell<Option<Weak<Node>>> なので take→set で安全に参照する
    let weak = handle.parent.take();
    handle.parent.set(weak.clone());
    weak?.upgrade()
}

/// 根から自身までの祖先列（自身を含む）
fn ancestor_chain(handle: &Handle) -> Vec<Handle> {
    let mut chain = vec![handle.clone()];
    let mut current = handle.clone();
    while let Some(p) = parent_of(&current) {
        chain.push(p.clone());
        current = p;
    }
    chain.reverse();
    chain
}

fn lowest_common_ancestor(nodes: &[Handle]) -> Option<Handle> {
    let chains: Vec<Vec<Handle>> = nodes.iter().map(ancestor_chain).collect();
    let first = chains.first()?;
    let mut common = None;
    for (depth, node) in first.iter().enumerate() {
        let shared = chains[1..]
            .iter()
            .all(|c| c.get(depth).is_some_and(|n| Rc::ptr_eq(n, node)));
        if !shared {
            break;
        }
        common = Some(node.clone());
    }
    common
}

/// ベスト候補が繰り返しパターンの1ユニットであれば親コンテナへ展開する。
///
/// 例: `ul > li > a > div`（div がベスト候補）の場合、
/// li が 3 つ以上あることを検出して ul を返す。
/// 最大 3 段階まで祖先を辿る。
fn try_sibling_expand(node: &Handle) -> Option<Handle> {
    let mut current = node.clone();
    for _ in 0..3 {
        let parent = parent_of(&current)?;

        let current_tag = match &current.data {
            NodeData::Element { name, .. } => name.local.as_ref().to_owned(),
            _ => return None,
        };

        let same_tag_count = parent
            .children
            .borrow()
            .iter()
            .filter(|c| {
                matches!(&c.data,
                NodeData::Element { name, .. } if name.local.as_ref() == current_tag)
            })
            .count();

        if same_tag_count >= 3 {
            return Some(parent);
        }

        current = parent;
    }
    None
}

/// p/pre/blockquote/td/li などコンテンツ信号になるノードを起点に、
/// 祖先コンテナへ最大 4 段階・重みを半減しながらスコアを伝播する。
fn collect_candidate_scores(
    handle: &Handle,
    ancestors: &mut Vec<Handle>,
    candidates: &mut HashMap<usize, (Handle, f64)>,
    index: &DomIndex,
) {
    if index.is_noise(handle) {
        return;
    }

    if let NodeData::Element { name, .. } = &handle.data {
        let tag = name.local.as_ref();
        let score = leaf_content_score(index.stats(handle).text, tag);

        if score > 0.0 {
            let mut weight = 1.0;
            let mut levels = 0usize;
            for ancestor in ancestors.iter().rev() {
                if let NodeData::Element { name: aname, .. } = &ancestor.data {
                    if is_candidate_tag(aname.local.as_ref()) {
                        candidates
                            .entry(node_key(ancestor))
                            .or_insert_with(|| (ancestor.clone(), 0.0))
                            .1 += score * weight;
                        weight *= 0.5;
                        levels += 1;
                        if levels >= 4 {
                            break;
                        }
                    }
                }
            }
        }
    }

    ancestors.push(handle.clone());
    for child in handle.children.borrow().iter() {
        collect_candidate_scores(child, ancestors, candidates, index);
    }
    ancestors.pop();
}

/// コンテンツ信号となるリーフノードの基礎スコア
fn leaf_content_score(text_len: usize, tag: &str) -> f64 {
    let text_len = text_len as f64;
    if text_len < 20.0 {
        return 0.0;
    }
    match tag {
        "p" => 1.0 + (text_len / 100.0).min(3.0),
        "pre" | "blockquote" => 3.0 + (text_len / 100.0).min(3.0),
        "td" => (text_len / 50.0).min(3.0),
        "li" => 0.5 + (text_len / 200.0).min(1.0),
        _ => 0.0,
    }
}

/// スコアを受け取るコンテナ候補として有効なタグ
fn is_candidate_tag(tag: &str) -> bool {
    matches!(
        tag,
        "div" | "section" | "article" | "main" | "blockquote" | "pre" | "td" | "tbody" | "p"
    )
}

fn class_score(handle: &Handle) -> f64 {
    let attrs = match &handle.data {
        NodeData::Element { attrs, .. } => attrs.borrow(),
        _ => return 0.0,
    };

    let mut score = 0.0;
    for attr in attrs.iter() {
        let name = attr.name.local.as_ref();
        if name != "class" && name != "id" {
            continue;
        }
        let val = attr.value.as_ref().to_lowercase();
        for pattern in CONTENT_CLASS_PATTERNS {
            if class_contains_pattern(&val, pattern) {
                score += 10.0;
            }
        }
        for pattern in NOISE_CLASS_PATTERNS {
            if class_contains_pattern(&val, pattern) {
                score -= 10.0;
            }
        }
    }
    score
}

/// CSSクラス文字列がパターンに一致するか、ハイフン区切りのコンポーネント単位で確認する。
/// "shadow-2xs" が "ad" にマッチする誤検出を防ぐため、
/// スペースで個々のクラス名に分割してからハイフンで分解して照合する。
fn class_contains_pattern(class_val: &str, pattern: &str) -> bool {
    class_val.split_whitespace().any(|token| {
        // Tailwind のレスポンシブプレフィックス (sm:, md:, lg: など) を除去
        let bare = token.split(':').next_back().unwrap_or(token);
        // ハイフン区切りのコンポーネントが完全一致するか確認
        bare.split('-').any(|part| part == pattern)
    })
}

/// 本文コンテナ以下を、html_to_ast / markdown が再パースする簡約 HTML と body_text に直列化する。
struct Serializer<'a> {
    index: &'a DomIndex,
    base_url: &'a Url,
    preserve_links: bool,
    html: String,
    text: String,
    links: Vec<ExtractedLink>,
    /// links の重複判定用。線形探索だとリンク数の二乗になり、数万リンクのページで秒単位かかる
    seen_links: HashSet<Url>,
    /// pre の内側では空白に意味があるため畳まない
    pre_depth: usize,
    /// 書き出し中の pre の本文が始まる text 上の位置
    pre_text_start: usize,
    /// pre 内のブロック要素の境界を通過し、次の内容の前で行を改める必要があるか。
    /// 境界ですぐ改行を書くと、ソース上の改行と重なって空行が増える
    pre_line_ended: bool,
    /// 書き出し中の装飾。同じ装飾が入れ子になると Markdown で `****` と並んで記法が壊れるため、
    /// 最も外側だけをタグにする
    in_strong: bool,
    in_em: bool,
    /// 書き出し中のインラインコードが始まる html 上の位置
    code_start: Option<usize>,
}

impl Serializer<'_> {
    fn node(&mut self, handle: &Handle) {
        if self.index.is_noise(handle) {
            return;
        }

        match &handle.data {
            NodeData::Text { contents } => {
                let t = contents.borrow();
                if self.pre_depth == 0 && t.trim().is_empty() {
                    // `<b>foo</b> <i>bar</i>` の間の空白ノードを捨てると語が連結するため、1 空白に畳んで残す
                    self.push_space();
                } else {
                    if self.pre_depth > 0 {
                        // ソース側に改行があるなら、それを行の区切りとして使う
                        if t.starts_with('\n') {
                            self.pre_line_ended = false;
                        }
                        self.flush_pre_line();
                    }
                    self.html.push_str(&html_escape(&t));
                    self.text.push_str(&t);
                }
            }
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref();
                match tag {
                    "script" | "style" | "noscript" | "iframe" => (),
                    "a" if self.preserve_links => self.anchor(handle, &attrs.borrow()),
                    _ if is_block_tag(tag) => self.block(handle, tag),
                    "strong" | "b" => self.inline(handle, "strong"),
                    "em" | "i" => self.inline(handle, "em"),
                    "code" => self.inline(handle, "code"),
                    _ => self.children(handle),
                }
            }
            _ => {}
        }
    }

    fn children(&mut self, handle: &Handle) {
        for child in handle.children.borrow().iter() {
            self.node(child);
        }
    }

    fn block(&mut self, handle: &Handle, tag: &str) {
        if self.pre_depth > 0 {
            self.pre_line(handle, tag);
            return;
        }
        let cell = matches!(tag, "td" | "th");
        self.break_text(cell);
        self.html.push('<');
        self.html.push_str(tag);
        self.html.push('>');
        if tag == "br" || tag == "hr" {
            return;
        }
        if tag == "pre" {
            // サイトごとに書かれる場所が違う言語名を、後段が読む `<code class="language-*">` に揃える
            let language = code_block_language(handle);
            if let Some(language) = &language {
                self.html
                    .push_str(&format!("<code class=\"language-{language}\">"));
            }
            self.pre_depth += 1;
            self.pre_text_start = self.text.len();
            self.children(handle);
            if self.index.stats(handle).has_block {
                self.trim_blank_pre_line();
            }
            self.pre_line_ended = false;
            self.pre_depth -= 1;
            if language.is_some() {
                self.html.push_str("</code>");
            }
        } else {
            self.children(handle);
        }
        self.html.push_str("</");
        self.html.push_str(tag);
        self.html.push('>');
        self.break_text(cell);
    }

    /// pre 内のブロック要素を、タグではなく改行文字で書き出す。
    ///
    /// 行を `<br>` や行ごとの `<div>` で分けるハイライターがあるが、後段は pre の中身を
    /// 文字どおりのテキストとして扱うため、タグのまま渡すと行がつながってしまう。
    fn pre_line(&mut self, handle: &Handle, tag: &str) {
        match tag {
            "br" => {
                self.flush_pre_line();
                self.html.push('\n');
                self.text.push('\n');
            }
            // 行番号の表は 1 行（tr）が 1 行のコードなので、セルでは行を改めない
            "td" | "th" => {
                if !self.pre_line_ended && self.pre_line_has_content() {
                    self.html.push(' ');
                    self.text.push(' ');
                }
                self.children(handle);
            }
            _ => {
                self.trim_blank_pre_line();
                self.end_pre_line();
                self.children(handle);
                self.end_pre_line();
            }
        }
    }

    fn pre_line_has_content(&self) -> bool {
        let content = &self.text[self.pre_text_start..];
        !content.is_empty() && !content.ends_with('\n')
    }

    fn end_pre_line(&mut self) {
        self.pre_line_ended = self.pre_line_has_content();
    }

    fn flush_pre_line(&mut self) {
        if std::mem::take(&mut self.pre_line_ended) {
            self.html.push('\n');
            self.text.push('\n');
        }
    }

    /// 書きかけの行が空白だけなら取り除く。行ごとの要素を字下げして並べたソースでは、
    /// 要素の間の改行と字下げはコードの一部ではないため。
    fn trim_blank_pre_line(&mut self) {
        // 前の境界から何も書いていないなら調べ直さない。空の要素が大量に並ぶページで
        // 同じ行を毎回走査すると二乗の計算量になる
        if self.pre_line_ended {
            return;
        }
        let content = &self.text[self.pre_text_start..];
        let keep = if content.trim().is_empty() {
            0
        } else {
            let line_start = content.rfind('\n').map_or(0, |i| i + 1);
            if !content[line_start..].trim().is_empty() {
                return;
            }
            line_start
        };
        let removed = content.len() - keep;
        // 空白の間にリンクの閉じタグなどが挟まっている場合は、タグを壊さないよう触らない
        if self.html.ends_with(&content[keep..]) {
            self.html.truncate(self.html.len() - removed);
            self.text.truncate(self.text.len() - removed);
        }
    }

    /// 太字・斜体・インラインコードを書き出す。`tag` は出力するタグ名（b/i は strong/em に揃える）。
    fn inline(&mut self, handle: &Handle, tag: &'static str) {
        let stats = self.index.stats(handle);
        let nested = match tag {
            "strong" => self.in_strong,
            "em" => self.in_em,
            _ => false,
        };
        // コードの内側は文字どおりの内容なので装飾しない。段落や改行をまたぐ装飾は Markdown で
        // 表せず `**` だけが残り、中身のないアイコン用の `<i>` も `**` になるため、中身だけを残す
        if nested
            || self.pre_depth > 0
            || self.code_start.is_some()
            || stats.has_block
            || stats.text == 0
        {
            self.children(handle);
            return;
        }

        let start = self.html.len();
        match tag {
            "code" => {
                self.code_start = Some(start);
                self.children(handle);
                // 途中のリンクで区切り直されると開始位置が変わる
                if let Some(start) = self.code_start.take() {
                    self.wrap_inline(start, tag);
                }
            }
            "strong" => {
                self.in_strong = true;
                self.children(handle);
                self.in_strong = false;
                self.wrap_inline(start, tag);
            }
            _ => {
                self.in_em = true;
                self.children(handle);
                self.in_em = false;
                self.wrap_inline(start, tag);
            }
        }
    }

    /// `start` 以降に書いた html を `tag` で囲む。
    /// `**注意: **` のように記号の内側へ空白が入ると Markdown で装飾にならないため、
    /// 両端の空白はタグの外へ出す。
    fn wrap_inline(&mut self, start: usize, tag: &str) {
        let inner = self.html.split_off(start);
        let content = inner.trim();
        if content.is_empty() {
            self.html.push_str(&inner);
            return;
        }
        let lead = inner.len() - inner.trim_start().len();
        let tail = lead + content.len();
        self.html.push_str(&inner[..lead]);
        self.html.push_str(&format!("<{tag}>{content}</{tag}>"));
        self.html.push_str(&inner[tail..]);
    }

    fn anchor(&mut self, handle: &Handle, attrs: &[html5ever::Attribute]) {
        let attr = |n: &str| {
            attrs
                .iter()
                .find(|a| a.name.local.as_ref() == n)
                .map(|a| a.value.as_ref().to_owned())
        };
        let href = attr("href");
        let rel = attr("rel");

        // javascript: / data: 等はリンクにせず、アンカーテキストだけを本文として残す
        let resolved = href
            .as_deref()
            .and_then(|h| self.base_url.join(h).ok())
            .filter(is_navigable_url);
        let (Some(_), Some(href_url)) = (href, resolved) else {
            self.children(handle);
            return;
        };
        let href_url = resolve_ddg_redirect(href_url);

        // `<code>Vec&lt;<a>T</a>&gt;</code>` のようにコード内にリンクがあると、コードスパンの中には
        // リンクを書けず辿れなくなる。コードをリンクの前後で区切り、リンクの内側にも付け直す
        let in_code = self.code_start.take();
        if let Some(start) = in_code {
            self.wrap_inline(start, "code");
        }

        // body_html には解決済みの絶対 URL を書く。生の相対 URL のままだと、後段の Markdown 化や
        // AST 化がページ URL（`<base href>` を無視した基準）で再解決してしまい、links 節と食い違う
        self.html
            .push_str(&format!("<a href=\"{}\">", html_escape(href_url.as_str())));
        if in_code.is_some() {
            self.code_start = Some(self.html.len());
        }
        let mut link_text = String::new();
        for child in handle.children.borrow().iter() {
            self.node(child);
            collect_text(child, &mut link_text);
        }
        if let Some(start) = self.code_start.take() {
            self.wrap_inline(start, "code");
        }
        self.html.push_str("</a>");
        if in_code.is_some() {
            self.code_start = Some(self.html.len());
        }

        let trimmed = link_text.trim().to_owned();
        // 画像リンク等でアンカーテキストが空、または同一URLの重複は除外
        if !trimmed.is_empty() && self.seen_links.insert(href_url.clone()) {
            self.links.push(ExtractedLink {
                text: trimmed,
                href: href_url,
                rel,
            });
        }
    }

    fn push_space(&mut self) {
        if !self.html.ends_with(char::is_whitespace) {
            self.html.push(' ');
        }
        if !self.text.is_empty() && !self.text.ends_with(char::is_whitespace) {
            self.text.push(' ');
        }
    }

    /// body_text でブロック同士が連結しないよう区切りを入れる。セルは空白、それ以外は改行。
    fn break_text(&mut self, cell: bool) {
        if self.text.is_empty() {
            return;
        }
        if cell {
            if !self.text.ends_with(char::is_whitespace) {
                self.text.push(' ');
            }
            return;
        }
        while self.text.ends_with(' ') {
            self.text.pop();
        }
        if !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }
}

/// 簡約 HTML にタグとして残すブロック要素
fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "header"
            | "figure"
            | "figcaption"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "blockquote"
            | "pre"
            | "br"
            | "hr"
            | "table"
            | "tr"
            | "td"
            | "th"
            | "thead"
            | "tbody"
    )
}

fn is_block_element(handle: &Handle) -> bool {
    matches!(&handle.data, NodeData::Element { name, .. } if is_block_tag(name.local.as_ref()))
}

/// pre のコードの言語名を返す。code → pre → 近い親要素の順に探す。
fn code_block_language(pre: &Handle) -> Option<String> {
    let own = find_tag(pre, "code")
        .and_then(|code| declared_language(&code, &["language-", "lang-"]))
        .or_else(|| declared_language(pre, &["language-", "lang-"]));
    if own.is_some() {
        return own;
    }
    let mut current = pre.clone();
    for _ in 0..LANGUAGE_WRAPPER_LEVELS {
        current = parent_of(&current)?;
        if let NodeData::Element { name, .. } = &current.data {
            if matches!(name.local.as_ref(), "article" | "main" | "body" | "html") {
                return None;
            }
        }
        // `lang-ja` のように自然言語を表すクラスと区別できないため、親要素では `lang-` を見ない
        if let Some(language) = declared_language(&current, &["language-"]) {
            return Some(language);
        }
    }
    None
}

/// 要素の class（`prefixes` で始まるもの）か data-lang / data-language に書かれた言語名
fn declared_language(handle: &Handle, prefixes: &[&str]) -> Option<String> {
    let NodeData::Element { attrs, .. } = &handle.data else {
        return None;
    };
    let attrs = attrs.borrow();
    let value = |n: &str| {
        attrs
            .iter()
            .find(|a| a.name.local.as_ref() == n)
            .map(|a| a.value.as_ref())
    };
    value("class")
        .and_then(|class| language_from_class(class, prefixes))
        .or_else(|| {
            ["data-lang", "data-language"]
                .into_iter()
                .filter_map(value)
                .find(|v| is_valid_language(v))
                .map(str::to_owned)
        })
}

/// 要素以下の可視テキストを集める。`script` / `style` / `template` の中身は本文ではないため除く。
///
/// 呼び出し元が script 要素自体を渡す場合（JSON-LD の読み取り）は、その中身を読む必要があるので
/// 根だけは除外しない。
pub(crate) fn collect_text(handle: &Handle, out: &mut String) {
    collect_text_inner(handle, out, true);
}

fn collect_text_inner(handle: &Handle, out: &mut String, is_root: bool) {
    match &handle.data {
        NodeData::Text { contents } => {
            out.push_str(contents.borrow().as_ref());
        }
        NodeData::Element { name, .. } => {
            if !is_root && matches!(name.local.as_ref(), "script" | "style" | "template") {
                return;
            }
            for child in handle.children.borrow().iter() {
                collect_text_inner(child, out, false);
            }
        }
        _ => {
            for child in handle.children.borrow().iter() {
                collect_text_inner(child, out, false);
            }
        }
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn extract_title(root: &Handle) -> Option<String> {
    // <title> タグを優先、次に <h1> を試みる
    if let Some(title_node) = find_tag(root, "title") {
        let mut text = String::new();
        collect_text(&title_node, &mut text);
        let trimmed = text.trim().to_owned();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if let Some(h1) = find_tag(root, "h1") {
        let mut text = String::new();
        collect_text(&h1, &mut text);
        let trimmed = text.trim().to_owned();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

fn extract_metadata(root: &Handle, base_url: &Url) -> PageMetadata {
    let mut meta = PageMetadata {
        description: None,
        og_title: None,
        og_image: None,
        canonical: None,
        published_at: None,
        author: None,
        date_modified: None,
    };
    collect_meta(root, &mut meta, base_url);
    apply_json_ld(root, &mut meta);
    meta
}

fn collect_meta(handle: &Handle, meta: &mut PageMetadata, base_url: &Url) {
    if let NodeData::Element { name, attrs, .. } = &handle.data {
        let tag = name.local.as_ref();
        let attrs_ref = attrs.borrow();

        if tag == "meta" {
            let name_attr = attrs_ref
                .iter()
                .find(|a| a.name.local.as_ref() == "name")
                .map(|a| a.value.as_ref().to_lowercase());
            let property_attr = attrs_ref
                .iter()
                .find(|a| a.name.local.as_ref() == "property")
                .map(|a| a.value.as_ref().to_lowercase());
            let content = attrs_ref
                .iter()
                .find(|a| a.name.local.as_ref() == "content")
                .map(|a| a.value.as_ref().to_owned());

            // メタデータは本文と別経路で LLM / 端末へ渡るため、リンクと同様に制御文字を除き、
            // URL は解決してナビゲート可能なものだけ残す
            match (name_attr.as_deref(), property_attr.as_deref(), content) {
                (Some("description"), _, Some(c)) => {
                    meta.description = Some(strip_control_chars(&c))
                }
                (Some("author"), _, Some(c)) => {
                    if meta.author.is_none() {
                        meta.author = normalize_author(&c);
                    }
                }
                (_, Some("og:description"), Some(c)) => {
                    meta.description
                        .get_or_insert_with(|| strip_control_chars(&c));
                }
                (_, Some("og:title"), Some(c)) => meta.og_title = Some(strip_control_chars(&c)),
                (_, Some("og:image"), Some(c)) => {
                    // 空の content を join するとページ自身の URL になるため、値があるときだけ解決する
                    let c = c.trim();
                    if !c.is_empty() {
                        if let Some(img) = base_url
                            .join(c)
                            .ok()
                            .filter(|u| matches!(u.scheme(), "http" | "https"))
                        {
                            meta.og_image = Some(img.to_string());
                        }
                    }
                }
                _ => {}
            };
        } else if tag == "link" {
            let is_canonical = attrs_ref
                .iter()
                .any(|a| a.name.local.as_ref() == "rel" && a.value.as_ref() == "canonical");
            if is_canonical {
                if let Some(href) = attrs_ref
                    .iter()
                    .find(|a| a.name.local.as_ref() == "href")
                    .and_then(|a| base_url.join(a.value.as_ref()).ok())
                    .filter(is_navigable_url)
                {
                    meta.canonical = Some(href);
                }
            }
        }
    }

    for child in handle.children.borrow().iter() {
        collect_meta(child, meta, base_url);
    }
}

/// `<script type="application/ld+json">` から構造化メタデータを抽出して meta に補完する。
/// OGP/meta タグで既に設定されているフィールドは上書きしない。
fn apply_json_ld(root: &Handle, meta: &mut PageMetadata) {
    let mut scripts: Vec<String> = Vec::new();
    collect_json_ld_scripts(root, &mut scripts);

    for script in scripts {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&script) {
            let objects: &[serde_json::Value] = if value.is_array() {
                value.as_array().map(|a| a.as_slice()).unwrap_or(&[])
            } else {
                std::slice::from_ref(&value)
            };
            for obj in objects {
                merge_json_ld_object(obj, meta);
            }
        }
    }
}

fn collect_json_ld_scripts(handle: &Handle, out: &mut Vec<String>) {
    if let NodeData::Element { name, attrs, .. } = &handle.data {
        if name.local.as_ref() == "script" {
            let is_json_ld = attrs.borrow().iter().any(|a| {
                a.name.local.as_ref() == "type" && a.value.as_ref() == "application/ld+json"
            });
            if is_json_ld {
                let mut text = String::new();
                collect_text(handle, &mut text);
                if !text.trim().is_empty() {
                    out.push(text);
                }
                return;
            }
        }
    }
    for child in handle.children.borrow().iter() {
        collect_json_ld_scripts(child, out);
    }
}

fn merge_json_ld_object(obj: &serde_json::Value, meta: &mut PageMetadata) {
    if meta.author.is_none() {
        meta.author = extract_json_ld_author(obj).and_then(|a| normalize_author(&a));
    }
    if meta.published_at.is_none() {
        meta.published_at = obj["datePublished"].as_str().and_then(parse_iso_date);
    }
    if meta.date_modified.is_none() {
        meta.date_modified = obj["dateModified"].as_str().and_then(parse_iso_date);
    }
    if meta.description.is_none() {
        if let Some(desc) = obj["description"].as_str() {
            meta.description = Some(strip_control_chars(desc));
        }
    }
}

/// 著者名を 1 行に整える。空なら None を返し、次の候補（JSON-LD など）で補えるようにする。
/// byline は Markdown の `*...*` の中に置くため、改行が残ると装飾が途切れる。
fn normalize_author(raw: &str) -> Option<String> {
    let name = collapse_whitespace(&strip_control_chars(raw));
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn extract_json_ld_author(obj: &serde_json::Value) -> Option<String> {
    let author = &obj["author"];
    // "author": "Name"
    if let Some(s) = author.as_str() {
        return Some(s.to_owned());
    }
    // "author": {"name": "Name"}
    if let Some(s) = author["name"].as_str() {
        return Some(s.to_owned());
    }
    // "author": [{"name": "Name"}, ...]
    if let Some(arr) = author.as_array() {
        return arr
            .first()
            .and_then(|a| a["name"].as_str())
            .map(|s| s.to_owned());
    }
    None
}

/// ISO 8601 日付文字列を DateTime<Utc> に変換する。
/// "2026-05-19" と "2026-05-19T10:00:00Z" の両形式に対応する。
fn parse_iso_date(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    // 日付のみ (YYYY-MM-DD) は UTC 00:00 として扱う
    if let Ok(nd) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return nd.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc());
    }
    None
}

// `resolve_ddg_redirect` は `crate::search` の 1 つに統合している。複製すると片方だけ
// ナビゲート可能性の検査を持つ状態になり、解決後の `javascript:` を通してしまったため
#[cfg(test)]
mod tests {
    use super::*;
    use html5ever::parse_document;
    use html5ever::tendril::TendrilSink;
    use markup5ever_rcdom::RcDom;

    fn parse_html(html: &str) -> RcDom {
        parse_document(RcDom::default(), Default::default())
            .from_utf8()
            .read_from(&mut html.as_bytes())
            .unwrap()
    }

    #[test]
    fn test_json_ld_article() {
        let html = r#"<!DOCTYPE html><html><head>
<script type="application/ld+json">
{
  "@context": "https://schema.org",
  "@type": "Article",
  "headline": "テスト記事",
  "author": {"@type": "Person", "name": "山田太郎"},
  "datePublished": "2026-05-19T10:00:00Z",
  "dateModified": "2026-05-20T08:00:00Z",
  "description": "これはテスト記事の説明です"
}
</script>
</head><body><p>本文テキスト</p></body></html>"#;

        let dom = parse_html(html);
        let base_url = Url::parse("https://example.com/article").unwrap();
        let extractor = ReadabilityExtractor {
            preserve_links: true,
        };
        let content = extractor.extract(&dom.document, &base_url);

        assert_eq!(content.metadata.author.as_deref(), Some("山田太郎"));
        assert!(content.metadata.published_at.is_some());
        assert!(content.metadata.date_modified.is_some());
        assert_eq!(
            content.metadata.description.as_deref(),
            Some("これはテスト記事の説明です")
        );

        let published = content.metadata.published_at.unwrap();
        assert_eq!(published.format("%Y-%m-%d").to_string(), "2026-05-19");

        let modified = content.metadata.date_modified.unwrap();
        assert_eq!(modified.format("%Y-%m-%d").to_string(), "2026-05-20");
    }

    #[test]
    fn test_json_ld_author_string() {
        let html = r#"<!DOCTYPE html><html><head>
<script type="application/ld+json">
{"@type": "Article", "author": "鈴木花子", "datePublished": "2026-01-01"}
</script>
</head><body><p>本文</p></body></html>"#;

        let dom = parse_html(html);
        let base_url = Url::parse("https://example.com/").unwrap();
        let extractor = ReadabilityExtractor {
            preserve_links: false,
        };
        let content = extractor.extract(&dom.document, &base_url);

        assert_eq!(content.metadata.author.as_deref(), Some("鈴木花子"));
        assert_eq!(
            content
                .metadata
                .published_at
                .unwrap()
                .format("%Y-%m-%d")
                .to_string(),
            "2026-01-01"
        );
    }

    #[test]
    fn test_json_ld_author_array() {
        let html = r#"<!DOCTYPE html><html><head>
<script type="application/ld+json">
{"@type": "Article", "author": [{"name": "著者A"}, {"name": "著者B"}]}
</script>
</head><body><p>本文</p></body></html>"#;

        let dom = parse_html(html);
        let base_url = Url::parse("https://example.com/").unwrap();
        let extractor = ReadabilityExtractor {
            preserve_links: false,
        };
        let content = extractor.extract(&dom.document, &base_url);

        // 配列の場合は最初の著者を採用
        assert_eq!(content.metadata.author.as_deref(), Some("著者A"));
    }

    #[test]
    #[ignore = "requires /tmp/rust_wiki.html (run: curl -s https://en.wikipedia.org/wiki/Rust_\\(programming_language\\) > /tmp/rust_wiki.html)"]
    fn test_json_ld_wikipedia_real_html() {
        let html =
            std::fs::read_to_string("/tmp/rust_wiki.html").expect("need /tmp/rust_wiki.html");
        let dom = parse_html(&html);
        let base_url =
            Url::parse("https://en.wikipedia.org/wiki/Rust_(programming_language)").unwrap();
        let extractor = ReadabilityExtractor {
            preserve_links: false,
        };
        let content = extractor.extract(&dom.document, &base_url);

        let meta = &content.metadata;
        println!("author       = {:?}", meta.author);
        println!("published_at = {:?}", meta.published_at);
        println!("date_modified= {:?}", meta.date_modified);
        println!("description  = {:?}", meta.description);
        println!("og_title     = {:?}", meta.og_title);

        assert!(meta.author.is_some(), "author が取れていない");
        assert!(meta.published_at.is_some(), "datePublished が取れていない");
        assert!(meta.date_modified.is_some(), "dateModified が取れていない");
    }

    #[test]
    fn test_json_ld_does_not_override_ogp() {
        // OGP の description が先に設定された場合、JSON-LD で上書きしない
        let html = r#"<!DOCTYPE html><html><head>
<meta property="og:description" content="OGPの説明">
<script type="application/ld+json">
{"@type": "Article", "description": "JSON-LDの説明"}
</script>
</head><body><p>本文</p></body></html>"#;

        let dom = parse_html(html);
        let base_url = Url::parse("https://example.com/").unwrap();
        let extractor = ReadabilityExtractor {
            preserve_links: false,
        };
        let content = extractor.extract(&dom.document, &base_url);

        assert_eq!(content.metadata.description.as_deref(), Some("OGPの説明"));
    }

    // -----------------------------------------------------------------------
    // is_noise / class_contains_pattern 回帰テスト
    // -----------------------------------------------------------------------

    /// class_contains_pattern の直接テスト。
    /// コンポーネント単位の完全一致で、部分文字列一致しないことを確認する。
    #[test]
    fn test_class_contains_pattern_component_matching() {
        // 回帰: Tailwind "shadow-2xs" が "ad" にヒットしてはならない（dev.classmethod.jp 障害）
        assert!(!class_contains_pattern("shadow-2xs", "ad"));
        assert!(!class_contains_pattern("header-image-container", "ad"));

        // コンポーネント完全一致はヒットする
        assert!(class_contains_pattern("ad", "ad"));
        assert!(class_contains_pattern("ad-banner sidebar", "ad"));
        assert!(class_contains_pattern("p-sidebar-nav", "nav"));

        // Tailwind レスポンシブプレフィックスは除去して判定
        assert!(class_contains_pattern("md:ad-banner", "ad"));
        assert!(!class_contains_pattern("md:shadow-2xs", "ad"));

        // 空文字列・無関係トークン
        assert!(!class_contains_pattern("", "ad"));
        assert!(!class_contains_pattern("card badge loading", "ad"));
    }

    /// ノード 1 つのノイズ判定。祖先情報が要るため、そのノードを含む文書全体で DomIndex を作る
    fn is_noise(handle: &Handle) -> bool {
        let root = ancestor_chain(handle)[0].clone();
        DomIndex::build(&root).is_noise(handle)
    }

    /// is_noise のタグ/クラス判定。shadow-2xs クラスのdivがノイズ扱いされないこと。
    #[test]
    fn test_is_noise_regression_shadow_2xs() {
        // 回帰: shadow-2xs が "ad" に誤ヒットして記事ラッパー全体が
        // スキップされ、本文が13行しか取れなかった障害の再現防止
        let html = r#"<html><body><div class="shadow-2xs bg-white rounded"><p>本文テキスト</p></div></body></html>"#;
        let dom = parse_html(html);
        let div = find_tag(&dom.document, "div").expect("div exists");
        assert!(!is_noise(&div), "shadow-2xs はノイズではない");
    }

    /// ノイズタグ（nav/aside等）とノイスクラスの検出を確認する。
    #[test]
    fn test_is_noise_tags_and_classes() {
        let html = r#"<html><body>
<nav>メニュー</nav>
<aside class="sidebar">関連</aside>
<div id="ad-container">広告</div>
<main><p>本文</p></main>
</body></html>"#;
        let dom = parse_html(html);

        let nav = find_tag(&dom.document, "nav").unwrap();
        assert!(is_noise(&nav), "nav タグはノイズ");

        let aside = find_tag(&dom.document, "aside").unwrap();
        assert!(is_noise(&aside), "sidebar クラスはノイズ");

        let ad_div = find_tag(&dom.document, "div").unwrap();
        assert!(
            is_noise(&ad_div),
            "id=ad-container はノイズ（ad コンポーネント一致）"
        );

        let main = find_tag(&dom.document, "main").unwrap();
        assert!(!is_noise(&main), "main はノイズではない");
    }

    /// id="advertisement" は "ad" にヒットしない（コンポーネント完全一致の設計意図）。
    /// 部分文字列一致に戻すと shadow-2xs→ad のような誤検出が再発するため、
    /// この挙動を回帰テストとして固定する。
    #[test]
    fn test_advertisement_id_is_not_noise_by_design() {
        let html = r#"<html><body><div id="advertisement"><p>本文テキスト</p></div></body></html>"#;
        let dom = parse_html(html);
        let div = find_tag(&dom.document, "div").unwrap();
        assert!(
            !is_noise(&div),
            "advertisement は ad コンポーネントに完全一致しないためノイズ扱いしない"
        );
    }

    /// shadow-2xs ラッパー内の本文が抽出されること（エンドツーエンド回帰）。
    #[test]
    fn test_extract_content_inside_shadow_wrapper() {
        let article =
            "これは記事の本文です。十分な長さを持たせて抽出対象になるようにしています。".repeat(3);
        let html = format!(
            r#"<!DOCTYPE html><html><head><title>テスト記事</title></head><body>
<div class="shadow-2xs"><article><h1>記事タイトル</h1><p>{}</p></article></div>
</body></html>"#,
            article
        );
        let dom = parse_html(&html);
        let base_url = Url::parse("https://dev.example.jp/articles/1").unwrap();
        let extractor = ReadabilityExtractor {
            preserve_links: true,
        };
        let content = extractor.extract(&dom.document, &base_url);

        assert!(
            content.body_text.contains("これは記事の本文です"),
            "shadow-2xs ラッパー内の本文が抽出されるべき: got {:?}",
            // バイト位置で切ると日本語の文字境界で panic するため文字数で切る
            content.body_text.chars().take(100).collect::<String>()
        );
    }

    fn extract_html(html: &str) -> ExtractedContent {
        let dom = parse_html(html);
        let base_url = Url::parse("https://example.com/blog/").unwrap();
        ReadabilityExtractor {
            preserve_links: true,
        }
        .extract(&dom.document, &base_url)
    }

    /// WordPress Twenty Seventeen は body に has-sidebar を付ける。body ごとノイズ扱いしてはならない
    #[test]
    fn test_body_with_sidebar_class_is_not_noise() {
        let html = format!(
            r#"<html><body class="page-template-default page has-sidebar">
<div id="content" class="site-content"><div id="primary" class="content-area"><p>{}</p></div></div>
</body></html>"#,
            "本文の段落です。".repeat(20)
        );
        let content = extract_html(&html);
        assert!(content.body_text.contains("本文の段落です"), "{content:?}");
        assert!(content.body_html.contains("本文の段落です"));
    }

    #[test]
    fn test_article_header_title_is_kept() {
        let html = format!(
            r#"<html><body><header class="site-header">サイト名</header>
<article><header class="entry-header"><h1 class="entry-title">記事タイトル</h1></header>
<div class="entry-content"><p>{}</p></div></article></body></html>"#,
            "本文です。".repeat(30)
        );
        let content = extract_html(&html);
        assert!(
            content.body_html.contains("記事タイトル"),
            "{}",
            content.body_html
        );
        assert!(
            !content.body_text.contains("サイト名"),
            "{}",
            content.body_text
        );
    }

    /// 一覧ページでは article が並ぶ。2 件目以降も本文に含める
    #[test]
    fn test_multiple_articles_are_all_extracted() {
        let html = format!(
            r#"<html><body class="blog has-sidebar"><div class="posts with-sidebar">
<article><h2>一件目</h2><p>{a}</p></article>
<article><h2>二件目</h2><p>{a}</p></article>
<article><h2>三件目</h2><p>{a}</p></article>
</div><aside class="sidebar">サイドバー</aside></body></html>"#,
            a = "記事の要約です。".repeat(10)
        );
        let content = extract_html(&html);
        for t in ["一件目", "二件目", "三件目"] {
            assert!(content.body_text.contains(t), "{t}: {}", content.body_text);
        }
        assert!(
            !content.body_text.contains("サイドバー"),
            "{}",
            content.body_text
        );
    }

    #[test]
    fn test_whitespace_between_inline_elements_is_kept() {
        let content = extract_html("<html><body><p><b>foo</b> <i>bar</i></p></body></html>");
        assert!(
            content.body_text.contains("foo bar"),
            "{:?}",
            content.body_text
        );
        assert!(
            content
                .body_html
                .contains("<strong>foo</strong> <em>bar</em>"),
            "{:?}",
            content.body_html
        );
    }

    #[test]
    fn test_body_text_separates_blocks() {
        let content = extract_html(
            "<html><body><div>alpha</div><div>beta</div><table><tr><td>c1</td><td>c2</td></tr></table></body></html>",
        );
        assert!(
            !content.body_text.contains("alphabeta"),
            "{:?}",
            content.body_text
        );
        assert!(
            !content.body_text.contains("c1c2"),
            "{:?}",
            content.body_text
        );
    }

    #[test]
    fn test_pre_whitespace_is_preserved() {
        let content = extract_html("<html><body><pre><b>a</b>\n    <b>b</b></pre></body></html>");
        assert!(
            content.body_html.contains("a\n    b"),
            "{:?}",
            content.body_html
        );
    }

    #[test]
    fn test_unsafe_scheme_links_are_dropped() {
        let content = extract_html(
            r#"<html><body><p><a href="javascript:alert(1)">js</a> <a href="data:text/html,x">data</a> <a href="/ok">ok</a> <a href="mailto:a@example.com">mail</a></p></body></html>"#,
        );
        let hrefs: Vec<&str> = content.links.iter().map(|l| l.href.as_str()).collect();
        assert_eq!(hrefs, ["https://example.com/ok", "mailto:a@example.com"]);
        assert!(
            !content.body_html.contains("javascript:"),
            "{}",
            content.body_html
        );
        assert!(
            !content.body_html.contains("data:"),
            "{}",
            content.body_html
        );
    }

    /// リンク重複除去が O(n²) だと 4 万リンクで数秒かかる
    #[test]
    fn test_many_links_extract_quickly() {
        let n = 40_000;
        let mut html = String::from("<html><body><div>");
        for i in 0..n {
            html.push_str(&format!("<p><a href=\"/p/{i}\">link {i}</a></p>"));
        }
        html.push_str("</div></body></html>");
        let dom = parse_html(&html);
        let base_url = Url::parse("https://example.com/").unwrap();
        let ex = ReadabilityExtractor {
            preserve_links: true,
        };
        let start = std::time::Instant::now();
        let content = ex.extract(&dom.document, &base_url);
        let elapsed = start.elapsed();
        assert_eq!(content.links.len(), n);
        // 修正後は debug ビルドで 0.4 秒程度。O(n²) の旧実装は release ビルドでも約 2 秒かかった（debug ではさらに遅い）。
        // CI ランナーの性能差で誤検知しないよう、二乗オーダーへの退行だけを検出できる緩い閾値にしている
        assert!(elapsed.as_secs_f64() < 10.0, "{elapsed:?}");
    }

    /// div と p の深いネストで候補ごとに部分木を再走査すると、ノード数 × 深さの計算量になる
    #[test]
    fn test_deep_div_p_nesting_is_not_quadratic() {
        let depth = 400;
        let para = format!("<p>{}</p>", "<span>テキスト</span>".repeat(100));
        let mut html = String::from("<html><body>");
        for _ in 0..depth {
            html.push_str("<div>");
            html.push_str(&para);
        }
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");
        let dom = crate::extractor::parse_html(&html);
        let base_url = Url::parse("https://example.com/").unwrap();
        let ex = ReadabilityExtractor {
            preserve_links: false,
        };
        let start = std::time::Instant::now();
        let content = ex.extract(&dom.document, &base_url);
        let elapsed = start.elapsed();
        assert!(content.body_text.contains("テキスト"));
        // 閾値を緩くしている理由は test_many_links_extract_quickly と同じ
        assert!(elapsed.as_secs_f64() < 10.0, "{elapsed:?}");
    }

    /// DDG のリダイレクトラッパーが `javascript:` を指していても、解決後の URL を links に入れない
    #[test]
    fn test_ddg_redirect_resolving_to_unsafe_scheme_is_not_a_link() {
        let html = format!(
            r#"<html><body><article><p>{}</p>
<a href="//duckduckgo.com/l/?uddg=javascript%3Aalert(1)">evil</a>
<a href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgood.example%2F">good</a>
</article></body></html>"#,
            "本文です。".repeat(40)
        );
        let content = extract_html(&html);
        assert!(
            content.links.iter().all(|l| is_navigable_url(&l.href)),
            "{:?}",
            content.links
        );
        assert!(
            content
                .links
                .iter()
                .all(|l| l.href.scheme() != "javascript"),
            "{:?}",
            content.links
        );
        // 正当な DDG リンクは実際の URL に解決される
        assert!(
            content
                .links
                .iter()
                .any(|l| l.href.as_str() == "https://good.example/"),
            "{:?}",
            content.links
        );
    }

    /// メタデータの URL はスキームを検査し、og:image は相対 URL を解決する。制御文字は除く。
    /// `&#x9b;` は HTML5 の数値文字参照規則で `›`（U+203A）に再マップされてしまうため、
    /// 実際の C1 制御文字（U+009B）はリテラルで埋め込む
    #[test]
    fn test_metadata_urls_are_resolved_and_filtered() {
        let html = "<html><head>\
<link rel=\"canonical\" href=\"javascript:alert(1)\">\
<meta property=\"og:image\" content=\"/img/cover.png\">\
<meta property=\"og:title\" content=\"T\u{9b}31m\">\
<meta name=\"description\" content=\"desc\u{202e}\">\
</head><body><p>x</p></body></html>";
        let meta = extract_html(html).metadata;
        assert_eq!(meta.canonical, None);
        assert_eq!(
            meta.og_image.as_deref(),
            Some("https://example.com/img/cover.png")
        );
        assert_eq!(meta.og_title.as_deref(), Some("T31m"));
        assert_eq!(meta.description.as_deref(), Some("desc"));

        let bad_image = r#"<html><head><meta property="og:image" content="data:image/png;base64,AAAA"></head><body><p>x</p></body></html>"#;
        assert_eq!(extract_html(bad_image).metadata.og_image, None);

        // 空の content はページ自身の URL として解決されない
        let empty_image = r#"<html><head><meta property="og:image" content=""></head><body><p>x</p></body></html>"#;
        assert_eq!(extract_html(empty_image).metadata.og_image, None);
    }

    /// 記事内の `<div class="entry-header">` にある見出しはノイズとして消してはならない
    #[test]
    fn test_div_entry_header_inside_article_keeps_title() {
        let html = format!(
            r#"<html><body><article>
<div class="entry-header"><h1>見出しタイトル</h1></div>
<div class="entry-content"><p>{}</p></div></article></body></html>"#,
            "本文です。".repeat(30)
        );
        let content = extract_html(&html);
        assert!(
            content.body_text.contains("見出しタイトル"),
            "{}",
            content.body_text
        );
    }
}
