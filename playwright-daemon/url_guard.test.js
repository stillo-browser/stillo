'use strict';

// 実行: cd playwright-daemon && node --test
const test = require('node:test');
const assert = require('node:assert/strict');
const {
  parseTargetUrl,
  isBlockedHost,
  anyBlockedAddress,
  shouldAbortRequest,
  redirectChainIsBlocked,
} = require('./url_guard');

test('parseTargetUrl は http(s) 以外のスキームを拒否する', () => {
  for (const bad of ['file:///etc/passwd', 'chrome://settings', 'javascript:alert(1)', 'ftp://x/']) {
    const r = parseTargetUrl(bad);
    assert.equal(r.ok, false, bad);
  }
  assert.equal(parseTargetUrl('https://example.com/a?b=1').ok, true);
  assert.equal(parseTargetUrl('http://127.0.0.1:3000/').ok, true); // 内部アドレスの遮断は別軸
});

test('parseTargetUrl は欠落・非文字列・不正 URL を拒否する', () => {
  for (const bad of [undefined, null, 42, '', 'not a url', {}]) {
    assert.equal(parseTargetUrl(bad).ok, false, String(bad));
  }
});

test('isBlockedHost は内部アドレスを判定する', () => {
  const blocked = [
    'localhost', 'LOCALHOST', 'foo.localhost', 'localhost.',
    '127.0.0.1', '127.255.0.1', '0.0.0.0', '0.1.2.3', '10.0.0.1',
    '172.16.0.1', '172.31.255.255', '192.168.1.1', '169.254.169.254',
    '100.64.0.1', '100.127.255.255', '192.0.0.8', '198.18.0.1', '224.0.0.1', '255.255.255.255',
    '[::1]', '[::]', '[fe80::1]', '[fd00::1]', '[fc00::1]', '[ff02::1]',
    '[::ffff:7f00:1]', '[::ffff:a00:1]', '[64:ff9b::7f00:1]', '[2002:7f00:1::]',
  ];
  for (const host of blocked) assert.equal(isBlockedHost(host), true, host);
});

test('isBlockedHost は公開アドレスとホスト名を通す', () => {
  const open = [
    'example.com', '8.8.8.8', '1.1.1.1', '172.15.0.1', '172.32.0.1', '100.63.0.1', '100.128.0.1',
    '198.17.0.1', '198.20.0.1', '192.0.1.1', '223.255.255.255',
    '[2606:4700:4700::1111]', '[::ffff:808:808]', '[64:ff9b::808:808]',
  ];
  for (const host of open) assert.equal(isBlockedHost(host), false, host);
});

test('URL の正規化後の IP 表記（10進・16進・8進）も内部アドレスとして判定される', () => {
  for (const raw of ['http://2130706433/', 'http://0x7f000001/', 'http://017700000001/', 'http://127.1/']) {
    const { hostname } = new URL(raw);
    assert.equal(hostname, '127.0.0.1', raw);
    assert.equal(isBlockedHost(hostname), true, raw);
  }
  assert.equal(isBlockedHost(new URL('http://[::ffff:127.0.0.1]/').hostname), true);
});

test('shouldAbortRequest は blockPrivate=false でも非 http(s) を止める', () => {
  assert.equal(shouldAbortRequest('file:///etc/passwd', false), true);
  assert.equal(shouldAbortRequest('ftp://example.com/', false), true);
  assert.equal(shouldAbortRequest('http://127.0.0.1/', false), false);
  assert.equal(shouldAbortRequest('https://example.com/', false), false);
  assert.equal(shouldAbortRequest('garbage', false), true);
});

test('shouldAbortRequest は blockPrivate=true で内部宛てを止め、data: は通す', () => {
  assert.equal(shouldAbortRequest('http://169.254.169.254/latest/', true), true);
  assert.equal(shouldAbortRequest('http://localhost:8080/', true), true);
  assert.equal(shouldAbortRequest('https://example.com/x', true), false);
  assert.equal(shouldAbortRequest('data:text/plain,hi', true), false);
  assert.equal(shouldAbortRequest('blob:https://example.com/uuid', true), false);
});

test('anyBlockedAddress は解決結果に内部アドレスが含まれるか判定する', () => {
  assert.equal(anyBlockedAddress(['8.8.8.8', '1.1.1.1']), false);
  assert.equal(anyBlockedAddress(['8.8.8.8', '127.0.0.1']), true);
  assert.equal(anyBlockedAddress(['::1']), true);
  assert.equal(anyBlockedAddress(['2606:4700:4700::1111']), false);
  assert.equal(anyBlockedAddress([]), false);
});

test('redirectChainIsBlocked はリダイレクト連鎖の内部アドレスを検出する', () => {
  const chain = (urls) => {
    // Playwright の Request 互換: url() と redirectedFrom() を持つ
    const build = (i) => (i >= urls.length ? null : { url: () => urls[i], redirectedFrom: () => build(i + 1) });
    return build(0);
  };
  assert.equal(redirectChainIsBlocked(chain(['https://example.com/', 'http://127.0.0.1:2375/']), true), true);
  assert.equal(redirectChainIsBlocked(chain(['https://example.com/', 'https://example.com/x']), true), false);
  // blockPrivate=false では内部アドレスでも止めない（ローカル開発サーバー用途）
  assert.equal(redirectChainIsBlocked(chain(['http://127.0.0.1:3000/']), false), false);
  assert.equal(redirectChainIsBlocked(null, true), false);
  // 循環しても止まる
  const looping = { url: () => 'https://example.com/', redirectedFrom() { return looping; } };
  assert.equal(redirectChainIsBlocked(looping, false), false);
});
