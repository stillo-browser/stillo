/**
 * stillo Playwright daemon の宛先検査（純粋関数）。
 *
 * playwright 本体に依存しないので、`node --test` で単体検証できる。
 * 判定規則は crates/fetcher/src/net_guard.rs の `is_blocked_ip` に合わせている。
 * 食い違いを防ぐため、両方のテストが crates/fetcher/tests/fixtures/ip_guard_cases.json を読む。
 *
 * ここで扱えるのはリテラルのホスト（IP 表記・localhost）だけで、名前解決の結果は見られない。
 * ホスト名を使った DNS リバインディングは stillo 側の事前・事後検査（net_guard::check_target）と
 * 併せて多層防御として扱う。
 */

'use strict';

const net = require('net');

/** デーモンが受け付ける 1 リクエスト（1 行）の最大サイズ。改行なしの巨大入力でメモリを使い切らせない */
const MAX_REQUEST_CHARS = 1024 * 1024;

/**
 * 依頼された URL を検証する。
 *
 * `file:` / `data:` / `chrome:` 等は page.goto でローカルファイルや内部ページを読めてしまうため、
 * 内部アドレス遮断の有無によらず http(s) 以外は常に拒否する。
 *
 * @param {unknown} value リクエストの url フィールド
 * @returns {{ok: true, url: URL} | {ok: false, error: string}}
 */
function parseTargetUrl(value) {
  if (typeof value !== 'string' || value.length === 0) {
    return { ok: false, error: 'missing url field' };
  }
  let url;
  try {
    url = new URL(value);
  } catch {
    return { ok: false, error: 'invalid url' };
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    return { ok: false, error: `unsupported scheme: ${url.protocol.replace(/:$/, '')}` };
  }
  return { ok: true, url };
}

function isBlockedIPv4(o) {
  const [a, b, c] = o;
  return (
    a === 0 || // 0.0.0.0/8
    a === 10 ||
    a === 127 ||
    (a === 100 && b >= 64 && b <= 127) || // CGNAT
    (a === 169 && b === 254) || // リンクローカル（クラウドのメタデータ）
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 0 && c === 0) ||
    (a === 192 && b === 168) ||
    (a === 198 && (b === 18 || b === 19)) || // ベンチマーク用
    a >= 224 // マルチキャスト・予約
  );
}

/** IPv6 を 8 個の 16bit 値に展開する。末尾の dotted-quad（::ffff:1.2.3.4）も扱う */
function ipv6Groups(host) {
  const dotted = host.match(/^(.*:)(\d+\.\d+\.\d+\.\d+)$/);
  if (dotted) {
    const o = dotted[2].split('.').map(Number);
    host = `${dotted[1]}${((o[0] << 8) | o[1]).toString(16)}:${((o[2] << 8) | o[3]).toString(16)}`;
  }
  const [head, tail] = host.split('::');
  const h = head ? head.split(':') : [];
  const t = tail === undefined ? [] : tail ? tail.split(':') : [];
  const fill = tail === undefined ? 0 : 8 - h.length - t.length;
  return [...h, ...Array(fill).fill('0'), ...t].map((g) => parseInt(g, 16));
}

function isBlockedIPv6(host) {
  const g = ipv6Groups(host);
  if (g.length !== 8 || g.some(Number.isNaN)) return true; // 解釈できないものは安全側に倒す
  if (g.every((x) => x === 0)) return true; // ::
  if (g.slice(0, 7).every((x) => x === 0) && g[7] === 1) return true; // ::1
  const embedded = [g[6] >> 8, g[6] & 0xff, g[7] >> 8, g[7] & 0xff];
  // ::ffff:a.b.c.d（IPv4-mapped）と ::a.b.c.d（IPv4-compatible）
  if (g.slice(0, 5).every((x) => x === 0) && (g[5] === 0xffff || g[5] === 0)) {
    return isBlockedIPv4(embedded);
  }
  // 64:ff9b::/96（NAT64）
  if (g[0] === 0x64 && g[1] === 0xff9b && g.slice(2, 6).every((x) => x === 0)) {
    return isBlockedIPv4(embedded);
  }
  // 64:ff9b:1::/48（ローカル用 NAT64、RFC 8215）。埋め込み位置が運用ごとに違うため範囲ごと拒否する
  if (g[0] === 0x64 && g[1] === 0xff9b && g[2] === 1) return true;
  // 2002::/16（6to4）。埋め込まれた IPv4 が g[1], g[2]
  if (g[0] === 0x2002) {
    return isBlockedIPv4([g[1] >> 8, g[1] & 0xff, g[2] >> 8, g[2] & 0xff]);
  }
  return (
    (g[0] & 0xffc0) === 0xfe80 || // fe80::/10
    (g[0] & 0xfe00) === 0xfc00 || // fc00::/7
    (g[0] & 0xff00) === 0xff00 // ff00::/8
  );
}

/**
 * リテラルのホスト名が内部ネットワーク宛てか判定する。
 * WHATWG URL は 2130706433 や 0x7f.1 のような表記を 127.0.0.1 に正規化するため、
 * `URL#hostname` を渡せばそれらの抜け道も同じ判定になる。
 *
 * @param {string} rawHost `URL#hostname`
 */
function isBlockedHost(rawHost) {
  let host = rawHost.toLowerCase();
  if (host.startsWith('[') && host.endsWith(']')) host = host.slice(1, -1);
  if (host.endsWith('.')) host = host.slice(0, -1);
  if (host === 'localhost' || host.endsWith('.localhost')) return true;
  const family = net.isIP(host);
  if (family === 4) return isBlockedIPv4(host.split('.').map(Number));
  if (family === 6) return isBlockedIPv6(host);
  return false;
}

/**
 * 解決済み IP の一覧に内部アドレスが 1 つでも含まれるか。
 *
 * `shouldAbortRequest` はリテラルのホストしか判定できないため、ホスト名が内部 IP に解決される
 * ケース（DNS リバインディングや社内ドメイン）は、呼び出し側が解決結果をこれに渡して判定する。
 *
 * @param {string[]} addresses
 */
function anyBlockedAddress(addresses) {
  return addresses.some((address) => isBlockedHost(String(address)));
}

/**
 * ブラウザが発行するリクエスト（ナビゲーション・サブリソース）を中断すべきか。
 * `blockPrivate` が false のときもスキームの検査は行う。
 *
 * @param {string} requestUrl
 * @param {boolean} blockPrivate
 */
function shouldAbortRequest(requestUrl, blockPrivate) {
  let url;
  try {
    url = new URL(requestUrl);
  } catch {
    return true;
  }
  // ページが読み込む data: / blob: は外部通信を伴わないので通す。それ以外の非 http(s) は止める
  if (url.protocol === 'data:' || url.protocol === 'blob:' || url.protocol === 'about:') {
    return false;
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return true;
  return blockPrivate && isBlockedHost(url.hostname);
}

/**
 * ナビゲーションのリダイレクト連鎖に、中断すべき URL が含まれるか。
 *
 * `route` のハンドラはリダイレクトの初回 URL しか渡さないことがあるため、公開 URL から
 * 内部アドレスへ 302 するケースは route だけでは止められない。取得後に連鎖を辿って確認する。
 *
 * request は Playwright の Request 互換（`url()` と `redirectedFrom()` を持つ）を想定する。
 *
 * @param {{url: () => string, redirectedFrom: () => any} | null} request
 * @param {boolean} blockPrivate
 */
function redirectChainIsBlocked(request, blockPrivate) {
  let req = request;
  // 壊れた実装で連鎖が循環しても止まるよう回数に上限を置く
  for (let depth = 0; req && depth < 20; depth += 1) {
    if (shouldAbortRequest(req.url(), blockPrivate)) {
      return true;
    }
    req = req.redirectedFrom();
  }
  return false;
}

module.exports = {
  MAX_REQUEST_CHARS,
  parseTargetUrl,
  isBlockedHost,
  anyBlockedAddress,
  shouldAbortRequest,
  redirectChainIsBlocked,
};
