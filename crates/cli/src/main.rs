mod args;

use std::io::IsTerminal;

use anyhow::{Context, Result};
use args::{Cli, Command, DelegateTarget, OutputFormat};
use clap::Parser;
use std::time::Duration;
use stillo_core::{
    document::{DelegationTarget, SpaDetection},
    ContentExtractor, ExtractorConfig, MarkdownConfig, MarkdownSerializer,
};
use stillo_fetcher::{
    DerivedGuard, HttpConfig, HttpFetcher, PrivateNetworkPolicy, SpaDelegationChain,
};
use stillo_llm::{prompts, CompletionConfig, LlmError, LlmProvider};
use stillo_mcp::McpServer;
use stillo_renderer::{TuiBrowser, TuiResult, TuiSession};
use url::Url;

/// `--allow-private` の指定。`fetch_raw` はサブコマンドの引数を持たないため静的領域に置く。
static ALLOW_PRIVATE_FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// プライベートネットワーク宛て取得の方針。
///
/// 既定は「起点が公開アドレスなら派生先も公開必須」。`--allow-private` か
/// `STILLO_ALLOW_PRIVATE_NETWORK=1` で全許可になる。
fn private_network_policy() -> PrivateNetworkPolicy {
    let flag = ALLOW_PRIVATE_FLAG.get().copied().unwrap_or(false);
    let env = std::env::var("STILLO_ALLOW_PRIVATE_NETWORK").is_ok_and(|v| v.trim() == "1");
    if flag || env {
        PrivateNetworkPolicy::Allow
    } else {
        PrivateNetworkPolicy::GuardPublicOrigin
    }
}

/// ログに出す URL。クエリ文字列と userinfo（`?token=…` / `user:pass@`）を落とす。
///
/// `-v` のデバッグログは端末やログファイルに残るため、認証情報を含みうる部分をそのまま出さない
fn loggable_url(url: &Url) -> String {
    let mut shown = url.clone();
    // userinfo は url クレートでは username/password で保持されるが、`set_*` で消すより
    // ホスト以降を組み立てた方が取りこぼしがない
    shown.set_password(None).ok();
    shown.set_query(None);
    let _ = shown.set_username("");
    shown.set_fragment(None);
    shown.to_string()
}

/// stdout へ書く。読み取り側が先に閉じた場合（`stillo dump URL | head`）は成功として扱う。
/// `print!` / `println!` は書き込み失敗で panic するため、パイプ向けの主要な出力経路では使わない
/// （`SIGPIPE` を無視する Rust では `head` が閉じた後に書くと Broken pipe になる）。
fn print_out(text: &str) -> Result<()> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match lock.write_all(text.as_bytes()).and_then(|()| lock.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// stderr へ書く。読み取り側が閉じていても panic しない（案内が届かなくても致命的ではない）。
/// `eprint!` は書き込み失敗で panic するため、終了直前の案内では使わない
fn write_stderr(text: &str) {
    use std::io::Write;
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(text.as_bytes()).and_then(|()| lock.flush());
}

/// `qa` / `summarize` は自然文を返すため `--format` が効かない。
/// 黙って無視すると `--format json` を信じたスクリプトが散文を JSON として解釈するため、拒否する
fn reject_machine_format(format: &OutputFormat, command: &str) -> Result<()> {
    if matches!(format, OutputFormat::Json) {
        anyhow::bail!(
            "--format json is not supported for {command}; it prints plain prose. Drop the flag or use the default format"
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let _ = ALLOW_PRIVATE_FLAG.set(cli.allow_private);

    let log_level = if cli.verbose { "debug" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level)),
        )
        .with_writer(std::io::stderr)
        .init();

    match cli.command {
        Some(Command::Dump {
            url,
            format,
            max_chars,
            delegate,
            no_delegate,
        }) => {
            let fmt = format.unwrap_or(cli.format);
            let max = max_chars.or(cli.max_chars);
            let del = delegate.or(cli.delegate);
            let no_del = no_delegate || cli.no_delegate;
            dump(&url, &fmt, cli.timeout, del.as_ref(), no_del, max).await?;
        }
        Some(Command::Browse {
            url,
            format,
            max_chars,
        }) => {
            let fmt = format.unwrap_or(cli.format);
            let max = max_chars.or(cli.max_chars);
            let del = cli.delegate.clone();
            let no_del = cli.no_delegate;
            browse(&url, cli.timeout, del.as_ref(), no_del, &fmt, max).await?;
        }
        Some(Command::Qa { question, url }) => {
            reject_machine_format(&cli.format, "qa")?;
            let del = cli.delegate.clone();
            let no_del = cli.no_delegate;
            qa(&question, &url, cli.timeout, del.as_ref(), no_del).await?;
        }
        Some(Command::Summarize { url }) => {
            reject_machine_format(&cli.format, "summarize")?;
            let del = cli.delegate.clone();
            let no_del = cli.no_delegate;
            summarize(&url, cli.timeout, del.as_ref(), no_del).await?;
        }
        Some(Command::Extract {
            fields,
            url,
            format,
        }) => {
            let fmt = format.unwrap_or(cli.format);
            let del = cli.delegate.clone();
            let no_del = cli.no_delegate;
            extract_fields(&fields, &url, &fmt, cli.timeout, del.as_ref(), no_del).await?;
        }
        Some(Command::Search {
            query,
            format,
            max_chars,
        }) => {
            let fmt = format.unwrap_or(cli.format);
            let max = max_chars.or(cli.max_chars);
            let q = query.join(" ");
            let page = run_web_search(&q, cli.timeout).await?;
            browse_page(
                page,
                cli.timeout,
                cli.delegate.as_ref(),
                cli.no_delegate,
                &fmt,
                max,
            )
            .await?;
        }
        Some(Command::Mcp) => {
            McpServer::new().run_stdio().await?;
        }
        None => {
            if let Some(url) = cli.url {
                browse(
                    &url,
                    cli.timeout,
                    cli.delegate.as_ref(),
                    cli.no_delegate,
                    &cli.format,
                    cli.max_chars,
                )
                .await?;
            } else {
                // 引数なしは「使い方の誤り」として扱う。ヘルプを stdout に出して 0 で終わると、
                // ラッパースクリプトが「コマンドが成功した」と誤認する
                use clap::CommandFactory;
                let mut cmd = Cli::command();
                write_stderr(&cmd.render_help().to_string());
                std::process::exit(2);
            }
        }
    }

    Ok(())
}

async fn browse(
    start_url: &Url,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
    format: &OutputFormat,
    max_chars: Option<usize>,
) -> Result<()> {
    let raw = fetch_raw(start_url, timeout, delegate, no_delegate).await?;
    let page = raw_to_browse_page(raw).map_err(|e| anyhow::anyhow!("{}", e))?;
    browse_page(page, timeout, delegate, no_delegate, format, max_chars).await
}

/// 取得済みの BrowsePage からTUIループを開始する。
/// Web検索結果など「URLフェッチ以外から得たページ」を扱うための入口。
/// 端末でない（パイプ・リダイレクト・CI）場合はTUIを開かずテキスト出力する。
async fn browse_page(
    page: stillo_core::BrowsePage,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
    format: &OutputFormat,
    max_chars: Option<usize>,
) -> Result<()> {
    if !is_interactive() {
        return print_out(&render_page(
            &page.sanitize_for_terminal(),
            format,
            max_chars,
        ));
    }

    let mut browser = TuiBrowser::new(page);
    // 遷移のたびに alternate screen を抜けるとフェッチ中に元のシェル画面のまま固まって見えるため、
    // 端末セッションはブラウズ全体で 1 つ保持し、フェッチ中も TUI 上に読み込み中表示を出す
    let mut session = TuiSession::start()?;

    let dump = loop {
        match browser.run(&mut session)? {
            // 遷移・リロード・検索の失敗で TUI ごと終了すると閲覧中のページと履歴を失うため、
            // エラーはヒントバーに表示してブラウズを続行する
            TuiResult::Navigate(next_url) => {
                let fetch = fetch_browse_page(&next_url, timeout, delegate, no_delegate);
                match load_cancellable(&mut browser, &mut session, &next_url, fetch).await? {
                    Some(Ok(page)) => browser.load_page(page),
                    Some(Err(e)) => browser.show_error(format!("{}: {:#}", next_url, e)),
                    None => browser.show_error(format!("cancelled: {}", next_url)),
                }
            }
            TuiResult::Reload => {
                let reload_url = browser.current_url().clone();
                // 検索結果ページは stillo:// スキームで HTTP 取得できないため、同じクエリで再検索する
                let result = match search_query_from_url(&reload_url) {
                    Some(query) => {
                        let search = run_web_search(&query, timeout);
                        load_cancellable(&mut browser, &mut session, &reload_url, search).await?
                    }
                    None => {
                        let fetch = fetch_browse_page(&reload_url, timeout, delegate, no_delegate);
                        load_cancellable(&mut browser, &mut session, &reload_url, fetch).await?
                    }
                };
                match result {
                    Some(Ok(page)) => browser.reload_page(page),
                    Some(Err(e)) => browser.show_error(format!("reload failed: {:#}", e)),
                    None => browser.show_error(format!("cancelled: {}", reload_url)),
                }
            }
            TuiResult::WebSearch(query) => {
                let search = run_web_search(&query, timeout);
                match load_cancellable(&mut browser, &mut session, &query, search).await? {
                    Some(Ok(page)) => browser.load_page(page),
                    Some(Err(e)) => browser.show_error(format!("search failed: {:#}", e)),
                    None => browser.show_error(format!("cancelled: {}", query)),
                }
            }
            TuiResult::Dump => break true,
            TuiResult::Quit => break false,
        }
    };
    // Markdown は元の画面（またはリダイレクト先）に出すため、alternate screen を抜けてから書く。
    // ページ由来の文字列なので、パイプ出力の経路と同じく制御文字を落としてから書く
    session.end();
    if dump {
        print_out(&stillo_core::strip_control_chars(browser.markdown()))?;
    }
    Ok(())
}

/// 読み込み中表示を出したまま `fut` を待つ。Esc / Ctrl-C でキャンセルされたら None を返す。
/// キー入力はブロッキング読み取りできないため、一定間隔で非ブロッキングにポーリングする。
/// キャンセル時は Future を drop してフェッチを中断する。
async fn load_cancellable<T>(
    browser: &mut TuiBrowser,
    session: &mut TuiSession,
    target: impl std::fmt::Display,
    fut: impl std::future::Future<Output = T>,
) -> Result<Option<T>> {
    browser.show_loading(session, format!("Loading {}...", target))?;
    tokio::pin!(fut);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(50));
    loop {
        tokio::select! {
            out = &mut fut => return Ok(Some(out)),
            _ = tick.tick() => {
                if browser.poll_cancel(session)? {
                    return Ok(None);
                }
            }
        }
    }
}

/// Web検索結果ページの URL。リロード時に search_query_from_url でクエリを取り出せる形にする。
fn search_page_url(query: &str) -> Result<Url> {
    Ok(Url::parse(&format!(
        "stillo://search?q={}",
        url::form_urlencoded::byte_serialize(query.as_bytes()).collect::<String>()
    ))?)
}

/// `stillo://search?q=...` から検索クエリを取り出す。検索結果ページ以外は None。
fn search_query_from_url(url: &Url) -> Option<String> {
    if url.scheme() != "stillo" || url.host_str() != Some("search") {
        return None;
    }
    url.query_pairs()
        .find(|(k, _)| k == "q")
        .map(|(_, v)| v.into_owned())
}

/// URL を取得して BrowsePage に変換する。TUI のナビゲーションループ用。
async fn fetch_browse_page(
    url: &Url,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
) -> Result<stillo_core::BrowsePage> {
    let raw = fetch_raw(url, timeout, delegate, no_delegate).await?;
    raw_to_browse_page(raw).map_err(|e| anyhow::anyhow!("{}", e))
}

/// Web検索を実行し、結果を BrowsePage に変換する。
/// バックエンドチェーン・ブロック検出・全体の期限は stillo-fetcher::search が担う。
async fn run_web_search(query: &str, timeout: u64) -> Result<stillo_core::BrowsePage> {
    let results = stillo_fetcher::web_search_with_timeout(query, timeout).await?;
    let md = stillo_fetcher::results_to_markdown(query, &results);
    let url = search_page_url(query)?;
    Ok(stillo_core::parse_markdown_to_ast(&md, &url))
}

/// RawHtml を Content-Type とボディの内容に応じてフォーマット判定し BrowsePage に変換する。
/// フォーマット判定をフェッチ後に行うことで、レスポンスの実態に基づいた処理ができる。
fn raw_to_browse_page(
    raw: stillo_core::document::RawHtml,
) -> Result<stillo_core::BrowsePage, stillo_core::ExtractionError> {
    let ct = raw.content_type.to_lowercase();

    let is_feed = ct.contains("rss")
        || ct.contains("atom")
        || (ct.contains("xml") && looks_like_feed(&raw.bytes));
    let is_markdown = ct.contains("markdown") || ct.contains("text/plain");

    if is_feed {
        // XML 宣言の encoding に従ってデコードする。from_utf8_lossy で先に潰すと、Shift_JIS や
        // ISO-8859-1 のフィードが U+FFFD だらけになる
        if let Some(page) = stillo_core::parse_rss_to_ast_bytes(&raw.bytes, &raw.url) {
            return Ok(page);
        }
        // フィードと判定したがパース失敗の場合は HTML として処理するためフォールスルーする
    }

    if is_markdown {
        let text = String::from_utf8_lossy(&raw.bytes);
        return Ok(stillo_core::parse_markdown_to_ast(&text, &raw.url));
    }

    // HTML パス（デフォルト）
    let extractor = ContentExtractor::new(ExtractorConfig::default());
    let content = extractor.extract(&raw)?;
    let doc = stillo_core::parse_html_to_ast(&content.body_html, &content.url);
    let serializer = MarkdownSerializer::new(MarkdownConfig::default());
    let md_doc = serializer.serialize(&content, chrono::Utc::now());
    Ok(stillo_core::BrowsePage {
        title: content.title,
        url: content.url,
        doc,
        links: content.links,
        markdown: md_doc.content,
    })
}

/// XML のバイト列先頭を見て RSS / Atom / RSS 1.0(RDF) らしいかを判定する。
/// Content-Type だけでは application/xml と返すサーバがあるため本文も確認する。
fn looks_like_feed(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(512)];
    let s = String::from_utf8_lossy(head).to_lowercase();
    s.contains("<rss") || s.contains("<feed") || s.contains("xmlns=\"http://purl.org/rss/")
}

async fn fetch_raw(
    url: &Url,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
) -> Result<stillo_core::document::RawHtml> {
    let http_config = HttpConfig {
        timeout_secs: timeout,
        private_network: private_network_policy(),
        ..Default::default()
    };
    let fetcher = HttpFetcher::new(http_config);
    let extractor = ContentExtractor::new(ExtractorConfig::default());

    // 起点が公開アドレスなら、フレームと委譲先も公開アドレスに限る
    let guard = fetcher.derived_guard(url).await;

    // クエリ文字列・userinfo にはトークンが載ることがあるため、ホストとパスだけをログに出す
    tracing::debug!("fetching {}", loggable_url(url));
    let raw = fetcher
        .fetch_with_guard(url, guard)
        .await
        .with_context(|| format!("failed to fetch {}", url))?;
    tracing::debug!("fetched {} bytes (status={})", raw.bytes.len(), raw.status);

    // frameset ページの場合、コンテンツが最も多いフレームを取得する
    let raw = {
        let frames = extractor.detect_frames(&raw);
        if frames.is_empty() {
            raw
        } else {
            tracing::debug!(
                "frameset detected ({} frames), fetching frame contents",
                frames.len()
            );
            // フレーム取得は全体で 1 つの期限に収める（N フレーム × per-request タイムアウトを防ぐ）
            let deadline =
                tokio::time::Instant::now() + std::time::Duration::from_secs(timeout.max(1));
            fetch_richest_frame(&fetcher, &extractor, frames, deadline, guard)
                .await
                .unwrap_or(raw)
        }
    };

    if no_delegate {
        return Ok(raw);
    }

    let detection = extractor
        .detect_spa_for(&raw)
        .with_context(|| "SPA detection failed")?;

    match &detection {
        SpaDetection::Static => Ok(raw),
        SpaDetection::SuspectedSpa { text_length } => {
            tracing::debug!(
                "SPA suspected (text_length={}), trying delegation",
                text_length
            );
            delegate_or_fallback(url, raw, delegate, timeout, guard).await
        }
        SpaDetection::FrameworkDetected { framework } => {
            tracing::debug!("JS framework detected ({:?}), trying delegation", framework);
            delegate_or_fallback(url, raw, delegate, timeout, guard).await
        }
    }
}

/// フレーム数に上限を設ける。N フレームを順に取得すると全体の所要時間が N 倍になるため
const MAX_FRAMES: usize = 8;

/// 複数フレームを順次取得してテキスト量が最多のものを返す。
/// URL に menu/nav/sidebar を含むフレームは低スコアとして扱う。
/// `deadline` を過ぎたら残りのフレームは諦める。
async fn fetch_richest_frame(
    fetcher: &HttpFetcher,
    extractor: &ContentExtractor,
    frames: Vec<Url>,
    deadline: tokio::time::Instant,
    guard: DerivedGuard,
) -> Option<stillo_core::document::RawHtml> {
    let mut best: Option<(stillo_core::document::RawHtml, i64)> = None;

    for url in frames.into_iter().take(MAX_FRAMES) {
        if tokio::time::Instant::now() >= deadline {
            tracing::debug!("frame fetch deadline reached, skipping remaining frames");
            break;
        }
        let Ok(raw) = fetcher.fetch_with_guard(&url, guard).await else {
            continue;
        };
        // ネストしたフレームセットはスキップ
        if !extractor.detect_frames(&raw).is_empty() {
            continue;
        }
        let url_str = raw.url.as_str().to_lowercase();
        let nav_penalty: i64 =
            if url_str.contains("menu") || url_str.contains("nav") || url_str.contains("sidebar") {
                -100_000
            } else {
                0
            };
        let score = raw.bytes.len() as i64 + nav_penalty;
        if best.as_ref().is_none_or(|(_, s)| score > *s) {
            best = Some((raw, score));
        }
    }

    best.map(|(raw, _)| raw)
}

async fn dump(
    url: &Url,
    format: &OutputFormat,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
    max_chars: Option<usize>,
) -> Result<()> {
    let raw = fetch_raw(url, timeout, delegate, no_delegate).await?;
    // ページ由来の文字列を stdout に書くため、端末エスケープシーケンスになる制御文字を除去する
    let page = raw_to_browse_page(raw)
        .with_context(|| "failed to extract content")?
        .sanitize_for_terminal();
    print_out(&render_page(&page, format, max_chars))
}

/// 端末が対話的か。TUI は端末を必要とするため、パイプ・リダイレクト時はテキストに切り替える。
fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// BrowsePage を指定形式の文字列にする。dump と非対話時の browse / search が共有する。
fn render_page(
    page: &stillo_core::BrowsePage,
    format: &OutputFormat,
    max_chars: Option<usize>,
) -> String {
    match format {
        OutputFormat::Markdown => truncate_with_note(&page.markdown, max_chars),
        OutputFormat::Plain => truncate_with_note(&plain_text(page), max_chars),
        OutputFormat::Json => {
            // 本文を含めないと --format json がリンク集にしかならないため content を入れる
            let json = serde_json::json!({
                "url": page.url.as_str(),
                "title": page.title,
                "content": take_chars(&page.markdown, max_chars),
                "content_chars": page.markdown.chars().count(),
                "truncated": exceeds_limit(&page.markdown, max_chars),
                "links": page.links.iter().map(|l| serde_json::json!({
                    "text": l.text,
                    "href": l.href.as_str(),
                    "rel": l.rel,
                })).collect::<Vec<_>>(),
            });
            let mut out = serde_json::to_string_pretty(&json).unwrap_or_default();
            out.push('\n');
            out
        }
    }
}

fn plain_text(page: &stillo_core::BrowsePage) -> String {
    use stillo_core::Block;
    let mut out = String::new();
    if !page.title.is_empty() {
        out.push_str(&page.title);
        out.push_str("\n\n");
    }
    for block in &page.doc.blocks {
        match block {
            Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
                out.push_str(&inlines_to_plain(inlines));
                out.push_str("\n\n");
            }
            Block::ListItem { inlines, .. } => {
                out.push_str("- ");
                out.push_str(&inlines_to_plain(inlines));
                out.push('\n');
            }
            Block::CodeBlock { content, .. } => {
                out.push_str(content);
                out.push_str("\n\n");
            }
            Block::Blockquote(inlines) => {
                out.push_str("> ");
                out.push_str(&inlines_to_plain(inlines));
                out.push_str("\n\n");
            }
            Block::Rule => out.push_str("---\n"),
        }
    }
    out
}

fn inlines_to_plain(inlines: &[stillo_core::Inline]) -> String {
    inlines.iter().map(inline_to_plain).collect()
}

/// 文字数上限までの先頭部分を返す（UTF-8 境界を壊さない）。0 と None は無効。
fn take_chars(s: &str, max_chars: Option<usize>) -> &str {
    match max_chars {
        Some(max) if max > 0 => match s.char_indices().nth(max) {
            Some((idx, _)) => &s[..idx],
            None => s,
        },
        _ => s,
    }
}

fn exceeds_limit(s: &str, max_chars: Option<usize>) -> bool {
    match max_chars {
        Some(max) if max > 0 => s.chars().count() > max,
        _ => false,
    }
}

fn truncate_with_note(s: &str, max_chars: Option<usize>) -> String {
    if !exceeds_limit(s, max_chars) {
        return s.to_owned();
    }
    let shown = max_chars.unwrap_or(0);
    let total = s.chars().count();
    format!(
        "{}\n\n... [truncated: {} of {} chars shown; raise with --max-chars]\n",
        take_chars(s, max_chars),
        shown,
        total
    )
}

fn inline_to_plain(inline: &stillo_core::Inline) -> String {
    use stillo_core::Inline;
    match inline {
        Inline::Text(s)
        | Inline::Bold(s)
        | Inline::Italic(s)
        | Inline::BoldItalic(s)
        | Inline::Code(s) => s.clone(),
        Inline::Link { text, .. } => text.clone(),
        Inline::SoftBreak => "\n".to_owned(),
    }
}

async fn qa(
    question: &str,
    url: &Url,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
) -> Result<()> {
    // プロバイダー未設定ならフェッチ前に落とす（無駄な取得をしない）
    let llm = LlmProvider::from_env()?;
    let doc = fetch_as_markdown(url, timeout, delegate, no_delegate).await?;
    let messages = prompts::qa_prompt(question, &doc);
    let answer = accept_truncated(llm.complete(messages, &CompletionConfig::default()).await)
        .context("LLM request failed")?;
    // LLM の回答はページ内容を含みうるため、制御文字を除去してから出力する
    print_out(&format!("{}\n", stillo_core::strip_control_chars(&answer)))
}

async fn summarize(
    url: &Url,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
) -> Result<()> {
    let llm = LlmProvider::from_env()?;
    let doc = fetch_as_markdown(url, timeout, delegate, no_delegate).await?;
    let messages = prompts::summarize_prompt(&doc);
    let summary = accept_truncated(llm.complete(messages, &CompletionConfig::default()).await)
        .context("LLM request failed")?;
    print_out(&format!("{}\n", stillo_core::strip_control_chars(&summary)))
}

async fn extract_fields(
    fields: &str,
    url: &Url,
    format: &OutputFormat,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
) -> Result<()> {
    let llm = LlmProvider::from_env()?;
    let doc = fetch_as_markdown(url, timeout, delegate, no_delegate).await?;
    let messages = prompts::extract_prompt(fields, &doc);
    // 抽出結果は途中で切れると JSON として壊れるため、qa/summarize と違い Truncated はエラーのまま扱う
    let result = llm
        .complete(messages, &CompletionConfig::extraction())
        .await
        .context("LLM request failed")?;

    // JSON 出力形式の場合は JSON として検証してから出す。
    // パースできない出力をそのまま流すと、スクリプト側が「成功した壊れた JSON」を受け取る
    if matches!(format, OutputFormat::Json) {
        let normalized = stillo_llm::normalize_json_output(&result)?;
        return print_out(&format!("{}\n", normalized));
    }
    print_out(&format!("{}\n", stillo_core::strip_control_chars(&result)))
}

/// max_tokens 到達で打ち切られた自然文の応答を、警告付きで部分出力として受け入れる。
/// qa/summarize では途中までの文章でも利用価値があり、エラーにすると何も表示されなくなるため。
/// 本文が空の場合（思考だけで上限に達したとき等）は見せるものが無く、空行を成功として返すことになるのでエラーのままにする
fn accept_truncated(result: Result<String, LlmError>) -> Result<String, LlmError> {
    match result {
        Err(LlmError::Truncated {
            max_tokens,
            partial,
        }) if !partial.trim().is_empty() => {
            eprintln!(
                "warning: LLM output was truncated at max_tokens={}",
                max_tokens
            );
            Ok(partial)
        }
        other => other,
    }
}

/// URL を取得して MarkdownDocument に変換する共通ヘルパー
async fn fetch_as_markdown(
    url: &Url,
    timeout: u64,
    delegate: Option<&DelegateTarget>,
    no_delegate: bool,
) -> Result<stillo_core::document::MarkdownDocument> {
    let extractor = ContentExtractor::new(ExtractorConfig::default());
    let raw = fetch_raw(url, timeout, delegate, no_delegate).await?;
    let content = extractor
        .extract(&raw)
        .context("failed to extract content")?;
    let serializer = MarkdownSerializer::new(MarkdownConfig::default());
    Ok(serializer.serialize(&content, chrono::Utc::now()))
}

/// SPA委譲を試み、全ターゲット失敗時は静的HTMLにフォールバックする
async fn delegate_or_fallback(
    url: &Url,
    static_raw: stillo_core::document::RawHtml,
    delegate: Option<&DelegateTarget>,
    timeout: u64,
    guard: DerivedGuard,
) -> Result<stillo_core::document::RawHtml> {
    // 静的取得と同じ --timeout を委譲チェーン全体の期限にする。CDP の読み込み待ち等が
    // 積み重なって指定時間を大きく超えないようにするため
    let chain = build_delegation_chain(delegate)
        .with_timeout(Duration::from_secs(timeout))
        .with_private_guard(guard);

    match chain.fetch_with_js(url).await {
        Ok(delegated) => Ok(delegated),
        Err(e) => {
            tracing::debug!(
                "all delegation targets failed ({}), falling back to static HTML",
                e
            );
            // 既定ログでは委譲の失敗を出さないので、利用者向けの案内を1行だけ stderr に出す
            let hint = if delegate.is_some() {
                "note: JS delegation failed; output may be incomplete. Try another --delegate target, or check network / API key."
            } else {
                "note: JS rendering unavailable; output may be incomplete. Start Chrome with --remote-debugging-port=9222, or use --delegate jina."
            };
            eprintln!("{}", hint);
            Ok(static_raw)
        }
    }
}

fn build_delegation_chain(delegate: Option<&DelegateTarget>) -> SpaDelegationChain {
    match delegate {
        None | Some(DelegateTarget::Auto) => SpaDelegationChain::from_env(9222),
        Some(DelegateTarget::Cdp) => {
            SpaDelegationChain::with_single_target(DelegationTarget::LocalCdp { port: 9222 })
        }
        Some(DelegateTarget::Playwright) => {
            // 明示指定でも所有者を確認できないソケットには接続しない（他ユーザーのなりすまし対策）
            let target = match stillo_fetcher::spa::playwright::discover_socket() {
                Some(socket_path) => DelegationTarget::PlaywrightDaemon { socket_path },
                None => DelegationTarget::Unavailable {
                    reason: "no Playwright daemon socket owned by the current user".into(),
                },
            };
            SpaDelegationChain::with_single_target(target)
        }
        Some(DelegateTarget::Jina) => {
            SpaDelegationChain::with_single_target(DelegationTarget::JinaReader {
                api_key: std::env::var("JINA_API_KEY").ok(),
            })
        }
        Some(DelegateTarget::Firecrawl) => {
            // 未設定のときだけ公式エンドポイントを使う。設定されているのに解釈できない URL を
            // 黙って公式エンドポイントに置き換えると、自前ホスト向けの API キーと閲覧先 URL が
            // 第三者のサービスへ送られてしまうため、利用不可として扱う（LLM 側の base URL と同じ方針）
            let target = match firecrawl_base_url(std::env::var("FIRECRAWL_URL").ok().as_deref()) {
                Ok(base_url) => DelegationTarget::Firecrawl {
                    base_url,
                    api_key: std::env::var("FIRECRAWL_API_KEY").unwrap_or_default(),
                },
                Err(reason) => DelegationTarget::Unavailable { reason },
            };
            SpaDelegationChain::with_single_target(target)
        }
    }
}

/// Firecrawl のベース URL を決める。未設定（または空）なら公式エンドポイント。
/// 設定があるのに http(s) の URL として解釈できなければ、値は含めずに変数名だけでエラーにする
/// （値に認証情報が含まれうるため）。
fn firecrawl_base_url(value: Option<&str>) -> std::result::Result<Url, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(Url::parse("https://api.firecrawl.dev/").expect("static URL is valid")),
        Some(v) => Url::parse(v)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
            .ok_or_else(|| "FIRECRAWL_URL is set but is not a valid http(s) URL".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stillo_core::{Block, Document, Inline};

    /// FIRECRAWL_URL が不正なとき、公式エンドポイントへ黙って置き換えない（API キーの誤送信を防ぐ）
    #[test]
    fn firecrawl_base_url_never_falls_back_when_set_but_invalid() {
        // 未設定・空白だけなら公式エンドポイント
        for unset in [None, Some(""), Some("   ")] {
            assert_eq!(
                firecrawl_base_url(unset).unwrap().as_str(),
                "https://api.firecrawl.dev/",
                "{unset:?}"
            );
        }
        // 自前ホストは尊重する
        assert_eq!(
            firecrawl_base_url(Some("http://localhost:3002/"))
                .unwrap()
                .as_str(),
            "http://localhost:3002/"
        );
        // 設定があるのに不正（スキーム欠落・非 http(s)・ホストなし）はエラー。値そのものは出さない
        for bad in [
            "localhost:3002",
            "not a url",
            "ftp://firecrawl.local/",
            "file:///x",
            "http://",
        ] {
            let err = firecrawl_base_url(Some(bad)).unwrap_err();
            assert!(err.contains("FIRECRAWL_URL"), "{bad}: {err}");
            assert!(!err.contains(bad), "エラーに値を含めない: {bad}: {err}");
        }
    }

    /// 不正な FIRECRAWL_URL では委譲先そのものが使えなくなり、API キーを送る先がない
    #[test]
    fn invalid_firecrawl_url_makes_target_unavailable() {
        // 環境変数を書き換えるテストは並列実行と競合するため、判定関数だけを検証する
        let target = match firecrawl_base_url(Some("oops")) {
            Ok(base_url) => DelegationTarget::Firecrawl {
                base_url,
                api_key: "secret".into(),
            },
            Err(reason) => DelegationTarget::Unavailable { reason },
        };
        assert!(matches!(target, DelegationTarget::Unavailable { .. }));
    }

    /// 検索結果ページの URL からクエリを復元でき、リロードで再検索できること
    #[test]
    fn search_query_roundtrips_through_search_page_url() {
        for q in ["rust tui", "日本語 検索", "a+b&c=d/e?"] {
            let url = search_page_url(q).unwrap();
            assert_eq!(search_query_from_url(&url).as_deref(), Some(q));
        }
    }

    #[test]
    fn non_search_urls_have_no_query() {
        let http = Url::parse("https://example.com/search?q=x").unwrap();
        assert_eq!(search_query_from_url(&http), None);
        let other = Url::parse("stillo://other?q=x").unwrap();
        assert_eq!(search_query_from_url(&other), None);
    }

    /// --format はトップレベルとサブコマンドの両方で受け付ける（後方互換）。
    #[test]
    fn cli_accepts_format_before_and_after_url() {
        let cli = Cli::try_parse_from(["stillo", "--format", "json", "https://example.com"])
            .expect("global --format before URL");
        assert!(matches!(cli.format, OutputFormat::Json));

        let cli =
            Cli::try_parse_from(["stillo", "dump", "https://example.com", "--format", "plain"])
                .expect("dump has its own --format");
        match cli.command {
            Some(Command::Dump {
                format: Some(OutputFormat::Plain),
                ..
            }) => {}
            other => panic!("unexpected: {other:?}"),
        }

        // サブコマンド側に --format が無いものはグローバル指定として通る
        let cli = Cli::try_parse_from([
            "stillo",
            "qa",
            "q",
            "https://example.com",
            "--format",
            "json",
        ])
        .expect("global --format after subcommand args");
        assert!(matches!(cli.command, Some(Command::Qa { .. })));
    }

    #[test]
    fn cli_requires_search_query() {
        assert!(Cli::try_parse_from(["stillo", "search"]).is_err());
        assert!(Cli::try_parse_from(["stillo", "search", "rust"]).is_ok());
    }

    #[test]
    fn cli_accepts_max_chars_for_dump_and_search() {
        let cli =
            Cli::try_parse_from(["stillo", "dump", "https://example.com", "--max-chars", "10"])
                .expect("dump --max-chars");
        match cli.command {
            Some(Command::Dump {
                max_chars: Some(10),
                ..
            }) => {}
            other => panic!("unexpected: {other:?}"),
        }

        let cli = Cli::try_parse_from(["stillo", "search", "rust", "--format", "json"])
            .expect("search --format");
        match cli.command {
            Some(Command::Search {
                format: Some(OutputFormat::Json),
                ..
            }) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }

    fn page(markdown: &str) -> stillo_core::BrowsePage {
        stillo_core::BrowsePage {
            title: "T".into(),
            url: Url::parse("https://example.com/").unwrap(),
            doc: Document {
                blocks: vec![Block::Paragraph(vec![Inline::Text("hello".into())])],
            },
            links: vec![],
            markdown: markdown.into(),
        }
    }

    /// `--format json` は本文を含まなければスクリプトから使えない。
    #[test]
    fn json_output_includes_content() {
        let p = page("# Title\n\nhello\n");
        let out = render_page(&p, &OutputFormat::Json, None);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["content"], "# Title\n\nhello\n");
        assert_eq!(v["content_chars"], 15);
        assert_eq!(v["truncated"], false);
    }

    /// 上限は UTF-8 の文字境界で切る（日本語でも壊れない）。
    #[test]
    fn max_chars_truncates_on_char_boundary() {
        let p = page("あいうえお");
        let out = render_page(&p, &OutputFormat::Markdown, Some(3));
        assert!(out.starts_with("あいう"));
        assert!(out.contains("3 of 5 chars"));
    }

    /// 0 は「上限なし」として扱う。
    #[test]
    fn max_chars_zero_disables_limit() {
        let p = page("あいうえお");
        assert_eq!(
            render_page(&p, &OutputFormat::Markdown, Some(0)),
            "あいうえお"
        );
    }

    /// 途中までの本文は警告付きで採用し、本文が空なら空行を成功として出さずエラーのままにする
    #[test]
    fn truncated_output_is_accepted_only_when_it_has_text() {
        let truncated = |partial: &str| {
            Err(LlmError::Truncated {
                max_tokens: 1,
                partial: partial.to_owned(),
            })
        };
        assert_eq!(accept_truncated(truncated("half")).unwrap(), "half");
        assert!(matches!(
            accept_truncated(truncated(" \n")),
            Err(LlmError::Truncated { .. })
        ));
    }

    /// plain は Markdown の見出し記号を付けない。
    #[test]
    fn plain_output_has_no_heading_marker() {
        let out = render_page(&page(""), &OutputFormat::Plain, None);
        assert!(out.starts_with("T\n\n"));
        assert!(out.contains("hello"));
        assert!(!out.contains("# "));
    }

    /// `-v` のデバッグログに出す URL は、資格情報・クエリ・フラグメントを含まない
    #[test]
    fn loggable_url_drops_credentials_query_and_fragment() {
        let url: Url = "https://user:secret@example.com/path?token=abc#frag"
            .parse()
            .unwrap();
        let shown = loggable_url(&url);
        assert!(!shown.contains("secret"), "{shown}");
        assert!(!shown.contains("user"), "{shown}");
        assert!(!shown.contains("token"), "{shown}");
        assert!(!shown.contains("abc"), "{shown}");
        assert!(!shown.contains("frag"), "{shown}");
        assert_eq!(shown, "https://example.com/path");
    }
}
