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
const fs = require('fs');
const path = require('path');
const { chromium } = require('playwright');
const { MAX_REQUEST_CHARS, parseTargetUrl, shouldAbortRequest } = require('./url_guard');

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

async function handleRequest(browser, socket, line) {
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

  const page = await browser.newPage();
  try {
    // ホスト名の名前解決まではここで見られないため、リテラルの内部アドレスだけを止める。
    // 名前解決を含む検査は stillo 側（取得前後）が担い、これは多層防御の一層
    await page.route('**/*', (route) => {
      if (shouldAbortRequest(route.request().url(), blockPrivate)) {
        return route.abort('blockedbyclient');
      }
      return route.continue();
    });
    // networkidle はバックグラウンドポーリングが続くサイト（Qiita 等）で
    // 永遠に到達しないため、load + 固定遅延を基本戦略とする。
    const response = await page.goto(target.url.href, {
      waitUntil: 'load',
      timeout: NAVIGATION_TIMEOUT_MS,
    });
    await page.waitForTimeout(POST_LOAD_DELAY_MS);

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
    await page.close();
  }
}

async function main() {
  removeStaleSocket();

  const browser = await chromium.launch({ headless: true });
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
          handleRequest(browser, socket, line).catch((e) => {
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
