use crate::http::{DerivedGuard, DEFAULT_MAX_BODY_BYTES};
use crate::net_guard;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use stillo_core::document::{FetchError, RawHtml};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use url::Url;

/// デーモン（playwright-daemon/daemon.js）と共有するソケットファイル名
pub const SOCKET_FILE_NAME: &str = "stillo-playwright.sock";

/// Playwright デーモンのソケットパス候補を優先順に返す（存在確認はしない）。
///
/// daemon.js と同じ規則: `STILLO_PLAYWRIGHT_SOCK` > `$XDG_RUNTIME_DIR` > `/tmp`。
/// `$XDG_RUNTIME_DIR` は所有者のみアクセス可能なディレクトリなので /tmp より優先する。
pub fn socket_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(p) = std::env::var_os("STILLO_PLAYWRIGHT_SOCK").filter(|p| !p.is_empty()) {
        candidates.push(PathBuf::from(p));
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|p| !p.is_empty()) {
        candidates.push(PathBuf::from(dir).join(SOCKET_FILE_NAME));
    }
    candidates.push(PathBuf::from("/tmp").join(SOCKET_FILE_NAME));
    candidates
}

/// 自ユーザーが所有する Playwright デーモンのソケットを探す。
///
/// /tmp は誰でもファイルを作れるため、存在するだけで信頼すると他ユーザーが
/// 偽デーモンを立てて任意の HTML を返せてしまう。所有者 uid が自プロセスと一致するものだけ使う。
pub fn discover_socket() -> Option<PathBuf> {
    let uid = current_uid()?;
    trusted_socket(&socket_candidates(), uid)
}

fn trusted_socket(candidates: &[PathBuf], uid: u32) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.uid() == uid))
        .cloned()
}

/// 自プロセスの実効 uid を返す。
///
/// libc を直接依存に加えないため、Linux では実効 uid で所有される /proc/self の所有者を使う。
/// /proc が無い環境（macOS 等）では $HOME の所有者で代用する。
fn current_uid() -> Option<u32> {
    if let Ok(m) = std::fs::metadata("/proc/self") {
        return Some(m.uid());
    }
    let home = std::env::var_os("HOME")?;
    std::fs::metadata(home).ok().map(|m| m.uid())
}

/// Playwright デーモン（`playwright-daemon/daemon.js`）経由でSPAのHTMLを取得する。
///
/// プロトコル（JSON-lines, Unix socket）:
///   request : `{"url":"https://...","block_private":true}\n`
///   response: `{"html":"...","url":"https://...","status":200}\n`
///             `{"error":"..."}\n`（失敗時）
///
/// デーモン側も http(s) 以外を拒否し、`block_private` が true なら、リテラルのホスト、
/// 名前解決結果、ナビゲーションのリダイレクト連鎖を送信直前/取得後に検査して中断する。
/// ただし、公開ホストから内部へ 302 する**サブリソース**のリダイレクトは、Playwright の route が
/// 初回 URL しか渡さないため残存する。
///
/// こちら側の検査: スキームは `guard` によらず常に http(s) に限る（`file:` 等でローカルファイルを
/// 読ませない）。`Enforce` のときは送信前に DNS 解決まで含めて宛先を検査し、JS 遷移やリダイレクトで
/// 内部へ飛ばされた場合に備えて、受け取った最終 URL も再検査して内部ページの本文を返さない。
/// 検査と実際の接続の間に DNS が入れ替わるリバインディングは完全には塞げない。
pub async fn fetch_via_playwright(
    socket_path: &Path,
    url: &Url,
    guard: DerivedGuard,
) -> Result<RawHtml, FetchError> {
    let enforce = guard == DerivedGuard::Enforce;
    net_guard::check_target(url, enforce)
        .await
        .map_err(|reason| FetchError::Blocked {
            url: url.clone(),
            reason,
        })?;
    let stream = UnixStream::connect(socket_path).await.map_err(|e| {
        FetchError::DelegationFailed(format!(
            "Playwright daemon not reachable at {}: {}",
            socket_path.display(),
            e
        ))
    })?;

    let (reader, mut writer) = tokio::io::split(stream);

    let req = format!(
        "{}\n",
        serde_json::json!({ "url": url.as_str(), "block_private": enforce })
    );
    writer.write_all(req.as_bytes()).await.map_err(|e| {
        FetchError::DelegationFailed(format!("Playwright socket write failed: {}", e))
    })?;

    let buf = tokio::time::timeout(
        tokio::time::Duration::from_secs(60),
        read_line_limited(BufReader::new(reader), DEFAULT_MAX_BODY_BYTES),
    )
    .await
    .map_err(|_| FetchError::DelegationFailed("Playwright response timed out".into()))??;

    let resp: serde_json::Value = serde_json::from_slice(&buf).map_err(|e| {
        FetchError::DelegationFailed(format!("Playwright response parse failed: {}", e))
    })?;

    if let Some(err) = resp["error"].as_str() {
        return Err(FetchError::DelegationFailed(format!("Playwright: {}", err)));
    }

    let html = resp["html"].as_str().ok_or_else(|| {
        FetchError::DelegationFailed("Playwright: response missing html field".into())
    })?;

    let final_url = resp["url"]
        .as_str()
        .and_then(|s| s.parse::<Url>().ok())
        .unwrap_or_else(|| url.clone());

    // 最終 URL がスキーム違反・内部アドレスなら本文を返さない。
    // 取得は済んでいるが、結果として呼び出し側（外部 LLM 等）へ渡さないことが目的
    net_guard::check_target(&final_url, enforce)
        .await
        .map_err(|reason| FetchError::Blocked {
            url: final_url.clone(),
            reason,
        })?;

    let status = resp["status"].as_u64().unwrap_or(200) as u16;

    Ok(RawHtml {
        bytes: html.as_bytes().to_vec(),
        url: final_url,
        content_type: "text/html; charset=utf-8".to_owned(),
        status,
    })
}

/// 改行までを最大 `limit` バイト読む。改行なしで上限を超えたら `BodyTooLarge`。
///
/// `read_line` は改行が来るまで際限なくバッファするため、デーモンが巨大な応答や
/// 改行のないデータを返すとメモリを使い切る。
async fn read_line_limited<R: tokio::io::AsyncBufRead + Unpin>(
    reader: R,
    limit: usize,
) -> Result<Vec<u8>, FetchError> {
    let mut buf = Vec::new();
    // 上限ちょうどの行と上限超過を区別するため 1 バイト余分に読む
    reader
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|e| {
            FetchError::DelegationFailed(format!("Playwright socket read failed: {}", e))
        })?;
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    if buf.len() > limit {
        return Err(FetchError::BodyTooLarge { limit });
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_line_limited_rejects_oversized_line() {
        let data = [b'a'; 100];
        let err = read_line_limited(&data[..], 10).await.unwrap_err();
        assert!(matches!(err, FetchError::BodyTooLarge { limit: 10 }));

        let ok = read_line_limited(&b"0123456789\nrest"[..], 10)
            .await
            .unwrap();
        assert_eq!(ok, b"0123456789");
    }

    #[test]
    fn socket_owned_by_other_user_is_not_trusted() {
        let dir = std::env::temp_dir().join(format!("stillo-pw-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SOCKET_FILE_NAME);
        std::fs::write(&path, b"").unwrap();
        let my_uid = current_uid().unwrap();
        let missing = dir.join("missing.sock");

        let candidates = [missing.clone(), path.clone()];
        assert_eq!(trusted_socket(&candidates, my_uid), Some(path.clone()));
        // 所有者 uid が一致しなければ存在していても使わない
        assert_eq!(trusted_socket(&candidates, my_uid.wrapping_add(1)), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn missing_socket() -> PathBuf {
        PathBuf::from("/nonexistent/stillo-test-never-created.sock")
    }

    #[tokio::test]
    async fn enforce_blocks_private_target_before_touching_the_socket() {
        // ソケットが存在しなくても Blocked になる = 接続より前に検査している
        for target in [
            "http://127.0.0.1:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
        ] {
            let url: Url = target.parse().unwrap();
            let err = fetch_via_playwright(&missing_socket(), &url, DerivedGuard::Enforce)
                .await
                .unwrap_err();
            assert!(
                matches!(err, FetchError::Blocked { .. }),
                "{target}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn non_http_scheme_is_blocked_even_when_guard_is_allow() {
        // デーモンは file: も page.goto できるため、スキームは guard によらず常に制限する
        for target in ["file:///etc/passwd", "ftp://example.com/x"] {
            let url: Url = target.parse().unwrap();
            let err = fetch_via_playwright(&missing_socket(), &url, DerivedGuard::Allow)
                .await
                .unwrap_err();
            assert!(
                matches!(err, FetchError::Blocked { .. }),
                "{target}: {err:?}"
            );
        }
    }

    /// 1 リクエストだけ受け付け、固定の 1 行を返す偽デーモンを Unix ソケットで起動する
    async fn fake_daemon(line: &'static str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "stillo-pw-fake-{}-{}",
            std::process::id(),
            line.len()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("pw.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(line.as_bytes()).await;
            }
        });
        (sock, dir)
    }

    #[tokio::test]
    async fn enforce_rejects_internal_final_url_reported_by_daemon() {
        // 公開 URL を依頼したが、デーモンが内部 URL に遷移した結果を返した場合は本文を渡さない
        let (sock, dir) = fake_daemon(
            "{\"html\":\"<p>secret admin</p>\",\"url\":\"http://127.0.0.1:2375/\",\"status\":200}\n",
        )
        .await;
        let url: Url = "http://8.8.8.8/".parse().unwrap();
        let err = fetch_via_playwright(&sock, &url, DerivedGuard::Enforce)
            .await
            .unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(err, FetchError::Blocked { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn allow_returns_daemon_result_for_private_final_url() {
        // 起点が非公開（ローカル開発サーバー等）のときは従来どおり通る
        let (sock, dir) = fake_daemon(
            "{\"html\":\"<p>ok</p>\",\"url\":\"http://127.0.0.1:3000/\",\"status\":200}\n",
        )
        .await;
        let url: Url = "http://127.0.0.1:3000/".parse().unwrap();
        let raw = fetch_via_playwright(&sock, &url, DerivedGuard::Allow)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(raw.status, 200);
        assert!(String::from_utf8_lossy(&raw.bytes).contains("ok"));
    }
}
