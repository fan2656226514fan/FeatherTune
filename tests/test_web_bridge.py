#!/usr/bin/env python3
"""Isolated Linux/WSL regression tests for the root HTTP/UNIX and WebUI bridges.

Run: python3 tests/test_web_bridge.py
Optional: FEATHER_TEST_BIN=/path/to/binary FEATHER_TEST_NODE=/path/to/node
All generated binaries, fake nodes, configs and sockets live in a temporary directory.
"""
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import socket
import stat
import subprocess
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]


class WebBridgeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if os.name != 'posix' or not hasattr(socket, 'AF_UNIX'):
            raise unittest.SkipTest('Run daemon tests under Linux/WSL')
        cls.temp = tempfile.TemporaryDirectory(prefix='feather-web-')
        cls.addClassCleanup(cls.temp.cleanup)
        cls.base = Path(cls.temp.name)
        cls.data = cls.base / 'data'
        cls.fake = cls.base / 'fake'
        cls.data.mkdir()
        subprocess.run(['sh', str(ROOT / 'tests/mkfake.sh'), str(cls.fake)], check=True,
                       stdout=subprocess.DEVNULL)
        for name in ('config.ini', 'games.conf', 'rules.conf'):
            shutil.copyfile(ROOT / 'module/etc' / name, cls.data / name)
        fakebin = cls.base / 'bin'
        fakebin.mkdir()
        for name in ('pm', 'dumpsys', 'getprop'):
            script = fakebin / name
            script.write_text('#!/bin/sh\nexit 0\n'.replace('\\n', '\n'))
            script.chmod(0o755)
        cls.binary = Path(os.environ.get('FEATHER_TEST_BIN', cls.base / 'feather'))
        if not os.environ.get('FEATHER_TEST_BIN'):
            rustc = shutil.which('rustc') or str(Path.home() / '.cargo/bin/rustc')
            subprocess.run([rustc, '--edition', '2021', '-O', str(ROOT / 'rust/main.rs'),
                            '-o', str(cls.binary)], check=True)
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0))
            cls.port = listener.getsockname()[1]
        cls.env = dict(os.environ, FEATHER_DATA=str(cls.data),
                       FEATHER_CPU_ROOT=str(cls.fake / 'sys/devices/system/cpu'),
                       FEATHER_CGROUP_ROOT=str(cls.fake / 'sys/fs/cgroup'),
                       FEATHER_CPUCTL_ROOT=str(cls.fake / 'sys/fs/cgroup'),
                       FEATHER_SYS_ROOT=str(cls.fake / 'sys'),
                       FEATHER_PROC_ROOT=str(cls.fake / 'proc'),
                       FEATHER_HMBIRD_SYS=str(cls.fake / 'proc/sys/hmbird_II'),
                       FEATHER_WEBROOT=str(ROOT / 'module/webroot'),
                       FEATHER_HTTP_PORT=str(cls.port),
                       PATH=str(fakebin) + ':' + os.environ.get('PATH', ''))
        cls.process = None
        cls.addClassCleanup(cls.stop_daemon)
        cls.start_daemon()
        cls.token = (cls.data / 'webui.token').read_text().strip()

    @classmethod
    def start_daemon(cls):
        cls.process = subprocess.Popen([str(cls.binary), 'run'], env=cls.env,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if cls.process.poll() is not None:
                raise AssertionError('daemon exited during startup')
            try:
                if cls.request('/version')[0] == 200:
                    return
            except (OSError, http.client.HTTPException):
                pass
            time.sleep(0.05)
        raise AssertionError('daemon did not listen')

    @classmethod
    def stop_daemon(cls):
        if cls.process and cls.process.poll() is None:
            cls.process.terminate()
            try:
                cls.process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                cls.process.kill()
                cls.process.wait(timeout=3)

    @classmethod
    def request(cls, path, headers=None, method='GET'):
        conn = http.client.HTTPConnection('127.0.0.1', cls.port, timeout=8)
        try:
            conn.request(method, path, headers=headers or {})
            response = conn.getresponse()
            return response.status, dict(response.getheaders()), response.read().decode(errors='replace')
        finally:
            conn.close()

    @classmethod
    def raw_request(cls, request):
        with socket.create_connection(('127.0.0.1', cls.port), timeout=6) as conn:
            conn.sendall(request)
            chunks = []
            while True:
                data = conn.recv(65536)
                if not data:
                    return b''.join(chunks)
                chunks.append(data)

    def test_01_token_and_socket_are_private(self):
        self.assertRegex(self.token, r'^[0-9a-f]{64}$')
        for name in ('webui.token', 'control.sock'):
            self.assertEqual(stat.S_IMODE((self.data / name).stat().st_mode), 0o600, name)
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(5)
            conn.connect(str(self.data / 'control.sock'))
            conn.sendall(b'version\n')
            self.assertIn(b'v', conn.recv(1024))

    def test_02_readonly_and_static_remain_compatible(self):
        for path in ('/version', '/', '/app.js', '/style.css'):
            status, headers, body = self.request(path)
            self.assertEqual(status, 200, path)
            self.assertNotEqual(headers.get('Access-Control-Allow-Origin'), '*')
            self.assertEqual(headers.get('X-Frame-Options'), 'DENY', path)
            if path == '/':
                self.assertIn("frame-ancestors 'none'", headers.get('Content-Security-Policy', ''))
            self.assertNotIn(self.token, body)
        # v2.0：状态/日志/名单含前台应用等隐私，必须带令牌
        for path in ('/status', '/rules', '/games', '/log'):
            status, _, body = self.request(path)
            self.assertEqual(status, 403, path)
            status, _, body = self.request(path, {'X-Feather-Token': self.token})
            self.assertEqual(status, 200, path)
            self.assertNotIn(self.token, body)
        for path in ('/token', '/webui.token', '/data/adb/feather/webui.token'):
            status, _, body = self.request(path)
            self.assertNotEqual(status, 200)
            self.assertNotIn(self.token, body)

    def test_03_all_mutations_and_cache_routes_require_token(self):
        original = (self.data / 'config.ini').read_bytes()
        paths = ('/set?k=intensity&v=71', '/mode?m=battery', '/apply', '/restore',
                 '/games/add?p=com.test.denied', '/games/del?p=com.test.denied',
                 '/app?op=set&p=com.test.denied&m=daily', '/app?op=del&p=com.test.denied',
                 '/apps', '/labels', '/icon?p=com.test.denied',
                 '/icon?p=com.test.denied&r=force', '/charge?probe=1', '/doctor', '/adpf',
                 '/corealloc', '/corealloc/rules', '/corealloc/app?p=com.test.denied',
                 '/corealloc/presets', '/corealloc/preset?p=com.test.denied&id=ue_render',
                 '/corealloc/set?p=com.test.denied&s=perf', '/corealloc/add?r=com.test.denied%3Dperf',
                 '/corealloc/del?r=com.test.denied%3Dperf',
                 '/status', '/log', '/rules', '/games')
        for path in paths:
            for headers in ({}, {'X-Feather-Token': '0' * 64}):
                status, _, body = self.request(path, headers)
                self.assertEqual(status, 403, path)
                self.assertIn('err=unauthorized', body)
        self.assertEqual((self.data / 'config.ini').read_bytes(), original)
        self.assertFalse((self.data / 'icons/com.test.denied').exists())
        self.assertEqual(self.request('/mode?m=battery&token=' + self.token)[0], 403)

    def test_04_authenticated_mutations_work(self):
        headers = {'X-Feather-Token': self.token}
        status, _, body = self.request('/set?k=intensity&v=71', headers)
        self.assertEqual(status, 200)
        self.assertNotIn('err=', body)
        self.assertRegex((self.data / 'config.ini').read_text(), r'(?m)^intensity=71$')
        for path in ('/mode?m=battery', '/apply', '/games/add?p=com.test.allowed',
                     '/games/del?p=com.test.allowed', '/apps', '/labels', '/restore', '/doctor', '/adpf'):
            status, _, body = self.request(path, headers)
            self.assertEqual(status, 200, (path, body))
            self.assertNotIn('err=', body, path)
        # 缓存未命中：后台抠图（pending），绝不阻塞也绝不返回令牌
        status, _, body = self.request('/icon?p=com.test.noicon', headers)
        self.assertEqual(status, 404)
        self.assertRegex(body, r'err=(pending|no_icon)')
        self.assertNotIn(self.token, body)
        # 未知配置键、非法取值、非法包名必须被拒绝且不落盘
        before = (self.data / 'config.ini').read_text()
        for path in ('/set?k=evil_key&v=1', '/set?k=intensity&v=999', '/set?k=mode&v=custom',
                     '/set?k=enable&v=1%0Aevil%3D1'):
            status, _, body = self.request(path, headers)
            self.assertIn('err=', body, path)
        self.assertEqual((self.data / 'config.ini').read_text(), before)
        for path in ('/games/add?p=bad%20pkg', '/games/add?p=..%2F..%2Fx', '/app?op=set&p=com.x&m=evil'):
            status, _, body = self.request(path, headers)
            self.assertIn('err=', body, path)

    def test_05_host_and_origin_validation(self):
        for host in ('localhost', '127.0.0.1', '[::1]', 'localhost:' + str(self.port)):
            self.assertEqual(self.request('/version', {'Host': host})[0], 200, host)
        for host in ('evil.example', 'localhost.evil', '127.0.0.1.evil', 'user@127.0.0.1',
                     '127.0.0.1:', 'localhost:0', 'localhost:65536', '[::1]:no'):
            self.assertEqual(self.request('/version', {'Host': host})[0], 403, host)
        self.assertEqual(self.request('/version', {'Origin': 'https://evil.example'})[0], 403)
        for extra in ('Host: localhost\r\nHost: localhost',
                      'Host: localhost\r\nX-Feather-Token: a\r\nX-Feather-Token: b'):
            result = self.raw_request(('GET /version HTTP/1.1\r\n' + extra + '\r\n\r\n').encode())
            self.assertIn(b'400 Bad Request', result)

    def test_06_preflight_allows_auth_header_without_executing(self):
        for origin in ('null', 'http://127.0.0.1:9999', 'https://mui.kernelsu.org', 'https://appassets.androidplatform.net'):
            status, headers, body = self.request('/mode?m=game', {
                'Origin': origin, 'Access-Control-Request-Method': 'GET',
                'Access-Control-Request-Headers': 'x-feather-token'}, 'OPTIONS')
            self.assertEqual(status, 204)
            self.assertEqual(body, '')
            self.assertEqual(headers.get('Access-Control-Allow-Origin'), origin)
            self.assertIn('X-Feather-Token', headers.get('Access-Control-Allow-Headers', ''))
            self.assertEqual(headers.get('Access-Control-Max-Age'), '600')
        self.assertEqual(self.request('/apply', {'Origin': 'null',
            'Access-Control-Request-Method': 'DELETE'}, 'OPTIONS')[0], 403)

    def test_07_bounded_headers_and_fragmented_requests(self):
        result = self.raw_request(b'GET /version HTTP/1.1\r\nHost: localhost\r\nX-Pad: ' + b'a' * 8300 + b'\r\n\r\n')
        self.assertIn(b'431 Request Header Fields Too Large', result)
        with socket.create_connection(('127.0.0.1', self.port), timeout=6) as conn:
            conn.sendall(b'GET /version HTTP/1.1\r\nHo')
            time.sleep(0.03)
            conn.sendall(b'st: localhost\r\n\r\n')
            self.assertIn(b'200 OK', conn.recv(2048))
        self.assertIn(b'400 Bad Request', self.raw_request(
            b'POST /apply HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\n'))
        self.assertEqual(self.request('/apply', {'X-Feather-Token': self.token}, 'DELETE')[0], 405)

    def test_08_slow_clients_have_absolute_deadlines(self):
        start = time.monotonic()
        with socket.create_connection(('127.0.0.1', self.port), timeout=6) as conn:
            conn.sendall(b'GET /version HTTP/1.1\r\n')
            def trickle():
                for _ in range(15):
                    time.sleep(0.06)
                    try:
                        conn.sendall(b'X')
                    except OSError:
                        return
            sender = threading.Thread(target=trickle)
            sender.start()
            self.assertIn(b'408 Request Timeout', conn.recv(4096))
            elapsed = time.monotonic() - start
            sender.join(timeout=3)
        self.assertLess(elapsed, 1.5)
        start = time.monotonic()
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(6)
            conn.connect(str(self.data / 'control.sock'))
            self.assertEqual(conn.recv(1), b'')
        self.assertLess(time.monotonic() - start, 3.5)
        self.assertEqual(self.request('/version')[0], 200)

    def test_09_token_reused_and_permissions_repaired(self):
        self.stop_daemon()
        (self.data / 'webui.token').chmod(0o666)
        self.start_daemon()
        self.assertEqual((self.data / 'webui.token').read_text().strip(), self.token)
        self.assertEqual(stat.S_IMODE((self.data / 'webui.token').stat().st_mode), 0o600)

    def test_10_restore_sched_requires_token_and_resumes(self):
        status, _, body = self.request('/restore-sched')
        self.assertEqual(status, 403)
        self.assertIn('err=unauthorized', body)
        status, _, body = self.request('/restore-sched', {'X-Feather-Token': self.token})
        self.assertEqual(status, 200)
        self.assertIn('ok=restored_sched', body)
        status, _, st_body = self.request('/status', {'X-Feather-Token': self.token})
        self.assertEqual(status, 200)
        self.assertIn('profile=sched_off', st_body)
        status, _, _ = self.request('/set?k=enable&v=1', {'X-Feather-Token': self.token})
        self.assertEqual(status, 200)
        status, _, st_body2 = self.request('/status', {'X-Feather-Token': self.token})
        self.assertEqual(status, 200)
        self.assertNotIn('profile=sched_off', st_body2)

    def test_11_chglog_endpoints_require_token_and_reject_traversal(self):
        for path in ('/chglog', '/chglog/read?f=latest', '/chglog/del?f=chg_20260101_000000.csv'):
            status, _, body = self.request(path)
            self.assertEqual(status, 403, path)
            self.assertIn('err=unauthorized', body)
        status, _, body = self.request('/chglog', {'X-Feather-Token': self.token})
        self.assertEqual(status, 200)
        self.assertIn('RESULT=ok', body)
        status, _, body = self.request('/chglog/read?f=../config.ini', {'X-Feather-Token': self.token})
        self.assertEqual(status, 200)
        self.assertIn('err=bad_file', body)
        status, _, body = self.request('/chglog/del?f=../config.ini', {'X-Feather-Token': self.token})
        self.assertEqual(status, 400)
        self.assertIn('err=bad_file', body)

    def test_12_apprule_and_rules_endpoints(self):
        headers = {'X-Feather-Token': self.token}
        self.assertEqual(self.request('/apprule?p=com.test.custom')[0], 403)
        status, _, body = self.request('/apprule?p=com.test.custom', headers)
        self.assertEqual(status, 200)
        self.assertIn('found=0', body)
        status, _, body = self.request('/app?op=set&p=com.test.custom&m=custom&a=78&b=64&c=25&d=0', headers)
        self.assertEqual(status, 200)
        status, _, body = self.request('/apprule?p=com.test.custom', headers)
        self.assertEqual(status, 200)
        self.assertIn('found=1', body)
        self.assertIn('mode=custom', body)
        self.assertIn('perf=78', body)
        self.assertIn('prime=64', body)
        self.assertIn('floor=25', body)
        self.assertIn('threads=0', body)
        self.request('/app?op=del&p=com.test.custom', headers)


JS_TEST = r'''
const assert = require('node:assert/strict');
const vm = require('node:vm');
const source = SOURCE;
function make(hash = '', store = new Map()) {
  const timers = new Map(), messages = [], requests = [], nodes = new Map();
  let serial = 0;
  function makeEl(tag, key) {
    const attrs = new Map();
    const cls = new Set();
    const n = { tagName: String(tag || 'div').toUpperCase(), value: '50', checked: true, hidden: true,
      dataset: {}, listeners: {}, children: [], className: '', parentNode: null, isConnected: true,
      classList: {
        add(c){cls.add(c);},
        remove(c){cls.delete(c);},
        contains(c){return cls.has(c);},
        toggle(c, f){if (f === undefined) { if (cls.has(c)) cls.delete(c); else cls.add(c); } else if (f) cls.add(c); else cls.delete(c);}
      }, style: { setProperty(k, v){this[k] = v;} },
      addEventListener(type, fn){this.listeners[type] = fn;},
      appendChild(c){
        if (c && c.tagName === 'FRAGMENT') {
          c.children.forEach((ch) => { ch.parentNode = this; this.children.push(ch); });
          c.children = [];
          return c;
        }
        c.parentNode = this; this.children.push(c); return c;
      },
      replaceChildren(...items){
        this.children = [];
        items.forEach((it) => this.appendChild(it));
      },
      querySelectorAll(){return [];}, querySelector(){return node((key || tag) + '/child');},
      setAttribute(k, v){attrs.set(k, String(v));}, getAttribute(k){return attrs.has(k) ? attrs.get(k) : null;},
      hasAttribute(k){return attrs.has(k);}, removeAttribute(k){attrs.delete(k);},
      scrollIntoView(){}, _text: '',
      get textContent(){return this._text;},
      set textContent(v){this._text = String(v); if (v === '') this.children = [];},
      set innerHTML(_v){throw new Error('unsafe innerHTML sink used');} };
    return n;
  }
  function node(key) {
    if (nodes.has(key)) return nodes.get(key);
    const n = makeEl('div', key);
    nodes.set(key, n); return n;
  }
  const modeButton = node('modeButton'); modeButton.dataset.mode = 'game';
  const document = { querySelector: node, querySelectorAll(s){return s === '#modeSeg button' ? [modeButton] : [];},
    getElementById: node, documentElement: node('html'), body: {appendChild(){}},
    createElement(tag){return makeEl(tag);},
    createDocumentFragment(){return makeEl('fragment');} };
  const location = { hash, search: '', protocol: 'http:', href: 'http://127.0.0.1:7891/' + hash };
  const context = { document, location, URLSearchParams, URL, AbortController, Date, console,
    atob: (s) => Buffer.from(s, 'base64').toString('utf8'),
    history: {state: null, replaceState(state, title, url){location.href=url; location.hash=url.includes('#') ? '#' + url.split('#')[1] : ''; }},
    sessionStorage: {getItem(k){return store.get(k);},setItem(k,v){store.set(k,v);},removeItem(k){store.delete(k);}},
    setTimeout(fn){const id=++serial;timers.set(id,fn);return id;},clearTimeout(id){timers.delete(id);},
    setInterval(fn){const id=++serial;timers.set(id,fn);return id;},clearInterval(id){timers.delete(id);},
    fetch: async (url, options)=>{requests.push({url,options});return {ok:true,text:async()=> 'ok=done\n'};},
    messages, window: {} };
  vm.createContext(context);
  vm.runInContext(source.slice(0, source.indexOf('let pollTimer = null;')), context);
  vm.runInContext("toast=(message)=>messages.push(message);",context);
  const origRefresh = context.refresh;
  vm.runInContext("refresh=async()=>{};",context);
  return {context, timers, messages, requests, nodes, modeButton, store, origRefresh,
    run: code=>vm.runInContext(code,context)};
}
(async()=>{
  const token='a'.repeat(64);
  const a=make('#token='+token+'&tab=apps');
  assert.equal(a.run('WEB_TOKEN'),token);
  assert.equal(a.context.location.hash,'#tab=apps');
  assert(!a.context.location.href.includes(token));
  assert.equal(a.store.get('ft-webui-token'),token);
  assert.equal(make('',a.store).run('WEB_TOKEN'),token);
  assert.equal(make('#token=invalid',a.store).run('WEB_TOKEN'),'');
  assert(!a.store.has('ft-webui-token'));
  await a.run("httpGetOn('', '/set?k=intensity&v=70')");
  assert.equal(a.requests[0].options.headers['X-Feather-Token'],token);
  assert(!a.requests[0].url.includes(token));
  assert.equal(a.timers.size,0);
  const b=make(); b.run("TRANSPORT='http'");
  assert.equal(await b.run("mutate('mode game')"),false);
  assert.equal(b.requests.length,0);
  assert(b.messages.some(m=>m.includes('令牌')));
  b.messages.length=0;
  await b.modeButton.listeners.click();
  assert(b.messages.some(m=>m.includes('令牌')));
  assert(!b.messages.some(m=>m.startsWith('场景：')));
  b.messages.length=0;
  await b.nodes.get('#appRefresh').listeners.click();
  assert(b.messages.some(m=>m.includes('令牌')));
  assert(!b.messages.includes('已刷新'));
  let command, calls=0;
  a.context.window.ksu={exec(cmd,options,callback){
    calls++; command=cmd; assert.equal(options,'{}'); assert.equal(typeof callback,'string');
    assert.equal(typeof a.context.window[callback],'function');
    a.context.window[callback](0,'ok=bridge\n','');
  }};
  assert.equal(await a.run("execApi(\"app set com.a';touch bad custom 70 70 0 1\")"),'ok=bridge\n');
  assert.equal(calls,1); assert(command.includes("'\"'\"'"));
  assert.equal(Object.keys(a.context.window).filter(k=>k.startsWith('__feather_exec_')).length,0);
  assert.equal(a.timers.size,0);
  a.context.window.ksu.exec=()=>{throw new Error('native unavailable');};
  assert.equal(await a.run("execApi('version')"),null);
  assert.equal(a.timers.size,0);
  a.context.window.ksu.exec=(cmd,options,cb)=>a.context.window[cb](1,'','denied');
  assert.match(await a.run("execApi('version')"),/^err=exec_failed/);
  a.context.window.ksu.exec=()=>{calls++;};
  const before=calls;
  const pending=a.run("execApi('mode game')");
  const callbacks=Object.keys(a.context.window).filter(k=>k.startsWith('__feather_exec_'));
  assert.equal(callbacks.length,1);
  [...a.timers.values()][0]();
  assert.equal(await pending,null);
  assert.equal(calls,before+1); // No retry of a command that may already have executed.
  assert(!Object.hasOwn(a.context.window,callbacks[0]));
  assert.equal(a.timers.size,0);
  // XSS 防护回归：恶意 appLabel / 包名 / rules 绝不经 innerHTML，原样进入 textContent
  a.nodes.get('#appSearch').value = '';
  a.run(`appListCache = [
    { pkg: 'com.evil.xss', mode: 'follow', game: false, label: '<img src=x onerror=ksu.exec("id")>' },
    { pkg: 'bad" onclick="alert(1)', mode: 'game', game: true, label: '' }
  ]; renderApps();`);
  const appChildren = a.nodes.get('#appList').children;
  assert.equal(appChildren.length, 2);
  const titleEl = appChildren[0].children[1].children[0];
  assert.equal(titleEl.textContent, '<img src=x onerror=ksu.exec("id")>');
  const badImg = appChildren[1].children[0].children[0];
  assert.equal(badImg.hasAttribute('src'), false);
  a.run(`renderRules('* <script>alert(1)</script> <b>prime</b>'); renderSceneTable(50, 'daily');`);
  assert.equal(a.nodes.get('#rulesView').children[0].children[0].textContent, '<script>alert(1)</script>');
  assert.equal(a.nodes.get('#rulesView').children[0].children[1].textContent, '<b>prime</b>');
  assert.equal(a.nodes.get('#sceneRows').children.length, 4);

  // 回归 1：无令牌时 probe() 绝不能因 /version 返回 200 而误切到 http，防止出现「均衡·本机端口 + 未知机型 + /—」
  const c = make();
  c.context.location.protocol = 'https:';
  c.context.fetch = async (url) => ({ ok: true, text: async () => url.endsWith('/version') ? 'v2.1.2 (20102)\n' : 'err=unauthorized\n' });
  assert.equal(await c.run('probe()'), '');
  assert.equal(c.run('TRANSPORT'), '');
  assert.equal(c.run('probePromise'), null);
  assert(c.run('lastProbeReason').includes('令牌'));

  // 回归 2：exec 单次瞬时失败且无 WEB_TOKEN 时，refresh() 绝不切换 http 也不清空已有正常 state
  const d = make();
  d.context.refresh = d.origRefresh;
  d.run("TRANSPORT='exec'; hasLoadedOnce=true; state={profile:'daily',runner:'running',model:'PLK110',gov_perf:'walt',gov_prime:'walt'};");
  d.context.window.ksu = { exec(){ throw new Error('busy'); } };
  await d.run('refresh()');
  assert.equal(d.run('TRANSPORT'), 'exec');
  assert.equal(d.run('state.model'), 'PLK110');
  assert.equal(d.run('consecutiveFails'), 1);

  // 回归 3：官方 KSU v2 ksu.io() 免 shell 读取 token 并直连回环 HTTP（0 次 ksu.exec）
  const e = make();
  e.context.refresh = e.origRefresh;
  e.context.location.protocol = 'https:';
  let execCount = 0;
  const tok64 = 'b'.repeat(64);
  const statusBody = 'profile=daily\nrunner=running\nmodel=PLK110\ngov_perf=walt\ngov_prime=walt\n';
  e.context.window.ksu = {
    exec(){ execCount++; },
    io(){ return { FileInputStream(){ return {
      open(p){ return p.endsWith('webui.token') ? 's1' : ''; },
      read(id){ return id === 's1' ? Buffer.from(tok64 + '\n').toString('base64') : ''; },
      close(){ return true; }
    }; } }; }
  };
  e.context.fetch = async (url, opts) => {
    if (url.endsWith('/status') && opts && opts.headers && opts.headers['X-Feather-Token'] === tok64) {
      return { ok: true, text: async () => statusBody };
    }
    return { ok: false, status: 403, text: async () => 'err=unauthorized\n' };
  };
  assert.equal(await e.run('probe()'), 'http');
  assert.equal(execCount, 0);
  assert.equal(e.run('KSU_HTTP'), true);
  assert.equal(e.run('transportLabel()'), '内核直连');
  await e.run('refresh()');
  assert.equal(e.run('state.model'), 'PLK110');

  // 回归 4：无 ksu.io() 时合并单次 ksu.exec 拿到首屏 status + token 并异步升级 HTTP
  const f = make();
  f.context.refresh = f.origRefresh;
  f.context.location.protocol = 'https:';
  let fExecCalls = 0;
  f.context.window.ksu = {
    exec(cmd, opts, cb){
      fExecCalls++;
      f.context.window[cb](0, '__FT_TOK__=' + tok64 + '\n' + statusBody, '');
    }
  };
  f.context.fetch = async (url, opts) => ({
    ok: true,
    text: async () => (opts && opts.headers && opts.headers['X-Feather-Token'] === tok64) ? statusBody : 'err=unauthorized\n'
  });
  assert.equal(await f.run('probe()'), 'exec');
  assert.equal(fExecCalls, 1);
  await f.run('refresh()');
  assert.equal(f.run('state.model'), 'PLK110');
  assert.equal(fExecCalls, 1); // 首屏直接复用 bootstrap 结果，不发第二次 shell！

  // 回归 5：render() 在 gov_perf 为空时绝不拼出 "/—"，并正确渲染 ADPF 状态
  f.run("state={profile:'daily',cfg_adpf_enable:'1',adpf_active:'1',adpf_mode:'daily',adpf_uclamp_min:'320',adpf_worker_max:'480',adpf_jank:'moderate',adpf_headroom:'85',adpf_crit_tids:'4',adpf_work_tids:'3'}; render();");
  assert.equal(f.nodes.get('#govText').textContent, '—');
  assert.equal(f.nodes.get('#stAdpf').textContent, '轻抖 · daily');
  assert(f.nodes.get('#stAdpfSub').textContent.includes('uclamp.min 320'));
  assert.equal(f.run("httpMap('adpf')"), '/adpf');
  assert.equal(f.run("httpMap('restore-sched')"), '/restore-sched');

  // 回归 6：ColorOS 17 主题同步 <meta name="color-scheme"> 与充电期安全还原二次确认弹层
  f.run("applyTheme('dark');");
  assert.equal(f.nodes.get('meta[name="color-scheme"]').getAttribute('content'), 'dark');
  f.run("applyTheme('light');");
  assert.equal(f.nodes.get('meta[name="color-scheme"]').getAttribute('content'), 'light');
  f.run("applyTheme('auto');");
  assert.equal(f.nodes.get('meta[name="color-scheme"]').getAttribute('content'), 'light dark');

  const g = make('#token=' + tok64);
  g.run("TRANSPORT='http'; state={profile:'daily',runner:'running',cfg_enable:'1',cvchg_engaged:'1',cvchg_phase:'engaged',cvchg_proto:'UFCS',chg_w:'520'};");
  g.nodes.get('#restoreSheet').classList.add('hidden');
  await g.nodes.get('#btnRestore').listeners.click();
  assert.equal(g.nodes.get('#restoreSheet').classList.contains('hidden'), false);
  assert.equal(g.requests.length, 0);
  await g.nodes.get('#btnRestoreSched').listeners.click();
  assert.equal(g.nodes.get('#restoreSheet').classList.contains('hidden'), true);
  assert(g.requests.some(r => r.url.endsWith('/restore-sched')));
  g.run("state={profile:'sched_off',runner:'running',cfg_enable:'1'}; render();");
  assert.equal(g.nodes.get('#profileName').textContent, '调度暂停');
  assert.equal(g.nodes.get('#resumeChip').classList.contains('hidden'), false);

  // 回归 7：ColorOS 17 全新 5 栏导航 + 充电曲线接口映射、CSV 解析、渐变色兼容与零 innerHTML KPI 渲染
  assert.equal(g.run("httpMap('chglog list')"), '/chglog');
  assert.equal(g.run("httpMap('chglog read chg_20261216_170000.csv')"), '/chglog/read?f=chg_20261216_170000.csv');
  assert.equal(g.run("httpMap('chglog del chg_20261216_170000.csv')"), '/chglog/del?f=chg_20261216_170000.csv');
  assert.equal(g.run("withAlpha('#0066ff', 0.22)"), 'rgba(0,102,255,0.22)');
  assert.equal(g.run("withAlpha('rgb(0, 102, 255)', 0.22)"), 'rgba(0,102,255,0.22)');
  g.run("TRANSPORT='demo'; showTab('charge'); loadDemoChargeCurve();");
  assert.equal(g.run('activeTab'), 'charge');
  assert.equal(g.nodes.get('#dock').style['--dock-idx'], '1');
  assert.equal(g.run('chgDetail.points.length'), 60);
  assert.equal(g.nodes.get('#csvDetailGrid').children.length, 6);
  const parsed = g.run("parseChgCsvPayload('RESULT=ok\\nCELL_SERIES=2\\nPROTO=15\\n---BEGIN---\\n1767268800.100,50,4200,5000,360,9200,15,5000,ENGAGE\\n')");
  assert.equal(parsed.points.length, 1);
  assert.equal(parsed.points[0].power, 42);

  // 回归 8：未插电不误判充电；连接电脑 USB（含慢充净耗）正确显示慢充态与流动脉冲状态
  g.run("showTab('home'); state={profile:'daily',runner:'running',cfg_enable:'1',plugged:'0',charging:'0',cvchg_engaged:'0',chg_w:'85',chg_status:'Discharging',chg_mv:'4100',chg_ma:'0'}; render();");
  assert.equal(g.nodes.get('#chargeCloud').classList.contains('hidden'), true);
  assert.equal(g.nodes.get('#bentoWatt').textContent, '未充电');
  assert.equal(g.nodes.get('#chgPowerBig').textContent, '0.0');
  assert.equal(g.nodes.get('#chgProtoPill').textContent, '未插线');
  assert.equal(g.nodes.get('#tileChargeJump').dataset.charging, '0');
  assert.equal(g.nodes.get('#chgHero').dataset.active, '0');

  g.run("state={profile:'game',runner:'running',cfg_enable:'1',plugged:'1',charging:'1',chg_net_dischg:'1',chg_proto:'USB',chg_w:'0',chg_dischg_w:'14',chg_status:'Charging',chg_mv:'4120',battery:'80'}; render();");
  assert.equal(g.nodes.get('#chargeCloud').classList.contains('hidden'), false);
  assert.equal(g.nodes.get('#bentoWatt').textContent, 'USB 慢充');
  assert.equal(g.nodes.get('#chgProtoPill').textContent, 'USB 慢充');
  assert.equal(g.nodes.get('#tileChargeJump').dataset.charging, 'slow');
  assert.equal(g.nodes.get('#chgHero').dataset.active, '1');
  assert.equal(g.nodes.get('#chgHero').dataset.mode, 'slow');
  assert(g.nodes.get('#chgModeHint').textContent.includes('净耗 1.4W'));
  assert.equal(g.nodes.get('#hero').dataset.scene, 'game');

  // 回归 9：v3.2.0 rules/apprule 路由、exec 模式 loadRules 不调错 doctor、prime1+preempt 高亮与 #appSheet 无静默覆盖
  assert.equal(g.run("httpMap('rules')"), '/rules');
  assert.equal(g.run("httpMap('apprule com.test.custom')"), '/apprule?p=com.test.custom');
  g.run("renderRules('* GameThread prime1+preempt\\n* AudioOut low');");
  assert.equal(g.nodes.get('#rulesView').children[0].children[1].className, 'tag t-game');
  assert.equal(g.nodes.get('#rulesView').children[1].children[1].className, 'tag');
  const h = make('#token=' + tok64);
  h.run("TRANSPORT='exec';");
  const execLog = [];
  h.context.window.ksu = {
    exec(cmd, opts, cb) {
      execLog.push(cmd);
      if (cmd.includes("'rules'")) h.context.window[cb](0, '* GameThread prime1+preempt\n', '');
      else if (cmd.includes("'apprule'")) h.context.window[cb](0, 'found=1\nmode=custom\nperf=77\nprime=63\nfloor=22\nthreads=0\n', '');
      else h.context.window[cb](0, 'ok=done\n', '');
    }
  };
  await h.run('loadRules()');
  assert(execLog.some(c => c.includes("'rules'")));
  assert(!execLog.some(c => c.includes("'doctor'")));
  execLog.length = 0;
  h.run("appListCache=[{pkg:'com.test.custom',mode:'custom',game:false,label:'测试'}]; openSheet('com.test.custom');");
  await new Promise(r => setImmediate(r));
  assert.equal(h.nodes.get('#sPerf').value, '77');
  assert.equal(h.nodes.get('#sPrime').value, '63');
  assert.equal(h.nodes.get('#sFloor').value, '22');
  assert.equal(h.nodes.get('#sThreads').checked, false);
  // 未修改直接点保存绝不发出冗余 app set 或 corealloc set 覆盖
  await h.nodes.get('#sheetClose').listeners.click();
  assert(!execLog.some(c => c.includes("'set'") || c.includes("'del'")));

  // 回归 10：v3.2.1 120W 峰值短时维持开关、端口输入功率与双芯压差 UI 渲染
  g.run("state={profile:'daily',runner:'running',cfg_enable:'1',plugged:'1',charging:'1',chg_net_dischg:'0',chg_proto:'UFCS',chg_w:'934',chg_in_w:'1046',chg_mv:'4285',chg_ma:'10900',battery:'32',cfg_cvchg_enable:'1',cfg_cvchg_timer_reset:'1',cfg_cvchg_peak_boost:'1',cvchg_phase:'engaged',cvchg_engaged:'1',cvchg_proto:'UFCS',cvchg_target_ma:'10900',cvchg_ceiling_ma:'10900',cvchg_setpoint_mv:'4530',cvchg_peak_boost_cnt:'1',cvchg_peak_active:'1',cvchg_vbat_diff_mv:'22'}; render();");
  assert(g.nodes.get('#chgModeHint').textContent.includes('120W 满载冲刺'));
  assert(g.nodes.get('#chgModeHint').textContent.includes('端口输入 104.6W'));
  assert(g.nodes.get('#cvPeakSub').textContent.includes('1/3 次'));
  assert(g.nodes.get('#cvSub').textContent.includes('芯差 22mV'));
  assert.equal(g.run("NOTE_EVENT_MAP.PEAK_HOLD"), '120W 峰值续接');
  g.run("state.cfg_cvchg_timer_reset='0'; render();");
  assert(g.nodes.get('#cvPeakSub').textContent.includes('UFCS 掉档自动重协商'));

  // 回归 11：v3.3.0 核心分配双引擎路由、实时状态、规则增删 XSS 防护与单应用弹层核心池同步
  assert.equal(g.run("httpMap('corealloc')"), '/corealloc');
  assert.equal(g.run("httpMap('corealloc rules')"), '/corealloc/rules');
  assert.equal(g.run("httpMap('corealloc app com.tencent.mm')"), '/corealloc/app?p=com.tencent.mm');
  assert.equal(g.run("httpMap('corealloc set com.tencent.mm perf')"), '/corealloc/set?p=com.tencent.mm&s=perf');
  assert.equal(g.run("httpMap('corealloc add com.tencent.mm{RenderThread}=prime')"), '/corealloc/add?r=com.tencent.mm%7BRenderThread%7D%3Dprime');
  assert.equal(g.run("httpMap('corealloc del com.tencent.mm=perf')"), '/corealloc/del?r=com.tencent.mm%3Dperf');
  g.run("state.cfg_core_alloc='1'; state.core_alloc_mode='yield_hmbird'; state.core_alloc_rules='3'; render();");
  assert(g.nodes.get('#caSub').textContent.includes('自动让渡一加风驰'));
  g.run("state.core_alloc_mode='auto'; state.core_alloc_pkg='com.tencent.mm'; state.core_alloc_leased='7'; state.core_alloc_backend='cpuset+affinity'; render();");
  assert(g.nodes.get('#caSub').textContent.includes('Auto 负载分配'));
  assert(g.nodes.get('#caSub').textContent.includes('租约 7 线程'));
  g.run("renderCoreAllocRules('com.evil{<script>alert(1)</script>}=prime1\\ncom.tencent.mm=auto');");
  assert.equal(g.nodes.get('#caRulesList').children.length, 2);
  assert.equal(g.nodes.get('#caRulesList').children[0].children[0].textContent, 'com.evil{<script>alert(1)</script>}');
  assert.equal(g.nodes.get('#caRulesList').children[1].children[1].className, 'tag t-auto');

  // 回归 12：v3.3.1 核心分配一键预设路由、只读判定、单应用推荐芯片高亮与零 innerHTML 点击落盘
  assert.equal(g.run("httpMap('corealloc presets')"), '/corealloc/presets');
  assert.equal(g.run("httpMap('corealloc preset com.tencent.tmgp.dfm ue_render')"), '/corealloc/preset?p=com.tencent.tmgp.dfm&id=ue_render');
  assert.equal(g.run("isReadOnlyCmd('corealloc presets')"), true);
  assert.equal(g.run("isReadOnlyCmd('corealloc preset com.tencent.tmgp.dfm ue_render')"), false);
  const p = make('#token=' + tok64);
  p.run("TRANSPORT='http';");
  let presetApplied = false;
  p.context.fetch = async (url, opts) => {
    p.requests.push({ url, opts });
    if (url.includes('/corealloc/preset?p=com.tencent.tmgp.dfm&id=ue_render')) {
      presetApplied = true;
      return { ok: true, text: async () => 'ok=preset:com.tencent.tmgp.dfm:ue_render:3\n' };
    }
    if (url.includes('/corealloc/app?p=com.tencent.tmgp.dfm')) {
      return {
        ok: true,
        text: async () => presetApplied
          ? 'found=1\npkg=com.tencent.tmgp.dfm\nmode=perf\nspec=perf\nthread_rules=2\nsuggested=ue_render\npreset=ue_render\n'
          : 'found=0\npkg=com.tencent.tmgp.dfm\nmode=follow\nspec=\nthread_rules=0\nsuggested=ue_render\npreset=\n'
      };
    }
    return { ok: true, text: async () => '' };
  };
  p.run("appListCache=[{pkg:'com.tencent.tmgp.dfm',mode:'follow',game:true,label:'三角洲行动'}]; openSheet('com.tencent.tmgp.dfm');");
  await new Promise(r => setImmediate(r));
  const chipsBefore = p.nodes.get('#sheetPresetBar').children;
  assert.equal(chipsBefore.length, 9);
  const recChip = chipsBefore.find(c => c.dataset.preset === 'ue_render');
  assert(recChip && recChip.className.includes('rec') && recChip.textContent.includes('★'));
  const clrChipBefore = chipsBefore.find(c => c.dataset.preset === 'clear');
  assert.equal(clrChipBefore.disabled, true);
  await recChip.listeners.click();
  await new Promise(r => setImmediate(r));
  assert(p.requests.some(r => r.url.includes('/corealloc/preset?p=com.tencent.tmgp.dfm&id=ue_render')));
  const chipsAfter = p.nodes.get('#sheetPresetBar').children;
  const activeChip = chipsAfter.find(c => c.dataset.preset === 'ue_render');
  assert(activeChip && activeChip.className.includes('on'));
  assert.equal(chipsAfter.find(c => c.dataset.preset === 'clear').disabled, false);

  // 回归 13：v3.3.2 OPLUS 原厂内核按场景协同开关与节点状态动态回显
  g.run("state.cfg_bouncing_guard='1'; state.oplus_bouncing_node='0'; state.oplus_bouncing_act='1'; state.cfg_game_opt_unlimit='1'; state.oplus_gameopt_node='1'; state.oplus_gameopt_act='1'; state.cfg_core_alloc_skip_self='1'; state.oplus_skipaff_node='1'; state.oplus_skipaff_act='1'; render();");
  assert(g.nodes.get('#bouncingSub').textContent.includes('暂关'));
  assert(g.nodes.get('#gameOptUnlimitSub').textContent.includes('暂清'));
  assert(g.nodes.get('#caSkipAffSub').textContent.includes('已激活内核拦截'));
  g.run("state.oplus_bouncing_node='-1'; state.oplus_gameopt_node='-1'; state.oplus_skipaff_node='-1'; render();");
  assert(g.nodes.get('#bouncingSub').textContent.includes('无 cpufreq_bouncing'));
  assert(g.nodes.get('#gameOptUnlimitSub').textContent.includes('自动跳过'));
  assert(g.nodes.get('#caSkipAffSub').textContent.includes('自动跳过'));

  console.log('PASS WebUI fragment/session token, authenticated fetch, no false success, string callbacks, errors/timeouts/cleanup, shell quoting, KSU io/bootstrap fast-path, ColorOS 17 restore guard, chglog curve and DOM XSS safety');
})().catch(e=>{console.error(e);process.exitCode=1;});
'''


class WebUiBridgeTests(unittest.TestCase):
    def test_native_callback_token_and_failure_paths(self):
        node = os.environ.get('FEATHER_TEST_NODE') or shutil.which('node') or shutil.which('node.exe')
        if not node:
            self.skipTest('Set FEATHER_TEST_NODE to Node.js (Windows node.exe also works from WSL)')
        script = JS_TEST.replace('SOURCE', json.dumps((ROOT / 'module/webroot/app.js').read_text()))
        result = subprocess.run([node, '-'], input=script, capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        print(result.stdout.strip())


if __name__ == '__main__':
    unittest.main(verbosity=2)
