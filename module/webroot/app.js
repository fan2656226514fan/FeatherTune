/* ============================================================================
   羽量调校 · ColorOS 17 Living Flow WebUI 逻辑  (v5.0.0 · sched_ext 主调度版)
   ---------------------------------------------------------------------------
   通道策略：
     1. 浏览器托管同源 HTTP（action.sh 带 #token=...）
     2. 官方 KSU v2 ksu.io().FileInputStream() 零 shell 读取 token 直连回环 HTTP
     3. 通用 KSU / SukiSU / APatch 单次合并 ksu.exec 首屏 + 异步升级高速 HTTP
   性能优化：
     - DOM 差量更新（setText/setWidth/setSegIdx），3s 轮询 0 无效回流
     - 长列表分片渲染（scheduler.yield 回退）+ content-visibility: auto
     - 全程零 innerHTML，严格匹配 CSP 与 DOM XSS 防护
   ========================================================================== */
'use strict';

const MODID = 'feather_tune';
const CTL   = `/data/adb/modules/${MODID}/bin/ctl.sh`;
const BIN   = `/data/adb/modules/${MODID}/bin/feather`;
const TOKEN_FILE = '/data/adb/feather/webui.token';
const BOOT_MARK  = '__FT_TOK__=';
let HTTP_BASE = 'http://127.0.0.1:7891';
const DEMO  = new URLSearchParams(location.search).get('mock') === '1';

const MOCK_STATE = {
  mode: 'auto', profile: 'daily', screen: '1', fg: 'com.tencent.mm', game: '0',
  battery: '76', temp: '36', batt_status: 'Discharging', cap_perf: '2611200', cap_prime: '2854400',
  max_perf: '3628800', max_prime: '4608000', gov_perf: 'walt',
  gov_prime: 'walt', hmbird: '1', hmbird_live: '0', hmbird_tuned: '0',
  threads: '0', boost_killed: '0', intensity: '50', interactive: '0',
  runner: 'running', market: 'OnePlus 15', model: 'PLK110', android: '17', sdk: '37',
  cfg_enable: '1', cfg_mode: 'auto', cfg_intensity: '50', cfg_auto_game: '1',
  cfg_thread_opt: '1', cfg_screen_off: '1', cfg_kill_boost: '0', cfg_touch_aware: '1',
  cfg_io: '0', cfg_launch_boost: '1', cfg_scx_enable: '1',
  cfg_scx_compaction: '1', cfg_scx_prime_bias: '50', cfg_scx_preempt: '1', cfg_scx_thermal_guard: '1',
  scx_active: '1', scx_engine: 'scx_feather', scx_reason: 'active',
  scx_kernel: '1', scx_btf: '1', scx_loader: '1', scx_headroom: '96',
  scx_local: '18420', scx_global: '3120', scx_crit: '4210', scx_prime: '640', scx_bg: '1890', scx_preempt: '128', scx_starve: '2', scx_cpuperf: '940',
  cfg_core_alloc: '0', cfg_core_alloc_cpuset: '1', cfg_core_alloc_game_yield: '1',
  cfg_core_alloc_skip_self: '0', cfg_bouncing_guard: '0', cfg_game_opt_unlimit: '0',
  oplus_bouncing_node: '1', oplus_bouncing_act: '0', oplus_gameopt_node: '0', oplus_gameopt_act: '0',
  oplus_skipaff_node: '0', oplus_skipaff_act: '0',
  core_alloc_mode: 'off', core_alloc_backend: 'none', core_alloc_pkg: '',
  core_alloc_leased: '0', core_alloc_rules: '2', core_alloc_parked: '0x0',
  games: '328'
};
const MOCK_CA_RULES = `com.ss.android.ugc.aweme=perf
com.tencent.mm{RenderThread|UIThread}=all
com.netease.yyslscn{top2:Thread-}=prime1|prime2`;
const MOCK_RULES = `*  RenderThread|UnityGfx|RHIThread|rhi.thread|VulkanThread  prime2+preempt
*  GameThread|UnityMain|main  prime1+preempt
*  AudioTrack|AudioOut_\\d|AAudio|oboe  low
*  Loading|AsyncLoading|TaskGraphThread|FileIO  perf
*  Network|Socket|NetThread  low`;

let TRANSPORT = '';        // 'exec' | 'http' | 'demo'
let KSU_HTTP = false;
let initialStatusTxt = '';
let hasLoadedOnce = false;
let consecutiveFails = 0;
let refreshInFlight = false;
let refreshQueued = false;
let mutateGen = 0;
let lastProbeReason = '';
const sliderDragging = { intensity: false, scxPrimeBias: false };

/* ------------------------------------------------------------------ 通道 1 */
let execCallbackCounter = 0;
function hasKsuExec() {
  return !!(window.ksu && typeof window.ksu.exec === 'function');
}
function isValidToken(t) {
  return typeof t === 'string' && /^[a-f0-9]{64}$/i.test(t);
}
function isValidStatus(txt) {
  return typeof txt === 'string'
    && txt.length > 0
    && !/^err=/m.test(txt)
    && /^(?:runner|profile|mode)=/m.test(txt);
}
function isReadOnlyCmd(cmd) {
  return cmd === 'status' || cmd === 'doctor' || cmd === 'scx' || cmd === 'rules'
    || cmd === 'corealloc' || cmd === 'corealloc status' || cmd === 'corealloc rules' || cmd === 'corealloc presets' || cmd.startsWith('corealloc app ')
    || cmd === 'labels' || cmd === 'apps' || cmd === 'version' || cmd.startsWith('apprule ')
    || cmd.startsWith('log');
}
function shellQuote(value) {
  return "'" + String(value).replace(/'/g, "'\"'\"'") + "'";
}
function ctlCommand(cmd) {
  const parts = String(cmd).trim().split(/\s+/).filter(Boolean);
  const first = parts[0] || '';
  if (first === 'start' || first === 'stop' || first === 'restart') {
    return ['sh', CTL, ...parts].map(shellQuote).join(' ');
  }
  return [BIN, ...parts].map(shellQuote).join(' ');
}
function ksuExecOnce(command, timeoutMs = 8000) {
  return new Promise((resolve) => {
    if (!hasKsuExec()) return resolve(null);
    let done = false;
    const name = '__feather_exec_' + Date.now() + '_' + execCallbackCounter++;
    const finish = (result) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      delete window[name];
      resolve(result);
    };
    const timer = setTimeout(() => finish(null), timeoutMs);
    window[name] = (errno, stdout, stderr) => finish(Number(errno) === 0
      ? (typeof stdout === 'string' ? stdout : '')
      : 'err=exec_failed\n' + (stderr || 'shell exit ' + errno));
    try {
      window.ksu.exec(command, '{}', name);
    } catch (e) { finish(null); }
  });
}

function readTokenViaKsuIo() {
  try {
    const k = window.ksu;
    if (!k || typeof k.io !== 'function') return '';
    const io = k.io();
    if (!io || typeof io.FileInputStream !== 'function') return '';
    const fis = io.FileInputStream();
    if (!fis || typeof fis.open !== 'function') return '';
    const id = fis.open(TOKEN_FILE);
    if (!id) return '';
    try {
      const b64 = fis.read(id, 128);
      if (!b64) return '';
      const raw = (typeof atob === 'function' ? atob(b64) : '').trim();
      return isValidToken(raw) ? raw : '';
    } finally {
      try { fis.close(id); } catch (e) {}
    }
  } catch (e) {
    return '';
  }
}

async function execApi(cmd) {
  return ksuExecOnce(ctlCommand(cmd));
}

/* ------------------------------------------------------------------ 通道 2 */
const TOKEN_STORAGE = 'ft-webui-token';
let WEB_TOKEN = (() => {
  const fragment = new URLSearchParams(location.hash.slice(1));
  let token = '';
  const supplied = fragment.has('token');
  if (supplied) {
    token = fragment.get('token') || '';
    fragment.delete('token');
    const rest = fragment.toString();
    try { history.replaceState(history.state, '', location.href.split('#')[0] + (rest ? '#' + rest : '')); } catch (e) {}
  } else {
    try { token = sessionStorage.getItem(TOKEN_STORAGE) || ''; } catch (e) {}
  }
  if (!isValidToken(token)) token = '';
  try {
    if (token) sessionStorage.setItem(TOKEN_STORAGE, token);
    else if (supplied) sessionStorage.removeItem(TOKEN_STORAGE);
  } catch (e) {}
  return token;
})();

function httpNeedsToken(path) {
  return !['/', '/index.html', '/style.css', '/app.js', '/favicon.ico', '/version'].includes(path.split('?')[0]);
}
async function httpGetOn(base, path, ms = 1600) {
  if (httpNeedsToken(path) && !WEB_TOKEN) return 'err=missing_token\n';
  const ac = new AbortController();
  const timer = setTimeout(() => ac.abort(), ms);
  try {
    const headers = WEB_TOKEN ? { 'X-Feather-Token': WEB_TOKEN } : {};
    const r = await fetch(base + path, { signal: ac.signal, cache: 'no-store', headers });
    const text = await r.text();
    return r.ok ? text : (/^err=/m.test(text) ? text : 'err=http_' + r.status + '\n');
  } catch (e) { return null; }
  finally { clearTimeout(timer); }
}
async function httpGet(path, ms = 1600) {
  return httpGetOn(HTTP_BASE, path, ms);
}

function httpMap(cmd) {
  const q = encodeURIComponent;
  if (cmd === 'status') return '/status';
  if (cmd === 'doctor') return '/doctor';
  if (cmd === 'scx')    return '/scx';
  if (cmd === 'corealloc' || cmd === 'corealloc status') return '/corealloc';
  if (cmd === 'corealloc rules') return '/corealloc/rules';
  if (cmd === 'corealloc presets') return '/corealloc/presets';
  if (cmd.startsWith('corealloc preset ')) {
    const parts = cmd.split(/\s+/);
    return `/corealloc/preset?p=${q(parts[2] || '')}&id=${q(parts[3] || '')}`;
  }
  if (cmd.startsWith('corealloc app ')) return '/corealloc/app?p=' + q(cmd.slice(14).trim());
  if (cmd.startsWith('corealloc set ')) {
    const parts = cmd.split(/\s+/);
    return `/corealloc/set?p=${q(parts[2] || '')}&s=${q(parts[3] || '')}`;
  }
  if (cmd.startsWith('corealloc add ')) return '/corealloc/add?r=' + q(cmd.slice(14).trim());
  if (cmd.startsWith('corealloc del ')) return '/corealloc/del?r=' + q(cmd.slice(14).trim());
  if (cmd === 'rules')  return '/rules';
  if (cmd === 'restore') return '/restore';
  if (cmd === 'apps') return '/apps';
  if (cmd === 'labels') return '/labels';
  if (cmd.startsWith('apprule ')) return '/apprule?p=' + q(cmd.slice(8).trim());
  if (cmd.startsWith('app ')) return '/app?' + cmd.slice(4).split(/\s+/)
      .map((v, i) => (i === 0 ? 'op=' : i === 1 ? 'p=' : i === 2 ? 'm=' : i === 3 ? 'a=' : i === 4 ? 'b=' : i === 5 ? 'c=' : 'd=') + q(v))
      .join('&');
  if (cmd.startsWith('log')) return '/log?n=' + (cmd.split(/\s+/)[1] || 60);
  if (cmd.startsWith('set ')) {
    const [, k, v] = cmd.split(/\s+/);
    return `/set?k=${q(k)}&v=${q(v || '')}`;
  }
  if (cmd.startsWith('mode ')) return '/mode?m=' + q(cmd.split(/\s+/)[1] || '');
  return null;
}

/* ------------------------------------------------------------------ 统一  */
async function api(cmd) {
  if (TRANSPORT === 'demo') return null;
  if (TRANSPORT === 'exec') return execApi(cmd);
  if (TRANSPORT === 'http') {
    const m = httpMap(cmd);
    if (!m) return hasKsuExec() ? execApi(cmd) : null;
    const slow = m.startsWith('/apps') || m.startsWith('/doctor') || m.startsWith('/log');
    const r = await httpGet(m, slow ? 8000 : 1600);
    if ((r === null || /^err=(unauthorized|http_403)/m.test(r)) && hasKsuExec() && isReadOnlyCmd(cmd)) {
      if (r && /^err=(unauthorized|http_403)/m.test(r)) { WEB_TOKEN = ''; KSU_HTTP = false; }
      const e = await execApi(cmd);
      if (e !== null && !/^err=/m.test(e)) {
        TRANSPORT = 'exec';
        KSU_HTTP = false;
        return e;
      }
    }
    return r;
  }
  return null;
}

function operationFailed(result) {
  const reason = /err=(missing_token|unauthorized)/.test(result || '')
    ? '缺少或无效的 WebUI 令牌，请从模块操作按钮重新打开授权入口。'
    : '操作失败：' + ((result || '命令通道不可用').trim());
  toast(reason);
  const output = document.querySelector('#output');
  if (output) {
    document.querySelector('#outputBox').hidden = false;
    output.textContent = reason;
  }
  return false;
}
async function mutate(cmd) {
  mutateGen++;
  const result = await api(cmd);
  if (result === null || !result || /^err=/m.test(result)) return operationFailed(result);
  return true;
}

let probePromise = null;
function parseBootstrapOutput(raw) {
  if (typeof raw !== 'string' || !raw || /^err=/m.test(raw)) return { token: '', status: '' };
  let token = '';
  const lines = [];
  raw.split('\n').forEach((line) => {
    if (line.startsWith(BOOT_MARK)) {
      const cand = line.slice(BOOT_MARK.length).trim();
      if (isValidToken(cand)) token = cand;
    } else {
      lines.push(line);
    }
  });
  const status = lines.join('\n').trim();
  return { token, status: isValidStatus(status) ? status : '' };
}
function tryUpgradeToHttp() {
  if (!isValidToken(WEB_TOKEN) || TRANSPORT !== 'exec') return;
  httpGetOn(HTTP_BASE, '/status', 1200).then((h) => {
    if (isValidStatus(h) && TRANSPORT === 'exec') {
      TRANSPORT = 'http';
      KSU_HTTP = true;
      state = parseKV(h);
      hasLoadedOnce = true;
      consecutiveFails = 0;
      render();
    }
  }).catch(() => {});
}
async function bootstrapKsuExec() {
  const cmd = `t=$(cat ${shellQuote(TOKEN_FILE)} 2>/dev/null); printf '${BOOT_MARK}%s\\n' "$t"; ${shellQuote(BIN)} 'status'`;
  for (let attempt = 0; attempt < 2; attempt++) {
    const raw = await ksuExecOnce(cmd, attempt === 0 ? 4500 : 6000);
    const parsed = parseBootstrapOutput(raw);
    if (parsed.status) return parsed;
    if (raw && /^err=exec_failed/m.test(raw)) {
      lastProbeReason = '管理器拒绝了 WebUI shell 调用（请到 设置 → 超级用户 允许 WebUI 高级 API）。';
      return { token: '', status: '' };
    }
    if (attempt === 0) await new Promise((r) => setTimeout(r, 250));
  }
  return { token: '', status: '' };
}

function clearInvalidStoredToken() {
  WEB_TOKEN = '';
  try { sessionStorage.removeItem(TOKEN_STORAGE); } catch (e) {}
}

function probe() {
  if (probePromise) return probePromise;
  probePromise = (async () => {
    lastProbeReason = '';
    KSU_HTTP = false;

    if (location.protocol === 'http:' && isValidToken(WEB_TOKEN)) {
      const s0 = await httpGetOn('', '/status', 1600);
      if (isValidStatus(s0)) {
        HTTP_BASE = '';
        TRANSPORT = 'http';
        initialStatusTxt = s0;
        return TRANSPORT;
      }
      if (s0 && /^err=(unauthorized|http_403)/m.test(s0)) {
        clearInvalidStoredToken();
        lastProbeReason = 'WebUI 授权令牌已失效，请点击模块「操作」按钮重新打开授权入口。';
      }
    }

    if (hasKsuExec()) {
      const ioTok = isValidToken(WEB_TOKEN) ? WEB_TOKEN : readTokenViaKsuIo();
      if (ioTok) {
        WEB_TOKEN = ioTok;
        const h0 = await httpGetOn(HTTP_BASE, '/status', 1200);
        if (isValidStatus(h0)) {
          TRANSPORT = 'http';
          KSU_HTTP = true;
          initialStatusTxt = h0;
          return TRANSPORT;
        }
        if (h0 && /^err=(unauthorized|http_403)/m.test(h0)) clearInvalidStoredToken();
      }
      const boot = await bootstrapKsuExec();
      if (boot.status) {
        initialStatusTxt = boot.status;
        TRANSPORT = 'exec';
        if (boot.token) {
          WEB_TOKEN = boot.token;
          tryUpgradeToHttp();
        }
        return TRANSPORT;
      }
    }

    if (isValidToken(WEB_TOKEN)) {
      const h = await httpGetOn(HTTP_BASE, '/status', 1600);
      if (isValidStatus(h)) {
        TRANSPORT = 'http';
        KSU_HTTP = hasKsuExec();
        initialStatusTxt = h;
        return TRANSPORT;
      }
      if (h && /^err=(unauthorized|http_403)/m.test(h)) {
        clearInvalidStoredToken();
        lastProbeReason = 'WebUI 授权令牌已失效，请点击模块「操作」按钮重新打开授权入口。';
      }
    } else if (!hasKsuExec() && !lastProbeReason) {
      const v = await httpGetOn(location.protocol === 'http:' ? '' : HTTP_BASE, '/version', 1200);
      if (v && /v\d/.test(v)) {
        lastProbeReason = '已检测到守护进程，但缺少 WebUI 授权令牌。请点击模块「操作」按钮打开带令牌的入口。';
      }
    }

    TRANSPORT = DEMO ? 'demo' : '';
    if (!TRANSPORT) probePromise = null;
    return TRANSPORT;
  })();
  return probePromise;
}

/* -------------------------------------------------------------------- 工具 */
function parseKV(txt) {
  const out = {};
  if (!txt) return out;
  txt.split('\n').forEach((line) => {
    const i = line.indexOf('=');
    if (i > 0) out[line.slice(0, i).trim()] = line.slice(i + 1).trim();
  });
  return out;
}
const $  = (s) => document.querySelector(s);
const $$ = (s) => Array.from(document.querySelectorAll(s));
function dom(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined) n.textContent = text;
  return n;
}
function setText(el, val) {
  if (!el) return;
  const s = String(val);
  if (el.textContent !== s) el.textContent = s;
}
function setWidth(el, pct) {
  if (!el || !el.style) return;
  const w = Math.max(0, Math.min(100, pct)).toFixed(1) + '%';
  if (el.style.width !== w) el.style.width = w;
}
function setSegIdx(segEl, idx) {
  if (!segEl || !segEl.style || typeof segEl.style.setProperty !== 'function') return;
  segEl.style.setProperty('--seg-idx', String(Math.max(0, idx)));
}
function yieldToMain() {
  if (typeof window !== 'undefined' && window.scheduler && typeof window.scheduler.yield === 'function') {
    return window.scheduler.yield();
  }
  return new Promise((r) => setTimeout(r, 0));
}
function replaceDom(host, frag) {
  if (!host) return;
  if (typeof host.replaceChildren === 'function') host.replaceChildren(frag);
  else { host.textContent = ''; host.appendChild(frag); }
}
const fmtMHz = (khz) => {
  const n = parseInt(khz, 10);
  if (!n) return '—';
  return n >= 1000000 ? (n / 1000000).toFixed(2) + 'G' : Math.round(n / 1000) + 'M';
};
const PROFILE_CN = {
  daily: '均衡', battery: '省电', game: '游戏', perf: '满速', sleep: '熄屏',
  camera: '相机', custom: '自定义', off: '已停用', stopped: '已停止', starting: '启动中'
};
const TRANSPORT_CN = { exec: '内核接口', http: '本机端口', 'ksu-http': '内核直连', demo: '演示', '': '未连接' };
function transportLabel() {
  if (TRANSPORT === 'http' && KSU_HTTP) return TRANSPORT_CN['ksu-http'];
  return TRANSPORT_CN[TRANSPORT] || TRANSPORT || '未连接';
}

let state = {};
let activeTab = 'home';

/* -------------------------------------------------------------------- 主题 */
function applyTheme(mode) {
  document.documentElement.setAttribute('data-theme', mode);
  const meta = document.querySelector('meta[name="color-scheme"]');
  if (meta) meta.setAttribute('content', mode === 'light' ? 'light' : mode === 'dark' ? 'dark' : 'light dark');
  try { localStorage.setItem('ft-theme', mode); } catch (e) {}
}
function syncSliderTrack(el) {
  if (!el || !el.style || typeof el.style.setProperty !== 'function') return;
  const min = parseFloat(el.min || '0');
  const max = parseFloat(el.max || '100');
  const val = parseFloat(el.value || '0');
  const pct = max > min ? Math.max(0, Math.min(100, (val - min) / (max - min) * 100)) : 0;
  el.style.setProperty('--p', pct.toFixed(1) + '%');
}
$('#themeBtn')?.addEventListener('click', () => {
  const cur = document.documentElement.getAttribute('data-theme') || 'auto';
  applyTheme(cur === 'auto' ? 'light' : cur === 'light' ? 'dark' : 'auto');
  toast(cur === 'auto' ? '浅色' : cur === 'light' ? '深色' : '跟随系统');
});

let toastEl = null;
let toastFadeTimer = null;
let toastHideTimer = null;
function toast(msg) {
  if (hasKsuExec() && window.ksu && window.ksu.toast) { window.ksu.toast(msg); return; }
  clearTimeout(toastFadeTimer);
  clearTimeout(toastHideTimer);
  if (!toastEl || !toastEl.isConnected) {
    toastEl = document.createElement('div');
    toastEl.style.cssText = 'position:fixed;left:50%;bottom:96px;transform:translateX(-50%);' +
      'background:rgba(20,22,27,.92);color:#fff;padding:9px 16px;border-radius:999px;' +
      'font-size:13px;font-weight:500;z-index:99;pointer-events:none;transition:opacity .25s';
    document.body.appendChild(toastEl);
  }
  toastEl.textContent = msg;
  toastEl.style.opacity = '1';
  toastFadeTimer = setTimeout(() => { if (toastEl) toastEl.style.opacity = '0'; }, 1400);
  toastHideTimer = setTimeout(() => { if (toastEl) { toastEl.remove(); toastEl = null; } }, 1750);
}

/* ---------------------------------------------------------------- 状态刷新 */
function showBlocker(on, msg) {
  const b = $('#blocker');
  if (!b) return;
  b.classList.toggle('hidden', !on);
  if (on) {
    setText($('#blockerMsg'), msg || '未检测到可用的命令通道。');
    setText($('#statusline'), '连接失败');
  }
}

async function refresh() {
  if (refreshInFlight) { refreshQueued = true; return; }
  refreshInFlight = true;
  try {
    if (TRANSPORT === 'demo') {
      state = { ...MOCK_STATE };
      hasLoadedOnce = true;
      render();
      return;
    }
    if (!TRANSPORT) {
      const t = await probe();
      if (!t) {
        showBlocker(true, lastProbeReason || 'WebUI 拿不到执行通道：管理器的 shell 接口未授权或守护进程未启动。');
        return;
      }
      showBlocker(false);
    }

    const myMutGen = mutateGen;
    let txt = '';
    if (initialStatusTxt) {
      txt = initialStatusTxt;
      initialStatusTxt = '';
    } else {
      txt = await api('status');
    }

    if (!isValidStatus(txt)) {
      if (TRANSPORT === 'exec' && isValidToken(WEB_TOKEN)) {
        const h = await httpGet('/status', 1600);
        if (isValidStatus(h)) {
          TRANSPORT = 'http';
          KSU_HTTP = hasKsuExec();
          txt = h;
        }
      } else if (TRANSPORT === 'http' && hasKsuExec()) {
        const boot = await bootstrapKsuExec();
        if (boot.status) {
          TRANSPORT = 'exec';
          KSU_HTTP = false;
          if (boot.token) { WEB_TOKEN = boot.token; tryUpgradeToHttp(); }
          txt = boot.status;
        }
      }
    }

    if (!isValidStatus(txt)) {
      consecutiveFails++;
      if (hasLoadedOnce && consecutiveFails < 3) return;
      probePromise = null;
      TRANSPORT = '';
      KSU_HTTP = false;
      const errMsg = /err=(missing_token|unauthorized)/.test(txt || '')
        ? '缺少或无效的 WebUI 令牌，请从模块操作按钮重新打开授权入口。'
        : '命令已发出但未获得有效状态。若管理器提示“高级 API 未授权”，请到 设置 → 超级用户 允许 WebUI 调用 shell。';
      showBlocker(true, errMsg);
      return;
    }

    // 若请求在途期间用户触发了写操作，丢弃过时快照并立即补拉最新状态，防止开关/滑条瞬时回弹
    if (myMutGen !== mutateGen) {
      refreshQueued = true;
      return;
    }

    consecutiveFails = 0;
    hasLoadedOnce = true;
    showBlocker(false);
    state = parseKV(txt);
    render();
  } finally {
    refreshInFlight = false;
    if (refreshQueued) {
      refreshQueued = false;
      setTimeout(refresh, 80);
    }
  }
}

function render() {
  const p = state.profile || state.mode || 'daily';
  const disabled = state.cfg_enable === '0' || p === 'off';
  const running = (state.runner || 'running') === 'running';

  const hero = $('#hero');
  if (hero && hero.dataset) hero.dataset.scene = disabled ? 'off' : p;
  setText($('#profileName'), PROFILE_CN[p] || p);
  const HERO_TAG = {
    daily:   state.scx_active === '1' ? 'sched_ext 4 级队列闭环 · 紧凑装箱省电跟手' : 'WALT/EAS 回退护栏 · 触控全速放开，离手平滑收紧',
    battery: '续航优先 · 严控超大核晋升与后台频限',
    game:    state.cfg_game_mode === 'scx' ? 'sched_ext 游戏低时延档 · 1.5ms 关键片双超大核' : '已自动卸载 SCX 并交还一加风驰引擎 · 零冲突满帧',
    perf:    '性能全开 · 频率护栏与超大核门槛全面放开',
    sleep:   '熄屏节能 · 封停超大核，亮屏或电源键即刻退出',
    camera:  '相机场景 · 已自动让渡一加 CameraScene 引擎',
    custom:  '单应用独立白名单策略生效中',
    off:     '全部参数已还原 · 点右上胶囊一键恢复',
    stopped: '守护进程未运行'
  };
  setText($('#heroTagline'), HERO_TAG[disabled ? 'off' : p] || '智能场景调度');

  const pill = $('#runPill');
  if (pill) {
    pill.classList.toggle('off', !running || disabled);
    pill.classList.toggle('actionable', disabled);
    setText(pill.querySelector('span'), !running ? '已停止' : (disabled ? '已停用 · 恢复' : '运行中'));
  }
  const rchip = $('#resumeChip');
  if (rchip) {
    rchip.classList.toggle('hidden', !(running && disabled));
    setText($('#resumeChipText') || rchip, '模块已停用 · 点此一键恢复启用');
  }

  setText($('#restartTitle'), disabled ? '恢复启用并重启' : '重启守护进程');
  setText($('#restartSub'), disabled
    ? '模块当前已停用，点击立即恢复启用并重启守护进程'
    : '改动异常或已停用时一键重启并恢复启用');

  const model = state.market || state.model || state.device || '未知机型';
  const andr = state.android || '';
  const subEl = $('#subtitle');
  if (subEl) {
    setText(subEl, `${model}${andr ? ' · Android ' + andr : ''}${state.hmbird === '1' ? ' · 风驰内核' : ''}`);
    subEl.title = [state.market, state.model, state.device, state.platform].filter(Boolean).join(' / ');
  }
  setText($('#statusline'), `${PROFILE_CN[p] || p} · ${transportLabel()}`);

  setText($('#capPerf'), fmtMHz(state.cap_perf));
  setText($('#capPrime'), fmtMHz(state.cap_prime));
  const cPerf = parseInt(state.cap_perf || '0', 10), mPerf = parseInt(state.max_perf || '0', 10);
  const cPrime = parseInt(state.cap_prime || '0', 10), mPrime = parseInt(state.max_prime || '0', 10);
  setWidth($('#capPerfBar'), mPerf > 0 && cPerf > 0 ? Math.min(100, (cPerf * 100) / mPerf) : 100);
  setWidth($('#capPrimeBar'), mPrime > 0 && cPrime > 0 ? Math.min(100, (cPrime * 100) / mPrime) : 100);
  const gp = state.gov_prime || '—', gf = state.gov_perf || '';
  setText($('#govText'), (!gf || gp === gf) ? gp : `${gf}/${gp}`);
  const scxEng = state.scx_engine || 'fallback_walt';
  const hrVal = state.scx_headroom || '100';
  setText($('#heroScxMini'), state.scx_active === '1'
    ? `SCX · ${hrVal}%`
    : (scxEng === 'yield_hmbird' ? '风驰让渡' : (scxEng === 'yield_camera' ? '相机让渡' : `WALT · ${hrVal}%`)));

  // 2×2 Bento 瓷砖更新（电池与温度为纯只读调度参考）
  const battNum = parseInt(state.battery || '0', 10);
  const bStat = state.batt_status || '';
  setText($('#mBattery'), state.battery ? state.battery + '%' : '—');
  setWidth($('#bentoBattBar'), battNum);
  const bs = $('#bentoBattState');
  if (bs) {
    const isPlug = bStat === 'Charging' || bStat === 'Full';
    const bTxt = bStat === 'Charging' ? '充电中' : (bStat === 'Full' ? '已充满' : (bStat === 'Not charging' ? '未充电' : '放电中'));
    setText(bs, bStat ? bTxt : '—');
    bs.classList.toggle('on', isPlug);
    bs.classList.toggle('warm', !isPlug && battNum > 0 && battNum <= 20);
  }
  setText($('#bentoBattHint'), (bStat === 'Charging' || bStat === 'Full') ? '外接供电中' : '≤20% 自动省电');

  const tempNum = parseInt(state.temp || '0', 10);
  setText($('#mTemp'), state.temp ? state.temp + '°C' : '—');
  setWidth($('#bentoTempBar'), tempNum > 0 ? Math.max(8, Math.min(100, (tempNum - 20) * 100 / 32)) : 0);
  const btTag = $('#bentoTempTag');
  if (btTag) {
    const tagTxt = !tempNum ? '—' : tempNum >= 45 ? '偏高' : tempNum >= 40 ? '温热' : tempNum >= 34 ? '温和' : '凉爽';
    setText(btTag, tagTxt);
    btTag.classList.toggle('hot', tempNum >= 45);
    btTag.classList.toggle('warm', tempNum >= 40 && tempNum < 45);
    btTag.classList.toggle('on', tempNum > 0 && tempNum < 40);
  }

  const fg = state.fg || '';
  setText($('#mFg'), (fg && labelsMap[fg]) ? labelsMap[fg] : (fg || '—'));
  const fgEl = $('#mFg');
  if (fgEl) fgEl.title = fg;
  setText($('#mFgSub'), fg && labelsMap[fg] ? fg : '前台应用');

  const hm = state.hmbird === '1';
  const hmEl = $('#stHm');
  if (hmEl) {
    setText(hmEl, hm ? (state.hmbird_live === '1' ? '风驰接管' : '风驰就绪') : '无风驰');
    hmEl.classList.toggle('on', hm);
  }

  // 守护状态三胶囊
  const rEl = $('#stRunner');
  if (rEl) { setText(rEl, running ? '运行中' : '已停止'); rEl.classList.toggle('ok', running); }
  const bk = parseInt(state.boost_killed || '0', 10);
  const bp = parseInt(state.boost_probed || '0', 10);
  const bm = parseInt(state.boost_mode || '0', 10);
  const bsrc = bm === 1 ? 'WALT' : bm === 2 ? 'oplus_touch' : bm === 3 ? 'legacy' : '';
  const bEl = $('#stBoost');
  if (bEl) {
    setText(bEl, state.cfg_kill_boost !== '1' ? '保留厂商' : (bk > 0 ? bk + ' 项' : (bp > 0 ? '不可写' : '无节点')));
    bEl.title = bk > 0 ? `来源 ${bsrc}，候选 ${bp} 个` : '';
    bEl.classList.toggle('on', bk > 0);
  }
  const tc = $('#stTransport');
  if (tc) {
    setText(tc, transportLabel());
    tc.classList.toggle('on', !!TRANSPORT && TRANSPORT !== 'demo');
  }

  // 全部开关同步
  const map = {
    scx_enable: state.cfg_scx_enable,
    scx_compaction: state.cfg_scx_compaction,
    scx_preempt: state.cfg_scx_preempt,
    scx_thermal_guard: state.cfg_scx_thermal_guard,
    auto_game: state.cfg_auto_game, thread_opt: state.cfg_thread_opt,
    screen_off_saver: state.cfg_screen_off, kill_boost: state.cfg_kill_boost,
    launch_boost: state.cfg_launch_boost, io_tune: state.cfg_io,
    touch_aware: state.cfg_touch_aware,
    prop_adreno_no_aff: state.cfg_prop_adreno_no_aff,
    core_alloc: state.cfg_core_alloc, core_alloc_cpuset: state.cfg_core_alloc_cpuset,
    core_alloc_game_yield: state.cfg_core_alloc_game_yield,
    core_alloc_skip_self: state.cfg_core_alloc_skip_self,
    bouncing_guard: state.cfg_bouncing_guard,
    game_opt_unlimit: state.cfg_game_opt_unlimit
  };
  $$('.cos-switch input').forEach((el) => {
    const k = el.dataset.key;
    if (k in map && map[k] !== undefined) {
      const v = map[k] === '1';
      if (el.checked !== v) el.checked = v;
    }
  });

  // 纯内存一次性 GPU 渲染属性读回状态
  const adrenoLive = state.prop_adreno_live || '';
  setText($('#propAdrenoSub'), state.cfg_prop_adreno_no_aff === '1'
    ? (adrenoLive === 'true'
      ? 'debug.adreno.disable_backend_affinity=true · 已写入内存，新开应用/游戏生效'
      : 'debug.adreno.disable_backend_affinity · 等待写入')
    : `debug.adreno.disable_backend_affinity · ${adrenoLive ? '当前=' + adrenoLive + '（原厂）' : '未设置（默认关闭，可能略增功耗）'}`);

  // 核心分配双引擎实时状态
  const caSub = $('#caSub');
  if (caSub) {
    const caEn = state.cfg_core_alloc === '1';
    const caMode = state.core_alloc_mode || (caEn ? 'idle' : 'off');
    const caPkg = state.core_alloc_pkg || '';
    const caLeased = parseInt(state.core_alloc_leased || '0', 10);
    const caRules = parseInt(state.core_alloc_rules || '0', 10);
    const caBack = state.core_alloc_backend || 'none';
    const CA_MODE_CN = { static: '静态分配', dynamic: '动态 Top-N', auto: 'Auto 负载分配', yield_hmbird: '风驰让渡' };
    setText(caSub, !caEn
      ? '默认关闭；支持静态包/线程规则、动态 top1/top2 匿名重线程与单应用 Auto 负载分配（RT 豁免，退出自动还原）'
      : caMode === 'yield_hmbird'
        ? `当前游戏 official 档已自动让渡一加风驰（零冲突 · 规则 ${caRules} 条）`
        : caLeased > 0
          ? `${CA_MODE_CN[caMode] || caMode} · ${caPkg || '前台'} · 租约 ${caLeased} 线程 · ${caBack}（规则 ${caRules} 条）`
          : `已启用待命（已加载 ${caRules} 条规则；请在「应用」页为目标应用分配核心）`);
  }

  // OPLUS 原厂内核按场景协同实时状态（无节点时自动标注，绝不误报）
  const bNode = state.oplus_bouncing_node;
  setText($('#bouncingSub'), bNode === '-1'
    ? '当前设备无 cpufreq_bouncing 节点（仅一加/OPLUS 内核支持，自动跳过）'
    : state.cfg_bouncing_guard === '1'
      ? (state.oplus_bouncing_act === '1'
        ? 'cpufreq_bouncing 已在本场景暂关（原值已入还原日志，退出/息屏自动恢复）'
        : `已启用待命（当前节点=${bNode === '1' ? '开启' : '关闭'}；日常保留原厂抑峰，进满速或 SCX/激进游戏档才暂关）`)
      : `默认关闭（当前原厂节点=${bNode === '1' ? '开启' : (bNode === '0' ? '关闭' : '未探测')}）；仅满速/SCX/激进游戏档暂关 50ms 弹跳限频`);

  const gNode = state.oplus_gameopt_node;
  setText($('#gameOptUnlimitSub'), gNode === '-1'
    ? '当前设备无 /proc/game_opt/disable_cpufreq_limit 节点（自动跳过）'
    : state.cfg_game_opt_unlimit === '1'
      ? (state.oplus_gameopt_act === '1'
        ? 'game_opt 自身限频已在本游戏档暂清（不碰温控，切出立即恢复）'
        : '已启用待命；仅在 SCX/激进游戏档暂清 game_opt 自身限频，官方风驰档不触碰')
      : '默认关闭；仅 SCX/激进游戏档暂清 /proc/game_opt 自身限频防双头互搏，不碰温控与官方风驰档');

  const sNode = state.oplus_skipaff_node;
  setText($('#caSkipAffSub'), sNode === '-1'
    ? '当前设备无 /proc/game_opt/skip_gameself_setaffinity 节点（自动跳过）'
    : state.cfg_core_alloc_skip_self === '1'
      ? (state.oplus_skipaff_act === '1'
        ? '已激活内核拦截：阻止当前游戏进程覆写亲和性，外部核心分配照常放行'
        : '已启用待命；仅在核心分配接管游戏线程期间激活，退出立即还原')
      : '默认关闭；仅核心分配接管游戏期间启用 skip_gameself_setaffinity，阻止游戏覆写亲和性，退出即还原');

  // sched_ext 主调度闭环状态
  const scxEl = $('#stScx');
  if (scxEl) {
    const en = state.cfg_scx_enable !== '0';
    const act = state.scx_active === '1';
    const eng = state.scx_engine || (en ? 'fallback_walt' : 'fallback_walt');
    const hr = parseInt(state.scx_headroom || '100', 10);
    const crit = parseInt(state.scx_crit || '0', 10);
    const pre = parseInt(state.scx_preempt || '0', 10);
    const bg = parseInt(state.scx_bg || '0', 10);
    const ENG_CN = {
      scx_feather: 'SCX 运行中',
      yield_hmbird: '风驰让渡',
      yield_camera: '相机让渡',
      yield_external: '外部 SCX',
      fallback_walt: 'WALT 回退',
      off: '已停用'
    };
    setText(scxEl, !en ? 'WALT 回退' : (ENG_CN[eng] || eng));
    scxEl.classList.toggle('on', en && act);
    setText($('#bentoHrBadge'), state.cfg_scx_thermal_guard === '0' ? '热护栏关' : `热裕量 ${hr}%`);
    setWidth($('#bentoHrBar'), state.cfg_scx_thermal_guard === '0' ? 100 : hr);
    const summary = !en
      ? 'sched_ext 已关闭，使用 WALT/EAS 护栏与核心分配'
      : act
        ? `feather_scx · 关键 ${crit} · 抢占 ${pre} · 后台限核 ${bg}`
        : eng === 'yield_hmbird'
          ? '游戏 official 档已卸载 SCX，完整让渡一加风驰'
          : eng === 'yield_camera'
            ? '相机场景已卸载 SCX，让渡原厂 CameraScene'
            : `已自动回退 WALT/EAS（${state.scx_reason || 'kernel_unsupported'}）`;
    setText($('#stScxSub'), summary);
    setText($('#scxSub'), summary);
  }

  // 超大核晋升倾向滑条同步
  const pb = parseInt(state.cfg_scx_prime_bias ?? '50', 10);
  const pbEl = $('#scxPrimeBias');
  if (pbEl && !sliderDragging.scxPrimeBias && document.activeElement !== pbEl) {
    pbEl.value = pb;
    syncSliderTrack(pbEl);
    setText($('#primeBiasVal'), pb + '%');
  }

  // 模式分段器 & Hero 快捷模式条同步
  const cfgMode = state.cfg_mode || state.mode || 'auto';
  const modeBtns = $$('#modeSeg button');
  let modeIdx = 0;
  modeBtns.forEach((b, i) => {
    const on = b.dataset.mode === cfgMode;
    b.classList.toggle('on', on);
    if (on) modeIdx = i;
  });
  setSegIdx($('#modeSeg'), modeIdx);
  $$('#heroModeBar button').forEach((b) => b.classList.toggle('on', b.dataset.qmode === cfgMode));
  setText($('#modeDesc'), MODE_DESC[cfgMode] || '');

  // 游戏档分段器
  const gm = state.cfg_game_mode || 'official';
  const gmBtns = $$('#gameModeSeg button');
  let gmIdx = 0;
  gmBtns.forEach((b, i) => {
    const on = b.dataset.gm === gm;
    b.classList.toggle('on', on);
    if (on) gmIdx = i;
  });
  setSegIdx($('#gameModeSeg'), gmIdx);
  setText($('#gameModeDesc'), GAME_MODE_DESC[gm] || '');

  // 强度滑条
  const iv = parseInt(state.cfg_intensity ?? state.intensity ?? '50', 10);
  const slider = $('#intensity');
  if (slider && !sliderDragging.intensity && document.activeElement !== slider) {
    slider.value = iv;
    syncSliderTrack(slider);
    setText($('#intVal'), iv + '%');
  }
  const curIv = slider && (sliderDragging.intensity || document.activeElement === slider)
    ? (parseInt(slider.value, 10) || iv) : iv;
  renderSceneTable(curIv, p, gm);
}

const MODE_DESC = {
  auto:    '根据前台应用、亮灭屏和电量自动切换场景，兼顾跟手与续航。',
  daily:   '锁定日常：触摸与切应用全速放开，离手空闲期适度收紧高频段。',
  battery: '锁定省电：限制性能簇与超大核上限并收紧后台 uclamp，延长续航。',
  game:    '锁定游戏：按游戏档位策略运行（默认交还一加风驰引擎）。',
  perf:    '锁定满速：完全释放频率上限，仅保留轻量后台 uclamp 约束。'
};
const GAME_MODE_DESC = {
  official:   '默认「风驰」：进游戏自动卸载 scx_feather 并还原 walt，完整交还一加风驰引擎，零冲突。',
  scx:        '「SCX」：由 scx_feather 游戏低时延档接管（1.5ms 关键片 + 双超大核分流 + 后台强隔离）。',
  light:      '「轻量」：仅同步风驰 frame_per_sec 到屏幕刷新率，不动频率地板与绑核。',
  aggressive: '「激进」：写入实验性风驰系数、抬高性能簇地板并按 rules.conf 标记线程亲和，可能增加发热。'
};

let lastSceneKey = '';
function renderSceneTable(iv, curProfile, gameMode) {
  const gm = gameMode || state.cfg_game_mode || 'official';
  const key = `${iv}|${curProfile}|${gm}`;
  if (key === lastSceneKey) return;
  lastSceneKey = key;
  const shift = (v) => Math.max(15, Math.min(100, v + Math.trunc((50 - iv) * 2 / 5)));
  const gameDesc = gm === 'scx'
    ? 'scx_feather 低时延游戏档（1.5ms 关键片 + 双超大核 + 后台隔离）'
    : gm === 'light'
      ? '100% 释放 + 风驰同步面板刷新率'
      : gm === 'aggressive'
        ? '地板抬升 + rules.conf 线程归位（实验）'
        : '默认卸载 SCX 并 100% 释放，完整交还风驰引擎';
  const rows = [
    ['daily',   '日常（离手空闲）', `性能 ${shift(72)}% / 超大 ${shift(62)}% · 触摸 100%`],
    ['battery', '省电（低电自动）', `性能 ${shift(50)}% / 超大 ${shift(45)}% · 触摸 75/65%`],
    ['sleep',   '熄屏 3 秒后',      `性能 ${shift(60)}% / 超大 ${shift(50)}% · 亮屏即退`],
    ['game',    '游戏（命中名单）', gameDesc]
  ];
  const host = $('#sceneRows');
  if (!host) return;
  const frag = document.createDocumentFragment();
  rows.forEach(([k, name, desc]) => {
    const row = dom('div', 'srow' + (curProfile === k ? ' cur' : ''));
    row.appendChild(dom('span', 'sn', name));
    row.appendChild(dom('span', 'sv', desc));
    frag.appendChild(row);
  });
  replaceDom(host, frag);
}

/* -------------------------------------------------------------------- 交互 */
const DOCK_ORDER = ['home', 'scene', 'apps', 'settings'];
function showTab(name) {
  const idx = DOCK_ORDER.indexOf(name);
  if (idx < 0) return;
  activeTab = name;
  DOCK_ORDER.forEach((t) => {
    const el = $('#tab-' + t);
    if (el) el.classList.toggle('hidden', t !== name);
  });
  $$('.dock-btn').forEach((b) => b.classList.toggle('on', b.dataset.tab === name));
  const dock = $('#dock');
  if (dock && dock.style && typeof dock.style.setProperty === 'function') {
    dock.style.setProperty('--dock-idx', String(idx));
  }
  if (name === 'apps' && !appsLoaded) { loadApps(); loadRules(); loadCoreAllocRules(); }
  else if (name === 'apps') { loadCoreAllocRules(); }
}

$$('.dock-btn').forEach((b) => b.addEventListener('click', () => showTab(b.dataset.tab)));

// 全部开关绑定
$$('.cos-switch input').forEach((el) => {
  el.addEventListener('change', async () => {
    const k = el.dataset.key;
    if (!k) return;
    if (!await mutate(`set ${k} ${el.checked ? 1 : 0}`)) { el.checked = !el.checked; return; }
    toast('已更新');
    setTimeout(refresh, 450);
  });
});

// 快捷模式条 & 调度页模式分段器
async function switchMode(m) {
  if (!m) return;
  if (!await mutate('mode ' + m)) return;
  toast('已切到 ' + ({ auto: '自动', daily: '均衡', battery: '省电', game: '游戏', perf: '满速' }[m] || m));
  setTimeout(refresh, 400);
}
$$('#modeSeg button').forEach((b) => b.addEventListener('click', () => switchMode(b.dataset.mode)));
$$('#heroModeBar button').forEach((b) => b.addEventListener('click', () => switchMode(b.dataset.qmode)));

$$('#gameModeSeg button').forEach((b) => b.addEventListener('click', async () => {
  const gm = b.dataset.gm;
  if (!await mutate('set game_mode ' + gm)) return;
  toast('游戏档已切到 ' + b.textContent);
  setTimeout(refresh, 400);
}));

// 强度滑条
const sliderEl = $('#intensity');
if (sliderEl) {
  syncSliderTrack(sliderEl);
  const startDrag = () => { sliderDragging.intensity = true; };
  const endDrag = () => { sliderDragging.intensity = false; };
  sliderEl.addEventListener('pointerdown', startDrag, { passive: true });
  sliderEl.addEventListener('pointerup', endDrag, { passive: true });
  sliderEl.addEventListener('pointercancel', endDrag, { passive: true });
  sliderEl.addEventListener('blur', endDrag);
  sliderEl.addEventListener('input', () => {
    sliderDragging.intensity = true;
    const v = parseInt(sliderEl.value, 10);
    syncSliderTrack(sliderEl);
    setText($('#intVal'), v + '%');
    renderSceneTable(v, state.profile || 'daily', state.cfg_game_mode || 'official');
  });
  sliderEl.addEventListener('change', async () => {
    sliderDragging.intensity = false;
    if (!await mutate('set intensity ' + sliderEl.value)) {
      const oldIv = parseInt(state.cfg_intensity ?? state.intensity ?? '50', 10);
      sliderEl.value = oldIv;
      syncSliderTrack(sliderEl);
      setText($('#intVal'), oldIv + '%');
      renderSceneTable(oldIv, state.profile || 'daily', state.cfg_game_mode || 'official');
      return;
    }
    toast('强度已设为 ' + sliderEl.value + '%');
    setTimeout(refresh, 500);
  });
}

// 超大核晋升倾向滑条
const pbSliderEl = $('#scxPrimeBias');
if (pbSliderEl) {
  syncSliderTrack(pbSliderEl);
  const startDrag = () => { sliderDragging.scxPrimeBias = true; };
  const endDrag = () => { sliderDragging.scxPrimeBias = false; };
  pbSliderEl.addEventListener('pointerdown', startDrag, { passive: true });
  pbSliderEl.addEventListener('pointerup', endDrag, { passive: true });
  pbSliderEl.addEventListener('pointercancel', endDrag, { passive: true });
  pbSliderEl.addEventListener('blur', endDrag);
  pbSliderEl.addEventListener('input', () => {
    sliderDragging.scxPrimeBias = true;
    syncSliderTrack(pbSliderEl);
    setText($('#primeBiasVal'), pbSliderEl.value + '%');
  });
  pbSliderEl.addEventListener('change', async () => {
    sliderDragging.scxPrimeBias = false;
    if (!await mutate('set scx_prime_bias ' + pbSliderEl.value)) {
      const oldPb = parseInt(state.cfg_scx_prime_bias ?? '50', 10);
      pbSliderEl.value = oldPb;
      syncSliderTrack(pbSliderEl);
      setText($('#primeBiasVal'), oldPb + '%');
      return;
    }
    toast('超大核晋升倾向已设为 ' + pbSliderEl.value + '%');
    setTimeout(refresh, 500);
  });
}

/* -------------------------------------------------------------------- 应用 */
let appsLoaded = false;
let appListCache = [];
let appFilterKey = 'all';
let sheetPkg = '';
let sheetReqSeq = 0;
let sheetInitial = null;
let labelsMap = {};
let appRenderGen = 0;
let appSearchTimer = null;
const ksuLabelChecked = new Set();

async function loadLabels() {
  if (TRANSPORT === 'demo') return;
  const txt = await api('labels');
  if (!txt || /^err=/m.test(txt)) return;
  const m = {};
  txt.split('\n').forEach((l) => {
    const i = l.indexOf('=');
    if (i > 0) m[l.slice(0, i).trim()] = l.slice(i + 1).trim();
  });
  labelsMap = m;
}
function fillKsuLabelsBatch(list) {
  if (!window.ksu || typeof window.ksu.getPackagesInfo !== 'function') return;
  const missing = [];
  for (let i = 0; i < list.length; i++) {
    const a = list[i];
    if (!a.label && !labelsMap[a.pkg] && !ksuLabelChecked.has(a.pkg)) {
      missing.push(a);
      ksuLabelChecked.add(a.pkg);
    }
  }
  const byPkg = new Map(missing.map((a) => [a.pkg, a]));
  for (let i = 0; i < missing.length; i += 64) {
    const chunk = missing.slice(i, i + 64).map((a) => a.pkg);
    try {
      const res = JSON.parse(window.ksu.getPackagesInfo(JSON.stringify(chunk)));
      if (Array.isArray(res)) {
        res.forEach((info) => {
          if (info && info.packageName && info.appLabel) {
            const item = byPkg.get(info.packageName);
            if (item) item.label = info.appLabel;
          }
        });
      }
    } catch (e) {}
  }
}
function appLabel(a) {
  if (a.label) return a.label;
  if (labelsMap[a.pkg]) return labelsMap[a.pkg];
  return '';
}
function hasKsuIcon() {
  return !!(window.ksu && (typeof window.ksu.listPackages === 'function' || typeof window.ksu.getPackagesInfo === 'function'));
}
function daemonIcon(pkg) {
  if (TRANSPORT !== 'http') return '';
  return `${HTTP_BASE}/icon?p=${encodeURIComponent(pkg)}`;
}
const PKG_RE = /^[A-Za-z0-9_]+(?:\.[A-Za-z0-9_]+)+$/;
function appIcon(pkg) {
  if (!PKG_RE.test(pkg)) return '';
  if (hasKsuIcon()) return `ksu://icon/${pkg}`;
  return daemonIcon(pkg);
}

const iconQueue = [];
let iconInFlight = 0;
const ICON_CONCURRENCY = 4;
const ICON_CACHE_MAX = 180;
const iconBlobCache = new Map();
function putIconBlob(url, objUrl) {
  if (iconBlobCache.has(url)) {
    const prev = iconBlobCache.get(url);
    if (prev && prev !== objUrl) { try { URL.revokeObjectURL(prev); } catch (e) {} }
    iconBlobCache.delete(url);
  }
  iconBlobCache.set(url, objUrl);
  while (iconBlobCache.size > ICON_CACHE_MAX) {
    const oldest = iconBlobCache.keys().next().value;
    const oldVal = iconBlobCache.get(oldest);
    iconBlobCache.delete(oldest);
    if (oldVal) { try { URL.revokeObjectURL(oldVal); } catch (e) {} }
  }
}
function pumpIconQueue() {
  while (iconInFlight < ICON_CONCURRENCY && iconQueue.length) {
    const img = iconQueue.shift();
    if (!img || !img.isConnected) continue;
    const url = img.dataset.fb;
    if (!url || !WEB_TOKEN) {
      if (img.parentNode) img.parentNode.classList.add('ph');
      continue;
    }
    const cached = iconBlobCache.get(url);
    if (cached) { img.src = cached; continue; }
    iconInFlight++;
    fetch(url, { headers: { 'X-Feather-Token': WEB_TOKEN } })
      .then((r) => (r.ok ? r.blob() : null))
      .then((blob) => {
        if (!blob) {
          const n = +(img.dataset.r || 0);
          if (n < 1) {
            img.dataset.r = String(n + 1);
            setTimeout(() => { iconQueue.push(img); pumpIconQueue(); }, 900);
          } else if (img.parentNode) img.parentNode.classList.add('ph');
          return;
        }
        const obj = URL.createObjectURL(blob);
        putIconBlob(url, obj);
        if (img.isConnected) img.src = obj;
      })
      .catch(() => { if (img.parentNode) img.parentNode.classList.add('ph'); })
      .finally(() => { iconInFlight--; pumpIconQueue(); });
  }
}
const iconIO = ('IntersectionObserver' in window)
  ? new IntersectionObserver((ents) => {
      ents.forEach((e) => {
        if (!e.isIntersecting) return;
        iconIO.unobserve(e.target);
        iconQueue.push(e.target);
        pumpIconQueue();
      });
    }, { rootMargin: '140px' })
  : null;

function bindIconImg(img) {
  img.addEventListener('error', () => {
    const fb = img.dataset.fb;
    if (fb && img.dataset.triedFb !== '1') {
      img.dataset.triedFb = '1';
      iconQueue.push(img);
      pumpIconQueue();
      return;
    }
    img.style.display = 'none';
    if (img.parentNode) img.parentNode.classList.add('ph');
  });
  if (!img.getAttribute('src') && img.dataset.fb) {
    if (iconIO) iconIO.observe(img);
    else { iconQueue.push(img); pumpIconQueue(); }
  } else if (!img.getAttribute('src') && img.parentNode) {
    img.parentNode.classList.add('ph');
  }
}

async function loadApps() {
  if (TRANSPORT === 'demo') {
    appListCache = [
      { pkg: 'com.miHoYo.Yuanshen', mode: 'game', game: true, label: '原神' },
      { pkg: 'com.tencent.tmgp.sgame', mode: 'game', game: true, label: '王者荣耀' },
      { pkg: 'com.kurogame.mingchao', mode: 'game', game: true, label: '鸣潮' },
      { pkg: 'com.tencent.mm', mode: 'follow', game: false, label: '微信' },
      { pkg: 'tv.danmaku.bili', mode: 'battery', game: false, label: '哔哩哔哩' }
    ];
    appsLoaded = true;
    renderApps();
    return true;
  }
  const txt = await api('apps');
  if (txt === null || /^err=/m.test(txt)) { operationFailed(txt); return false; }
  appListCache = txt.trim().split('\n').filter(Boolean).map((line) => {
    const [pkg, mode, game, label] = line.split('|');
    return { pkg, mode: mode === '-' ? 'follow' : mode, game: game === '1', label: label || '' };
  });
  fillKsuLabelsBatch(appListCache);
  appsLoaded = true;
  renderApps();
  return true;
}

async function loadCoreAllocRules() {
  let txt = MOCK_CA_RULES;
  if (TRANSPORT !== 'demo') {
    const r = await api('corealloc rules');
    if (r !== null && !/^err=/m.test(r)) txt = r;
    else txt = '';
  }
  renderCoreAllocRules(txt);
}
function renderCoreAllocRules(txt) {
  const lines = String(txt || '').split('\n').map((l) => l.trim()).filter((l) => l && !l.startsWith('#'));
  const box = $('#caRulesList');
  if (!box) return;
  const frag = document.createDocumentFragment();
  if (!lines.length) {
    frag.appendChild(dom('div', 'empty', '暂无核心分配规则（可在上方添加或在应用弹层中一键选择）'));
    replaceDom(box, frag);
    return;
  }
  lines.slice(0, 60).forEach((l) => {
    const eq = l.indexOf('=');
    const lhs = eq > 0 ? l.slice(0, eq).trim() : l;
    const rhs = eq > 0 ? l.slice(eq + 1).trim() : '';
    const row = dom('div', 'rule-row');
    row.appendChild(dom('code', '', lhs));
    const tagCls = rhs.startsWith('auto') ? 'tag t-auto' : (rhs.startsWith('prime') ? 'tag t-game' : 'tag');
    row.appendChild(dom('span', tagCls, rhs || '—'));
    const del = dom('button', 'ca-del-btn', '删除');
    del.type = 'button';
    del.addEventListener('click', async () => {
      if (!await mutate('corealloc del ' + l)) return;
      toast('已删除核心分配规则');
      loadCoreAllocRules();
      setTimeout(refresh, 400);
    });
    row.appendChild(del);
    frag.appendChild(row);
  });
  replaceDom(box, frag);
}

async function loadRules() {
  let txt = MOCK_RULES;
  if (TRANSPORT !== 'demo') {
    const r = await api('rules');
    if (r && !/^err=/m.test(r)) txt = r;
  }
  renderRules(txt);
}
function renderRules(txt) {
  const lines = txt.split('\n').filter((l) => l.trim() && !l.trim().startsWith('#'));
  const box = $('#rulesView');
  if (!box) return;
  const frag = document.createDocumentFragment();
  if (!lines.length) {
    frag.appendChild(dom('div', 'empty', '暂无规则'));
    replaceDom(box, frag);
    return;
  }
  lines.slice(0, 40).forEach((l) => {
    const parts = l.trim().split(/\s+/);
    const tgt = parts[parts.length - 1] || '';
    const pat = parts.length >= 3 ? parts.slice(1, -1).join(' ') : l;
    const row = dom('div', 'rule-row');
    row.appendChild(dom('code', '', pat));
    row.appendChild(dom('span', 'tag' + (tgt.startsWith('prime') ? ' t-game' : ''), tgt));
    frag.appendChild(row);
  });
  replaceDom(box, frag);
}

const MODE_CN = { follow: '跟随场景', daily: '均衡', sleep: '熄屏', game: '游戏', battery: '省电', perf: '满速', custom: '自定义' };

function buildAppRow(a) {
  const label = appLabel(a);
  const title = label || a.pkg;
  const initial = (title[0] || '?').toUpperCase();
  const modeText = a.mode !== 'follow' ? (MODE_CN[a.mode] || a.mode) : (a.game ? '游戏名单' : '跟随场景');
  const src = appIcon(a.pkg);

  const btn = dom('button', 'list-row action-row app-row');
  btn.type = 'button';

  const wrap = dom('span', 'ico-wrap');
  const img = dom('img', 'ico');
  img.setAttribute('loading', 'lazy');
  img.setAttribute('decoding', 'async');
  img.setAttribute('width', '40');
  img.setAttribute('height', '40');
  img.setAttribute('alt', '');
  if (src.startsWith('ksu://')) {
    img.setAttribute('src', src);
    img.setAttribute('data-fb', daemonIcon(a.pkg));
  } else if (src) {
    img.setAttribute('data-fb', src);
  }
  wrap.appendChild(img);
  wrap.appendChild(dom('i', 'ph-l', initial));
  btn.appendChild(wrap);

  const main = dom('div', 'row-copy');
  main.appendChild(dom('span', 'row-title', title));
  main.appendChild(dom('span', 'row-sub', `${a.pkg} · ${modeText}`));
  btn.appendChild(main);

  btn.appendChild(dom('span', a.mode === 'follow' ? 'badge' : 'badge on',
    a.mode === 'follow' ? '—' : (MODE_CN[a.mode] || a.mode)));

  btn.addEventListener('click', () => openSheet(a.pkg));
  bindIconImg(img);
  return btn;
}

function renderApps() {
  const q = ($('#appSearch')?.value || '').trim().toLowerCase();
  const list = appListCache.filter((a) => {
    if (appFilterKey === 'set' && a.mode === 'follow') return false;
    if (appFilterKey === 'game' && !a.game && a.mode !== 'game') return false;
    if (!q) return true;
    return a.pkg.toLowerCase().includes(q) || (appLabel(a) || '').toLowerCase().includes(q);
  });
  const box = $('#appList');
  if (!box) return;
  const myGen = ++appRenderGen;
  if (iconIO) iconIO.disconnect();
  iconQueue.length = 0;
  box.textContent = '';
  if (!list.length) {
    box.appendChild(dom('div', 'empty', appListCache.length ? '没有匹配的应用' : '未能读取已安装应用列表'));
    return;
  }
  const FIRST_BATCH = 36;
  const firstFrag = document.createDocumentFragment();
  const firstEnd = Math.min(FIRST_BATCH, list.length);
  for (let i = 0; i < firstEnd; i++) firstFrag.appendChild(buildAppRow(list[i]));
  box.appendChild(firstFrag);

  if (list.length > FIRST_BATCH) {
    (async () => {
      for (let offset = FIRST_BATCH; offset < list.length; offset += 40) {
        await yieldToMain();
        if (myGen !== appRenderGen) return;
        const frag = document.createDocumentFragment();
        const end = Math.min(offset + 40, list.length);
        for (let i = offset; i < end; i++) frag.appendChild(buildAppRow(list[i]));
        box.appendChild(frag);
      }
    })();
  }
}

// ---- 应用策略底部弹层（按真实 apprule 回填，未改不落盘）
function setSheetSliders(perf, prime, floor, threads) {
  const sp = $('#sPerf'), sm = $('#sPrime'), sf = $('#sFloor'), st = $('#sThreads');
  if (sp) { sp.value = String(perf); syncSliderTrack(sp); }
  if (sm) { sm.value = String(prime); syncSliderTrack(sm); }
  if (sf) { sf.value = String(floor); syncSliderTrack(sf); }
  setText($('#vPerf'), perf + '%');
  setText($('#vPrime'), prime + '%');
  setText($('#vFloor'), floor + '%');
  if (st) st.checked = !!threads;
}
function readSheetSnapshot() {
  return {
    mode: ($('#sheetMode')?.dataset?.cur) || 'follow',
    perf: +($('#sPerf')?.value || 100),
    prime: +($('#sPrime')?.value || 100),
    floor: +($('#sFloor')?.value || 0),
    threads: !!($('#sThreads')?.checked),
    ca: ($('#sheetCoreSeg')?.dataset?.cur) || 'follow'
  };
}
const CA_SEG_LABEL = { follow: '跟随系统', perf: '性能核（perf）', low: '低功耗（low）', prime: '超大核（prime）', auto: '自动负载分配（auto）' };
const CA_PRESETS = [
  { id: 'unity_dual', title: 'Unity 双核', desc: '原神/崩铁/绝区零/金铲铲：UnityMain+UnityGfx 分置双超大核，音频归能效核' },
  { id: 'unity_single', title: 'Unity 单核', desc: '王者荣耀/碧蓝/FGO：UnityMain 独占超大核，其余线程归性能核' },
  { id: 'ue_game', title: 'UE Game优先', desc: '鸣潮/和平精英/PUBGM：GameThread→prime1，RenderThread→prime2' },
  { id: 'ue_render', title: 'UE Render优先', desc: '三角洲行动：RenderThread→prime1，GameThread→prime2' },
  { id: 'ue_rhi', title: 'UE RHI优先', desc: '无限暖暖/幻塔/堡垒之夜：RHIThread→prime1，GameThread→prime2' },
  { id: 'ue_game_rhi', title: 'UE Game+RHI', desc: '暗区/尘白/无畏契约/极品飞车：GameThread+RHIThread 分置双超大核' },
  { id: 'anon_top2', title: '匿名 Top2', desc: '燕云/第五人格/荒野乱斗：动态隔离最重 2 条 Thread- 线程至双超大核' },
  { id: 'daily_eco', title: '日常省电', desc: '抖音/B站/微信：常规线程限性能核，渲染/UI 线程放行全核' }
];
let sheetSuggestedPreset = '';
let sheetActivePreset = '';

function setSheetCore(caMode, extraHint) {
  const norm = (caMode in CA_SEG_LABEL) ? caMode : 'follow';
  const btns = $$('#sheetCoreSeg button');
  let idx = 0;
  btns.forEach((b, i) => {
    const on = b.dataset.ca === norm;
    b.classList.toggle('on', on);
    if (on) idx = i;
  });
  if ($('#sheetCoreSeg')) {
    $('#sheetCoreSeg').dataset.cur = norm;
    setSegIdx($('#sheetCoreSeg'), idx);
  }
  setText($('#sheetCoreHint'), extraHint || CA_SEG_LABEL[norm] || '跟随系统');
}
function renderSheetPresets(suggestedId, activeId, hasRules) {
  const bar = $('#sheetPresetBar');
  if (!bar) return;
  const frag = document.createDocumentFragment();
  let hintTxt = '风驰游戏默认交还原厂；按需点选模板一键生成规则';
  CA_PRESETS.forEach((p) => {
    const isRec = p.id === suggestedId;
    const isOn = p.id === activeId;
    const cls = 'preset-chip' + (isOn ? ' on' : (isRec ? ' rec' : ''));
    const btn = dom('button', cls, isRec ? '★ ' + p.title : p.title);
    btn.type = 'button';
    btn.dataset.preset = p.id;
    btn.title = p.desc;
    btn.addEventListener('click', () => applySheetPreset(p.id, p.title));
    frag.appendChild(btn);
    if (isOn) hintTxt = `已套用「${p.title}」· ${p.desc}`;
    else if (isRec && !activeId) hintTxt = `推荐「${p.title}」· ${p.desc}（风驰游戏默认让渡，按需选用）`;
  });
  const clr = dom('button', 'preset-chip danger', '清空规则');
  clr.type = 'button';
  clr.dataset.preset = 'clear';
  clr.disabled = !hasRules && !activeId;
  clr.addEventListener('click', () => applySheetPreset('clear', '清空规则'));
  frag.appendChild(clr);
  replaceDom(bar, frag);
  setText($('#sheetPresetHint'), hintTxt);
}
function applyCoreInfoToSheet(kv) {
  const caMode = (kv.mode && kv.mode in CA_SEG_LABEL) ? kv.mode : 'follow';
  const thrN = parseInt(kv.thread_rules || '0', 10) || 0;
  const spec = kv.spec || '';
  const hasRules = kv.found === '1' || thrN > 0 || caMode !== 'follow';
  if (hasRules) {
    const hint = kv.mode === 'custom'
      ? `自定义核池 ${spec}${thrN > 0 ? ' · ' + thrN + ' 条线程规则' : ''}`
      : `${CA_SEG_LABEL[caMode] || '跟随系统'}${thrN > 0 ? ' · 含 ' + thrN + ' 条线程规则' : ''}`;
    setSheetCore(caMode, hint);
  } else {
    setSheetCore('follow', '跟随系统');
  }
  sheetSuggestedPreset = kv.suggested || '';
  sheetActivePreset = kv.preset || '';
  renderSheetPresets(sheetSuggestedPreset, sheetActivePreset, hasRules);
  if (sheetInitial) {
    sheetInitial = { ...sheetInitial, ca: caMode, thrN };
  }
}
async function applySheetPreset(presetId, title) {
  if (!sheetPkg) return;
  if (TRANSPORT === 'demo') {
    const clearing = presetId === 'clear';
    sheetActivePreset = clearing ? '' : presetId;
    setSheetCore(clearing ? 'follow' : 'perf', clearing ? '跟随系统' : `性能核（perf）· 预设 ${title}`);
    renderSheetPresets(sheetSuggestedPreset, sheetActivePreset, !clearing);
    if (sheetInitial) sheetInitial = { ...sheetInitial, ca: clearing ? 'follow' : 'perf', thrN: clearing ? 0 : 2 };
    toast(clearing ? '已清空演示规则' : `已套用预设：${title}`);
    return;
  }
  const pkg = sheetPkg;
  const reqSeq = sheetReqSeq;
  if (!await mutate(`corealloc preset ${pkg} ${presetId}`)) return;
  toast(presetId === 'clear' ? '已清空该应用核心分配规则' : `已套用预设：${title}`);
  const raw = await api(`corealloc app ${pkg}`);
  if (reqSeq === sheetReqSeq && sheetPkg === pkg && raw && !/^err=/m.test(raw)) {
    applyCoreInfoToSheet(parseKV(raw));
  }
  loadCoreAllocRules();
  setTimeout(refresh, 400);
}
function openSheet(pkg) {
  sheetPkg = pkg;
  const reqSeq = ++sheetReqSeq;
  const rec = appListCache.find((a) => a.pkg === pkg) || { pkg, mode: 'follow', game: false };
  setText($('#sheetPkg'), pkg + (rec.game && rec.mode === 'follow' ? ' · 游戏名单' : ''));
  const initMode = rec.mode || 'follow';
  setSheetMode(initMode);
  setSheetSliders(100, 100, 0, true);
  sheetSuggestedPreset = '';
  sheetActivePreset = '';
  setSheetCore('follow', '跟随系统');
  renderSheetPresets('', '', false);
  sheetInitial = { mode: initMode, perf: 100, prime: 100, floor: 0, threads: true, ca: 'follow', thrN: 0 };
  $('#appSheet')?.classList.remove('hidden');

  if (TRANSPORT !== 'demo' && initMode !== 'follow') {
    api(`apprule ${pkg}`).then((raw) => {
      if (reqSeq !== sheetReqSeq || sheetPkg !== pkg || !raw || /^err=/m.test(raw)) return;
      const kv = parseKV(raw);
      if (kv.found !== '1') return;
      const m = kv.mode || initMode;
      const perf = Math.max(30, Math.min(100, parseInt(kv.perf || '100', 10) || 100));
      const prime = Math.max(30, Math.min(100, parseInt(kv.prime || '100', 10) || 100));
      const floor = Math.max(0, Math.min(80, parseInt(kv.floor || '0', 10) || 0));
      const threads = kv.threads !== '0';
      setSheetMode(m);
      setSheetSliders(perf, prime, floor, threads);
      sheetInitial = { ...sheetInitial, mode: m, perf, prime, floor, threads };
    }).catch(() => {});
  }
  if (TRANSPORT !== 'demo') {
    api(`corealloc app ${pkg}`).then((raw) => {
      if (reqSeq !== sheetReqSeq || sheetPkg !== pkg || !raw || /^err=/m.test(raw)) return;
      applyCoreInfoToSheet(parseKV(raw));
    }).catch(() => {});
  }
}
function setSheetMode(mode) {
  const btns = $$('#sheetMode button');
  let idx = 0;
  btns.forEach((b, i) => {
    const on = b.dataset.m === mode;
    b.classList.toggle('on', on);
    if (on) idx = i;
  });
  if ($('#sheetMode')) {
    $('#sheetMode').dataset.cur = mode;
    setSegIdx($('#sheetMode'), idx);
  }
  $('#sheetCustom')?.classList.toggle('hidden', mode !== 'custom');
}
async function saveApp(pkg, mode, perf, prime, floor, threads) {
  if (mode === 'follow') return mutate(`app del ${pkg}`);
  return mutate(`app set ${pkg} ${mode} ${perf} ${prime} ${floor} ${threads ? 1 : 0}`);
}

$('#appSearch')?.addEventListener('input', () => {
  clearTimeout(appSearchTimer);
  appSearchTimer = setTimeout(renderApps, 150);
});
$('#appFilter')?.addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (!b) return;
  appFilterKey = b.dataset.f;
  const btns = $$('#appFilter button');
  let idx = 0;
  btns.forEach((x, i) => { x.classList.toggle('on', x === b); if (x === b) idx = i; });
  setSegIdx($('#appFilter'), idx);
  renderApps();
});
$('#appRefresh')?.addEventListener('click', async () => {
  setText($('#appRefresh'), '刷新中');
  const loaded = await loadApps();
  setText($('#appRefresh'), '刷新');
  if (loaded) toast('已刷新');
});
$('#sheetMode')?.addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (b) setSheetMode(b.dataset.m);
});
$('#sheetCoreSeg')?.addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (b && b.dataset.ca) setSheetCore(b.dataset.ca);
});
$('#caAddBtn')?.addEventListener('click', async () => {
  const pkg = ($('#caAddPkg')?.value || '').trim();
  const thr = ($('#caAddThread')?.value || '').trim();
  const tgt = ($('#caAddTarget')?.value || '').trim();
  if (!pkg || !tgt || /\s/.test(pkg) || /\s/.test(thr) || /\s/.test(tgt)) {
    toast('请填写合法包名（或 *）与目标核，且不可含空格');
    return;
  }
  const rule = thr ? `${pkg}{${thr}}=${tgt}` : `${pkg}=${tgt}`;
  if (!await mutate('corealloc add ' + rule)) return;
  if ($('#caAddThread')) $('#caAddThread').value = '';
  toast('已添加核心分配规则');
  loadCoreAllocRules();
  setTimeout(refresh, 400);
});
['sPerf', 'sPrime', 'sFloor'].forEach((id) => {
  const el = document.getElementById(id);
  if (!el) return;
  syncSliderTrack(el);
  el.addEventListener('input', () => {
    syncSliderTrack(el);
    const lbl = document.getElementById(id === 'sPerf' ? 'vPerf' : id === 'sPrime' ? 'vPrime' : 'vFloor');
    setText(lbl, el.value + '%');
  });
});
$('#sheetCancel')?.addEventListener('click', () => {
  $('#appSheet')?.classList.add('hidden');
});
$('#sheetClose')?.addEventListener('click', async () => {
  const cur = readSheetSnapshot();
  const appSame = sheetInitial
    && cur.mode === sheetInitial.mode
    && (cur.mode !== 'custom'
      || (cur.perf === sheetInitial.perf
        && cur.prime === sheetInitial.prime
        && cur.floor === sheetInitial.floor
        && cur.threads === sheetInitial.threads));
  const caSame = !sheetInitial || cur.ca === sheetInitial.ca;
  if (appSame && caSame) {
    $('#appSheet')?.classList.add('hidden');
    return;
  }
  if (!appSame) {
    if (!await saveApp(sheetPkg, cur.mode, cur.perf, cur.prime, cur.floor, cur.threads)) return;
    const rec = appListCache.find((a) => a.pkg === sheetPkg);
    if (rec) rec.mode = cur.mode;
  }
  if (!caSame) {
    if (!await mutate(`corealloc set ${sheetPkg} ${cur.ca}`)) return;
    loadCoreAllocRules();
  }
  $('#appSheet')?.classList.add('hidden');
  renderApps();
  toast((cur.mode === 'follow' && cur.ca === 'follow') ? '已恢复跟随场景' : '已保存');
});
$('#sheetReset')?.addEventListener('click', async () => {
  if (!await saveApp(sheetPkg, 'follow', 100, 100, 0, 1)) return;
  if (sheetInitial && ((sheetInitial.ca && sheetInitial.ca !== 'follow') || sheetInitial.thrN > 0 || sheetActivePreset)) {
    await mutate(`corealloc preset ${sheetPkg} clear`);
    loadCoreAllocRules();
  }
  const rec = appListCache.find((a) => a.pkg === sheetPkg);
  if (rec) rec.mode = 'follow';
  $('#appSheet')?.classList.add('hidden');
  renderApps();
  toast('已恢复跟随场景');
});
$('#appSheet')?.addEventListener('click', (e) => {
  if (e.target.id === 'appSheet') $('#appSheet').classList.add('hidden');
});

/* -------------------------------------------------------------------- 设置 */
async function showOutput(title, txt) {
  const box = $('#outputBox');
  if (!box) return;
  box.hidden = false;
  setText($('#output'), `# ${title}\n` + txt);
  box.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
}

$('#btnScx')?.addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('scx');
  showOutput('sched_ext 调度遥测', r || '（通道不可用）');
});
$('#btnCoreAlloc')?.addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('corealloc');
  showOutput('核心分配遥测', r || '（通道不可用）');
});
$('#btnDoctor')?.addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('doctor');
  showOutput('环境诊断', r || '（通道不可用）');
});
$('#btnLog')?.addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('log 60');
  showOutput('最近 60 行', r || '（通道不可用）');
});

async function resumeEnabled() {
  if (!await mutate('set enable 1')) return;
  toast('已恢复启用模块');
  setTimeout(refresh, 500);
}
$('#resumeChip')?.addEventListener('click', resumeEnabled);
$('#runPill')?.addEventListener('click', () => {
  if (state.cfg_enable === '0' || state.profile === 'off') resumeEnabled();
});

$('#btnRestart')?.addEventListener('click', async () => {
  if (!hasKsuExec()) {
    if (state.cfg_enable === '0' || state.profile === 'off') {
      await resumeEnabled();
      return;
    }
    toast('纯浏览器端口模式下不支持重启，请用命令行');
    return;
  }
  const r = await execApi('restart');
  if (r === null || /^err=/m.test(r)) { operationFailed(r); return; }
  // 重启后复位通道状态以重新探测新令牌并升级高速回环 HTTP
  WEB_TOKEN = '';
  KSU_HTTP = false;
  TRANSPORT = '';
  probePromise = null;
  initialStatusTxt = '';
  toast('守护进程已重启并恢复启用');
  setTimeout(refresh, 1500);
});

function openRestoreSheet() {
  const sheet = $('#restoreSheet');
  if (!sheet) return false;
  sheet.classList.remove('hidden');
  const cancelBtn = $('#btnRestoreCancel');
  if (cancelBtn && typeof cancelBtn.focus === 'function') {
    try { cancelBtn.focus(); } catch (e) {}
  }
  return true;
}

$('#btnRestore')?.addEventListener('click', async () => {
  if (openRestoreSheet()) return;
  if (!await mutate('restore')) return;
  toast('已还原频率与参数');
  setTimeout(refresh, 800);
});
$('#btnRestoreAll')?.addEventListener('click', async () => {
  $('#restoreSheet')?.classList.add('hidden');
  if (!await mutate('restore')) return;
  toast('已还原频率与参数并停用模块');
  setTimeout(refresh, 800);
});
$('#btnRestoreCancel')?.addEventListener('click', () => $('#restoreSheet')?.classList.add('hidden'));
$('#restoreSheet')?.addEventListener('click', (e) => {
  if (e.target.id === 'restoreSheet') $('#restoreSheet').classList.add('hidden');
});

// Escape 键统一关闭任意打开的底部弹层
if (typeof document.addEventListener === 'function') {
  document.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape') return;
    ['#appSheet', '#restoreSheet'].forEach((id) => {
      const el = $(id);
      if (el && !el.classList.contains('hidden')) el.classList.add('hidden');
    });
  });
}

$('#btnRetry')?.addEventListener('click', async () => {
  probePromise = null;
  TRANSPORT = '';
  KSU_HTTP = false;
  initialStatusTxt = '';
  consecutiveFails = 0;
  showBlocker(false);
  await probe();
  await refresh();
  if (TRANSPORT && TRANSPORT !== 'demo') {
    loadLabels().then(() => { if (hasLoadedOnce) render(); });
    toast('已连接：' + transportLabel());
  }
});

/* -------------------------------------------------------------------- 启动 */
let pollTimer = null;
function stopPolling() {
  if (pollTimer !== null) { clearInterval(pollTimer); pollTimer = null; }
}
function startPolling() {
  if (DEMO || pollTimer !== null) return;
  pollTimer = setInterval(() => {
    if (!document.hidden && !refreshInFlight) refresh();
  }, 3000);
}

(async function boot() {
  try {
    const t = localStorage.getItem('ft-theme');
    if (t) applyTheme(t);
  } catch (e) {}
  const qs = new URLSearchParams(location.search);
  if (qs.get('theme')) applyTheme(qs.get('theme'));

  await probe();
  await refresh();
  if (TRANSPORT && TRANSPORT !== 'demo') {
    loadLabels().then(() => { if (hasLoadedOnce) render(); });
  }

  const hash = location.hash.slice(1);
  const tab = new URLSearchParams(hash).get('tab') || (hash.includes('=') ? '' : hash) || qs.get('tab');
  if (tab) showTab(tab);

  if (!DEMO) {
    startPolling();
    document.addEventListener('visibilitychange', () => {
      if (document.hidden) stopPolling();
      else { startPolling(); refresh(); }
    });
    window.addEventListener('pagehide', stopPolling);
    window.addEventListener('beforeunload', stopPolling);
  }
})();
