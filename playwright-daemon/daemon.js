/**
 * stillo Playwright daemon
 *
 * Unix ソケット上で JSON-lines プロトコルを話す。
 *   request : {"url": "https://...", "block_private": true}\n
 *   response: {"html": "...", "url": "...", "status": 200}\n
 *             {"error": "..."}\n  (失敗時)
 *
 * url は http(s) のみ受け付ける（file: 等でローカルファイルを読ませない）。
 * block_private が true のときは、内部ネットワーク宛て（localhost・プライベート IP・
 * クラウドのメタデータ等）のナビゲーション・サブリソースを中断する。stillo 側は起点が公開
 * アドレスの場合にこれを要求する。省略・false ならローカル開発サーバーも読める。
 *
 * ブラウザインスタンスは起動時に1つだけ作成し、リクエストごとに新しいページを開く。
 */

'use strict';

const net = require('net');
const dns = require('dns');
const fs = require('fs');
const path = require('path');
const { chromium } = require('playwright');
const {
  MAX_REQUEST_CHARS,
  parseTargetUrl,
  anyBlockedAddress,
  shouldAbortRequest,
  redirectChainIsBlocked,
} = require('./url_guard');

// stillo 側（crates/fetcher/src/spa/playwright.rs の socket_candidates）と同じ優先順位。
// $XDG_RUNTIME_DIR は所有者のみアクセス可能なため、誰でも書ける /tmp より優先する。
const SOCKET_PATH =
  process.env.STILLO_PLAYWRIGHT_SOCK ||
  (process.env.XDG_RUNTIME_DIR
    ? path.join(process.env.XDG_RUNTIME_DIR, 'stillo-playwright.sock')
    : '/tmp/stillo-playwright.sock');
const NAVIGATION_TIMEOUT_MS = 30_000;
// load 後にバックグラウンド JS の描画を待つ固定遅延（ms）
const POST_LOAD_DELAY_MS = 1_000;

// context 単位で登録する route の判定は「現在処理中のリクエスト」の設定に依存する。
// 同時に走ると互いの設定を上書きするため、リクエスト処理は直列化する（ローカル用途では十分）
let activeBlockPrivate = false;
let requestQueue = Promise.resolve();

function enqueueRequest(task) {
  const run = requestQueue.then(task, task);
  // 失敗してもキューを止めない
  requestQueue = run.then(
    () => undefined,
    () => undefined,
  );
  return run;
}

/// 内部アドレスへ解決されると分かったホスト。許可側は保存しない
/// （TTL 0 の DNS で後から内部へ切り替える攻撃をキャッシュ越しに通さないため）
const blockedHosts = new Set();

/**
 * ホスト名が内部アドレスへ解決されるか。リテラルのホストしか見ない `shouldAbortRequest` の穴を埋める。
 *
 * 解決に失敗したホストは接続もできないため、ここでは止めない（ページが壊れるのを避ける）。
 * 名前解決を含む top-level の検査は stillo 側も行う。
 */
async function hostResolvesToBlocked(host) {
  if (blockedHosts.has(host)) return true;
  try {
    const addrs = await dns.promises.lookup(host, { all: true, verbatim: true });
    if (anyBlockedAddress(addrs.map((a) => a.address))) {
      blockedHosts.add(host);
      return true;
    }
    return false;
  } catch {
    return false;
  }
}

/**
 * SPA がナビゲーション中に別パスへ離脱したかを判定する。
 *
 * 同 origin 内で先頭パスセグメントが変わった場合のみ「離脱」とみなす。
 * origin をまたぐ変化（http→https 等の正規リダイレクト）は除外する。
 *
 * 例:
 *   qiita.com/masakai/items/...  → qiita.com/embed-contents/mermaid  ✓ 離脱
 *   http://example.com/page      → https://example.com/page           ✗ 正規
 *   example.com/page             → example.com/page#section           ✗ 正規
 */
function isNavigatedAway(requestedUrl, actualUrl) {
  try {
    const req = new URL(requestedUrl);
    const act = new URL(actualUrl);
    if (req.origin !== act.origin) return false;
    const reqSeg = req.pathname.split('/').filter(Boolean)[0] ?? '';
    const actSeg = act.pathname.split('/').filter(Boolean)[0] ?? '';
    return reqSeg !== actSeg;
  } catch {
    return false;
  }
}

/**
 * 前回の異常終了で残ったソケットファイルを片付ける。
 *
 * STILLO_PLAYWRIGHT_SOCK に任意のパスを指定できるため、無条件に unlink すると
 * 通常ファイルを消してしまう。ソケット以外が居座っていたら起動を中止する。
 */
function removeStaleSocket() {
  let st;
  try {
    st = fs.lstatSync(SOCKET_PATH);
  } catch (e) {
    if (e.code === 'ENOENT') return;
    throw e;
  }
  if (!st.isSocket()) {
    throw new Error(`${SOCKET_PATH} exists and is not a socket; refusing to remove it`);
  }
  fs.unlinkSync(SOCKET_PATH);
}

async function handleRequest(context, socket, line) {
  let req;
  try {
    req = JSON.parse(line);
  } catch (e) {
    socket.write(JSON.stringify({ error: `invalid JSON: ${e.message}` }) + '\n');
    return;
  }

  // JSON としては正しい null / 数値 / 配列などで req.url が例外にならないようにする
  if (req === null || typeof req !== 'object' || Array.isArray(req)) {
    socket.write(JSON.stringify({ error: 'request must be a JSON object' }) + '\n');
    return;
  }
  const target = parseTargetUrl(req.url);
  if (!target.ok) {
    socket.write(JSON.stringify({ error: target.error }) + '\n');
    return;
  }
  const blockPrivate = req.block_private === true;
  activeBlockPrivate = blockPrivate;

  const page = await context.newPage();
  try {
    // route は context 単位で登録済み（popup で開かれたページの要求も同じ判定を通る）。
    // networkidle はバックグラウンドポーリングが続くサイト（Qiita 等）で
    // 永遠に到達しないため、load + 固定遅延を基本戦略とする。
    const response = await page.goto(target.url.href, {
      waitUntil: 'load',
      timeout: NAVIGATION_TIMEOUT_MS,
    });
    await page.waitForTimeout(POST_LOAD_DELAY_MS);

    // 公開 URL から内部アドレスへ 302 するケースは route が初回 URL しか見ないため、
    // 連鎖を辿って検出する（本文は返さない）
    if (
      blockPrivate &&
      redirectChainIsBlocked(response ? response.request() : null, blockPrivate)
    ) {
      socket.write(JSON.stringify({ error: 'blocked: redirect to a private address' }) + '\n');
      return;
    }

    // Mermaid embed 等、SPA が意図せず別パスへ遷移した場合は元 URL へ再ナビ。
    if (isNavigatedAway(req.url, page.url())) {
      console.log(`re-navigating: ${page.url()} → ${req.url}`);
      await page.goto(target.url.href, {
        waitUntil: 'load',
        timeout: Math.floor(NAVIGATION_TIMEOUT_MS / 2),
      });
      await page.waitForTimeout(POST_LOAD_DELAY_MS);
    }

    const html = await page.content();
    const finalUrl = page.url();
    const status = response ? response.status() : 200;

    socket.write(JSON.stringify({ html, url: finalUrl, status }) + '\n');
  } catch (e) {
    socket.write(JSON.stringify({ error: e.message }) + '\n');
  } finally {
    activeBlockPrivate = false;
    await page.close();
  }
}

async function main() {
  removeStaleSocket();

  const browser = await chromium.launch({ headless: true });
  // サービスワーカーは route の傍受を迂回してリクエストを発行できるため無効化する。
  // route は context 単位で登録し、window.open で開かれたページの要求も検査対象にする
  // （page 単位の登録は popup を覆わない）
  const context = await browser.newContext({ serviceWorkers: 'block' });
  await context.route('**/*', async (route) => {
    const requestUrl = route.request().url();
    if (shouldAbortRequest(requestUrl, activeBlockPrivate)) {
      return route.abort('blockedbyclient');
    }
    if (activeBlockPrivate) {
      const parsed = new URL(requestUrl);
      if (
        (parsed.protocol === 'http:' || parsed.protocol === 'https:') &&
        (await hostResolvesToBlocked(parsed.hostname))
      ) {
        return route.abort('blockedbyclient');
      }
    }
    return route.continue();
  });
  console.log('Browser launched');

  const server = net.createServer((socket) => {
    // 複数バイト文字がチャンク境界で壊れないよう StringDecoder に任せる
    socket.setEncoding('utf8');
    let buf = '';

    socket.on('data', (chunk) => {
      if (socket.destroyed) return;
      buf += chunk;

      // 改行がないまま巨大な入力を送り続けられるとメモリを使い切るため、上限で切断する
      if (buf.length > MAX_REQUEST_CHARS) {
        socket.write(JSON.stringify({ error: 'request too large' }) + '\n');
        socket.destroy();
        return;
      }

      // 改行ごとにリクエストを処理する（1接続1リクエスト想定）
      let nl;
      while ((nl = buf.indexOf('\n')) !== -1) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (line.length > 0) {
          enqueueRequest(() => handleRequest(context, socket, line)).catch((e) => {
            socket.write(JSON.stringify({ error: String(e) }) + '\n');
          });
        }
      }
    });

    socket.on('error', (e) => {
      console.error('socket error:', e.message);
    });
  });

  // ソケットファイルは作成時の umask で権限が決まる。listen 後に chmod するだけだと、その間に
  // 他ユーザーが接続できてしまうため、作成前に所有者のみのマスクにしておく
  const previousUmask = process.umask(0o177);
  server.listen(SOCKET_PATH, () => {
    process.umask(previousUmask);
    // 念のため明示的にも絞る（umask が効かない環境向け）
    fs.chmodSync(SOCKET_PATH, 0o600);
    console.log(`Playwright daemon listening on ${SOCKET_PATH}`);
    // 親プロセスへ起動完了を通知する（テスト用）
    if (process.send) process.send('ready');
  });

  process.on('SIGTERM', async () => {
    server.close();
    await browser.close();
    if (fs.existsSync(SOCKET_PATH)) fs.unlinkSync(SOCKET_PATH);
    process.exit(0);
  });

  process.on('SIGINT', async () => {
    server.close();
    await browser.close();
    if (fs.existsSync(SOCKET_PATH)) fs.unlinkSync(SOCKET_PATH);
    process.exit(0);
  });
}

main().catch((e) => {
  console.error('Failed to start daemon:', e);
  process.exit(1);
});
