/* ============================================================================
   羽量调校 · ColorOS 17 Living Flow WebUI 逻辑  (v3.3.2)
   ---------------------------------------------------------------------------
   通道策略：
     1. 浏览器托管同源 HTTP（action.sh 带 #token=...）
     2. 官方 KSU v2 ksu.io().FileInputStream() 零 shell 读取 token 直连回环 HTTP
     3. 通用 KSU / SukiSU / APatch 单次合并 ksu.exec 首屏 + 异步升级高速 HTTP
   性能优化：
     - DOM 差量更新（setText/setClass/setStyleVar），3s 轮询 0 无效回流
     - 双缓冲 High-DPI <canvas> + rAF 合并绘制，120Hz 滑查单帧 < 0.3ms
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
  battery: '76', temp: '36', cap_perf: '2611200', cap_prime: '2854400',
  max_perf: '3628800', max_prime: '4608000', gov_perf: 'walt',
  gov_prime: 'walt', hmbird: '1', hmbird_live: '0', hmbird_tuned: '0',
  threads: '0', boost_killed: '0', intensity: '50', interactive: '0',
  runner: 'running', market: 'OnePlus 15', model: 'PLK110', android: '17', sdk: '37',
  cfg_enable: '1', cfg_mode: 'auto', cfg_intensity: '50', cfg_auto_game: '1',
  cfg_thread_opt: '1', cfg_screen_off: '1', cfg_kill_boost: '0', cfg_touch_aware: '1',
  cfg_io: '0', cfg_launch_boost: '1', cfg_adpf_enable: '1',
  cfg_cvchg_enable: '1', cfg_cvchg_kmod_enable: '1', cfg_cvchg_thermal_target: '450',
  cfg_cvchg_timer_reset: '1', cfg_cvchg_peak_boost: '0', cfg_cvchg_shell_inject: '0',
  cvchg_phase: 'engaged', cvchg_engaged: '1', cvchg_proto: 'UFCS',
  cvchg_target_ma: '10900', cvchg_ceiling_ma: '10900', cvchg_cap_ma: '10900', cvchg_setpoint_mv: '4530',
  cvchg_tv_derate_mv: '0', cvchg_vbat_diff_mv: '2', cvchg_shell_on: '0', cvchg_tr_count: '0',
  cvchg_peak_boost_cnt: '0', cvchg_peak_active: '0',
  cvchg_th_pred: '412', cvchg_kmod: '1', cvchg_nodes_ok: '1', cvchg_hooks: '1011',
  charging: '1', cells: '2', chg_mv: '4280', chg_ma: '6750', chg_w: '578', chg_in_w: '612',
  chg_peak: '764', chg_peak_on: '612', chg_peak_off: '764', chg_node: 'hidl',
  chglog_active: 'chg_20261216_170000.csv', chglog_rows: '42',
  adpf_active: '1', adpf_mode: 'daily', adpf_uclamp_min: '0', adpf_worker_max: '512',
  adpf_jank: 'light', adpf_headroom: '96', adpf_crit_tids: '4', adpf_work_tids: '6',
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
const sliderDragging = { intensity: false, cvThermal: false };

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
  return cmd === 'status' || cmd === 'doctor' || cmd === 'adpf' || cmd === 'rules'
    || cmd === 'corealloc' || cmd === 'corealloc status' || cmd === 'corealloc rules' || cmd === 'corealloc presets' || cmd.startsWith('corealloc app ')
    || cmd === 'labels' || cmd === 'apps' || cmd === 'version' || cmd.startsWith('apprule ')
    || cmd.startsWith('log') || cmd === 'chglog list' || cmd.startsWith('chglog read');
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
  if (cmd === 'adpf')   return '/adpf';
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
  if (cmd === 'restore-sched') return '/restore-sched';
  if (cmd === 'chglog list') return '/chglog';
  if (cmd.startsWith('chglog read ')) return '/chglog/read?f=' + q(cmd.slice(12).trim());
  if (cmd.startsWith('chglog del '))  return '/chglog/del?f=' + q(cmd.slice(11).trim());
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
    const slow = m.startsWith('/apps') || m.startsWith('/doctor') || m.startsWith('/log') || m.startsWith('/chglog');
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
const fmtMHz = (khz) => {
  const n = parseInt(khz, 10);
  if (!n) return '—';
  return n >= 1000000 ? (n / 1000000).toFixed(2) + 'G' : Math.round(n / 1000) + 'M';
};
const pad2 = (n) => (n < 10 ? '0' + n : String(n));
function fmtDuration(sec) {
  const s = Math.max(0, Math.round(Number(sec) || 0));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const r = s % 60;
  if (h > 0) return `${h}h ${pad2(m)}m`;
  if (m > 0) return `${m}m ${pad2(r)}s`;
  return `${r}s`;
}
function fmtClock(tsSec, withDate) {
  const t = Number(tsSec);
  if (!isFinite(t) || t <= 0) return '—';
  if (t < 1000000000) return fmtDuration(Math.round(t));
  const d = new Date(t * 1000);
  if (isNaN(d.getTime())) return '—';
  const hm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
  return withDate ? `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${hm}` : hm;
}
function fmtCsvFileLabel(bn) {
  const m = /^chg_(\d{4})(\d{2})(\d{2})_(\d{2})(\d{2})(\d{2})/.exec(bn || '');
  if (!m) return bn || '未知会话';
  return `${m[2]}-${m[3]} ${m[4]}:${m[5]}`;
}
const PROTO_MAP = {
  '0': '标准充电', '1': 'SDP', '2': 'DCP', '3': 'CDP', '4': 'ACA', '5': 'Type-C',
  '6': 'PD', '7': 'PD-DRP', '8': 'PPS', '9': 'PD-SDP', '10': 'OCP',
  '11': 'QC2', '12': 'QC3', '13': 'VOOC', '14': 'SVOOC', '15': 'UFCS',
  UFCS: 'UFCS', PPS: 'PPS', SVOOC: 'SVOOC', VOOC: 'VOOC', PD: 'PD', QC2: 'QC2', QC3: 'QC3', DCP: 'DCP', SDP: 'SDP'
};
const PROFILE_CN = {
  daily: '均衡', battery: '省电', game: '游戏', perf: '满速', sleep: '熄屏',
  camera: '相机', custom: '自定义', sched_off: '调度暂停', off: '已停用', stopped: '已停止', starting: '启动中'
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
  if (chgDetail && chgDetail.points.length) {
    chgBaseDirty = true;
    scheduleChartDraw();
  }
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
      if (activeTab === 'charge' && !chgLoaded) loadDemoChargeCurve();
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
    maybeRefreshLiveCurve();
  } finally {
    refreshInFlight = false;
    if (refreshQueued) {
      refreshQueued = false;
      setTimeout(refresh, 80);
    }
  }
}

function updateChargeCloud() {
  const w10 = parseInt(state.chg_w || '0', 10);
  const dw10 = parseInt(state.chg_dischg_w || '0', 10);
  const wStr = (w10 / 10).toFixed(1);
  const dwStr = (dw10 / 10).toFixed(1);
  const isPlugged = state.plugged === '1' || state.charging === '1' || state.cvchg_engaged === '1';
  const isChg = state.charging === '1' || state.cvchg_engaged === '1';
  const isNetDischg = isPlugged && state.chg_net_dischg === '1';
  const liveProto = (state.cvchg_proto && state.cvchg_proto !== '-')
    ? state.cvchg_proto
    : (state.chg_proto || (isChg ? '充电中' : (isPlugged ? '已插线' : '')));
  const chgCloud = $('#chargeCloud');
  if (chgCloud) {
    const showCloud = isChg && activeTab !== 'charge';
    chgCloud.classList.toggle('hidden', !showCloud);
    if (showCloud) {
      const proto = PROTO_MAP[liveProto] || liveProto || '充电中';
      const rows = parseInt(state.chglog_rows || '0', 10);
      const tStr = state.temp ? `${state.temp}℃` : '';
      const pwrPart = isNetDischg
        ? `${proto} 慢充${dw10 > 0 ? ' · 净耗 ' + dwStr + 'W' : ''}`
        : `${proto} ${wStr}W`;
      setText($('#chargeCloudText'), `${pwrPart}${tStr ? ' · ' + tStr : ''}${rows > 0 ? ' · 已录 ' + rows + ' 点' : ''} · 查看曲线`);
    }
  }
  return { w10, dw10, wStr, dwStr, isPlugged, isChg, isNetDischg, liveProto };
}

function render() {
  const p = state.profile || state.mode || 'daily';
  const disabled = state.cfg_enable === '0' || p === 'off';
  const schedPaused = !disabled && p === 'sched_off';
  const needResume = disabled || schedPaused;
  const running = (state.runner || 'running') === 'running';

  const hero = $('#hero');
  if (hero && hero.dataset) hero.dataset.scene = disabled ? 'off' : p;
  setText($('#profileName'), PROFILE_CN[p] || p);
  const HERO_TAG = {
    daily:   'ADPF 线程闭环 · 触控全速放开，离手平滑收紧',
    battery: '续航优先 · 压低高频峰值与后台 uclamp',
    game:    state.cfg_game_mode === 'adpf' ? 'ADPF 游戏闭环接管 · 动态保帧稳功耗' : '完整交还一加风驰引擎 · 零干预满帧',
    perf:    '性能全开 · 频率护栏完全释放',
    sleep:   '熄屏节能 · 亮屏或电源键即刻退出',
    camera:  '相机场景 · 保留满频与厂商影像调度',
    custom:  '单应用独立白名单策略生效中',
    sched_off: '调度已暂停 · 当前充电会话继续受保护',
    off:     '全部参数已还原 · 点右上胶囊一键恢复',
    stopped: '守护进程未运行'
  };
  setText($('#heroTagline'), HERO_TAG[disabled ? 'off' : p] || '智能场景调度');

  const pill = $('#runPill');
  if (pill) {
    pill.classList.toggle('off', !running || needResume);
    pill.classList.toggle('actionable', needResume);
    setText(pill.querySelector('span'), !running
      ? '已停止'
      : (disabled ? '已停用 · 恢复' : (schedPaused ? '调度暂停 · 恢复' : '运行中')));
  }
  const rchip = $('#resumeChip');
  if (rchip) {
    rchip.classList.toggle('hidden', !(running && needResume));
    const rtxt = schedPaused ? '调度已暂停（充电保留中）· 点此恢复调度' : '模块已停用 · 点此一键恢复启用';
    setText($('#resumeChipText') || rchip, rtxt);
  }

  // 充电流体云胶囊（基于内核 uevent + power_supply 三态真源：未插电 / 充电中 / 电脑USB慢充净耗）
  const { w10, dw10, wStr, dwStr, isPlugged, isChg, isNetDischg, liveProto } = updateChargeCloud();

  setText($('#restartTitle'), disabled ? '恢复启用并重启' : (schedPaused ? '恢复调度并重启' : '重启守护进程'));
  setText($('#restartSub'), disabled
    ? '模块当前已停用，点击立即恢复启用并重启守护进程'
    : (schedPaused ? '仅暂停了调度（充电保留中），点击恢复调度或重启守护进程' : '改动异常或已停用时一键重启并恢复启用'));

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
  setText($('#heroAdpfMini'), state.cfg_adpf_enable === '0' ? '传统上限' : (state.adpf_active === '1' ? `ADPF · ${state.adpf_headroom || 100}%` : 'ADPF 待命'));

  // 2×2 Bento 瓷砖更新（带电量条流式充电脉冲状态）
  const battNum = parseInt(state.battery || '0', 10);
  setText($('#mBattery'), state.battery ? state.battery + '%' : '—');
  setWidth($('#bentoBattBar'), battNum);
  const tileBatt = $('#tileChargeJump');
  if (tileBatt && tileBatt.dataset) {
    tileBatt.dataset.charging = !isChg ? '0' : (isNetDischg || w10 < 50 ? 'slow' : '1');
  }
  const bw = $('#bentoWatt');
  if (bw) {
    const bwTxt = isChg
      ? (isNetDischg ? `${PROTO_MAP[liveProto] || 'USB'} 慢充` : `${wStr}W`)
      : (isPlugged ? (state.chg_status === 'Full' ? '已充满' : '已插线') : '未充电');
    setText(bw, bwTxt);
    bw.classList.toggle('on', isChg && !isNetDischg);
    bw.classList.toggle('warm', isNetDischg);
  }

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
  setText($('#bentoCells'), `${parseInt(state.cells || '2', 10)}S 电芯`);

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
    adpf_enable: state.cfg_adpf_enable,
    auto_game: state.cfg_auto_game, thread_opt: state.cfg_thread_opt,
    screen_off_saver: state.cfg_screen_off, kill_boost: state.cfg_kill_boost,
    launch_boost: state.cfg_launch_boost, io_tune: state.cfg_io,
    touch_aware: state.cfg_touch_aware, charge_ctrl: state.cfg_charge_ctrl,
    cvchg_enable: state.cfg_cvchg_enable, cvchg_kmod_enable: state.cfg_cvchg_kmod_enable,
    cvchg_timer_reset: state.cfg_cvchg_timer_reset, cvchg_peak_boost: state.cfg_cvchg_peak_boost,
    cvchg_shell_inject: state.cfg_cvchg_shell_inject,
    prop_sf_adpf: state.cfg_prop_sf_adpf, prop_hwui_hint: state.cfg_prop_hwui_hint,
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

  // 纯内存一次性属性实时读回状态
  const sfLive = state.prop_sf_live || '';
  const hwuiLive = state.prop_hwui_live || '';
  const adrenoLive = state.prop_adreno_live || '';
  setText($('#propSfSub'), state.cfg_prop_sf_adpf === '1'
    ? (sfLive === 'true'
      ? (state.prop_sf_boot === '1'
        ? 'debug.sf.enable_adpf_cpu_hint=true · 已在开机前注入生效'
        : 'debug.sf.enable_adpf_cpu_hint=true · 已写内存，重启后 SurfaceFlinger 生效')
      : 'debug.sf.enable_adpf_cpu_hint · 等待写入（模块停用或缺少 resetprop）')
    : `debug.sf.enable_adpf_cpu_hint · ${sfLive ? '当前=' + sfLive + '（原厂）' : '未设置（默认关闭）'}`);
  setText($('#propHwuiSub'), state.cfg_prop_hwui_hint === '1'
    ? (hwuiLive === 'true'
      ? 'debug.hwui.use_hint_manager=true · 已写入内存，新开应用立即生效'
      : 'debug.hwui.use_hint_manager · 等待写入')
    : `debug.hwui.use_hint_manager · ${hwuiLive ? '当前=' + hwuiLive + '（原厂）' : '未设置（默认关闭）'}`);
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
        : `已启用待命（当前节点=${bNode === '1' ? '开启' : '关闭'}；日常保留原厂抑峰，进满速或 ADPF/激进游戏档才暂关）`)
      : `默认关闭（当前原厂节点=${bNode === '1' ? '开启' : (bNode === '0' ? '关闭' : '未探测')}）；仅满速/ADPF/激进游戏档暂关 50ms 弹跳限频`);

  const gNode = state.oplus_gameopt_node;
  setText($('#gameOptUnlimitSub'), gNode === '-1'
    ? '当前设备无 /proc/game_opt/disable_cpufreq_limit 节点（自动跳过）'
    : state.cfg_game_opt_unlimit === '1'
      ? (state.oplus_gameopt_act === '1'
        ? 'game_opt 自身限频已在本游戏档暂清（不碰温控，切出立即恢复）'
        : '已启用待命；仅在 ADPF/激进游戏档暂清 game_opt 自身限频，官方风驰档不触碰')
      : '默认关闭；仅 ADPF/激进游戏档暂清 /proc/game_opt 自身限频防双头互搏，不碰温控与官方风驰档');

  const sNode = state.oplus_skipaff_node;
  setText($('#caSkipAffSub'), sNode === '-1'
    ? '当前设备无 /proc/game_opt/skip_gameself_setaffinity 节点（自动跳过）'
    : state.cfg_core_alloc_skip_self === '1'
      ? (state.oplus_skipaff_act === '1'
        ? '已激活内核拦截：阻止当前游戏进程覆写亲和性，外部核心分配照常放行'
        : '已启用待命；仅在核心分配接管游戏线程期间激活，退出立即还原')
      : '默认关闭；仅核心分配接管游戏期间启用 skip_gameself_setaffinity，阻止游戏覆写亲和性，退出即还原');

  // ADPF 主调度闭环
  const adpfEl = $('#stAdpf');
  if (adpfEl) {
    const en = state.cfg_adpf_enable !== '0';
    const act = state.adpf_active === '1';
    const JANK_CN = { light: '流畅', moderate: '轻抖', severe: '重载' };
    const jk = JANK_CN[state.adpf_jank] || '流畅';
    const umin = parseInt(state.adpf_uclamp_min || '0', 10);
    const wmax = parseInt(state.adpf_worker_max || '1024', 10);
    const hr = parseInt(state.adpf_headroom || '100', 10);
    const ct = parseInt(state.adpf_crit_tids || '0', 10);
    const wt = parseInt(state.adpf_work_tids || '0', 10);
    setText(adpfEl, !en ? '已关闭' : (act ? `${jk} · ${state.adpf_mode || 'daily'}` : '待命/让渡'));
    adpfEl.classList.toggle('on', en && act);
    setText($('#bentoHrBadge'), en ? `热裕量 ${hr}%` : '已关闭');
    setWidth($('#bentoHrBar'), en ? hr : 0);
    const summary = !en
      ? '已回退传统全局频率上限模式'
      : (act
        ? `uclamp.min ${umin} · worker≤${wmax} · 热裕量 ${hr}% · 线程 ${ct}关/${wt}工`
        : '当前场景（熄屏/官方游戏）自动让渡，零干预');
    setText($('#stAdpfSub'), summary);
    setText($('#adpfSub'), summary);
  }

  // 充电 Hero（带液态光波背景、流式电量进度条与电脑 USB 慢充/净耗精确区分）
  const cells = parseInt(state.cells || '2', 10);
  const rawMv = parseInt(state.chg_mv || '0', 10);
  const mv = rawMv > 20000 ? Math.round(rawMv / 1000) : rawMv;
  const rawMa = parseInt(state.chg_ma || '0', 10);
  const ma = Math.abs(rawMa) > 20000 ? Math.round(rawMa / 1000) : rawMa;
  const chgHero = $('#chgHero');
  const isSlowMode = isChg && (isNetDischg || w10 < 50);
  if (chgHero && chgHero.dataset) {
    chgHero.dataset.active = isChg ? '1' : '0';
    chgHero.dataset.mode = !isChg ? 'idle' : (isSlowMode ? 'slow' : 'fast');
  }
  const inW10 = parseInt(state.chg_in_w || '0', 10);
  const peakAct = state.cvchg_peak_active === '1';
  const diffMv = parseInt(state.cvchg_vbat_diff_mv || '0', 10);
  setWidth($('#chgSocRail'), battNum);
  setText($('#chgHeroEyebrow'), isNetDischg ? '已连接供电 · 慢充净消耗' : '实时充电功率（电池包）');
  setText($('#chgPowerBig'), isChg && !isNetDischg ? wStr : '0.0');
  setText($('#chgModeHint'), isChg
    ? (isNetDischg
      ? `外接 ${PROTO_MAP[liveProto] || liveProto || 'USB'} 已连 · 当前整机耗电高于输入${dw10 > 0 ? '（净耗 ' + dwStr + 'W）' : ''}${inW10 > 0 ? ' · 端口 ' + (inW10 / 10).toFixed(1) + 'W' : ''}，不记入充电功率曲线`
      : `${PROTO_MAP[liveProto] || liveProto || '标准'} ${peakAct ? '120W 满载冲刺' : '正在充入'}${inW10 >= w10 && inW10 > 0 ? ' · 端口输入 ' + (inW10 / 10).toFixed(1) + 'W' : ''} · ${state.uevent === '1' ? '内核 uevent 实时监听' : 'sysfs 实时监听'}`)
    : (isPlugged
      ? (state.chg_status === 'Full' ? '已插线 · 电池已充满' : '已插线 · 暂停充电或旁路供电中')
      : '未连接外接电源'));
  setText($('#chgVolt'), mv > 0 ? (mv / 1000).toFixed(3) + 'V' : '—');
  setText($('#chgAmp'), isChg && !isNetDischg && ma !== 0 ? Math.abs(ma) + 'mA' : (isNetDischg ? '净放电' : '—'));
  setText($('#chgTempLive'), state.temp ? state.temp + '℃' : '—');
  const ceilMa = parseInt(state.cvchg_ceiling_ma || '0', 10);
  setText($('#chgCeilLive'), ceilMa > 0 ? ceilMa + 'mA' : `${cells}S`);
  const protoEl = $('#chgProtoPill');
  const protoLabel = isChg
    ? (isNetDischg ? `${PROTO_MAP[liveProto] || liveProto || 'USB'} 慢充` : (PROTO_MAP[liveProto] || liveProto || '充电中'))
    : (isPlugged ? (state.chg_status === 'Full' ? '已充满' : `${PROTO_MAP[liveProto] || '已插线'}`) : '未插线');
  setText(protoEl, protoLabel);
  if (protoEl) {
    protoEl.classList.toggle('slow', isSlowMode);
    protoEl.classList.toggle('idle', !isChg);
  }

  const cvEl = $('#cvState');
  if (cvEl) {
    const CV_PHASE_CN = {
      off: '已关闭', unplugged: '未插线', idle: '待命', engaged: '闭环接管',
      cv_only: '恒压段', bypass: '旁路让渡', high_temp: '高温交还',
      failsafe: '过压锁存', done_full: '满充交还', drop_latched: '掉压熔断',
      unsupported: '不支持'
    };
    const ph = state.cvchg_phase || (state.cfg_cvchg_enable === '1' ? 'idle' : 'off');
    const en = state.cfg_cvchg_enable === '1';
    setText(cvEl, CV_PHASE_CN[ph] || ph);
    cvEl.classList.toggle('on', ph === 'engaged' || ph === 'cv_only');
    const thTgt = parseInt(state.cfg_cvchg_thermal_target || '450', 10);
    const cvSlider = $('#cvThermal');
    if (cvSlider && !sliderDragging.cvThermal && document.activeElement !== cvSlider) {
      cvSlider.value = thTgt;
      syncSliderTrack(cvSlider);
      setText($('#cvThVal'), (thTgt / 10).toFixed(1) + '℃');
    }
    const kmodOn = state.cvchg_kmod === '1';
    const kmodEn = state.cfg_cvchg_kmod_enable === '1';
    const nodesOk = state.cvchg_nodes_ok !== '0';
    const kmodErr = (state.cvchg_kmod_err || '').trim();
    if ($('#cvKmodSub')) {
      setText($('#cvKmodSub'), kmodOn
        ? `cvchg.ko 已就绪 · 钩子 ${state.cvchg_hooks || '0000'} (阶/满/温/PDO)${en ? '' : ' · 闭环未开，拔线后卸载'}`
        : !kmodEn ? '内核协同已关闭（纯用户态模式，PPS 上限 ≤4480mV）'
        : !nodesOk ? '当前固件缺少一加充电节点，未加载'
        : kmodErr ? `cvchg.ko 加载失败（已退纯用户态）：${kmodErr}`
        : en ? 'cvchg.ko 未加载（等待按需加载或已退纯用户态）'
        : '开启闭环控充时按需加载（4 钩子默认全 0 + 看门狗保活）');
    }
    if ($('#cvTrSub')) {
      const trOn = state.cfg_cvchg_timer_reset !== '0';
      const trCnt = parseInt(state.cvchg_tr_count || '0', 10);
      setText($('#cvTrSub'), trOn
        ? `仅在 <43.5℃ 且电压安全时针对真掉档/退档至 QC2 重握手${trCnt > 0 ? ' · 本次已触发 ' + trCnt + ' 次' : ''}`
        : '已关闭（全程不主动断开重协商，杜绝任何重握手脉冲）');
    }
    if ($('#cvPeakSub')) {
      const pkCfg = state.cfg_cvchg_peak_boost === '1';
      const trOn = state.cfg_cvchg_timer_reset !== '0';
      const pkCnt = parseInt(state.cvchg_peak_boost_cnt || '0', 10);
      setText($('#cvPeakSub'), !pkCfg
        ? '默认关闭；仅 120W UFCS 熄屏、<41.5℃、<60% 电量、<4.39V 且双芯均衡时续接峰值（限 3 次，过热自动收束）'
        : !trOn
          ? '已开启，但需同时打开「UFCS 掉档自动重协商」才可续接峰值'
          : `已开启 · 120W 熄屏短时维持（<41.5℃ / <60% / <4.39V，本轮 ${pkCnt}/3 次${peakAct ? ' · 满载冲刺中' : ''}）`);
    }
    if ($('#cvShellSub')) {
      const shCfg = state.cfg_cvchg_shell_inject === '1';
      const shLive = state.cvchg_shell_on === '1';
      setText($('#cvShellSub'), shLive
        ? 'shell_back 壳温注入生效中（受控期防 45℃ 壳温限流，≥50℃/拔线自动归零）'
        : shCfg
          ? '已开启，将在 UFCS/PPS 接管且电池 <50℃ 时按需介入（真实电芯温度绝不伪造）'
          : '默认关闭；目标 >45℃ 时可选开启，防止机身壳温触发原厂限流（≥50℃/拔线/退出自动归零）');
    }
    if ($('#cvSub')) {
      const tgtMa = parseInt(state.cvchg_target_ma || '0', 10);
      const predT = parseInt(state.cvchg_th_pred || '0', 10);
      const spMv = parseInt(state.cvchg_setpoint_mv || '0', 10);
      const tvDer = parseInt(state.cvchg_tv_derate_mv || '0', 10);
      setText($('#cvSub'), !en
        ? 'UFCS/PPS 恒压加速 + 速度型 PI 闭环控温（SVOOC 与旁路自动交还原厂，≥50℃ 强退）'
        : (ph === 'engaged' || ph === 'cv_only')
          ? `${state.cvchg_proto || '快充'} 目标 ${tgtMa}mA · 温限 ${ceilMa}mA · 恒压 ${spMv}mV${tvDer > 0 ? ' (-' + tvDer + 'mV 温压保护)' : ''}${diffMv >= 15 ? ' · 芯差 ' + diffMv + 'mV' : ''}${predT > 0 ? ' · 预测 ' + (predT / 10).toFixed(1) + '℃' : ''}`
          : ph === 'bypass' ? '当前为原厂 SVOOC / PD 或旁路充电，已自动让渡原厂'
          : ph === 'high_temp' ? '温度 ≥50℃ 已安全交还原厂，降至 ≤48℃ 自动恢复'
          : ph === 'failsafe' ? '电芯电压触红线，已锁存 CHG_DISABLE=1 保护直至拔线/回落'
          : ph === 'unsupported' ? '当前设备缺少 oplus-votable 节点，无法接管'
          : '已启用，插上 UFCS / PPS 充电器自动接管闭环');
    }
  }

  // 兼容限流状态
  const chgEl = $('#chgState');
  if (chgEl) {
    const en = state.cfg_charge_ctrl === '1';
    const cvEng = state.cvchg_engaged === '1';
    const susp = state.chg_suspend === '1';
    const pct = parseInt(state.chg_last_pct || '-1', 10);
    const node = state.chg_node || 'none';
    setText(chgEl, cvEng ? '已让渡闭环' : !en ? '已关闭' : susp ? '高温暂停' : pct > 0 && pct < 100 ? `限流 ${pct}%` : '不限流');
    chgEl.classList.toggle('on', en && !cvEng && (susp || (pct > 0 && pct < 100)));
    setText($('#chgSub'), cvEng ? '多协议恒压闭环接管中，兼容限流自动让渡'
      : !en ? '只降不升，默认关闭；多协议闭环接管时自动让渡'
      : node === 'none' ? '未找到可写限流节点（仅温控保护有效）'
      : susp ? '电池过热已暂停输入，降温后自动恢复'
      : '满速段不干预；达自定义温控墙降流，回落至恢复温度即恢复 100%');
  }
  const pEl = $('#chgPower');
  if (pEl) {
    const pk = parseInt(state.chg_peak || '0', 10);
    const pkOn = parseInt(state.chg_peak_on || '0', 10);
    const pkOff = parseInt(state.chg_peak_off || '0', 10);
    const pkTxt = pk > 0 ? ` · 峰值 ${(pk / 10).toFixed(1)}W（亮 ${(pkOn / 10).toFixed(1)} / 熄 ${(pkOff / 10).toFixed(1)}）` : '';
    setText(pEl, isChg ? `${wStr}W` : '—');
    setText($('#chgPowerSub'), isChg
      ? `${(mv / 1000).toFixed(2)}V×${cells}S · ${(Math.abs(ma) / 1000).toFixed(2)}A${pkTxt}`
      : (mv > 0 ? `${(mv / 1000).toFixed(2)}V×${cells}S · 未充电` : '未在充电'));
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
  official:   '默认「风驰」：进游戏释放全部改动，完整交还一加风驰引擎，避免两套调度互搏。',
  adpf:       '「ADPF」：由 FeatherTune 单轴 sched_setattr 闭环直接接管游戏渲染线程，适合非风驰机型或 A/B 对照。',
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
  const gameDesc = gm === 'adpf'
    ? 'ADPF 线程闭环接管（单轴 uclamp PID + 热裕量）'
    : gm === 'light'
      ? '100% 释放 + 风驰同步面板刷新率'
      : gm === 'aggressive'
        ? '地板抬升 + rules.conf 线程归位（实验）'
        : '默认 100% 释放，完整交给风驰引擎';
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

/* ------------------------------------------------------ 120Hz 充电曲线中心 */
const CHG_SERIES_META = [
  { key: 'power',   label: '功率', unit: 'W',  css: '--accent', fallback: '#0066ff', dec: 1 },
  { key: 'current', label: '电流', unit: 'mA', css: '--cyan',   fallback: '#00a8c6', dec: 0 },
  { key: 'temp',    label: '温度', unit: '℃',  css: '--orange', fallback: '#ff8a00', dec: 1 },
  { key: 'soc',     label: 'SOC',  unit: '%',  css: '--violet', fallback: '#7c3aed', dec: 0 },
  { key: 'vbat',    label: '电压', unit: 'V',  css: '--green',  fallback: '#00b36b', dec: 3 }
];
const NOTE_EVENT_MAP = {
  BUS_DROP:          '掉 5V 释放',
  HARD_RED:          '硬红线降流',
  EMERG:             '急降保护',
  FAILSAFE:          'FAILSAFE 过压锁存',
  CV_ONLY:           '进入 CV 恒压段',
  TIMER_DONE:        'Timer Reset 完成',
  PEAK_HOLD:         '120W 峰值续接',
  HIGH_TEMP_RELEASE: '高温交还原厂',
  TERMINATE:         '满充终止',
  'RE-ENGAGE':       '重新接管',
  ENGAGE:            '开始接管'
};

let chgSessions = [];        // [{ file, rows, active }]
let chgCurrentFile = '';
let chgDetail = null;        // { file, kv, points }
let chgLoaded = false;
let chgLoading = false;
let chgFileReqSeq = 0;
let chgLastRowSeen = -1;
let chgLastLivePull = 0;
let chgSeriesOn = { power: true, current: true, temp: true, soc: false, vbat: false };
let chgScrubIdx = null;
let chgScrubbing = false;
let chgPlot = null;          // { W, H, padL, padR, padT, padB, active, px, ys, rect }
let chgBaseCanvas = null;
let chgBaseDirty = true;
let chgRafId = 0;
let chgChartVisible = true;

function readCssColor(varName, fallback) {
  try {
    if (typeof getComputedStyle === 'function') {
      const v = getComputedStyle(document.documentElement).getPropertyValue(varName).trim();
      if (v) return v;
    }
  } catch (e) {}
  return fallback;
}
function withAlpha(color, alpha) {
  const s = String(color || '').trim();
  const hex = /^#([0-9a-f]{6})$/i.exec(s);
  if (hex) {
    const n = parseInt(hex[1], 16);
    return `rgba(${(n >> 16) & 255},${(n >> 8) & 255},${n & 255},${alpha})`;
  }
  const rgb = /^rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)/i.exec(s);
  if (rgb) return `rgba(${rgb[1]},${rgb[2]},${rgb[3]},${alpha})`;
  return `rgba(0,102,255,${alpha})`;
}
function replaceDom(host, frag) {
  if (!host) return;
  if (typeof host.replaceChildren === 'function') host.replaceChildren(frag);
  else { host.textContent = ''; host.appendChild(frag); }
}
function niceCeil(v, steps) {
  for (let i = 0; i < steps.length; i++) if (v <= steps[i]) return steps[i];
  const m = steps[steps.length - 1];
  return Math.ceil(v / m) * m;
}
function getPointVal(pt, key) {
  if (key === 'power') return pt.power;
  if (key === 'current') return pt.ibat;
  if (key === 'temp') return pt.temp;
  if (key === 'soc') return pt.soc;
  return pt.vbat / 1000;
}
function tempBucketDomain(points) {
  let lo = Infinity, hi = -Infinity;
  for (let i = 0; i < points.length; i++) {
    const v = points[i].temp;
    if (v < lo) lo = v;
    if (v > hi) hi = v;
  }
  if (!isFinite(lo) || !isFinite(hi)) return { lo: 20, hi: 60 };
  const a = Math.floor(lo / 10) * 10;
  let b = Math.ceil(hi / 10) * 10;
  if (b - a < 20) b = a + 20;
  return { lo: a, hi: b };
}
function parseChgCsvPayload(raw) {
  const parts = String(raw || '').split(/\r?\n---BEGIN---(?:\r?\n|$)/);
  const kv = parseKV(parts[0] || '');
  const body = (parts[1] || '').trim();
  const cells = Math.max(1, parseInt(kv.CELL_SERIES || state.cells || '2', 10) || 2);
  const points = [];
  if (body) {
    const lines = body.split(/\r?\n/);
    for (let i = 0; i < lines.length; i++) {
      const c = lines[i].split(',');
      if (c.length < 9) continue;
      const ts = parseFloat(c[0]);
      const soc = parseInt(c[1], 10);
      const vb = parseInt(c[2], 10);
      if (!isFinite(ts) || !isFinite(soc) || !(vb > 0)) continue;
      const ib = Math.abs(parseInt(c[3], 10) || 0);
      points.push({
        ts,
        soc,
        vbat: vb,
        ibat: ib,
        temp: (parseFloat(c[4]) || 0) / 10,
        vbus: parseInt(c[5], 10) || 0,
        chgtype: (c[6] || '').trim(),
        target: parseInt(c[7], 10) || 0,
        note: c.slice(8).join(',').trim(),
        power: (cells * vb * ib) / 1000000
      });
    }
  }
  return { kv, points };
}
function parseChgList(raw) {
  const out = [];
  String(raw || '').split(/\r?\n/).forEach((ln) => {
    if (!ln.startsWith('CSV=')) return;
    const [file, rows, active] = ln.slice(4).split('|');
    if (file) out.push({ file: file.trim(), rows: parseInt(rows || '0', 10) || 0, active: active === '1' });
  });
  return out;
}

function loadDemoChargeCurve() {
  const nowS = Math.floor(Date.now() / 1000);
  const pts = [];
  for (let i = 0; i < 60; i++) {
    const p = i / 59;
    const soc = Math.round(24 + p * 64);
    const temp = 31.5 + Math.sin(p * Math.PI * 0.85) * 12.2 + (p > 0.7 ? -2.4 * (p - 0.7) / 0.3 : 0);
    const vbat = Math.round(3940 + p * 575);
    const ibat = Math.round(p < 0.35 ? 8600 - p * 2200 : p < 0.75 ? 7800 - (p - 0.35) * 8500 : 4400 - (p - 0.75) * 9500);
    const power = (2 * vbat * ibat) / 1000000;
    const note = i === 0 ? 'ENGAGE' : i === 46 ? 'CV_ONLY' : 'PID';
    pts.push({ ts: nowS - (59 - i) * 28, soc, vbat, ibat, temp, vbus: 10800, chgtype: '15', target: ibat + 100, note, power });
  }
  chgSessions = [{ file: 'chg_20261216_170000.csv', rows: 60, active: true }];
  chgCurrentFile = chgSessions[0].file;
  chgDetail = {
    file: chgCurrentFile,
    kv: {
      RESULT: 'ok', FILE: chgCurrentFile, ACTIVE: '1', CELL_SERIES: '2', ROWS: '60',
      DURATION_S: '1652', START_SOC: '24', END_SOC: '88',
      PEAK_W: '76.4', MIN_W: '18.2', PEAK_MA: '8600', MIN_MA: '2025',
      PEAK_T: '43.7', MIN_T: '31.5', MIN_VBAT_MV: '3940', MAX_VBAT_MV: '4515', PEAK_VBUS_MV: '10800',
      CHARGE_AH: '4.618', CHARGE_WH: '39.42', EST_FCC_AH: '7.22',
      PROTECT_HITS: '0', CV_ONLY_SOC: '74', TIMER_DONE: '0', PROTO: '15', BAD_ROWS: '0'
    },
    points: pts
  };
  chgLoaded = true;
  chgScrubIdx = null;
  chgBaseDirty = true;
  renderChgMeta();
  scheduleChartDraw();
}

async function loadChgSessions(autoLoadFirst = true) {
  if (TRANSPORT === 'demo') { loadDemoChargeCurve(); return; }
  if (chgLoading) return;
  chgLoading = true;
  try {
    const raw = await api('chglog list');
    if (!raw || /^err=/m.test(raw)) {
      if (!chgDetail) renderChgEmpty('读取充电记录列表失败，点击刷新重试');
      return;
    }
    chgSessions = parseChgList(raw);
    if (!chgSessions.length) {
      chgCurrentFile = '';
      chgDetail = null;
      chgLoaded = true;
      renderChgEmpty();
      return;
    }
    const stillExists = chgSessions.some((s) => s.file === chgCurrentFile);
    if (!stillExists) chgCurrentFile = chgSessions[0].file;
    if (autoLoadFirst && chgCurrentFile) {
      await loadChgFile(chgCurrentFile);
    } else {
      renderChgSessionBtn();
    }
    chgLoaded = true;
  } finally {
    chgLoading = false;
  }
}

async function loadChgFile(filename) {
  if (!filename) { renderChgEmpty(); return; }
  const seq = ++chgFileReqSeq;
  const raw = await api(`chglog read ${filename}`);
  if (seq !== chgFileReqSeq) return;
  if (!raw || /^err=/m.test(raw)) {
    renderChgEmpty('读取充电记录失败');
    return;
  }
  const { kv, points } = parseChgCsvPayload(raw);
  if (kv.RESULT === 'empty') {
    renderChgEmpty();
    return;
  }
  chgCurrentFile = kv.FILE || filename;
  chgDetail = { file: chgCurrentFile, kv, points };
  chgLastRowSeen = parseInt(state.chglog_rows || '0', 10);
  chgLastLivePull = Date.now();
  if (chgScrubIdx !== null && chgScrubIdx >= points.length) chgScrubIdx = null;
  chgBaseDirty = true;
  renderChgMeta();
  scheduleChartDraw();
}

function maybeRefreshLiveCurve() {
  if (activeTab !== 'charge' || chgScrubbing || chgLoading || TRANSPORT === 'demo') return;
  const actFile = state.chglog_active || '';
  const rows = parseInt(state.chglog_rows || '0', 10);
  if (!chgLoaded) {
    loadChgSessions(true);
    return;
  }
  if (!actFile || rows <= 0) return;
  const hasActInList = chgSessions.some((s) => s.file === actFile);
  const isViewingLive = !chgCurrentFile || chgCurrentFile === actFile;
  if (!hasActInList) {
    // 正在浏览历史记录期间新接入充电：静默刷新会话下拉列表而不强行切走当前历史视图
    loadChgSessions(isViewingLive);
  } else if (isViewingLive && rows !== chgLastRowSeen && Date.now() - chgLastLivePull >= 4500) {
    loadChgSessions(true);
  }
}

function renderChgSessionBtn() {
  const rec = chgSessions.find((s) => s.file === chgCurrentFile);
  if (!rec) {
    setText($('#chgSessionLabel'), '暂无记录');
    if ($('#btnChgDelete')) $('#btnChgDelete').disabled = true;
    return;
  }
  setText($('#chgSessionLabel'), `${rec.active ? '实时 · ' : ''}${fmtCsvFileLabel(rec.file)} (${rec.rows})`);
  if ($('#btnChgDelete')) $('#btnChgDelete').disabled = !!rec.active;
}

function renderChgEmpty(msg) {
  chgPlot = null;
  chgScrubIdx = null;
  renderChgSessionBtn();
  const emptyEl = $('#chgCanvasEmpty');
  if (emptyEl) {
    setText(emptyEl, msg || '插上充电器后将自动记录实时充电曲线');
    emptyEl.classList.remove('hidden');
  }
  const canvas = $('#chgCanvas');
  if (canvas && typeof canvas.getContext === 'function') {
    const ctx = canvas.getContext('2d');
    if (ctx) ctx.clearRect(0, 0, canvas.width, canvas.height);
  }
  const stats = $('#csvStats');
  if (stats) replaceDom(stats, dom('span', '', '暂无采样记录'));
  const grid = $('#csvDetailGrid');
  if (grid) grid.textContent = '';
  renderScrubReadout();
}

function createKpiCell(label, value, sub) {
  const cell = dom('div', 'kpi-cell');
  cell.appendChild(dom('span', '', label));
  cell.appendChild(dom('b', '', value));
  if (sub) cell.appendChild(dom('small', '', sub));
  return cell;
}

function renderChgMeta() {
  renderChgSessionBtn();
  const detail = chgDetail;
  if (!detail || !detail.points.length) {
    renderChgEmpty('当前会话正在等待首个采样点…');
    return;
  }
  const kv = detail.kv || {};
  const pts = detail.points;
  const proto = PROTO_MAP[kv.PROTO] || (kv.PROTO || '标准充电');

  const stats = $('#csvStats');
  if (stats) {
    const frag = document.createDocumentFragment();
    [
      `样本 ${kv.ROWS || pts.length} 点`,
      `峰值 ${kv.PEAK_W || '0.0'}W`,
      `峰温 ${kv.PEAK_T || '0.0'}℃`,
      `${proto}${parseInt(kv.TIMER_DONE || '0', 10) > 0 ? ' · TR ' + kv.TIMER_DONE : ''}`
    ].forEach((t) => frag.appendChild(dom('span', '', t)));
    replaceDom(stats, frag);
  }

  const grid = $('#csvDetailGrid');
  if (grid) {
    const durS = parseInt(kv.DURATION_S || '0', 10) || 0;
    const sSoc = parseInt(kv.START_SOC ?? pts[0].soc, 10) || 0;
    const eSoc = parseInt(kv.END_SOC ?? pts[pts.length - 1].soc, 10) || 0;
    const dSoc = eSoc - sSoc;
    const minV = ((parseInt(kv.MIN_VBAT_MV || '0', 10) || 0) / 1000).toFixed(3);
    const maxV = ((parseInt(kv.MAX_VBAT_MV || '0', 10) || 0) / 1000).toFixed(3);
    const pkVbus = ((parseInt(kv.PEAK_VBUS_MV || '0', 10) || 0) / 1000).toFixed(1);
    const fccRaw = kv.EST_FCC_AH || 'NA';
    const fccVal = fccRaw !== 'NA' ? `~${fccRaw} Ah` : '样本不足';
    const cvSoc = kv.CV_ONLY_SOC && kv.CV_ONLY_SOC !== 'NA' ? `${kv.CV_ONLY_SOC}%` : '未触发';
    const frag = document.createDocumentFragment();
    frag.appendChild(createKpiCell('充电耗时 · 协议', `${fmtDuration(durS)} · ${proto}`, `有效样本 ${kv.ROWS || pts.length} 点`));
    frag.appendChild(createKpiCell('电量变化', `${sSoc}% → ${eSoc}%`, `净充入 ${dSoc >= 0 ? '+' : ''}${dSoc}%`));
    frag.appendChild(createKpiCell('估算充入电量', `${kv.CHARGE_AH || '0.000'} Ah`, `${kv.CHARGE_WH || '0.00'} Wh（梯形积分）`));
    frag.appendChild(createKpiCell('峰值功率 / 电流', `${kv.PEAK_W || '0.0'}W · ${kv.PEAK_MA || 0}mA`, `最低 ${kv.MIN_W || '0.0'}W · ${kv.MIN_MA || 0}mA`));
    frag.appendChild(createKpiCell('温区与单芯电压', `${kv.MIN_T || '0.0'}~${kv.PEAK_T || '0.0'}℃`, `${minV}~${maxV}V · VBUS≤${pkVbus}V`));
    frag.appendChild(createKpiCell('等效容量与事件', fccVal, `保护 ${kv.PROTECT_HITS || 0} · TR ${kv.TIMER_DONE || 0} · CV ${cvSoc}`));
    replaceDom(grid, frag);
  }
  renderScrubReadout();
}

function renderScrubReadout() {
  const box = $('#csvDetailReadout');
  const noteEl = $('#roNote');
  if (!chgDetail || !chgDetail.points.length || chgScrubIdx === null || chgScrubIdx < 0 || chgScrubIdx >= chgDetail.points.length) {
    if (box) box.classList.remove('active');
    setText($('#roTime'), '按住图表左右滑动查看任意时刻数据');
    if (noteEl) noteEl.classList.add('hidden');
    ['#roPower', '#roIbat', '#roVbat', '#roTemp', '#roVbus', '#roTarget'].forEach((id) => setText($(id), '—'));
    return;
  }
  const pt = chgDetail.points[chgScrubIdx];
  if (box) box.classList.add('active');
  const pName = PROTO_MAP[pt.chgtype] || (pt.chgtype || '标准');
  setText($('#roTime'), `${fmtClock(pt.ts, false)} · SOC ${pt.soc}% · ${pName}`);
  const friendly = pt.note && pt.note !== 'PID' ? (NOTE_EVENT_MAP[pt.note] || pt.note) : '';
  if (noteEl) {
    noteEl.classList.toggle('hidden', !friendly);
    if (friendly) setText(noteEl, friendly);
  }
  setText($('#roPower'), pt.power.toFixed(1) + 'W');
  setText($('#roIbat'), pt.ibat + 'mA');
  setText($('#roVbat'), (pt.vbat / 1000).toFixed(3) + 'V');
  setText($('#roTemp'), pt.temp.toFixed(1) + '℃');
  setText($('#roVbus'), (pt.vbus / 1000).toFixed(2) + 'V');
  setText($('#roTarget'), pt.target > 0 ? pt.target + 'mA' : '原厂');
}

function rebuildChartBase(cssW, cssH, dpr) {
  const detail = chgDetail;
  if (!detail || !detail.points.length) { chgPlot = null; return; }
  const points = detail.points;
  const kv = detail.kv || {};
  const active = CHG_SERIES_META.filter((m) => chgSeriesOn[m.key]).map((m) => ({
    ...m, color: readCssColor(m.css, m.fallback)
  }));
  if (!active.length) {
    const m0 = CHG_SERIES_META[0];
    active.push({ ...m0, color: readCssColor(m0.css, m0.fallback) });
  }

  const padL = 32, padR = 12, padT = 24, padB = 22;
  const plotW = Math.max(40, cssW - padL - padR);
  const plotH = Math.max(40, cssH - padT - padB);

  let maxP = 0, maxI = 0;
  for (let i = 0; i < points.length; i++) {
    if (points[i].power > maxP) maxP = points[i].power;
    if (points[i].ibat > maxI) maxI = points[i].ibat;
  }
  maxP = Math.max(maxP, parseFloat(kv.PEAK_W || '0') || 0, 10);
  const axP = niceCeil(maxP * 1.08, [20, 30, 40, 60, 80, 100, 120, 150, 200]);
  const domains = {
    power: { lo: 0, hi: axP },
    temp: tempBucketDomain(points),
    soc: { lo: 0, hi: 100 },
    vbat: { lo: 2.8, hi: 5.0 },
    current: { lo: 0, hi: niceCeil(Math.max(1000, maxI * 1.06), [2000, 4000, 6000, 8000, 10000, 12000, 14000]) }
  };

  const t0 = points[0].ts, t1 = points[points.length - 1].ts;
  const useTs = points.length > 1 && t1 > t0 && t0 > 0;
  const px = new Array(points.length);
  const ys = {};
  active.forEach((m) => { ys[m.key] = new Array(points.length); });

  for (let i = 0; i < points.length; i++) {
    const pt = points[i];
    const rx = points.length === 1 ? 0.5 : (useTs ? (pt.ts - t0) / (t1 - t0) : i / (points.length - 1));
    px[i] = padL + Math.max(0, Math.min(1, rx)) * plotW;
    for (let j = 0; j < active.length; j++) {
      const m = active[j];
      const d = domains[m.key];
      const ry = Math.max(0, Math.min(1, (getPointVal(pt, m.key) - d.lo) / (d.hi - d.lo || 1)));
      ys[m.key][i] = cssH - padB - ry * plotH;
    }
  }
  chgPlot = { W: cssW, H: cssH, padL, padR, padT, padB, active, px, ys, rect: null };

  if (!chgBaseCanvas) chgBaseCanvas = document.createElement('canvas');
  chgBaseCanvas.width = Math.round(cssW * dpr);
  chgBaseCanvas.height = Math.round(cssH * dpr);
  const ctx = chgBaseCanvas.getContext('2d');
  if (!ctx) return;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, cssW, cssH);

  const lineCol = readCssColor('--line', 'rgba(128,128,128,0.16)');
  const muteCol = readCssColor('--mute', '#8e96a8');

  // 水平网格与动态左轴（优先功率；若关闭功率则自动采用首个启用指标的真实量程）
  const leftAxis = active[0];
  const leftDom = domains[leftAxis.key];
  const fmtAxisTick = (v) => {
    if (leftAxis.key === 'current') return v >= 1000 ? (v / 1000).toFixed(v % 1000 === 0 ? 0 : 1) + 'k' : String(Math.round(v));
    if (leftAxis.key === 'vbat') return v.toFixed(1);
    return String(Math.round(v));
  };
  ctx.strokeStyle = lineCol;
  ctx.lineWidth = 1;
  ctx.font = '600 9.5px system-ui, -apple-system, sans-serif';
  ctx.fillStyle = muteCol;
  for (let g = 0; g <= 4; g++) {
    const gy = Math.round(padT + (g / 4) * plotH) + 0.5;
    ctx.beginPath();
    ctx.moveTo(padL, gy);
    ctx.lineTo(cssW - padR, gy);
    ctx.stroke();
    const tickVal = leftDom.lo + (leftDom.hi - leftDom.lo) * (4 - g) / 4;
    ctx.textAlign = 'right';
    ctx.textBaseline = 'middle';
    ctx.fillText(fmtAxisTick(tickVal), padL - 5, gy);
  }
  ctx.textAlign = 'left';
  ctx.textBaseline = 'top';
  ctx.fillText(`${leftAxis.label} ${leftAxis.unit}`, 6, 6);

  // 功率柔光面积填充（ColorOS 17 流光层次）
  if (chgSeriesOn.power && ys.power && points.length > 1) {
    const pCol = active.find((a) => a.key === 'power')?.color || '#0066ff';
    const grad = ctx.createLinearGradient(0, padT, 0, cssH - padB);
    grad.addColorStop(0, withAlpha(pCol, 0.22));
    grad.addColorStop(1, withAlpha(pCol, 0.01));
    ctx.beginPath();
    ctx.moveTo(px[0], cssH - padB);
    for (let i = 0; i < points.length; i++) ctx.lineTo(px[i], ys.power[i]);
    ctx.lineTo(px[points.length - 1], cssH - padB);
    ctx.closePath();
    ctx.fillStyle = grad;
    ctx.fill();
  }

  // 多指标折线（单点会话显式绘制可见圆点）
  ctx.lineJoin = 'round';
  ctx.lineCap = 'round';
  active.forEach((m) => {
    const arr = ys[m.key];
    if (points.length === 1) {
      ctx.beginPath();
      ctx.arc(px[0], arr[0], 3.5, 0, Math.PI * 2);
      ctx.fillStyle = m.color;
      ctx.fill();
      return;
    }
    ctx.beginPath();
    ctx.strokeStyle = m.color;
    ctx.lineWidth = m.key === 'power' ? 2.1 : 1.45;
    for (let i = 0; i < points.length; i++) {
      if (i === 0) ctx.moveTo(px[i], arr[i]);
      else ctx.lineTo(px[i], arr[i]);
    }
    ctx.stroke();
  });

  // 极值点标注（简易防重叠顺移）
  const placed = [];
  ctx.font = '700 8.5px system-ui, -apple-system, sans-serif';
  active.forEach((m) => {
    let hiIdx = -1, loIdx = -1, hiV = -Infinity, loV = Infinity;
    for (let i = 0; i < points.length; i++) {
      const v = getPointVal(points[i], m.key);
      if (v > hiV) { hiV = v; hiIdx = i; }
      if (v < loV) { loV = v; loIdx = i; }
    }
    const drawTag = (idx, isMax) => {
      if (idx < 0) return;
      const xx = px[idx], yy = ys[m.key][idx];
      const v = getPointVal(points[idx], m.key);
      const txt = m.key === 'power' ? v.toFixed(1) + 'W'
        : m.key === 'current' ? Math.round(v) + 'mA'
        : m.key === 'temp' ? v.toFixed(1) + '℃'
        : m.key === 'soc' ? Math.round(v) + '%'
        : v.toFixed(3) + 'V';
      ctx.beginPath();
      ctx.arc(xx, yy, 2.7, 0, Math.PI * 2);
      ctx.fillStyle = m.color;
      ctx.fill();
      const tx = Math.max(padL + 22, Math.min(cssW - padR - 22, xx));
      let ty = isMax ? yy - 9 : yy + 10;
      for (let a = 0; a < 4; a++) {
        if (!placed.some((p) => Math.abs(p.y - ty) < 10 && Math.abs(p.x - tx) < 46)) break;
        ty += isMax ? -10 : 10;
      }
      ty = Math.max(padT + 5, Math.min(cssH - padB - 4, ty));
      placed.push({ x: tx, y: ty });
      ctx.textAlign = 'center';
      ctx.textBaseline = 'middle';
      ctx.fillText(txt, tx, ty);
    };
    drawTag(hiIdx, true);
    if (loIdx !== hiIdx && points.length > 3) drawTag(loIdx, false);
  });

  // X 轴时间刻度（仅 RTC 墙钟做 HH:MM 精简；非 RTC 相对秒保留完整时长不被截断）
  const xShort = (t1 - t0) < 120;
  const fmtX = (ts) => {
    const s = fmtClock(ts, false);
    if (Number(ts) < 1000000000) return s;
    return xShort ? s : s.slice(0, 5);
  };
  ctx.fillStyle = muteCol;
  ctx.font = '500 9.5px system-ui, -apple-system, sans-serif';
  ctx.textBaseline = 'bottom';
  if (points.length === 1) {
    ctx.textAlign = 'center';
    ctx.fillText(fmtX(t0), padL + plotW / 2, cssH - 4);
  } else {
    ctx.textAlign = 'left';
    ctx.fillText(fmtX(t0), padL, cssH - 4);
    if (points.length > 2) {
      const midTs = useTs ? (t0 + (t1 - t0) * 0.5) : points[Math.floor(points.length / 2)].ts;
      ctx.textAlign = 'center';
      ctx.fillText(fmtX(midTs), padL + plotW / 2, cssH - 4);
    }
    ctx.textAlign = 'right';
    ctx.fillText(fmtX(t1), cssW - padR, cssH - 4);
  }

  const noteParts = [];
  const prefix = (k, txt) => (leftAxis.key === k ? '左轴 ' + txt : txt);
  if (chgSeriesOn.power) noteParts.push(prefix('power', `功率 0–${axP}W`));
  if (chgSeriesOn.current) noteParts.push(prefix('current', `电流 0–${Math.round(domains.current.hi)}mA`));
  if (chgSeriesOn.temp) noteParts.push(prefix('temp', `温度 ${domains.temp.lo}–${domains.temp.hi}℃`));
  if (chgSeriesOn.soc) noteParts.push(prefix('soc', 'SOC 0–100%'));
  if (chgSeriesOn.vbat) noteParts.push(prefix('vbat', '单芯电压 2.8–5.0V'));
  setText($('#csvAxisNote'), '量程：' + noteParts.join(' · '));
  chgBaseDirty = false;
}

function drawChartNow() {
  chgRafId = 0;
  if (!chgChartVisible || activeTab !== 'charge') return;
  const canvas = $('#chgCanvas');
  const wrap = $('#chgCanvasWrap');
  const emptyEl = $('#chgCanvasEmpty');
  if (!canvas || !wrap || typeof canvas.getContext !== 'function') return;
  if (!chgDetail || !chgDetail.points.length) {
    if (emptyEl) emptyEl.classList.remove('hidden');
    return;
  }
  if (emptyEl) emptyEl.classList.add('hidden');

  const cssW = Math.max(240, wrap.clientWidth || 340);
  const cssH = Math.max(160, wrap.clientHeight || 214);
  const dpr = Math.min(3, (typeof window !== 'undefined' && window.devicePixelRatio) || 1);
  const targetW = Math.round(cssW * dpr);
  const targetH = Math.round(cssH * dpr);
  if (canvas.width !== targetW || canvas.height !== targetH) {
    canvas.width = targetW;
    canvas.height = targetH;
    chgBaseDirty = true;
  }
  if (chgBaseDirty || !chgBaseCanvas || !chgPlot) {
    rebuildChartBase(cssW, cssH, dpr);
  }
  const ctx = canvas.getContext('2d');
  if (!ctx || !chgBaseCanvas) return;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, cssW, cssH);
  ctx.drawImage(chgBaseCanvas, 0, 0, cssW, cssH);

  // 高刷交互十字线 + 激活节点（仅单次位图合成 + 1 竖线 + <=5 圆点）
  if (chgPlot && chgScrubIdx !== null && chgScrubIdx >= 0 && chgScrubIdx < chgPlot.px.length) {
    const xv = chgPlot.px[chgScrubIdx];
    ctx.save();
    ctx.strokeStyle = readCssColor('--sub', '#667085');
    ctx.lineWidth = 1.2;
    ctx.setLineDash([3, 3]);
    ctx.beginPath();
    ctx.moveTo(xv, chgPlot.padT);
    ctx.lineTo(xv, chgPlot.H - chgPlot.padB);
    ctx.stroke();
    ctx.setLineDash([]);
    const surf = readCssColor('--surface', '#ffffff');
    chgPlot.active.forEach((m) => {
      const yv = chgPlot.ys[m.key][chgScrubIdx];
      if (yv === undefined) return;
      ctx.beginPath();
      ctx.arc(xv, yv, 4.3, 0, Math.PI * 2);
      ctx.fillStyle = m.color;
      ctx.fill();
      ctx.lineWidth = 1.8;
      ctx.strokeStyle = surf;
      ctx.stroke();
    });
    ctx.restore();
  }
}

function scheduleChartDraw() {
  if (chgRafId) return;
  if (typeof requestAnimationFrame === 'function') {
    chgRafId = requestAnimationFrame(drawChartNow);
  } else {
    drawChartNow();
  }
}

function scrubAtClientX(clientX) {
  if (!chgPlot || !chgPlot.px.length) return;
  const canvas = $('#chgCanvas');
  if (!canvas || typeof canvas.getBoundingClientRect !== 'function') return;
  const rect = chgPlot.rect || (chgPlot.rect = canvas.getBoundingClientRect());
  if (!rect.width) return;
  const x = ((clientX - rect.left) / rect.width) * chgPlot.W;
  // 二分查找最近采样点 O(log N)
  const arr = chgPlot.px;
  let lo = 0, hi = arr.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (arr[mid] < x) lo = mid + 1;
    else hi = mid;
  }
  const best = (lo > 0 && Math.abs(arr[lo - 1] - x) < Math.abs(arr[lo] - x)) ? lo - 1 : lo;
  if (chgScrubIdx !== best) {
    chgScrubIdx = best;
    renderScrubReadout();
    scheduleChartDraw();
  }
}

/* -------------------------------------------------------------------- 交互 */
const DOCK_ORDER = ['home', 'charge', 'scene', 'apps', 'settings'];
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
  updateChargeCloud();
  if (name === 'charge') {
    chgChartVisible = true;
    chgBaseDirty = true;
    if (!chgLoaded) loadChgSessions(true);
    else scheduleChartDraw();
  }
  if (name === 'apps' && !appsLoaded) { loadApps(); loadRules(); loadCoreAllocRules(); }
  else if (name === 'apps') { loadCoreAllocRules(); }
}

$$('.dock-btn').forEach((b) => b.addEventListener('click', () => showTab(b.dataset.tab)));
$('#tileChargeJump')?.addEventListener('click', () => showTab('charge'));
$('#chargeCloud')?.addEventListener('click', () => showTab('charge'));

// 曲线画布可见性生命周期（Modern Web Guidance efficient-background-processing）
$('#curveCard')?.addEventListener('contentvisibilityautostatechange', (e) => {
  chgChartVisible = !e.skipped;
  if (chgChartVisible && activeTab === 'charge') scheduleChartDraw();
});
if (typeof ResizeObserver === 'function' && $('#chgCanvasWrap')) {
  new ResizeObserver(() => {
    if (chgPlot) chgPlot.rect = null;
    chgBaseDirty = true;
    if (activeTab === 'charge') scheduleChartDraw();
  }).observe($('#chgCanvasWrap'));
}

// 曲线指标芯片切换
$('#csvSeriesBar')?.addEventListener('click', (e) => {
  const btn = e.target.closest('.series-chip');
  if (!btn) return;
  const k = btn.dataset.series;
  if (!k) return;
  const activeCnt = Object.keys(chgSeriesOn).filter((x) => chgSeriesOn[x]).length;
  if (chgSeriesOn[k] && activeCnt <= 1) { toast('至少保留一项曲线指标'); return; }
  chgSeriesOn[k] = !chgSeriesOn[k];
  btn.classList.toggle('on', chgSeriesOn[k]);
  chgBaseDirty = true;
  scheduleChartDraw();
});

// 单指 120Hz 曲线滑查（touch-action: pan-y 保证竖向滚动不冲突，指针捕获 + window 兜底防卡死）
const chgCanvas = $('#chgCanvas');
if (chgCanvas) {
  chgCanvas.addEventListener('pointerdown', (e) => {
    if (!chgDetail || !chgDetail.points.length) return;
    chgScrubbing = true;
    try { if (typeof chgCanvas.setPointerCapture === 'function') chgCanvas.setPointerCapture(e.pointerId); } catch (_) {}
    if (chgPlot) chgPlot.rect = null;
    scrubAtClientX(e.clientX);
  }, { passive: true });
  chgCanvas.addEventListener('pointermove', (e) => {
    if (!chgScrubbing) return;
    scrubAtClientX(e.clientX);
  }, { passive: true });
  const endScrub = (e) => {
    if (!chgScrubbing) return;
    chgScrubbing = false;
    try {
      if (e && e.pointerId !== undefined && typeof chgCanvas.releasePointerCapture === 'function') {
        chgCanvas.releasePointerCapture(e.pointerId);
      }
    } catch (_) {}
  };
  chgCanvas.addEventListener('pointerup', endScrub, { passive: true });
  chgCanvas.addEventListener('pointercancel', endScrub, { passive: true });
  chgCanvas.addEventListener('lostpointercapture', endScrub, { passive: true });
  if (typeof window.addEventListener === 'function') {
    window.addEventListener('pointerup', endScrub, { passive: true });
    window.addEventListener('pointercancel', endScrub, { passive: true });
    window.addEventListener('blur', endScrub);
  }
}

// 历史会话选择与删除
function openSessionSheet() {
  const list = $('#sessionList');
  if (!list) return;
  const frag = document.createDocumentFragment();
  if (!chgSessions.length) {
    frag.appendChild(dom('div', 'empty', '暂无已保存的充电记录'));
  } else {
    chgSessions.forEach((s) => {
      const btn = dom('button', 'session-item' + (s.file === chgCurrentFile ? ' on' : ''));
      btn.type = 'button';
      const left = dom('div');
      left.appendChild(dom('b', '', `${s.active ? '● 实时记录 · ' : ''}${fmtCsvFileLabel(s.file)}`));
      left.appendChild(dom('small', '', `${s.file} · ${s.rows} 个采样点`));
      btn.appendChild(left);
      btn.appendChild(dom('span', 'badge' + (s.active ? ' ok' : ''), s.active ? '记录中' : '历史'));
      btn.addEventListener('click', async () => {
        $('#sessionSheet')?.classList.add('hidden');
        chgScrubIdx = null;
        await loadChgFile(s.file);
      });
      frag.appendChild(btn);
    });
  }
  replaceDom(list, frag);
  $('#sessionSheet')?.classList.remove('hidden');
}
$('#chgSessionBtn')?.addEventListener('click', openSessionSheet);
$('#sessionSheetClose')?.addEventListener('click', () => $('#sessionSheet')?.classList.add('hidden'));
$('#sessionSheet')?.addEventListener('click', (e) => { if (e.target.id === 'sessionSheet') $('#sessionSheet').classList.add('hidden'); });
$('#btnChgRefresh')?.addEventListener('click', async () => {
  await loadChgSessions(true);
  toast('已刷新充电曲线');
});
$('#btnChgDelete')?.addEventListener('click', () => {
  const rec = chgSessions.find((s) => s.file === chgCurrentFile);
  if (!rec) { toast('暂无可删除记录'); return; }
  if (rec.active) { toast('正在实时记录的会话不可删除'); return; }
  setText($('#deleteSheetMsg'), `确认永久删除 ${fmtCsvFileLabel(rec.file)}（${rec.file}，${rec.rows} 个样本）？此操作不可撤销。`);
  $('#deleteSheet')?.classList.remove('hidden');
});
$('#btnDeleteCancel')?.addEventListener('click', () => $('#deleteSheet')?.classList.add('hidden'));
$('#deleteSheet')?.addEventListener('click', (e) => { if (e.target.id === 'deleteSheet') $('#deleteSheet').classList.add('hidden'); });
$('#btnDeleteConfirm')?.addEventListener('click', async () => {
  $('#deleteSheet')?.classList.add('hidden');
  if (!chgCurrentFile) return;
  if (!await mutate(`chglog del ${chgCurrentFile}`)) return;
  toast('已删除该条充电记录');
  chgCurrentFile = '';
  chgScrubIdx = null;
  await loadChgSessions(true);
});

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

// 闭环目标温度滑条
const cvThEl = $('#cvThermal');
if (cvThEl) {
  syncSliderTrack(cvThEl);
  const startDrag = () => { sliderDragging.cvThermal = true; };
  const endDrag = () => { sliderDragging.cvThermal = false; };
  cvThEl.addEventListener('pointerdown', startDrag, { passive: true });
  cvThEl.addEventListener('pointerup', endDrag, { passive: true });
  cvThEl.addEventListener('pointercancel', endDrag, { passive: true });
  cvThEl.addEventListener('blur', endDrag);
  cvThEl.addEventListener('input', () => {
    sliderDragging.cvThermal = true;
    syncSliderTrack(cvThEl);
    setText($('#cvThVal'), (parseInt(cvThEl.value, 10) / 10).toFixed(1) + '℃');
  });
  cvThEl.addEventListener('change', async () => {
    sliderDragging.cvThermal = false;
    if (!await mutate('set cvchg_thermal_target ' + cvThEl.value)) {
      const oldTh = parseInt(state.cfg_cvchg_thermal_target || '450', 10);
      cvThEl.value = oldTh;
      syncSliderTrack(cvThEl);
      setText($('#cvThVal'), (oldTh / 10).toFixed(1) + '℃');
      return;
    }
    toast('闭环目标温度已设为 ' + (parseInt(cvThEl.value, 10) / 10).toFixed(1) + '℃');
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

$('#btnAdpf')?.addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('adpf');
  showOutput('ADPF 闭环遥测', r || '（通道不可用）');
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
  if (state.cfg_enable === '0' || state.profile === 'off' || state.profile === 'sched_off') resumeEnabled();
});

$('#btnRestart')?.addEventListener('click', async () => {
  if (!hasKsuExec()) {
    if (state.cfg_enable === '0' || state.profile === 'off' || state.profile === 'sched_off') {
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

function isChargingControlActive() {
  const ph = state.cvchg_phase || '';
  const cvActive = state.cvchg_engaged === '1' || ph === 'engaged' || ph === 'cv_only' || ph === 'failsafe';
  const chgPct = parseInt(state.chg_last_pct || '-1', 10);
  const legacyActive = state.chg_suspend === '1' || (chgPct >= 0 && chgPct < 100);
  const pluggedKmod = state.charging === '1' && state.cvchg_kmod === '1';
  return cvActive || legacyActive || pluggedKmod;
}
function openRestoreSheet(chargingActive) {
  const sheet = $('#restoreSheet');
  if (!sheet) return false;
  const titleEl = $('#restoreSheetTitle');
  const msgEl = $('#restoreSheetMsg');
  const schedBtn = $('#btnRestoreSched');
  const allBtn = $('#btnRestoreAll');
  if (chargingActive) {
    setText(titleEl, '当前正在执行充电控制');
    if (schedBtn) schedBtn.classList.remove('hidden');
    setText(allBtn, '全部停用并软移交原厂充电');
    if (msgEl) {
      if (state.cvchg_phase === 'failsafe') {
        setText(msgEl, '当前正处于电芯过压 FAILSAFE 锁存保护！若选择全部停用，模块将释放调流与内核钩子，但强制保留 CHG_DISABLE=1 直至拔线或电芯回落至安全电压，绝不裸奔。');
      } else {
        const w10 = parseInt(state.chg_w || '0', 10);
        const proto = state.cvchg_proto && state.cvchg_proto !== '-' ? state.cvchg_proto + ' ' : '';
        const pwr = w10 > 0 ? `${(w10 / 10).toFixed(1)}W` : '充电中';
        setText(msgEl, `检测到当前处于快充受控会话（${proto}${pwr}）。推荐仅还原调度与频率参数以保持充电稳定；若全部停用，将先平滑交还电流/电压给原厂再归零钩子，cvchg.ko 延后至拔线后卸载。`);
      }
    }
  } else {
    setText(titleEl, '确认还原全部频率与参数？');
    if (schedBtn) schedBtn.classList.add('hidden');
    setText(allBtn, '确认还原并停用模块');
    setText(msgEl, '将立刻释放所有频率上限、ADPF 线程 uclamp、一次性内存属性与温控改动并暂停模块；后续可在顶部胶囊一键恢复启用。');
  }
  sheet.classList.remove('hidden');
  return true;
}

$('#btnRestore')?.addEventListener('click', async () => {
  if (openRestoreSheet(isChargingControlActive())) return;
  if (!await mutate('restore')) return;
  toast('已还原频率与参数');
  setTimeout(refresh, 800);
});
$('#btnRestoreSched')?.addEventListener('click', async () => {
  $('#restoreSheet')?.classList.add('hidden');
  if (!await mutate('restore-sched')) return;
  toast('已仅还原调度，当前充电会话保留');
  setTimeout(refresh, 600);
});
$('#btnRestoreAll')?.addEventListener('click', async () => {
  $('#restoreSheet')?.classList.add('hidden');
  if (!await mutate('restore')) return;
  toast('已安全软移交原厂充电并停用模块');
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
    ['#appSheet', '#restoreSheet', '#sessionSheet', '#deleteSheet'].forEach((id) => {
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
