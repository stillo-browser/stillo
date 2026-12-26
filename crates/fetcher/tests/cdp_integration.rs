// Chrome DevTools Protocol 経由の SPA フェッチ統合テスト
//
// 実行方法:
//   cargo test -p stillo-fetcher --test cdp_integration --features cdp
//
// テスト内で使い捨ての headless Chrome プロセスを自動起動・停止する。
// google-chrome/chromium 系バイナリが見つからない場合はスキップされる。
#![cfg(feature = "cdp")]

use std::path::PathBuf;
use std::time::Duration;
use stillo_fetcher::DerivedGuard;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CHROME_CANDIDATES: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "chrome",
];

/// 実行可能な Chrome バイナリを探す。
///
/// spawn できても異常終了するラッパー（未インストール時に案内を出すだけのスクリプト等）を
/// 掴まないよう、終了ステータスまで確認する。
fn find_chrome_binary() -> Option<&'static str> {
    CHROME_CANDIDATES.iter().copied().find(|candidate| {
        std::process::Command::new(candidate)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

const SPA_BODY: &str = r#"<!DOCTYPE html>
<html>
<head><title>SPA Test</title></head>
<body>
<div id="app">Loading...</div>
<script>
document.addEventListener('DOMContentLoaded', function() {
  document.getElementById('app').innerHTML = '<h1>Hello from JavaScript!</h1>';
});
</script>
</body>
</html>"#;

/// サブリソース（画像）の読み込み完了を JS で本文に書き込むページ。
/// Fetch 傍受（requestPaused → continueRequest）が機能していなければ img は失敗し、
/// "subresource loaded" は現れない。
const SUBRESOURCE_BODY: &str = r#"<!DOCTYPE html>
<html><head><title>Subresource Test</title></head>
<body>
<div id="app">Loading...</div>
<img id="img" src="/pixel.png" alt="">
<script>
const img = document.getElementById('img');
img.addEventListener('load', () => {
  document.getElementById('app').textContent = 'subresource loaded';
});
img.addEventListener('error', () => {
  document.getElementById('app').textContent = 'subresource failed';
});
</script>
</body></html>"#;

/// load の後に API を呼び、その応答で本文を描くページ（React / Vue の SPA でよくある形）。
/// load イベントは fetch の完了を待たないため、load 直後に DOM を読むと "Loading..." しか取れない。
const LATE_BODY: &str = r#"<!DOCTYPE html>
<html><head><title>Late Test</title></head>
<body>
<div id="app">Loading...</div>
<script>
window.addEventListener('load', async () => {
  const res = await fetch('/late-data');
  document.getElementById('app').textContent = await res.text();
});
</script>
</body></html>"#;

/// `/late-data` が応答するまでの遅延。cdp.rs の load 後の待ち時間（1 秒）より十分短くする
const LATE_DATA_DELAY: Duration = Duration::from_millis(300);

/// 上限（10MiB）を超える DOM を JS で組み立てるページ。本文サイズの打ち切りを検証する。
const HUGE_BODY: &str = r#"<!DOCTYPE html>
<html><head><title>Huge</title></head>
<body>
<script>
document.addEventListener('DOMContentLoaded', () => {
  const d = document.createElement('div');
  d.textContent = 'x'.repeat(11 * 1024 * 1024);
  document.body.appendChild(d);
});
</script>
</body></html>"#;

/// 1x1 の PNG（透明）
const PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// テスト用 HTTP サーバーを起動し、ポートを返す。
///
/// `/redirect` は `/final` への 302、`/subresource` は画像を読み込むページ、
/// `/huge` は 10MiB 超の DOM を作るページ、`/pixel.png` は画像本体、
/// `/late` は load 後に `/late-data`（遅れて応答する API）を読んで描画するページ。
/// それ以外は SPA ページを返す。SPA ページは初期状態で "Loading..." を表示し、
/// DOMContentLoaded 後に JS で "Hello from JavaScript!" へ書き換える。
async fn start_spa_test_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let resp: Vec<u8> = if request.starts_with("GET /redirect ") {
                    "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .as_bytes()
                        .to_vec()
                } else if request.starts_with("GET /pixel.png ") {
                    let mut r = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        PIXEL_PNG.len()
                    )
                    .into_bytes();
                    r.extend_from_slice(PIXEL_PNG);
                    r
                } else if request.starts_with("GET /late-data ") {
                    tokio::time::sleep(LATE_DATA_DELAY).await;
                    let body = "rendered after load";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .into_bytes()
                } else {
                    let body = if request.starts_with("GET /subresource ") {
                        SUBRESOURCE_BODY
                    } else if request.starts_with("GET /late ") {
                        LATE_BODY
                    } else if request.starts_with("GET /huge ") {
                        HUGE_BODY
                    } else {
                        SPA_BODY
                    };
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .into_bytes()
                };
                stream.write_all(&resp).await.ok();
            });
        }
    });

    port
}

/// 接続を受け付けるが一切応答しないサーバー。ナビゲーションを終わらせないために使う。
async fn start_hanging_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    port
}

/// 空きポートを1つ確保する。TOCTOU上の小さな競合リスクは許容する。
async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// 使い捨ての headless Chrome プロセスを起動し、CDP ポートで応答するまで待機する。
///
/// 本番コード(cdp.rs)は「ユーザー環境で起動済みの Chrome」に接続するだけで起動はしない。
/// このハーネスはその起動済み Chrome を模すため、tokio::process::Command で直接起動する。
async fn start_headless_chrome(
    port: u16,
    user_data_dir: &std::path::Path,
    binary: &str,
) -> tokio::process::Child {
    let mut child = tokio::process::Command::new(binary)
        .arg("--headless=new")
        .arg(format!("--remote-debugging-port={}", port))
        .arg(format!("--user-data-dir={}", user_data_dir.display()))
        .arg("--no-sandbox")
        .arg("--disable-gpu")
        // CI コンテナでは /dev/shm が小さく、共有メモリ不足で起動が遅れたり落ちたりするため
        .arg("--disable-dev-shm-usage")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .kill_on_drop(true)
        .spawn()
        .expect("chrome コマンドの起動に失敗しました");

    // GitHub Actions のランナーでは初回起動（フォントキャッシュ生成等）に 10 秒以上かかり、
    // 以前の 10 秒固定の待機ではテストが間欠的に失敗していた。
    // is_chrome_available 自体が最大 5 秒かかりうるため、試行回数ではなく経過時間で打ち切る
    let deadline = tokio::time::Instant::now() + CHROME_STARTUP_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if stillo_fetcher::spa::cdp::is_chrome_available(port).await {
            return child;
        }
        // プロセスが既に終了していれば待っても無駄なので、終了ステータス付きで即座に失敗させる
        if let Ok(Some(status)) = child.try_wait() {
            panic!("Chrome が起動直後に終了しました（{}）", status);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!(
        "Chrome が {:?} 以内に --remote-debugging-port={} でリッスンしませんでした",
        CHROME_STARTUP_TIMEOUT, port
    );
}

/// Chrome の CDP ポートが応答するまでの待機上限
const CHROME_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

fn unique_user_data_dir(label: &str) -> PathBuf {
    let pid = std::process::id();
    let tid = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>();
    std::env::temp_dir().join(format!("stillo-cdp-test-{}-{}-{}", label, pid, tid))
}

/// Chrome の page ターゲット（タブ）数を返す
async fn page_count(port: u16) -> usize {
    let list: serde_json::Value = reqwest::get(format!("http://localhost:{}/json/list", port))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    list.as_array()
        .unwrap()
        .iter()
        .filter(|t| t["type"].as_str() == Some("page"))
        .count()
}

/// タブ数が `expected` に戻るまで最大 5 秒待つ。close は非同期に反映されるため
async fn wait_page_count(port: u16, expected: usize) -> usize {
    let mut count = page_count(port).await;
    for _ in 0..50 {
        if count == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        count = page_count(port).await;
    }
    count
}

#[tokio::test]
async fn test_cdp_fetches_js_rendered_content() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("content");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;

    let server_port = start_spa_test_server().await;
    let url = format!("http://127.0.0.1:{}/", server_port)
        .parse()
        .unwrap();

    let result = stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow).await;
    let _ = std::fs::remove_dir_all(&user_data_dir);

    let raw = result.expect("fetch_via_cdp が失敗しました");
    let html = String::from_utf8_lossy(&raw.bytes);
    assert!(
        html.contains("Hello from JavaScript!"),
        "JS レンダリング結果が含まれていません。HTML:\n{}",
        &html[..html.len().min(500)]
    );
    assert_eq!(raw.status, 200);
}

#[tokio::test]
async fn test_cdp_error_when_chrome_not_running() {
    // 何もリッスンしていないポート。Chromeバイナリの有無に関わらず実行できる。
    let port = free_port().await;
    let url = "https://example.com".parse().unwrap();

    let result = stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow).await;

    assert!(result.is_err(), "Chrome未起動時はエラーになるべきです");
}

/// フェッチ後も共有 Chrome が生きていることを確認する回帰テスト。
///
/// cdp.rs はユーザーが起動した Chrome にタブを1つ作って使うだけで、
/// Browser.close のようにブラウザ全体を終了させる操作をしてはならない。
#[tokio::test]
async fn test_cdp_leaves_chrome_running_after_fetch() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("survive");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;

    let server_port = start_spa_test_server().await;
    let url = format!("http://127.0.0.1:{}/", server_port)
        .parse()
        .unwrap();

    let _ = stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow).await;

    assert!(
        stillo_fetcher::spa::cdp::is_chrome_available(port).await,
        "fetch_via_cdp 実行後もChromeは起動したままであるべきです"
    );

    let _ = std::fs::remove_dir_all(&user_data_dir);
}

/// 到達不能 URL では Page.navigate の errorText を検出して Err を返し、タブも閉じること。
///
/// errorText を見ないと Chrome のエラーページ（chrome-error://）の HTML が
/// Ok として返り、委譲チェーンが「成功」と誤認する。
#[tokio::test]
async fn test_cdp_errors_for_unreachable_target() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("unreachable");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;
    let baseline = page_count(port).await;

    // 何もリッスンしていないローカルポート（接続拒否）
    let dead_port = free_port().await;
    let url = format!("http://127.0.0.1:{}/", dead_port).parse().unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(60),
        stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow),
    )
    .await
    .expect("到達不能ターゲットに対してタイムアウト予算内に完了しませんでした(ハングの可能性)");

    let after = wait_page_count(port, baseline).await;
    let _ = std::fs::remove_dir_all(&user_data_dir);

    let err = result.expect_err("到達不能 URL は Err になるべきです");
    assert!(
        err.to_string().contains("ERR_"),
        "errorText が含まれていません: {err}"
    );
    assert_eq!(after, baseline, "失敗時にタブが閉じられていません");
}

/// リダイレクト後の最終 URL が RawHtml.url に反映されること。
/// 反映されないと相対リンクが元 URL 基準で解決されてしまう。
#[tokio::test]
async fn test_cdp_reports_final_url_after_redirect() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("redirect");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;

    let server_port = start_spa_test_server().await;
    let url = format!("http://127.0.0.1:{}/redirect", server_port)
        .parse()
        .unwrap();

    let result = stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow).await;
    let _ = std::fs::remove_dir_all(&user_data_dir);

    let raw = result.expect("fetch_via_cdp が失敗しました");
    assert_eq!(raw.url.path(), "/final");
}

/// 呼び出し側の timeout で future がキャンセルされてもタブが閉じられること。
#[tokio::test]
async fn test_cdp_closes_tab_when_cancelled() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("cancel");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;
    let baseline = page_count(port).await;

    let server_port = start_hanging_server().await;
    let url = format!("http://127.0.0.1:{}/", server_port)
        .parse()
        .unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(2),
        stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow),
    )
    .await;
    assert!(
        result.is_err(),
        "応答しないサーバーで完了するはずがありません"
    );

    let after = wait_page_count(port, baseline).await;
    let _ = std::fs::remove_dir_all(&user_data_dir);
    assert_eq!(after, baseline, "キャンセル時にタブが閉じられていません");
}

#[tokio::test]
async fn test_cdp_blocks_private_target_when_guarded() {
    // 起点が公開アドレスだった場合、委譲先（Chrome）にも内部アドレスを渡さない。
    // 検査はタブを作る前に行われるため、Chrome の起動は不要
    let url: url::Url = "http://169.254.169.254/latest/meta-data/".parse().unwrap();
    let err = stillo_fetcher::spa::cdp::fetch_via_cdp(9222, &url, DerivedGuard::Enforce)
        .await
        .expect_err("内部アドレスへの委譲が拒否されていません");
    match err {
        stillo_core::document::FetchError::Blocked { reason, .. } => {
            assert!(reason.contains("169.254.169.254"), "{reason}");
        }
        other => panic!("expected Blocked, got {other:?}"),
    }

    // 監視モードでは同じ URL でも事前検査を通る（Chrome 未起動のエラーになる）
    let allowed = stillo_fetcher::spa::cdp::fetch_via_cdp(9222, &url, DerivedGuard::Allow).await;
    assert!(
        !matches!(
            allowed,
            Err(stillo_core::document::FetchError::Blocked { .. })
        ),
        "{allowed:?}"
    );
}

/// サブリソースの要求を `Fetch` 傍受で継続できること。
///
/// 傍受した要求に応答（continueRequest）を返さないと、ブラウザはその要求を保留したままになり
/// サブリソースが読み込まれない。実際の Chrome で画像の load イベントが発火するところまで確認する。
#[tokio::test]
async fn test_cdp_interception_continues_subresource_requests() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("subresource");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;

    let server_port = start_spa_test_server().await;
    let url = format!("http://127.0.0.1:{server_port}/subresource")
        .parse()
        .unwrap();

    let result = stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow).await;
    let _ = std::fs::remove_dir_all(&user_data_dir);

    let raw = result.expect("fetch_via_cdp が失敗しました");
    let html = String::from_utf8_lossy(&raw.bytes);
    assert!(
        html.contains("subresource loaded"),
        "傍受したサブリソース要求を継続できていません。HTML:\n{}",
        &html[..html.len().min(500)]
    );
}

/// 上限（10MiB）を超える HTML は `BodyTooLarge` として打ち切る。
/// CDP だけ上限がなく、巨大 DOM をそのままメモリに載せる回帰を防ぐ。
#[tokio::test]
async fn test_cdp_rejects_body_over_limit() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("huge");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;

    let server_port = start_spa_test_server().await;
    let url = format!("http://127.0.0.1:{server_port}/huge")
        .parse()
        .unwrap();

    let result = stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow).await;
    let _ = std::fs::remove_dir_all(&user_data_dir);

    match result {
        Err(stillo_core::document::FetchError::BodyTooLarge { limit }) => {
            assert_eq!(limit, stillo_fetcher::DEFAULT_MAX_BODY_BYTES);
        }
        other => panic!("expected BodyTooLarge, got {other:?}"),
    }
}

/// load の後に API の応答で描画される本文を取得できること。
///
/// load 直後に DOM を読む実装では "Loading..." のまま返る。
#[tokio::test]
async fn test_cdp_waits_for_content_rendered_after_load() {
    let Some(binary) = find_chrome_binary() else {
        eprintln!("Chrome/Chromiumバイナリが見つかりません。このテストをスキップします。");
        return;
    };

    let port = free_port().await;
    let user_data_dir = unique_user_data_dir("late");
    let _chrome = start_headless_chrome(port, &user_data_dir, binary).await;

    let server_port = start_spa_test_server().await;
    let url = format!("http://127.0.0.1:{server_port}/late")
        .parse()
        .unwrap();

    let result = stillo_fetcher::spa::cdp::fetch_via_cdp(port, &url, DerivedGuard::Allow).await;
    let _ = std::fs::remove_dir_all(&user_data_dir);

    let raw = result.expect("fetch_via_cdp が失敗しました");
    let html = String::from_utf8_lossy(&raw.bytes);
    assert!(
        html.contains("rendered after load"),
        "load 後に描画された本文が含まれていません。HTML:\n{}",
        &html[..html.len().min(500)]
    );
}
