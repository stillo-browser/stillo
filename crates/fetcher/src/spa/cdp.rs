use std::time::Duration;
use stillo_core::document::{FetchError, RawHtml};
use url::Url;

/// CDP の HTTP エンドポイント（/json/*）呼び出しのタイムアウト。
/// ポートを別プロセスが握っていて応答しない場合に委譲チェーン全体を止めないため
const CDP_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// loadEventFired を待つ上限。超えたら読み込み途中の DOM を取得する。
/// 委譲チェーンの期限（CLI 既定 --timeout 30 秒）より短くしないと、
/// 長時間ポーリングするページで HTML 取得前にチェーンごと打ち切られるため
#[cfg(feature = "cdp")]
const LOAD_WAIT: Duration = Duration::from_secs(15);

/// load 後にバックグラウンド JS の描画を待つ固定遅延。
/// load イベントは fetch / XHR の完了を待たないため、直後に読むと API の応答で本文を描く SPA が
/// 空のまま取れる。通信が止むまで待つ方式はポーリングするページで終わらないので、
/// playwright-daemon の POST_LOAD_DELAY_MS と同じ固定時間にする
#[cfg(feature = "cdp")]
const POST_LOAD_DELAY: Duration = Duration::from_secs(1);

/// /json/version / /json/new / /json/close 用の HTTP クライアント
fn cdp_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(CDP_HTTP_TIMEOUT)
        .build()
        .expect("failed to build CDP HTTP client")
}

/// Chrome が CDP ポートでリッスンしているか確認する
pub async fn is_chrome_available(port: u16) -> bool {
    cdp_http_client()
        .get(format!("http://localhost:{}/json/version", port))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Chrome DevTools Protocol 経由でSPAのHTMLを取得する。
/// Chrome が --remote-debugging-port={port} で起動済みである必要がある。
///
/// 作成したタブは成否にかかわらず閉じる。呼び出し側の timeout で future ごと
/// 破棄された場合も `TabGuard` の Drop で閉じる（ユーザーの Chrome にタブが溜まるのを防ぐ）。
#[cfg(feature = "cdp")]
pub async fn fetch_via_cdp(
    port: u16,
    url: &Url,
    derived_guard: crate::http::DerivedGuard,
) -> Result<RawHtml, FetchError> {
    // タブを作る前に宛先を検査する（IP リテラルと DNS 解決結果）。
    // Chrome 側の名前解決は差し替えられないため、最終 URL の検査と URL パターンで二重に守る
    if derived_guard == crate::http::DerivedGuard::Enforce {
        if let Err(reason) = crate::net_guard::check_target(url, true).await {
            return Err(FetchError::Blocked {
                url: url.clone(),
                reason,
            });
        }
    }

    let client = cdp_http_client();
    let new_tab: serde_json::Value = client
        .put(format!("http://localhost:{}/json/new", port))
        .send()
        .await
        .map_err(|e| FetchError::DelegationFailed(format!("CDP new tab failed: {}", e)))?
        .json()
        .await
        .map_err(|e| FetchError::DelegationFailed(format!("CDP new tab parse failed: {}", e)))?;

    let target_id = new_tab["id"]
        .as_str()
        .ok_or_else(|| FetchError::DelegationFailed("CDP: no target id".into()))?
        .to_owned();
    let mut guard = TabGuard {
        client,
        port,
        target_id: Some(target_id),
    };

    let result = match new_tab["webSocketDebuggerUrl"].as_str() {
        Some(ws_url) => match check_debugger_ws_url(ws_url, port) {
            Ok(()) => fetch_in_tab(ws_url, url, derived_guard).await,
            Err(e) => Err(e),
        },
        None => Err(FetchError::DelegationFailed("CDP: no WebSocket URL".into())),
    };

    guard.close().await;
    result
}

/// 作成したタブを確実に閉じるためのガード。
#[cfg(feature = "cdp")]
struct TabGuard {
    client: reqwest::Client,
    port: u16,
    /// close 済みなら None
    target_id: Option<String>,
}

#[cfg(feature = "cdp")]
impl TabGuard {
    async fn close(&mut self) {
        if let Some(id) = self.target_id.take() {
            close_tab(&self.client, self.port, &id).await;
        }
    }
}

#[cfg(feature = "cdp")]
impl Drop for TabGuard {
    fn drop(&mut self) {
        // ここに来るのは future がキャンセルされた場合のみ。Drop では await できないため
        // 実行中のランタイムに close を投げる（ランタイム終了中なら諦める）
        if let Some(id) = self.target_id.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let client = self.client.clone();
                let port = self.port;
                handle.spawn(async move { close_tab(&client, port, &id).await });
            }
        }
    }
}

#[cfg(feature = "cdp")]
async fn close_tab(client: &reqwest::Client, port: u16, target_id: &str) {
    let _ = client
        .get(format!(
            "http://localhost:{}/json/close/{}",
            port, target_id
        ))
        .send()
        .await;
}

/// `/json/new` が返す WebSocket URL を検査する。
///
/// CDP の HTTP エンドポイント（`/json/*`）は認証を持たないため、9222 番を先に握った別プロセスが
/// 任意の `webSocketDebuggerUrl` を返せる。返された先へそのまま接続すると、stillo が手元の
/// 任意の WebSocket サービスと CDP を話してしまう（ローカル SSRF の一種）。
/// 実際にリッスン中のポート宛（localhost 系）だけを許可する。
#[cfg(feature = "cdp")]
fn check_debugger_ws_url(raw: &str, port: u16) -> Result<(), FetchError> {
    let url = Url::parse(raw)
        .map_err(|e| FetchError::DelegationFailed(format!("CDP: invalid WebSocket URL: {}", e)))?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(FetchError::DelegationFailed(format!(
            "CDP: unexpected WebSocket scheme: {}",
            url.scheme()
        )));
    }
    let local = match url.host() {
        Some(url::Host::Domain(h)) => h.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(v4)) => v4.is_loopback(),
        Some(url::Host::Ipv6(v6)) => v6.is_loopback(),
        None => false,
    };
    if !local {
        return Err(FetchError::DelegationFailed(format!(
            "CDP: WebSocket host is not local: {}",
            url.host_str().unwrap_or("")
        )));
    }
    // `url` クレートは既定ポートを省略するため、`ws://localhost:80/...` は port() が None になる。
    // スキームの既定ポートを含めて比較する
    if url.port_or_known_default() != Some(port) {
        return Err(FetchError::DelegationFailed(format!(
            "CDP: WebSocket port {:?} does not match the CDP port {}",
            url.port(),
            port
        )));
    }
    Ok(())
}

/// ログに出す URL。クエリ文字列と userinfo を落とし、スキームとホストだけ残す。
/// 遮断したリクエストの URL には認証トークンが載っていることがあるため
#[cfg(feature = "cdp")]
fn loggable_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => match url.host_str() {
            Some(host) => format!("{}://{}", url.scheme(), host),
            None => url.scheme().to_owned(),
        },
        Err(_) => "(unparsable URL)".to_owned(),
    }
}

/// ブラウザが発行しようとした各リクエストの検査係。
///
/// `Network.setBlockedURLs` は URL 文字列の一致しか見ないため、ホスト名を内部 IP に解決させて
/// から接続させる DNS リバインディングは捕まえられない。`Fetch` ドメインでリクエスト送信直前に
/// 割り込み、*実際に接続しようとした URL* を名前解決まで含めて検査する。
///
/// 検査と Chrome の接続は同一リクエスト内でも別の名前解決になるため、TTL 0 の DNS で
/// 検査時だけ公開 IP を返す攻撃までは塞げない（多層防御の一層として扱う）。
#[cfg(feature = "cdp")]
struct RequestGate {
    enforce: bool,
    /// ホスト名 → 拒否するか。同じホストへのサブリソース要求で毎回 DNS を引かないためのキャッシュ
    verdicts: std::collections::HashMap<String, bool>,
}

#[cfg(feature = "cdp")]
impl RequestGate {
    fn new(enforce: bool) -> Self {
        Self {
            enforce,
            verdicts: std::collections::HashMap::new(),
        }
    }

    /// このリクエストを中断すべきか。判定できない場合は安全側（中断）に倒す。
    async fn should_block(&mut self, raw_url: &str) -> bool {
        let Ok(url) = Url::parse(raw_url) else {
            return true;
        };
        // data: / blob: / about: は外部通信を伴わないため通す（スキーム判定より先に許可する）
        if matches!(url.scheme(), "data" | "blob" | "about") {
            return false;
        }
        if !self.enforce {
            // 宛先の許可はしないが、`file:` 等のスキームは常に止める
            return crate::net_guard::check_url(&url, false).is_err();
        }
        let Some(host) = url.host_str().map(str::to_owned) else {
            return true;
        };
        // 拒否だけを保存する。許可を保存すると、TTL 0 の DNS で「最初は公開、次は内部」に
        // 切り替える攻撃を、同一タブ内の後続リクエストがキャッシュ越しに通してしまう
        if self.verdicts.get(&host).copied().unwrap_or(false) {
            return true;
        }
        let blocked = crate::net_guard::check_target(&url, true).await.is_err();
        if blocked {
            self.verdicts.insert(host, true);
        }
        blocked
    }
}

/// `Fetch.requestPaused` に対して、検査結果に応じて中断または継続を返す。
#[cfg(feature = "cdp")]
async fn settle_paused_request<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    gate: &mut RequestGate,
    event: &serde_json::Value,
) -> Result<(), FetchError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let Some(request_id) = event["params"]["requestId"].as_str() else {
        return Ok(());
    };
    let raw_url = event["params"]["request"]["url"].as_str().unwrap_or("");
    let (method, params) = if gate.should_block(raw_url).await {
        // クエリ文字列にはトークンが載りうるため、スキームとホストだけを残す
        tracing::debug!("CDP: blocking request to {}", loggable_url(raw_url));
        (
            "Fetch.failRequest",
            serde_json::json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
        )
    } else {
        (
            "Fetch.continueRequest",
            serde_json::json!({ "requestId": request_id }),
        )
    };
    ws.send(Message::Text(cdp_command(0, method, params).into()))
        .await
        .map_err(|e| FetchError::DelegationFailed(format!("CDP {} failed: {}", method, e)))
}

/// load 後の描画を `delay` だけ待つ。
///
/// 単なる sleep にすると、load 後に始まった fetch / XHR が `Fetch` 傍受で止まったままになり、
/// 待っても描画が進まない。待つ間もイベントを読み、要求を検査して継続させる。
#[cfg(feature = "cdp")]
async fn wait_for_late_rendering<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    gate: &mut RequestGate,
    delay: Duration,
) -> Result<(), FetchError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let deadline = tokio::time::Instant::now() + delay;
    // timeout_at は受信済みのメッセージを期限より優先するため、イベントが途切れないページでも
    // 終わるよう、期限は毎回自分でも確かめる
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(msg)) = tokio::time::timeout_at(deadline, ws.next()).await else {
            break;
        };
        let Ok(Message::Text(text)) = msg else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if event["method"].as_str() == Some("Fetch.requestPaused") {
            settle_paused_request(ws, gate, &event).await?;
        }
    }
    Ok(())
}

/// タブの WebSocket に接続してナビゲーションし、描画後の HTML と最終 URL を取得する。
///
/// `guard` が `Enforce` のときは、ナビゲーション前後に宛先を検査する。Chrome 側の名前解決は
/// 差し替えられないため、事前検査（IP リテラル＋DNS 解決結果）、`Fetch` ドメインで
/// 各リクエストの送信直前に実際の接続先を検査して中断する傍受（主）、URL パターン（控え）、
/// 取得後の最終 URL の再検査の4段で守る。
#[cfg(feature = "cdp")]
async fn fetch_in_tab(
    ws_url: &str,
    url: &Url,
    guard: crate::http::DerivedGuard,
) -> Result<RawHtml, FetchError> {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::Value;
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let enforce = guard == crate::http::DerivedGuard::Enforce;

    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(10), connect_async(ws_url))
        .await
        .map_err(|_| FetchError::DelegationFailed("CDP WebSocket connect timed out".into()))?
        .map_err(|e| {
            FetchError::DelegationFailed(format!("CDP WebSocket connect failed: {}", e))
        })?;

    ws.send(Message::Text(
        cdp_command(1, "Page.enable", serde_json::json!({})).into(),
    ))
    .await
    .map_err(|e| FetchError::DelegationFailed(format!("CDP Page.enable failed: {}", e)))?;

    // リクエスト送信直前の傍受を有効にする。`guard` が Allow でもスキーム検査（file: 等）は行う。
    // 内部アドレスの遮断は `gate.enforce` に従う。
    // URL パターンは傍受が使えない場合の控え（多層防御）
    let mut gate = RequestGate::new(enforce);
    {
        ws.send(Message::Text(
            cdp_command(
                12,
                "Fetch.enable",
                serde_json::json!({
                    "patterns": [{ "urlPattern": "*://*/*", "requestStage": "Request" }]
                }),
            )
            .into(),
        ))
        .await
        .map_err(|e| FetchError::DelegationFailed(format!("CDP Fetch.enable failed: {}", e)))?;
    }
    if enforce {
        for (id, method, params) in [
            (10, "Network.enable", serde_json::json!({})),
            (
                11,
                "Network.setBlockedURLs",
                serde_json::json!({ "urls": private_url_patterns() }),
            ),
        ] {
            ws.send(Message::Text(cdp_command(id, method, params).into()))
                .await
                .map_err(|e| {
                    FetchError::DelegationFailed(format!("CDP {} failed: {}", method, e))
                })?;
        }
    }

    ws.send(Message::Text(
        cdp_command(
            2,
            "Page.navigate",
            serde_json::json!({ "url": url.as_str() }),
        )
        .into(),
    ))
    .await
    .map_err(|e| FetchError::DelegationFailed(format!("CDP navigate failed: {}", e)))?;

    // Page.navigate の応答（id=2）と loadEventFired の両方を待つ。
    // 接続拒否・DNS 失敗などは応答の errorText でしか分からず、見落とすと
    // Chrome のエラーページの HTML を成功として返してしまう
    let mut navigated = false;
    let mut loaded = false;
    let wait = tokio::time::timeout(LOAD_WAIT, async {
        // `while let` はスクルータの一時値がループ本体の終わりまで残り、本体で `ws` を
        // 再び可変借用できないため、`loop` + `let ... else` で毎回借用を切る
        loop {
            let Some(msg) = ws.next().await else {
                break;
            };
            let Ok(Message::Text(text)) = msg else {
                continue;
            };
            let Ok(v): Result<Value, _> = serde_json::from_str(&text) else {
                continue;
            };
            if v["id"].as_u64() == Some(2) {
                if let Some(err) = navigate_error(&v) {
                    return Err(FetchError::DelegationFailed(format!(
                        "CDP navigate to {} failed: {}",
                        url, err
                    )));
                }
                navigated = true;
            } else if v["method"].as_str() == Some("Page.loadEventFired") {
                loaded = true;
            } else if v["method"].as_str() == Some("Fetch.requestPaused") {
                settle_paused_request(&mut ws, &mut gate, &v).await?;
            }
            if navigated && loaded {
                break;
            }
        }
        Ok(())
    })
    .await;
    if let Ok(Err(e)) = wait {
        return Err(e);
    }
    if !navigated {
        return Err(FetchError::DelegationFailed(
            "CDP: no response to Page.navigate within timeout".into(),
        ));
    }
    if loaded {
        wait_for_late_rendering(&mut ws, &mut gate, POST_LOAD_DELAY).await?;
    } else {
        // LOAD_WAIT を使い切っているので、これ以上は待たずに今の DOM を読む
        tracing::warn!("CDP: page load event not received within timeout");
    }

    // HTML と最終 URL を 1 回の評価でまとめて取る。
    // リダイレクトや JS による遷移後の URL を RawHtml.url にしないと相対リンクの解決がずれる。
    // 本文は UTF-8 のバイト数で先に測り、上限超過なら HTML を返さずフラグだけ返す
    // （巨大 DOM を WebSocket で運ぼうとしてメモリを使い切らないため）
    let size_limit = crate::http::DEFAULT_MAX_BODY_BYTES;
    let expression = format!(
        "(function() {{ const html = document.documentElement.outerHTML; \
         const size = new TextEncoder().encode(html).length; \
         return size > {size_limit} ? {{ tooLarge: true, url: location.href }} \
         : {{ html: html, url: location.href }}; }})()"
    );
    ws.send(Message::Text(
        cdp_command(
            3,
            "Runtime.evaluate",
            serde_json::json!({ "expression": expression, "returnByValue": true }),
        )
        .into(),
    ))
    .await
    .map_err(|e| FetchError::DelegationFailed(format!("CDP evaluate send failed: {}", e)))?;

    let value = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = ws.next().await?;
            let Ok(Message::Text(text)) = msg else {
                continue;
            };
            let Ok(v): Result<Value, _> = serde_json::from_str(&text) else {
                continue;
            };
            if v["id"].as_u64() == Some(3) {
                return Some(v["result"]["result"]["value"].clone());
            }
            // 読み込み後の XHR 等で新たに発生した要求も、ここで検査して中断する
            if v["method"].as_str() == Some("Fetch.requestPaused")
                && settle_paused_request(&mut ws, &mut gate, &v).await.is_err()
            {
                return None;
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| FetchError::DelegationFailed("CDP: failed to get page HTML".into()))?;

    if value["tooLarge"].as_bool() == Some(true) {
        let _ = ws.close(None).await;
        return Err(FetchError::BodyTooLarge { limit: size_limit });
    }

    let html = value["html"]
        .as_str()
        .ok_or_else(|| FetchError::DelegationFailed("CDP: failed to get page HTML".into()))?
        .to_owned();
    // JS 側の判定をすり抜けた場合の保険（UTF-8 バイト数でもう一度測る）
    if html.len() > size_limit {
        let _ = ws.close(None).await;
        return Err(FetchError::BodyTooLarge { limit: size_limit });
    }
    let final_url = value["url"]
        .as_str()
        .and_then(|s| Url::parse(s).ok())
        .unwrap_or_else(|| url.clone());

    // JS 遷移後の最終 URL も検査する。悪性 SPA が location を内部 URL に変えた場合、
    // ここで落とさないとその HTML を取得結果として返してしまう
    if enforce {
        if let Err(reason) = crate::net_guard::check_target(&final_url, true).await {
            let _ = ws.close(None).await;
            return Err(FetchError::Blocked {
                url: final_url,
                reason,
            });
        }
    }

    let _ = ws.close(None).await;

    Ok(RawHtml {
        bytes: html.into_bytes(),
        url: final_url,
        content_type: "text/html; charset=utf-8".to_owned(),
        status: 200,
    })
}

/// Page.navigate の応答からエラー内容を取り出す。
/// CDP プロトコルエラー（`error`）とナビゲーション失敗（`result.errorText`）の両方を見る。
#[cfg(feature = "cdp")]
fn navigate_error(resp: &serde_json::Value) -> Option<String> {
    if let Some(msg) = resp["error"]["message"].as_str() {
        return Some(msg.to_owned());
    }
    resp["result"]["errorText"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
}

/// CDP コマンドの JSON-RPC メッセージ文字列を組み立てる
#[cfg(feature = "cdp")]
fn cdp_command(id: u64, method: &str, params: serde_json::Value) -> String {
    serde_json::json!({
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string()
}

/// CDP feature が無効な場合は常にエラーを返す
#[cfg(not(feature = "cdp"))]
pub async fn fetch_via_cdp(
    _port: u16,
    _url: &Url,
    _guard: crate::http::DerivedGuard,
) -> Result<RawHtml, FetchError> {
    Err(FetchError::DelegationFailed(
        "CDP support not compiled in (build with --features cdp)".into(),
    ))
}

#[cfg(all(test, feature = "cdp"))]
mod tests {
    use super::*;

    #[test]
    fn navigate_error_detects_error_text_and_protocol_error() {
        let failed = serde_json::json!({
            "id": 2,
            "result": { "frameId": "F", "errorText": "net::ERR_CONNECTION_REFUSED" }
        });
        assert_eq!(
            navigate_error(&failed).as_deref(),
            Some("net::ERR_CONNECTION_REFUSED")
        );
        let protocol = serde_json::json!({ "id": 2, "error": { "code": -32000, "message": "Cannot navigate to invalid URL" } });
        assert!(navigate_error(&protocol).is_some());
        let ok = serde_json::json!({ "id": 2, "result": { "frameId": "F", "loaderId": "L" } });
        assert_eq!(navigate_error(&ok), None);
    }

    /// 9222 番を握った別プロセスが返す任意の WebSocket URL へ接続しない
    #[test]
    fn check_debugger_ws_url_only_allows_the_local_cdp_port() {
        for ok in [
            "ws://localhost:9222/devtools/page/ABC",
            "ws://127.0.0.1:9222/devtools/page/ABC",
            "ws://[::1]:9222/devtools/page/ABC",
            "wss://localhost:9222/devtools/page/ABC",
        ] {
            assert!(check_debugger_ws_url(ok, 9222).is_ok(), "{ok}");
        }
        // スキーム既定ポート（ws=80）は URL 上で省略される。実効ポートで比較していることを確認する
        assert!(check_debugger_ws_url("ws://localhost/devtools/page/ABC", 80).is_ok());
        assert!(check_debugger_ws_url("ws://localhost:80/devtools/page/ABC", 80).is_ok());
        for bad in [
            // 別ホスト（ローカル SSRF）
            "ws://169.254.169.254:9222/x",
            "ws://127.0.0.1:2375/x",
            "ws://example.com:9222/x",
            // ポート違い
            "ws://127.0.0.1:9333/x",
            "ws://127.0.0.1/x",
            // スキーム違い・不正
            "http://127.0.0.1:9222/x",
            "file:///tmp/sock",
            "not a url",
        ] {
            assert!(check_debugger_ws_url(bad, 9222).is_err(), "{bad}");
        }
    }

    /// 傍受の判定: スキームは常に、内部宛ては Enforce のときだけ止める。
    /// DNS 依存のテストを避けるため IP リテラルのホストだけを使う
    #[tokio::test]
    async fn request_gate_blocks_schemes_and_private_literals_when_enforcing() {
        let mut allow = RequestGate::new(false);
        assert!(allow.should_block("file:///etc/passwd").await);
        assert!(!allow.should_block("http://127.0.0.1:3000/").await);
        assert!(!allow.should_block("https://8.8.8.8/").await);
        assert!(!allow.should_block("data:text/plain,hi").await);

        let mut enforce = RequestGate::new(true);
        assert!(
            enforce
                .should_block("http://127.0.0.1:2375/v1.24/containers/json")
                .await
        );
        assert!(
            enforce
                .should_block("http://169.254.169.254/latest/meta-data/")
                .await
        );
        assert!(enforce.should_block("http://[::ffff:127.0.0.1]/").await);
        assert!(enforce.should_block("http://localhost:8080/").await);
        assert!(!enforce.should_block("https://8.8.8.8/").await);
        assert!(!enforce.should_block("data:image/png;base64,AAAA").await);
        assert!(enforce.should_block("garbage").await);
    }

    /// load 後の待ち時間に届いた要求が、検査を経て継続・中断されること。
    /// 応答を返さないと、ブラウザ側の fetch が止まったまま待ち時間だけが過ぎる
    #[tokio::test]
    async fn late_requests_are_settled_while_waiting_for_rendering() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{protocol::Role, Message};
        use tokio_tungstenite::WebSocketStream;

        let (client_io, chrome_io) = tokio::io::duplex(64 * 1024);
        let mut client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut chrome = WebSocketStream::from_raw_socket(chrome_io, Role::Server, None).await;

        // load の少し後に、公開アドレスと内部アドレスへの要求を 1 件ずつ出すページを模す
        let page = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut replies = Vec::new();
            for (id, url) in [
                ("public", "https://8.8.8.8/api"),
                ("private", "http://169.254.169.254/latest/"),
            ] {
                let event = serde_json::json!({
                    "method": "Fetch.requestPaused",
                    "params": { "requestId": id, "request": { "url": url } }
                });
                chrome
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
                let reply = chrome.next().await.unwrap().unwrap();
                let reply: serde_json::Value =
                    serde_json::from_str(reply.to_text().unwrap()).unwrap();
                replies.push((
                    reply["params"]["requestId"].as_str().unwrap().to_owned(),
                    reply["method"].as_str().unwrap().to_owned(),
                ));
            }
            // 接続を保ち、切断ではなく期限で待ちが終わることも確かめる
            (replies, chrome)
        });

        let delay = Duration::from_millis(500);
        let started = std::time::Instant::now();
        wait_for_late_rendering(&mut client, &mut RequestGate::new(true), delay)
            .await
            .unwrap();
        assert!(started.elapsed() >= delay);

        let (replies, _chrome) = tokio::time::timeout(Duration::from_secs(5), page)
            .await
            .expect("要求に応答が返っていません")
            .unwrap();
        assert_eq!(
            replies,
            [
                ("public".to_owned(), "Fetch.continueRequest".to_owned()),
                ("private".to_owned(), "Fetch.failRequest".to_owned()),
            ]
        );
    }
}

/// 内部ネットワークを指す URL パターン（`Network.setBlockedURLs` 用）。
///
/// ここで作るのはホスト名・IP 表記の一致だけで、DNS 解決を経た内部アドレスは捕まらない。
/// リクエスト送信直前の傍受（`RequestGate` / `Fetch.enable`）を主とし、これは傍受が使えない
/// 場合の控え（多層防御）として扱う。名前解決を含む検査は事前検査（`net_guard::check_target`）
/// と最終 URL の再検査、および傍受時点の検査が担う。
#[cfg_attr(not(feature = "cdp"), allow(dead_code))]
pub(crate) fn private_url_patterns() -> Vec<String> {
    let mut patterns: Vec<String> = [
        "*://localhost/*",
        "*://127.*/*",
        "*://0.*/*",
        "*://[::1]/*",
        "*://169.254.*/*",
        "*://10.*/*",
        "*://192.168.*/*",
        "*://100.64.*/*",
        "*://*.localhost/*",
        "*://localhost./*",
    ]
    .iter()
    .map(|p| (*p).to_owned())
    .collect();
    // 172.16.0.0/12
    for second in 16..=31 {
        patterns.push(format!("*://172.{second}.*/*"));
    }
    patterns
}

#[cfg(test)]
mod url_pattern_tests {
    use super::*;

    #[test]
    fn private_patterns_cover_rfc1918_and_loopback() {
        let patterns = private_url_patterns();
        for expected in [
            "*://localhost/*",
            "*://127.*/*",
            "*://[::1]/*",
            "*://10.*/*",
            "*://192.168.*/*",
            "*://169.254.*/*",
            "*://172.16.*/*",
            "*://172.31.*/*",
        ] {
            assert!(patterns.iter().any(|p| p == expected), "missing {expected}");
        }
        assert!(!patterns.iter().any(|p| p == "*://172.32.*/*"));
    }
}
