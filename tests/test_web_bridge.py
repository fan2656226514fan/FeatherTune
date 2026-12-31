#!/usr/bin/env python3
"""Isolated Linux/WSL regression tests for the zero-port UNIX control socket,
Markdown visual logger (feather.md), and pure-native ksu.exec WebUI bridge.

Run: python3 tests/test_web_bridge.py
Optional: FEATHER_TEST_BIN=/path/to/binary FEATHER_TEST_NODE=/path/to/node
All generated binaries, fake nodes, configs and sockets live in a temporary directory.
"""
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]


class ControlSocketAndLogTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if os.name != 'posix' or not hasattr(socket, 'AF_UNIX'):
            raise unittest.SkipTest('Run daemon tests under Linux/WSL')
        cls.temp = tempfile.TemporaryDirectory(prefix='feather-ctl-')
        cls.addClassCleanup(cls.temp.cleanup)
        cls.base = Path(cls.temp.name)
        cls.data = cls.base / 'data'
        cls.fake = cls.base / 'fake'
        cls.data.mkdir()
        subprocess.run(['sh', str(ROOT / 'tests/mkfake.sh'), str(cls.fake)], check=True,
                       stdout=subprocess.DEVNULL)
        for name in ('config.ini', 'games.conf', 'rules.conf', 'corealloc.conf'):
            shutil.copyfile(ROOT / 'module/etc' / name, cls.data / name)
        # 故意放入一个旧版遗留 webui.token，验证守护进程启动自动清理
        (cls.data / 'webui.token').write_text('a' * 64 + '\n')
        fakebin = cls.base / 'bin'
        fakebin.mkdir()
        for name in ('pm', 'dumpsys', 'getprop'):
            script = fakebin / name
            script.write_text('#!/bin/sh\nexit 0\n')
            script.chmod(0o755)
        cls.binary = Path(os.environ.get('FEATHER_TEST_BIN', cls.base / 'feather'))
        if not os.environ.get('FEATHER_TEST_BIN'):
            rustc = shutil.which('rustc') or str(Path.home() / '.cargo/bin/rustc')
            subprocess.run([rustc, '--edition', '2021', '-O', str(ROOT / 'rust/main.rs'),
                            '-o', str(cls.binary)], check=True)
        cls.env = dict(os.environ, FEATHER_DATA=str(cls.data),
                       FEATHER_CPU_ROOT=str(cls.fake / 'sys/devices/system/cpu'),
                       FEATHER_CGROUP_ROOT=str(cls.fake / 'sys/fs/cgroup'),
                       FEATHER_CPUCTL_ROOT=str(cls.fake / 'sys/fs/cgroup'),
                       FEATHER_SYS_ROOT=str(cls.fake / 'sys'),
                       FEATHER_PROC_ROOT=str(cls.fake / 'proc'),
                       FEATHER_HMBIRD_SYS=str(cls.fake / 'proc/sys/hmbird_II'),
                       PATH=str(fakebin) + ':' + os.environ.get('PATH', ''))
        cls.process = None
        cls.addClassCleanup(cls.stop_daemon)
        cls.start_daemon()

    @classmethod
    def start_daemon(cls):
        cls.process = subprocess.Popen([str(cls.binary), 'run'], env=cls.env,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if cls.process.poll() is not None:
                raise AssertionError('daemon exited during startup')
            if (cls.data / 'control.sock').exists():
                try:
                    if 'v' in cls.sock_cmd('version'):
                        return
                except OSError:
                    pass
            time.sleep(0.05)
        raise AssertionError('daemon did not bind control.sock')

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
    def sock_cmd(cls, cmd: str) -> str:
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(6)
            conn.connect(str(cls.data / 'control.sock'))
            conn.sendall((cmd + '\n').encode())
            conn.shutdown(socket.SHUT_WR)
            chunks = []
            while True:
                data = conn.recv(65536)
                if not data:
                    return b''.join(chunks).decode(errors='replace')
                chunks.append(data)

    def test_01_zero_tcp_port_and_private_unix_socket(self):
        # 启动后自动清理旧版遗留 webui.token，绝不创建网络监听端口
        self.assertFalse((self.data / 'webui.token').exists())
        self.assertEqual(stat.S_IMODE((self.data / 'control.sock').stat().st_mode), 0o600)
        # 检查当前守护进程 fd 表中不存在监听态 TCP socket（仅允许 UNIX socket）
        pid = self.process.pid
        tcp_inodes = set()
        for proc_tcp in ('/proc/net/tcp', '/proc/net/tcp6'):
            p = Path(proc_tcp)
            if p.exists():
                for ln in p.read_text().splitlines()[1:]:
                    cols = ln.split()
                    if len(cols) >= 10 and cols[3] == '0A':  # TCP_LISTEN
                        tcp_inodes.add(cols[9])
        fd_dir = Path(f'/proc/{pid}/fd')
        if fd_dir.exists():
            for fd in fd_dir.iterdir():
                try:
                    target = os.readlink(fd)
                except OSError:
                    continue
                if target.startswith('socket:['):
                    inode = target[8:-1]
                    self.assertNotIn(inode, tcp_inodes, f'daemon must not listen on any TCP port (inode={inode})')

    def test_02_socket_commands_and_validation(self):
        self.assertIn('v', self.sock_cmd('version'))
        st = self.sock_cmd('status')
        self.assertIn('runner=running', st)
        self.assertIn('profile=', st)

        self.assertNotIn('err=', self.sock_cmd('set intensity 71'))
        self.assertRegex((self.data / 'config.ini').read_text(), r'(?m)^intensity=71$')
        for cmd in ('mode battery', 'apply', 'pkg add com.test.allowed',
                    'pkg del com.test.allowed', 'apps', 'labels', 'doctor', 'scx', 'rules'):
            out = self.sock_cmd(cmd)
            self.assertNotIn('err=', out, (cmd, out))

        # 拒绝非法键/值/包名
        before = (self.data / 'config.ini').read_text()
        for bad in ('set evil_key 1', 'set intensity 999', 'set mode custom',
                    'pkg add ../../etc', 'app set com.x evil'):
            self.assertIn('err=', self.sock_cmd(bad), bad)
        self.assertEqual((self.data / 'config.ini').read_text(), before)

    def test_03_slow_unix_client_times_out_without_blocking(self):
        start = time.monotonic()
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(6)
            conn.connect(str(self.data / 'control.sock'))
            self.assertEqual(conn.recv(1), b'')
        self.assertLess(time.monotonic() - start, 3.5)
        self.assertIn('v', self.sock_cmd('version'))

    def test_04_removed_charging_and_adpf_commands_rejected(self):
        for cmd in ('charge', 'chglog', 'power', 'restore-sched', 'adpf'):
            out = self.sock_cmd(cmd)
            self.assertIn('err=unknown_cmd', out, (cmd, out))

    def test_05_apprule_and_corealloc_crud_over_socket(self):
        self.assertIn('found=0', self.sock_cmd('apprule com.test.custom'))
        self.assertIn('ok=app:com.test.custom', self.sock_cmd('app set com.test.custom custom 78 64 25 0'))
        info = self.sock_cmd('apprule com.test.custom')
        self.assertIn('found=1', info)
        self.assertIn('perf=78', info)
        self.assertIn('prime=64', info)
        self.assertIn('floor=25', info)
        self.assertIn('threads=0', info)
        self.sock_cmd('app del com.test.custom')

        self.assertIn('err=bad_rule', self.sock_cmd('corealloc add *=low'))
        self.assertIn('ok=added:com.test.a=perf', self.sock_cmd('corealloc add com.test.a=perf'))
        self.assertIn('mode=perf', self.sock_cmd('corealloc app com.test.a'))
        self.assertIn('ok=deleted:com.test.a=perf', self.sock_cmd('corealloc del com.test.a=perf'))

    def test_06_markdown_log_structure_and_tail_command(self):
        md_path = self.data / 'feather.md'
        self.assertTrue(md_path.exists(), 'feather.md must be created')
        self.assertFalse((self.data / 'feather.log').exists(), 'legacy feather.log must not be created')
        raw = md_path.read_text(encoding='utf-8')
        self.assertIn('# 羽量调校 · FeatherTune 运行日志', raw)
        self.assertIn('## 会话启动 · ', raw)
        self.assertIn('| 时间 | 级别 | 模块 | 事件详情 |', raw)
        self.assertIn('UNIX Socket (0600)', raw)

        # 通过 socket 请求 log 10：返回完整合法的 Markdown（含会话标题 + GFM 表头 + 数据行）
        tail = self.sock_cmd('log 10')
        self.assertIn('## 会话启动 · ', tail)
        self.assertIn('| 时间 | 级别 | 模块 | 事件详情 |', tail)
        self.assertTrue(any(l.startswith('| `') for l in tail.splitlines()), tail)


JS_TEST = r'''
const assert = require('node:assert/strict');
const vm = require('node:vm');
const source = SOURCE;
function make(search = '') {
  const timers = new Map(), messages = [], nodes = new Map();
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
  const location = { hash: '', search, protocol: 'https:', href: 'https://mui.kernelsu.org/' + search };
  const context = { document, location, URLSearchParams, URL, Date, console,
    setTimeout(fn){const id=++serial;timers.set(id,fn);return id;},clearTimeout(id){timers.delete(id);},
    setInterval(fn){const id=++serial;timers.set(id,fn);return id;},clearInterval(id){timers.delete(id);},
    fetch: async ()=>{ throw new Error('network fetch must never be called after HTTP port removal'); },
    messages, window: {} };
  vm.createContext(context);
  vm.runInContext(source.slice(0, source.indexOf('let pollTimer = null;')), context);
  vm.runInContext("toast=(message)=>messages.push(message);",context);
  const origRefresh = context.refresh;
  vm.runInContext("refresh=async()=>{};",context);
  return {context, timers, messages, nodes, modeButton, origRefresh,
    run: code=>vm.runInContext(code,context)};
}
(async()=>{
  // 1. 源码静态约束：绝不含 HTTP 端口、fetch 与 webui.token
  assert(!source.includes('127.0.0.1'));
  assert(!source.includes('webui.token'));
  assert(!source.includes('fetch('));

  // 2. 无 ksu.exec 时 probe() 明确返回空并给出原因，绝不尝试发网络请求
  const a = make();
  assert.equal(await a.run('probe()'), '');
  assert.equal(a.run('TRANSPORT'), '');
  assert(a.run('lastProbeReason').includes('网络端口通道已移除'));
  assert.equal(await a.run("mutate('mode game')"), false);
  assert(a.messages.some(m => m.includes('操作失败')));

  // 3. 原生 ksu.exec 通道：安全 shell 引号、回调自清理、失败与超时不重试
  let command, calls = 0;
  a.context.window.ksu = { exec(cmd, options, callback){
    calls++; command = cmd; assert.equal(options, '{}'); assert.equal(typeof callback, 'string');
    assert.equal(typeof a.context.window[callback], 'function');
    a.context.window[callback](0, 'ok=bridge\n', '');
  }};
  assert.equal(await a.run("execApi(\"app set com.a';touch bad custom 70 70 0 1\")"), 'ok=bridge\n');
  assert.equal(calls, 1); assert(command.includes("'\"'\"'"));
  assert.equal(Object.keys(a.context.window).filter(k => k.startsWith('__feather_exec_')).length, 0);
  assert.equal(a.timers.size, 0);

  a.context.window.ksu.exec = () => { throw new Error('native unavailable'); };
  assert.equal(await a.run("execApi('version')"), null);
  assert.equal(a.timers.size, 0);
  a.context.window.ksu.exec = (cmd, opts, cb) => a.context.window[cb](1, '', 'denied');
  assert.match(await a.run("execApi('version')"), /^err=exec_failed/);

  a.context.window.ksu.exec = () => { calls++; };
  const before = calls;
  const pending = a.run("execApi('mode game')");
  const callbacks = Object.keys(a.context.window).filter(k => k.startsWith('__feather_exec_'));
  assert.equal(callbacks.length, 1);
  [...a.timers.values()][0]();
  assert.equal(await pending, null);
  assert.equal(calls, before + 1);
  assert(!Object.hasOwn(a.context.window, callbacks[0]));
  assert.equal(a.timers.size, 0);

  // 4. 单次 ksu.exec 首屏复用（不重复拉 status）+ 瞬时失败保留已有状态
  const f = make();
  f.context.refresh = f.origRefresh;
  let fExecCalls = 0;
  const statusBody = 'profile=daily\nrunner=running\nmodel=PLK110\ngov_perf=schedutil\ngov_prime=schedutil\n';
  f.context.window.ksu = { exec(cmd, opts, cb){ fExecCalls++; f.context.window[cb](0, statusBody, ''); } };
  assert.equal(await f.run('probe()'), 'exec');
  assert.equal(fExecCalls, 1);
  assert.equal(f.run('transportLabel()'), '内核接口');
  await f.run('refresh()');
  assert.equal(f.run('state.model'), 'PLK110');
  assert.equal(fExecCalls, 1);

  f.context.window.ksu = { exec(){ throw new Error('busy'); } };
  await f.run('refresh()');
  assert.equal(f.run('TRANSPORT'), 'exec');
  assert.equal(f.run('state.model'), 'PLK110');
  assert.equal(f.run('consecutiveFails'), 1);

  // 5. XSS 防护回归 + 纯 DOM Markdown 日志表格可视化渲染与原始切换
  a.nodes.get('#appSearch').value = '';
  a.run(`appListCache = [
    { pkg: 'com.evil.xss', mode: 'follow', game: false, label: '<img src=x onerror=ksu.exec("id")>' },
    { pkg: 'bad" onclick="alert(1)', mode: 'game', game: true, label: '' }
  ]; renderApps();`);
  assert.equal(a.nodes.get('#appList').children.length, 2);
  assert.equal(a.nodes.get('#appList').children[0].children[1].children[0].textContent, '<img src=x onerror=ksu.exec("id")>');
  assert.equal(a.nodes.get('#appList').children[1].children[0].children[0].hasAttribute('src'), false);

  const mdSample = [
    '## 会话启动 · 12-31 15:20:01 (`v5.0.1` · PID `1234`)',
    '> **设备**：`OnePlus 15 (PLK110)` · **控制面**：`UNIX Socket (0600)`',
    '',
    '| 时间 | 级别 | 模块 | 事件详情 |',
    '| :--- | :---: | :--- | :--- |',
    '| `15:20:01` | ⚡ `SCX` | `scx` | feather_scx 已挂载 |',
    '| `15:20:02` | 🎯 `SCENE` | `switch` | daily -> game (fg=com.a\\|b <script>alert(1)</script>) |',
    '| `15:20:03` | 🔴 `ERR` | `props` | 设置失败 debug.test |'
  ].join('\n');
  a.run('logShowRaw = false; renderMarkdownLog(' + JSON.stringify(mdSample) + ');');
  const vis = a.nodes.get('#logVisual');
  assert.equal(vis.hidden, false);
  assert.equal(a.nodes.get('#output').hidden, true);
  // 1 session + 1 quote + 3 event rows = 5 children
  assert.equal(vis.children.length, 5);
  assert.equal(vis.children[2].children[1].className, 'md-lvl scx');
  assert.equal(vis.children[3].children[3].textContent, 'daily -> game (fg=com.a|b <script>alert(1)</script>)');
  assert.equal(vis.children[4].children[1].className, 'md-lvl err');
  // 切至原始 Markdown 视图
  a.nodes.get('#btnLogRaw').listeners.click();
  assert.equal(vis.hidden, true);
  assert.equal(a.nodes.get('#output').hidden, false);
  assert(a.nodes.get('#output').textContent.includes('| 时间 | 级别 | 模块 | 事件详情 |'));

  // 6. ColorOS 17 4 栏底栏、sched_ext 渲染、纯调度还原弹层、核心分配预设与 OPLUS 协同
  assert.equal(f.run("DOCK_ORDER.join(',')"), 'home,scene,apps,settings');
  f.run("state={profile:'daily',cfg_scx_enable:'1',scx_active:'1',scx_engine:'scx_feather',scx_headroom:'85',scx_crit:'420',scx_preempt:'12',scx_bg:'98'}; render();");
  assert.equal(f.nodes.get('#govText').textContent, '—');
  assert.equal(f.nodes.get('#stScx').textContent, 'SCX 运行中');

  const h = make();
  h.run("TRANSPORT='exec';");
  const execLog = [];
  let presetApplied = false;
  h.context.window.ksu = {
    exec(cmd, opts, cb) {
      execLog.push(cmd);
      if (cmd.includes("'rules'")) h.context.window[cb](0, '* GameThread prime1+preempt\n', '');
      else if (cmd.includes("'apprule'")) h.context.window[cb](0, 'found=1\nmode=custom\nperf=77\nprime=63\nfloor=22\nthreads=0\n', '');
      else if (cmd.includes("'preset'") && cmd.includes("'ue_render'")) { presetApplied = true; h.context.window[cb](0, 'ok=preset:com.tencent.tmgp.dfm:ue_render:3\n', ''); }
      else if (cmd.includes("'corealloc'") && cmd.includes("'app'") && cmd.includes("'com.tencent.tmgp.dfm'")) {
        h.context.window[cb](0, presetApplied
          ? 'found=1\npkg=com.tencent.tmgp.dfm\nmode=perf\nspec=perf\nthread_rules=2\nsuggested=ue_render\npreset=ue_render\n'
          : 'found=0\npkg=com.tencent.tmgp.dfm\nmode=follow\nspec=\nthread_rules=0\nsuggested=ue_render\npreset=\n', '');
      } else h.context.window[cb](0, 'ok=done\n', '');
    }
  };
  await h.run('loadRules()');
  assert(execLog.some(c => c.includes("'rules'")));
  h.run("appListCache=[{pkg:'com.tencent.tmgp.dfm',mode:'follow',game:true,label:'三角洲行动'}]; openSheet('com.tencent.tmgp.dfm');");
  await new Promise(r => setImmediate(r));
  const recChip = h.nodes.get('#sheetPresetBar').children.find(c => c.dataset.preset === 'ue_render');
  assert(recChip && recChip.className.includes('rec'));
  await recChip.listeners.click();
  await new Promise(r => setImmediate(r));
  assert(execLog.some(c => c.includes("'ue_render'")));

  console.log('PASS WebUI zero-TCP pure ksu.exec channel, Markdown visual log rendering, shell quoting, timeouts/cleanup, ColorOS 17 4-tab UI, corealloc presets and DOM XSS safety');
})().catch(e=>{console.error(e);process.exitCode=1;});
'''


class WebUiBridgeTests(unittest.TestCase):
    def test_native_exec_markdown_log_and_xss_safety(self):
        node = os.environ.get('FEATHER_TEST_NODE') or shutil.which('node') or shutil.which('node.exe')
        if not node:
            self.skipTest('Set FEATHER_TEST_NODE to Node.js (Windows node.exe also works from WSL)')
        script = JS_TEST.replace('SOURCE', json.dumps((ROOT / 'module/webroot/app.js').read_text(encoding='utf-8')))
        result = subprocess.run([node, '-'], input=script, capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        print(result.stdout.strip())


if __name__ == '__main__':
    unittest.main(verbosity=2)
