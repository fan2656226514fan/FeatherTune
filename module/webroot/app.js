/* ============================================================================
   羽量调校 · WebUI 逻辑  (v3.0)
   ---------------------------------------------------------------------------
   三条通道，按优先级探测：
     1. exec   —— 管理器的 ksu.exec（KernelSU / Magisk+MMRL / APatch）
     2. http   —— daemon 自带的 127.0.0.1:7891（BakaSU / KSU-Next 会禁掉 exec）
     3. 页面本身也可以直接从 http://127.0.0.1:7891/ 打开，此时走同源 fetch
   任何一条都不通时，页面不再空转，而是给出明确的排查提示。
   ========================================================================== */
'use strict';

const MODID = 'feather_tune';
const CTL   = `/data/adb/modules/${MODID}/bin/ctl.sh`;
const BIN   = `/data/adb/modules/${MODID}/bin/feather`;
const TOKEN_FILE = '/data/adb/feather/webui.token';
const BOOT_MARK  = '__FT_TOK__=';
/* daemon 的本机端口。默认走 127.0.0.1:7891；
 * 只有当「页面本身就是 daemon 托管的」时才改成同源 ''。
 * 这一点以前只判断协议（http:）就置空，于是被 SukiSU/KernelSU 的 WebUI 服务器
 * （同样是 http://127.0.0.1:<另一个端口>）打开时，图标请求发到了 WebUI 服务器上，
 * 全部 404 —— 应用列表一切正常、只有图标全是首字母色块，就是这个原因。
 * 现在由 probe() 实测同源 /status（带令牌）后才决定 HTTP_BASE。 */
let HTTP_BASE = 'http://127.0.0.1:7891';
const DEMO  = new URLSearchParams(location.search).get('mock') === '1';

/* 演示数据（?mock=1 或完全无通道时给页面一个可看的样子） */
const MOCK_STATE = {
  mode: 'auto', profile: 'daily', screen: '1', fg: 'com.tencent.mm', game: '0',
  battery: '78', temp: '33', cap_perf: '2611200', cap_prime: '2854400',
  max_perf: '3628800', max_prime: '4608000', gov_perf: 'schedutil',
  gov_prime: 'schedutil', hmbird: '1', hmbird_live: '0', hmbird_tuned: '0',
  threads: '0', boost_killed: '0', intensity: '50', interactive: '0',
  runner: 'running', model: 'OnePlus 15 (PLK110)', android: '17', sdk: '37',
  cfg_enable: '1', cfg_mode: 'auto', cfg_intensity: '50', cfg_auto_game: '1',
  cfg_thread_opt: '1', cfg_screen_off: '1', cfg_kill_boost: '0', cfg_touch_aware: '1',
  cfg_io: '0', cfg_launch_boost: '1', cfg_adpf_enable: '1',
  adpf_active: '1', adpf_mode: 'daily', adpf_uclamp_min: '0', adpf_worker_max: '512',
  adpf_jank: 'light', adpf_headroom: '100', adpf_crit_tids: '4', adpf_work_tids: '6',
  games: '148'
};
const MOCK_GAMES = ['com.miHoYo.Yuanshen', 'com.miHoYo.hkrpg', 'com.tencent.tmgp.sgame',
  'com.kurogame.mingchao', 'com.hypergryph.arknights', 'com.mojang.minecraftpe'];
const MOCK_RULES = `*  RenderThread|UnityGfx|RHIThread|rhi.thread|VulkanThread  prime
*  GameThread|UnityMain|main  prime
*  AudioTrack|AudioOut_\\d|AAudio|oboe  low
*  Loading|AsyncLoading|TaskGraphThread|FileIO  perf
*  Network|Socket|NetThread  low`;

let TRANSPORT = '';        // 'exec' | 'http' | 'demo'
let KSU_HTTP = false;      // KSU WebView 通过授权令牌升级到 127.0.0.1:7891 高速通道
let initialStatusTxt = ''; // probe() 期间已顺带拉回的首屏状态，避免重复请求
let hasLoadedOnce = false;
let consecutiveFails = 0;
let refreshInFlight = false;
let lastProbeReason = '';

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
  return cmd === 'status' || cmd === 'doctor' || cmd === 'adpf' || cmd === 'charge'
    || cmd === 'labels' || cmd === 'apps' || cmd === 'pkg list' || cmd === 'version' || cmd.startsWith('log');
}
function shellQuote(value) {
  return "'" + String(value).replace(/'/g, "'\"'\"'") + "'";
}
function ctlCommand(cmd) {
  const parts = String(cmd).trim().split(/\s+/).filter(Boolean);
  const first = parts[0] || '';
  // start/stop/restart 需走 ctl.sh -> service.sh；其余命令直调 feather 二进制，省去一层 sh 进程
  if (first === 'start' || first === 'stop' || first === 'restart') {
    return ['sh', CTL, ...parts].map(shellQuote).join(' ');
  }
  return [BIN, ...parts].map(shellQuote).join(' ');
}
function ksuExecOnce(command, variant = 3, timeoutMs = 8000) {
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
    // Native KernelSU accepts the global callback NAME, not a function object.
    window[name] = (errno, stdout, stderr) => finish(Number(errno) === 0
      ? (typeof stdout === 'string' ? stdout : '')
      : 'err=exec_failed\n' + (stderr || 'shell exit ' + errno));
    try {
      if (variant === 2) window.ksu.exec(command, name);
      else window.ksu.exec(command, '{}', name);
    } catch (e) { finish(null); }
  });
}

// 官方 KernelSU v2 ksu.io().FileInputStream()（零 shell fork 毫秒级读取 webui.token）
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
  // Never retry a timed-out command: a mutation may already have taken effect.
  return ksuExecOnce(ctlCommand(cmd));
}

/* ------------------------------------------------------------------ 通道 2 */
// action.sh supplies #token=<64 hex>; fragments are never sent to the HTTP server.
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
  // v2.0：除静态页面与版本号外，所有接口都要求令牌（前台应用、日志属于隐私）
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
  if (cmd === 'charge') return '/charge';
  if (cmd === 'apply')  return '/apply';
  if (cmd === 'restore') return '/restore';
  if (cmd === 'restore-sched') return '/restore-sched';
  if (cmd === 'pkg list') return '/games';
  if (cmd === 'apps') return '/apps';
  if (cmd === 'labels') return '/labels';
  if (cmd.startsWith('app ')) return '/app?' + cmd.slice(4).split(/\s+/)
      .map((v, i) => (i === 0 ? 'op=' : i === 1 ? 'p=' : i === 2 ? 'm=' : i === 3 ? 'a=' : i === 4 ? 'b=' : i === 5 ? 'c=' : 'd=') + q(v))
      .join('&');
  if (cmd.startsWith('log')) return '/log?n=' + (cmd.split(/\s+/)[1] || 60);
  if (cmd.startsWith('pkg add ')) return '/games/add?p=' + q(cmd.slice(8).trim());
  if (cmd.startsWith('pkg del ')) return '/games/del?p=' + q(cmd.slice(8).trim());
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
    // apps/doctor/log 在真机上要跑 pm/dumpsys，1.6s 会超时（qemu 下更慢）
    const slow = m.startsWith('/apps') || m.startsWith('/doctor') || m.startsWith('/log');
    const r = await httpGet(m, slow ? 8000 : 1600);
    // 仅对只读查询在高速端口暂不可用时透明回退 exec，写操作绝不重复执行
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

// 合并单次 root shell：一次取回 webui.token + feather status（退出重进遇瞬时竞态自动重试 1 次）
async function bootstrapKsuExec() {
  const cmd = `t=$(cat ${shellQuote(TOKEN_FILE)} 2>/dev/null); printf '${BOOT_MARK}%s\\n' "$t"; ${shellQuote(BIN)} 'status'`;
  for (let attempt = 0; attempt < 2; attempt++) {
    const raw = await ksuExecOnce(cmd, 3, attempt === 0 ? 4500 : 6000);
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

function probe() {
  if (probePromise) return probePromise;   // 并发调用共享同一次探测
  probePromise = (async () => {
    lastProbeReason = '';
    KSU_HTTP = false;

    // 1. 浏览器通过 action.sh（带 #token=...）直连 daemon 托管页面：直接同源 /status 一步到位
    if (location.protocol === 'http:' && isValidToken(WEB_TOKEN)) {
      const s0 = await httpGetOn('', '/status', 1600);
      if (isValidStatus(s0)) {
        HTTP_BASE = '';
        TRANSPORT = 'http';
        initialStatusTxt = s0;
        return TRANSPORT;
      }
    }

    // 2. 官方 KSU v2 ksu.io() 免 shell 极速路径：零进程创建读取令牌，直接走 2ms 回环 HTTP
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
        // 令牌失效或 7891 端口不可达时清掉旧令牌，回退单次合并 exec
        if (h0 && /^err=(unauthorized|http_403)/m.test(h0)) WEB_TOKEN = '';
      }

      // 3. 通用 KSU / SukiSU / APatch：1 次合并 exec 直接拿到首屏 status + token，随后异步升级高速 HTTP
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

    // 4. 仅在持有合法 WEB_TOKEN 时才允许切入本机端口 HTTP，严禁拿免鉴权 /version 误判！
    if (isValidToken(WEB_TOKEN)) {
      const h = await httpGetOn(HTTP_BASE, '/status', 1600);
      if (isValidStatus(h)) {
        TRANSPORT = 'http';
        KSU_HTTP = hasKsuExec();
        initialStatusTxt = h;
        return TRANSPORT;
      }
    } else if (!hasKsuExec()) {
      // 浏览器无令牌打开 127.0.0.1:7891 时给出明确指引，绝不伪造空状态界面
      const v = await httpGetOn(location.protocol === 'http:' ? '' : HTTP_BASE, '/version', 1200);
      if (v && /v\d/.test(v)) {
        lastProbeReason = '已检测到守护进程，但缺少 WebUI 授权令牌。请点击模块「操作」按钮打开带令牌的入口。';
      }
    }

    TRANSPORT = DEMO ? 'demo' : '';
    if (!TRANSPORT) probePromise = null;   // 探测失败不锁死，允许后续自动/手动重连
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
const fmtMHz = (khz) => {
  const n = parseInt(khz, 10);
  if (!n) return '—';
  return n >= 1000000 ? (n / 1000000).toFixed(2) + 'G' : Math.round(n / 1000) + 'M';
};
const PROFILE_CN = { daily: '均衡', battery: '省电', game: '游戏', perf: '满速', sleep: '熄屏',
  camera: '相机', custom: '自定义', sched_off: '调度暂停', off: '已停用', stopped: '已停止', starting: '启动中' };
const TRANSPORT_CN = { exec: '内核接口', http: '本机端口', 'ksu-http': '内核直连', demo: '演示', '': '未连接' };
function transportLabel() {
  if (TRANSPORT === 'http' && KSU_HTTP) return TRANSPORT_CN['ksu-http'];
  return TRANSPORT_CN[TRANSPORT] || TRANSPORT || '未连接';
}

let state = {};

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
  el.style.setProperty('--attr-min', String(min));
  el.style.setProperty('--attr-max', String(max));
  el.style.setProperty('--control-value', String(val));
  const pct = max > min ? Math.max(0, Math.min(100, (val - min) / (max - min) * 100)) : 0;
  el.style.setProperty('--p', pct.toFixed(1) + '%');
}
$('#themeBtn').addEventListener('click', () => {
  const cur = document.documentElement.getAttribute('data-theme') || 'auto';
  applyTheme(cur === 'auto' ? 'light' : cur === 'light' ? 'dark' : 'auto');
  toast(cur === 'auto' ? '浅色' : cur === 'light' ? '深色' : '跟随系统');
});

function toast(msg) {
  if (hasKsuExec() && window.ksu && window.ksu.toast) { window.ksu.toast(msg); return; }
  const el = document.createElement('div');
  el.textContent = msg;
  el.style.cssText = 'position:fixed;left:50%;bottom:100px;transform:translateX(-50%);' +
    'background:rgba(28,28,30,.92);color:#fff;padding:9px 16px;border-radius:12px;' +
    'font-size:13px;z-index:99;pointer-events:none;transition:opacity .3s';
  document.body.appendChild(el);
  setTimeout(() => { el.style.opacity = '0'; }, 1400);
  setTimeout(() => el.remove(), 1800);
}

/* ---------------------------------------------------------------- 状态刷新 */
function showBlocker(on, msg) {
  const b = $('#blocker');
  if (!b) return;
  b.classList.toggle('hidden', !on);
  if (on) {
    $('#blockerMsg').textContent = msg || '未检测到可用的命令通道。';
    $('#statusline').textContent = '连接失败';
  }
}

async function refresh() {
  if (refreshInFlight) return;
  refreshInFlight = true;
  try {
    if (TRANSPORT === 'demo') { state = { ...MOCK_STATE }; hasLoadedOnce = true; render(); return; }
    if (!TRANSPORT) {
      const t = await probe();
      if (!t) {
        showBlocker(true, lastProbeReason || 'WebUI 拿不到执行通道：管理器的 shell 接口未授权或守护进程未启动。');
        return;
      }
      showBlocker(false);
    }

    // 优先消费 probe() 期间已拉回的首屏状态，避免二次请求
    let txt = '';
    if (initialStatusTxt) {
      txt = initialStatusTxt;
      initialStatusTxt = '';
    } else {
      txt = await api('status');
    }

    // 仅在持有合法令牌且回传有效状态时才允许切到 HTTP，严禁把 err=missing_token 渲染成空界面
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
      // 页面已有正常画面时容忍偶发 1~2 次瞬时丢包/切换抖动，保留原画面并待下次自愈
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

    consecutiveFails = 0;
    hasLoadedOnce = true;
    showBlocker(false);
    state = parseKV(txt);
    render();
  } finally {
    refreshInFlight = false;
  }
}

function render() {
  const p = state.profile || state.mode || 'daily';
  const disabled = state.cfg_enable === '0' || p === 'off';
  const schedPaused = !disabled && p === 'sched_off';
  const needResume = disabled || schedPaused;
  const hero = $('#hero');
  if (hero && hero.dataset) hero.dataset.scene = disabled ? 'off' : p;
  $('#profileName').textContent = PROFILE_CN[p] || p;

  const running = (state.runner || 'running') === 'running';
  const pill = $('#runPill');
  pill.classList.toggle('off', !running || needResume);
  pill.classList.toggle('actionable', needResume);
  pill.querySelector('span').textContent = !running
    ? '已停止'
    : (disabled ? '已停用 · 恢复' : (schedPaused ? '调度暂停 · 恢复' : '运行中'));
  const rchip = $('#resumeChip');
  if (rchip) {
    rchip.classList.toggle('hidden', !(running && needResume));
    rchip.textContent = schedPaused ? '调度已暂停（充电保留中）· 点此恢复调度' : '模块已停用 · 点此一键恢复启用';
  }
  if ($('#restartTitle')) $('#restartTitle').textContent = disabled ? '恢复启用并重启' : (schedPaused ? '恢复调度并重启' : '重启守护进程');
  if ($('#restartSub')) $('#restartSub').textContent = disabled
    ? '模块当前已停用，点击立即恢复启用并重启守护进程'
    : (schedPaused ? '仅暂停了调度（充电保留中），点击恢复调度或重启守护进程' : '改动异常或已停用时可一键恢复启用');

  // 机型/系统版本一律来自系统属性（marketname → model → device），不再硬编码「OnePlus 15」
  const model = state.market || state.model || state.device || '未知机型';
  const andr = state.android || '';
  $('#subtitle').textContent = `${model}${andr ? ' · Android ' + andr : ''}` +
    (state.hmbird === '1' ? ' · 风驰内核' : '');
  $('#subtitle').title = [state.market, state.model, state.device, state.platform]
    .filter(Boolean).join(' / ');
  const sl = $('#statusline');
  if (sl) sl.textContent = `${PROFILE_CN[p] || p} · ${transportLabel()}`;

  $('#capPerf').textContent  = fmtMHz(state.cap_perf);
  $('#capPrime').textContent = fmtMHz(state.cap_prime);
  const gp = state.gov_prime || '—', gf = state.gov_perf || '';
  $('#govText').textContent = (!gf || gp === gf) ? gp : `${gf}/${gp}`;

  $('#mBattery').textContent = state.battery ? state.battery + '%' : '—';
  $('#mTemp').textContent    = state.temp ? state.temp + '°C' : '—';
  const fg = state.fg || '';
  // 完整包名，不再截断（手机上一行放不下就换行，见 .metric b 的样式）
  $('#mFg').textContent = (fg && labelsMap[fg]) ? labelsMap[fg] : (fg || '—');
  const fgEl = document.getElementById('mFg');
  if (fgEl) { fgEl.title = fg; fgEl.classList.toggle('long', fg.length > 14); }
  const fgSub = document.getElementById('mFgSub');
  if (fgSub) fgSub.textContent = fg && labelsMap[fg] ? fg : '前台应用';

  $('#stRunner').textContent = running ? '运行中' : '已停止';
  $('#stRunner').classList.toggle('on', running);
  const hm = state.hmbird === '1';
  $('#stHm').textContent = hm ? (state.hmbird_live === '1' ? '已接管' : '已就绪') : '未检测到';
  $('#stHm').classList.toggle('on', hm);
  const bk = parseInt(state.boost_killed || '0', 10);
  const bp = parseInt(state.boost_probed || '0', 10);
  const bm = parseInt(state.boost_mode || '0', 10);
  const bsrc = bm === 1 ? 'WALT' : bm === 2 ? 'oplus_touch' : bm === 3 ? 'legacy' : '';
  $('#stBoost').textContent = state.cfg_kill_boost !== '1' ? '保留厂商' : (bk > 0 ? bk + ' 项' : (bp > 0 ? '节点不可写' : '无节点'));
  if (bk > 0) $('#stBoost').title = `来源 ${bsrc}，候选存在 ${bp} 个`;
  $('#stBoost').classList.toggle('on', bk > 0);
  const tc = $('#stTransport');
  if (tc) {
    tc.textContent = transportLabel();
    tc.classList.toggle('on', !!TRANSPORT && TRANSPORT !== 'demo');
  }

  const map = {
    adpf_enable: state.cfg_adpf_enable,
    auto_game: state.cfg_auto_game, thread_opt: state.cfg_thread_opt,
    screen_off_saver: state.cfg_screen_off, kill_boost: state.cfg_kill_boost,
    launch_boost: state.cfg_launch_boost, io_tune: state.cfg_io,
    touch_aware: state.cfg_touch_aware, charge_ctrl: state.cfg_charge_ctrl,
    cvchg_enable: state.cfg_cvchg_enable, cvchg_kmod_enable: state.cfg_cvchg_kmod_enable
  };
  $$('.switch input').forEach((el) => {
    const k = el.dataset.key;
    if (k in map && map[k] !== undefined) el.checked = map[k] === '1';
  });

  // ADPF 主调度闭环实时状态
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
    adpfEl.textContent = !en ? '已关闭' : (act ? `${jk} · ${state.adpf_mode || 'daily'}` : '待命/让渡');
    adpfEl.classList.toggle('on', en && act);
    const summary = !en
      ? '已回退传统全局频率上限模式'
      : (act
        ? `uclamp.min ${umin} · worker≤${wmax} · 热裕量 ${hr}% · 线程 ${ct}关/${wt}工`
        : '当前场景（熄屏/官方游戏）自动让渡，零干预');
    if ($('#stAdpfSub')) $('#stAdpfSub').textContent = summary;
    if ($('#adpfSub')) $('#adpfSub').textContent = summary;
  }

  // 多协议恒压与闭环温控状态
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
    cvEl.textContent = CV_PHASE_CN[ph] || ph;
    cvEl.classList.toggle('on', ph === 'engaged' || ph === 'cv_only');
    const thTgt = parseInt(state.cfg_cvchg_thermal_target || '450', 10);
    const cvSlider = $('#cvThermal');
    if (cvSlider && document.activeElement !== cvSlider) {
      cvSlider.value = thTgt;
      syncSliderTrack(cvSlider);
    }
    if ($('#cvThVal')) $('#cvThVal').textContent = (thTgt / 10).toFixed(1) + '℃';
    const kmodOn = state.cvchg_kmod === '1';
    const kmodEn = state.cfg_cvchg_kmod_enable === '1';
    const nodesOk = state.cvchg_nodes_ok !== '0';
    const kmodErr = (state.cvchg_kmod_err || '').trim();
    if ($('#cvKmodSub')) {
      if (kmodOn) {
        $('#cvKmodSub').textContent = `cvchg.ko 已就绪 · 钩子 ${state.cvchg_hooks || '0000'} (阶/满/温/PDO)${en ? '' : ' · 闭环未开，钩子待命'}`;
      } else if (!kmodEn) {
        $('#cvKmodSub').textContent = '内核协同已关闭（纯用户态模式，PPS 上限 ≤4480mV）';
      } else if (!nodesOk) {
        $('#cvKmodSub').textContent = '当前固件缺少一加充电节点，未加载';
      } else if (kmodErr) {
        $('#cvKmodSub').textContent = `cvchg.ko 加载失败（已退纯用户态）：${kmodErr}`;
      } else {
        $('#cvKmodSub').textContent = 'cvchg.ko 未加载（等待探测或已退纯用户态）';
      }
    }
    const subParts = [];
    if (!en) {
      subParts.push('默认关闭，不干预厂商充电');
    } else {
      if (state.cvchg_proto) subParts.push(state.cvchg_proto);
      const tgt = parseInt(state.cvchg_target_ma || '0', 10);
      const ceil = parseInt(state.cvchg_ceiling_ma || '0', 10);
      const sp = parseInt(state.cvchg_setpoint_mv || '0', 10);
      const fs = parseInt(state.cvchg_failsafe_mv || '0', 10);
      const pred = parseInt(state.cvchg_th_pred || '0', 10);
      if (tgt > 0) subParts.push(`目标 ${tgt}mA`);
      if (ceil > 0) subParts.push(`温控上限 ${ceil}mA`);
      if (sp > 0) subParts.push(`CV ${sp}mV / FS ${fs}mV`);
      if (pred > 0) subParts.push(`预测 ${(pred / 10).toFixed(1)}℃`);
    }
    if ($('#cvSub')) $('#cvSub').textContent = subParts.join(' · ') || '—';
  }

  // 充电状态：暂停 / 限流百分比 / 未接管
  const chgEl = $('#chgState');
  if (chgEl) {
    const suspended = state.chg_suspend === '1';
    const pct = parseInt(state.chg_last_pct || '-1', 10);
    const soc = parseInt(state.battery || '0', 10);
    const temp = parseInt(state.temp || '0', 10);
    if (state.cfg_charge_ctrl !== '1') {
      chgEl.textContent = '已关闭';
      chgEl.classList.remove('on');
      $('#chgSub').textContent = '不干预厂商充电曲线';
    } else if (suspended) {
      chgEl.textContent = '已暂停';
      chgEl.classList.add('on');
      $('#chgSub').textContent = `${soc}% · ${temp}℃ 超过安全线，已暂停`;
    } else if (pct >= 0 && pct < 100) {
      chgEl.textContent = pct + '%';
      chgEl.classList.add('on');
      $('#chgSub').textContent = `${soc}% · ${temp}℃ 降档中（${pct}%）`;
    } else {
      chgEl.textContent = '全功率';
      chgEl.classList.remove('on');
      $('#chgSub').textContent = soc < 67 ? `${soc}% · 拐点前不干预` : `${soc}% · ${temp}℃`;
    }
    // 实测功率：双电芯必须 ×串联数，否则显示只有真实的一半。
    // 必须按充电状态分支——放电时 current_now 也是非零，直接算会把放电功率当成充电功率。
    const watt = parseInt(state.chg_w || '0', 10);
    const peak = parseInt(state.chg_peak || '0', 10);
    const cells = Math.max(1, parseInt(state.cells || '1', 10) || 1);
    const mvRaw = parseInt(state.chg_mv || '0', 10);
    const mv = mvRaw > 20000 ? mvRaw / 1000 : mvRaw;
    const maRaw = Math.abs(parseInt(state.chg_ma || '0', 10));
    const ma = maRaw > 20000 ? maRaw / 1000 : maRaw;
    const stStr = (state.chg_status || '').trim();
    // 优先用 daemon 写的 charging 布尔；老版本 state 没有这个键时退回状态字符串
    const charging = state.charging === undefined
      ? /^Charging$/i.test(stStr)
      : state.charging === '1';
    const full = /^Full$/i.test(stStr);
    const pwEl = $('#chgPower');
    const pwSub = $('#chgPowerSub');
    if (pwEl) {
      if (!charging) {
        pwEl.textContent = full ? '已充满' : '未充电';
        pwEl.classList.remove('on');
        const off = [];
        if (mv > 0) off.push(`${(mv / 1000).toFixed(2)}V×${cells}S`);
        if (ma > 0) off.push(`放电 ${(ma / 1000).toFixed(2)}A`);
        if (pwSub) pwSub.textContent = off.length ? off.join(' · ') : '—';
      } else {
        pwEl.textContent = watt > 0 ? (watt / 10).toFixed(1) + 'W' : '读取中';
        pwEl.classList.toggle('on', watt > 0);
        const parts = [];
        if (mv > 0) parts.push(`${(mv / 1000).toFixed(2)}V×${cells}S`);
        if (ma > 0) parts.push(`${(ma / 1000).toFixed(2)}A`);
        if (peak > 0) parts.push(`峰值 ${(peak / 10).toFixed(1)}W`);
        const peakOff = parseInt(state.chg_peak_off || '0', 10);
        if (peakOff > 0) parts.push(`息屏峰值 ${(peakOff / 10).toFixed(1)}W`);
        const kind = state.chg_node || '-';
        if (kind === 'v2-current-now') parts.push('息屏限流节点');
        else if (kind === 'none') parts.push('本机内核未开放限流节点');
        if (pwSub) pwSub.textContent = parts.length ? parts.join(' · ') : '—';
      }
    }
  }

  const gm = state.cfg_game_mode || 'official';
  $$('#gameModeSeg button').forEach((b) => b.classList.toggle('on', b.dataset.gm === gm));

  const mode = state.cfg_mode || 'auto';
  $$('#modeSeg button').forEach((b) => b.classList.toggle('on', b.dataset.mode === mode));

  const iv = parseInt(state.cfg_intensity || state.intensity || '50', 10);
  const slider = $('#intensity');
  if (document.activeElement !== slider) slider.value = iv;
  $('#intVal').textContent = slider.value;
  syncSliderTrack(slider);
  renderSceneTable(parseInt(slider.value, 10), p);
}

/* 场景空闲上限表：与 daemon 侧 policy::spec() 同一套公式（触控/启动期间日常档不限） */
const SCENE_BASE = [
  { key: 'sleep',   name: '熄屏', perf: 60,  prime: 50 },
  { key: 'battery', name: '省电', perf: 50,  prime: 45 },
  { key: 'daily',   name: '日常（空闲）', perf: 72,  prime: 62 },
  { key: 'game',    name: '游戏', perf: 100, prime: 100 }
];
function scenePct(base, intensity) {
  const d = Math.trunc((50 - intensity) * 2 / 5);
  return Math.max(15, Math.min(100, base + d));
}
function renderSceneTable(intensity, curProfile) {
  const box = $('#sceneRows');
  if (!box) return;
  box.textContent = '';
  SCENE_BASE.forEach((s) => {
    const fixed = s.key === 'game';
    const pf = fixed ? '满频' : scenePct(s.perf, intensity) + '%';
    const pr = fixed ? '满频' : scenePct(s.prime, intensity) + '%';
    const row = dom('div', curProfile === s.key ? 'tr cur' : 'tr');
    row.appendChild(dom('span', '', s.name));
    row.appendChild(dom('span', '', pf));
    row.appendChild(dom('span', '', pr));
    box.appendChild(row);
  });
}

/* ------------------------------------------------------------------- 开关 */
$$('.switch input').forEach((el) => {
  el.addEventListener('change', async () => {
    const key = el.dataset.key;
    const val = el.checked ? '1' : '0';
    if (!await mutate(`set ${key} ${val}`)) { el.checked = !el.checked; return; }
    toast(el.checked ? '已开启' : '已关闭');
    setTimeout(refresh, 600);
  });
});

/* ------------------------------------------------------- 游戏档策略分段 ---- */
$$('#gameModeSeg button').forEach((b) => {
  b.addEventListener('click', async () => {
    $$('#gameModeSeg button').forEach((x) => x.classList.remove('on'));
    b.classList.add('on');
    const gm = b.dataset.gm;
    if (!await mutate(`set game_mode ${gm}`)) { await refresh(); return; }
    toast(gm === 'official' ? '已交给系统' : gm === 'adpf' ? 'ADPF 闭环接管' : gm === 'light' ? '轻量模式' : '激进模式');
    setTimeout(refresh, 500);
  });
});

/* --------------------------------------------------------------- 场景分段 */
$$('#modeSeg button').forEach((b) => {
  b.addEventListener('click', async () => {
    $$('#modeSeg button').forEach((x) => x.classList.remove('on'));
    b.classList.add('on');
    const m = b.dataset.mode;
    if (!await mutate(`mode ${m}`)) { await refresh(); return; }
    toast('场景：' + (PROFILE_CN[m] || m));
    setTimeout(refresh, 500);
  });
});

/* ----------------------------------------------------------------- 强度条 */
const intEl = $('#intensity');
intEl.addEventListener('input', () => {
  $('#intVal').textContent = intEl.value;
  syncSliderTrack(intEl);
  renderSceneTable(parseInt(intEl.value, 10), state.profile || 'daily');
});
intEl.addEventListener('change', async () => {
  if (!await mutate(`set intensity ${intEl.value}`)) { await refresh(); return; }
  toast('省电强度 ' + intEl.value);
  setTimeout(refresh, 500);
});

const cvThEl = $('#cvThermal');
if (cvThEl) {
  syncSliderTrack(cvThEl);
  cvThEl.addEventListener('input', () => {
    syncSliderTrack(cvThEl);
    if ($('#cvThVal')) $('#cvThVal').textContent = (parseInt(cvThEl.value, 10) / 10).toFixed(1) + '℃';
  });
  cvThEl.addEventListener('change', async () => {
    if (!await mutate(`set cvchg_thermal_target ${cvThEl.value}`)) { await refresh(); return; }
    toast('温控目标 ' + (parseInt(cvThEl.value, 10) / 10).toFixed(1) + '℃');
    setTimeout(refresh, 500);
  });
}

/* ----------------------------------------------------------------- 标签页 */
function showTab(name) {
  const btn = $$('.tabbtn').find((b) => b.dataset.tab === name);
  if (!btn) return;
  $$('.tabbtn').forEach((x) => x.classList.remove('on'));
  btn.classList.add('on');
  $$('.tab').forEach((t) => t.classList.add('hidden'));
  const p = $('#tab-' + name);
  if (p) p.classList.remove('hidden');
  if (name === 'apps') kickApps();
}

/* 游戏页依赖通道，早期打开时先等探测完成 */
async function kickApps() {
  if (!TRANSPORT && !DEMO) {
    const t = await probe();
    if (!t) { $('#appCount').textContent = '通道未连接'; return; }
  }
  await loadApps();
}
$$('.tabbtn').forEach((b) => {
  b.addEventListener('click', () => {
    showTab(b.dataset.tab);
    window.scrollTo({ top: 0, behavior: 'smooth' });
  });
});

/* --------------------------------------------------------------------- 游戏 */
let gamesCache = [];
let pickMode = false;

function renderRules(text) {
  const box = $('#rulesView');
  if (!box) return;
  const rows = (text || '').split('\n')
    .map((l) => l.replace(/#.*$/, '').trim())
    .filter(Boolean)
    .map((l) => l.split(/\s+/))
    .filter((a) => a.length >= 3)
    .map((a) => ({ re: a[1], tgt: a[2] }));
  box.textContent = '';
  if (!rows.length) {
    box.appendChild(dom('div', 'empty', '（空）'));
    return;
  }
  rows.forEach((r) => {
    const hot = (r.tgt === 'prime' || r.tgt === 'prime1');
    const row = dom('div', 'rule-row');
    row.appendChild(dom('code', '', r.re));
    row.appendChild(dom('span', hot ? 'tag t-game' : 'tag', r.tgt));
    box.appendChild(row);
  });
}

async function readRules() {
  if (TRANSPORT === 'http' && isValidToken(WEB_TOKEN)) {
    const r = await httpGet('/rules');
    if (r !== null && !/^err=/m.test(r)) return r;
  }
  if (hasKsuExec()) {
    const r = await ksuExecOnce('cat ' + shellQuote('/data/adb/feather/rules.conf'));
    return (r && !/^err=/m.test(r)) ? r : '';
  }
  return '';
}

/* ------------------------------------------------------------ 应用管理 ---- */
let appListCache = [];        // [{pkg, mode, game, label}]
let appFilterKey = 'all';
let sheetPkg = null;
const MODE_CN = { follow: '跟随场景', game: '游戏', battery: '省电', daily: '日常', perf: '满血', custom: '自定义' };

/* --------------------------------------------------------------------------
 * KSU / APatch 管理器自带的两个能力（kernel: manager WebViewInterface + WebViewHelper）：
 *   ksu.listPackages('user')                → JSON 包名数组
 *   ksu.getPackagesInfo(JSON.stringify([]))  → [{packageName, appLabel, isSystem, uid, ...}]
 *   ksu://icon/<包名>                        → 管理器渲染好的 512px PNG（自适应图标也对）
 * 新 API 在 ksu.pm() 上（KernelSU 2.x），旧 API 直接在 ksu 上；两个都试。
 *
 * 这比自己从 APK 里抠图靠谱得多：名字是系统的 appLabel，图标是系统渲染的成品。
 * 只有管理器 WebView 里才有 window.ksu；用浏览器直连 127.0.0.1:7891（Magisk 等）
 * 时没有它，仍然回落到 daemon 的抠图接口。
 * ------------------------------------------------------------------------ */
function ksuObj() {
  try {
    return (window.ksu && typeof window.ksu === 'object') ? window.ksu : null;
  } catch (e) { return null; }
}
function ksuPm() {
  try {
    const k = ksuObj();
    return (k && typeof k.pm === 'function') ? k.pm() : null;
  } catch (e) { return null; }
}
function parseJsonish(v) {
  if (v == null) return null;
  if (typeof v === 'object') return v;
  try { return JSON.parse(v); } catch (e) { return null; }
}
function nativeList(type) {
  const pm = ksuPm();
  if (pm && typeof pm.listPackages === 'function') {
    const r = parseJsonish(pm.listPackages(type));
    if (Array.isArray(r)) return r;
  }
  const k = ksuObj();
  if (k && typeof k.listPackages === 'function') {
    const r = parseJsonish(k.listPackages(type));
    if (Array.isArray(r)) return r;
  }
  return null;
}
function nativeInfo(pkgs) {
  if (!pkgs || !pkgs.length) return null;
  const arg = JSON.stringify(pkgs);
  const pm = ksuPm();
  if (pm && typeof pm.getPackagesInfo === 'function') {
    const r = parseJsonish(pm.getPackagesInfo(arg));
    if (Array.isArray(r)) return r;
  }
  const k = ksuObj();
  if (k && typeof k.getPackagesInfo === 'function') {
    const r = parseJsonish(k.getPackagesInfo(arg));
    if (Array.isArray(r)) return r;
  }
  return null;
}

// 图标地址：管理器里优先用 ksu://icon（系统渲染，PNG），否则走 daemon 的抠图缓存。
// v=4 是抠图算法版本：换算法时浏览器缓存也要失效。
const ICON_VER = 4;
function daemonIcon(pkg) {
  return `${HTTP_BASE}/icon?p=${encodeURIComponent(pkg)}&v=${ICON_VER}`;
}
function iconSrc(pkg) {
  return (ksuObj() && /^[A-Za-z0-9._-]+$/.test(pkg)) ? `ksu://icon/${pkg}` : daemonIcon(pkg);
}
// 一张图可能有两级来源：ksu://icon 失败 → daemon；再失败 → 首字母
function bindIconImg(img) {
  const hide = () => {
    img.style.display = 'none';
    if (img.parentNode) img.parentNode.classList.add('ph');
  };
  const loadDaemon = async () => {
    const url = img.getAttribute('data-fb');
    img.removeAttribute('data-fb');
    if (!url || !WEB_TOKEN) { hide(); return; }
    const ac = new AbortController();
    const timer = setTimeout(() => ac.abort(), 8000);
    try {
      const response = await fetch(url, { headers: { 'X-Feather-Token': WEB_TOKEN }, signal: ac.signal });
      if (!response.ok || !(response.headers.get('Content-Type') || '').startsWith('image/')) { hide(); return; }
      const blob = await response.blob();
      if (!img.isConnected) return;
      const objectUrl = URL.createObjectURL(blob);
      const release = () => URL.revokeObjectURL(objectUrl);
      img.addEventListener('load', release, { once: true });
      img.addEventListener('error', release, { once: true });
      img.src = objectUrl;
    } catch (e) { hide(); }
    finally { clearTimeout(timer); }
  };
  img.addEventListener('error', () => {
    if (img.hasAttribute('data-fb')) loadDaemon();
    else hide();
  });
  if (!img.hasAttribute('src')) loadDaemon();
}

let labelsMap = {};
async function loadLabels() {
  if (TRANSPORT === 'demo') {
    labelsMap = { 'com.tencent.mm': '微信', 'com.tencent.tmgp.sgame': '王者荣耀' };
    return;
  }
  const r = await api('labels');
  labelsMap = {};
  (r && !/^err=/m.test(r) ? r : '').split('\n').forEach((line) => {
    const i = line.indexOf('=');
    if (i > 0) labelsMap[line.slice(0, i)] = line.slice(i + 1);
  });
}

const DEMO_APPS = [
  { pkg: 'com.tencent.tmgp.sgame', mode: 'game', game: true },
  { pkg: 'com.tencent.mm', mode: 'battery', game: false },
  { pkg: 'com.netease.cloudmusic', mode: 'custom', game: false },
  { pkg: 'com.bilibili.app.in', mode: 'follow', game: false },
  { pkg: 'com.taobao.taobao', mode: 'follow', game: false },
];

async function loadApps() {
  if (TRANSPORT === 'demo') {
    appListCache = DEMO_APPS.slice();
  } else {
    // daemon 给出的应用列表带策略（mode/game）与 labels.conf 的名字；
    // 管理器原生 API 给出权威的包名集合与系统 appLabel。两边合并。
    const [r, npkgs] = await Promise.all([api('apps'), Promise.resolve(nativeList('user'))]);
    if (r === null || /^err=/m.test(r)) return operationFailed(r);
    const parsed = (r || '').split('\n').map((x) => x.trim()).filter(Boolean).map((line) => {
      const [pkg, mode, game, label] = line.split('|');
      return {
        pkg, mode: !mode || mode === '-' ? 'follow' : mode,
        game: game === '1', label: label || '',
      };
    });
    const byPkg = new Map(parsed.map((a) => [a.pkg, a]));
    const nativeMap = new Map();
    if (npkgs && npkgs.length) {
      const infos = nativeInfo(npkgs) || [];
      infos.forEach((it) => {
        if (it && it.packageName) nativeMap.set(it.packageName, it);
      });
      // 原生列表里 daemon 没扫到的（新装应用、没有启动图标的应用）也补进来，
      // 否则它们在“应用管理”里根本没法单独指定策略。
      npkgs.forEach((p) => {
        if (p && !byPkg.has(p)) {
          byPkg.set(p, { pkg: p, mode: 'follow', game: false, label: '' });
        }
      });
    }
    appListCache = Array.from(byPkg.values()).map((a) => {
      const it = nativeMap.get(a.pkg);
      return {
        ...a,
        // 名字优先级：系统 appLabel（ColorOS 上本身就是中文）> labels.conf > 包名末段。
        // labels.conf 只在拿不到 appLabel（浏览器直连 / 老管理器）时兜底。
        label: (it && it.appLabel) || a.label || '',
      };
    });
    appListCache.sort((x, y) => (x.label || x.pkg).localeCompare(y.label || y.pkg, 'zh-Hans-CN'));
  }
  renderRules(await readRules());
  renderApps();
  return true;
}

function renderApps() {
  const kw = ($('#appSearch').value || '').toLowerCase();
  let list = appListCache.filter((a) => !kw
    || a.pkg.toLowerCase().includes(kw)
    || (a.label && a.label.toLowerCase().includes(kw)));
  if (appFilterKey === 'set') list = list.filter((a) => a.mode !== 'follow');
  if (appFilterKey === 'game') list = list.filter((a) => a.game || a.mode === 'game');

  const configured = appListCache.filter((a) => a.mode !== 'follow' || a.game).length;
  $('#appCount').textContent = `${configured} 个已配置 / 共 ${appListCache.length} 个应用`;

  const box = $('#appList');
  box.textContent = '';
  if (!list.length) {
    box.appendChild(dom('div', 'empty', '没有匹配的应用'));
    return;
  }
  list.forEach((a) => {
    const modeText = a.mode === 'follow' ? (a.game ? '游戏名单' : '跟随场景') : (MODE_CN[a.mode] || a.mode);
    const title = a.label || a.pkg.split('.').pop();
    const initial = (a.label || a.pkg.replace(/^com\.|^cn\.|^net\./, '')).charAt(0).toUpperCase();
    const src = iconSrc(a.pkg);

    const btn = dom('button', 'row btn-row');
    btn.dataset.pkg = a.pkg;

    const wrap = dom('span', 'ico-wrap');
    const img = dom('img', 'ico');
    img.setAttribute('loading', 'lazy');
    img.setAttribute('decoding', 'async');
    img.setAttribute('width', '38');
    img.setAttribute('height', '38');
    img.setAttribute('alt', '');
    // ksu://icon 拿不到（系统应用不在管理器列表里）时，再退到 daemon 抠图
    if (src.startsWith('ksu://')) {
      img.setAttribute('src', src);
      img.setAttribute('data-fb', daemonIcon(a.pkg));
    } else {
      img.setAttribute('data-fb', src);
    }
    wrap.appendChild(img);
    wrap.appendChild(dom('i', 'ph-l', initial));
    btn.appendChild(wrap);

    const main = dom('div', 'row-main');
    main.appendChild(dom('span', 'row-title', title));
    main.appendChild(dom('span', 'row-sub', `${a.pkg} · ${modeText}`));
    btn.appendChild(main);

    const chip = dom('span', a.mode === 'follow' ? 'chip' : 'chip on',
      a.mode === 'follow' ? '—' : (MODE_CN[a.mode] || a.mode));
    btn.appendChild(chip);

    btn.addEventListener('click', () => openSheet(a.pkg));
    box.appendChild(btn);
    bindIconImg(img);
  });
}

// ---- 底部弹层
function openSheet(pkg) {
  sheetPkg = pkg;
  const rec = appListCache.find((a) => a.pkg === pkg) || { pkg, mode: 'follow' };
  $('#sheetPkg').textContent = pkg;
  setSheetMode(rec.mode === 'follow' && rec.game ? 'game' : rec.mode);
  $('#appSheet').classList.remove('hidden');
}

function setSheetMode(mode) {
  const btns = $('#sheetMode').querySelectorAll('button');
  btns.forEach((b) => b.classList.toggle('on', b.dataset.m === mode));
  $('#sheetMode').dataset.cur = mode;
  $('#sheetCustom').classList.toggle('hidden', mode !== 'custom');
}

async function saveApp(pkg, mode, perf, prime, floor, threads) {
  if (mode === 'follow') return mutate(`app del ${pkg}`);
  return mutate(`app set ${pkg} ${mode} ${perf} ${prime} ${floor} ${threads ? 1 : 0}`);
}

$('#appSearch').addEventListener('input', renderApps);
$('#appFilter').addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (!b) return;
  appFilterKey = b.dataset.f;
  $('#appFilter').querySelectorAll('button').forEach((x) => x.classList.toggle('on', x === b));
  renderApps();
});
$('#appRefresh').addEventListener('click', async () => {
  $('#appRefresh').textContent = '刷新中';
  const loaded = await loadApps();
  $('#appRefresh').textContent = '刷新';
  if (loaded) toast('已刷新');
});

$('#sheetMode').addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (b) setSheetMode(b.dataset.m);
});

['sPerf', 'sPrime', 'sFloor'].forEach((id) => {
  const el = document.getElementById(id);
  syncSliderTrack(el);
  el.addEventListener('input', () => {
    syncSliderTrack(el);
    document.getElementById(id === 'sPerf' ? 'vPerf' : id === 'sPrime' ? 'vPrime' : 'vFloor').textContent = el.value + '%';
  });
});

$('#sheetClose').addEventListener('click', async () => {
  const mode = $('#sheetMode').dataset.cur || 'follow';
  if (!await saveApp(sheetPkg, mode,
    +$('#sPerf').value, +$('#sPrime').value, +$('#sFloor').value, $('#sThreads').checked)) return;
  const rec = appListCache.find((a) => a.pkg === sheetPkg);
  if (rec) rec.mode = mode;
  $('#appSheet').classList.add('hidden');
  renderApps();
  toast(mode === 'follow' ? '已恢复跟随场景' : '已保存');
});

$('#sheetReset').addEventListener('click', async () => {
  if (!await saveApp(sheetPkg, 'follow', 100, 100, 0, 1)) return;
  const rec = appListCache.find((a) => a.pkg === sheetPkg);
  if (rec) rec.mode = 'follow';
  $('#appSheet').classList.add('hidden');
  renderApps();
  toast('已恢复跟随场景');
});

$('#appSheet').addEventListener('click', (e) => {
  if (e.target.id === 'appSheet') $('#appSheet').classList.add('hidden');
});

/* -------------------------------------------------------------------- 设置 */
async function showOutput(title, txt) {
  const box = $('#outputBox');
  box.hidden = false;
  $('#output').textContent = `# ${title}\n` + txt;
  box.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
}

$('#btnAdpf')?.addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('adpf');
  showOutput('ADPF 闭环遥测', r || '（通道不可用）');
});

$('#btnDoctor').addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('doctor');
  showOutput('环境诊断', r || '（通道不可用）');
});

$('#btnLog').addEventListener('click', async () => {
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

$('#btnRestart').addEventListener('click', async () => {
  if (!hasKsuExec()) {
    // 纯浏览器端口模式下若只是被 restore / restore-sched 停用或暂停，直接恢复 enable=1 即可
    if (state.cfg_enable === '0' || state.profile === 'off' || state.profile === 'sched_off') {
      await resumeEnabled();
      return;
    }
    toast('纯浏览器端口模式下不支持重启，请用命令行');
    return;
  }
  const r = await execApi('restart');
  if (r === null || /^err=/m.test(r)) { operationFailed(r); return; }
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

function openRestoreSheet() {
  const sheet = $('#restoreSheet');
  if (!sheet) return false;
  const msgEl = $('#restoreSheetMsg');
  if (msgEl) {
    if (state.cvchg_phase === 'failsafe') {
      msgEl.textContent = '当前正处于电芯过压 FAILSAFE 锁存保护！若选择全部停用，模块将释放调流与内核钩子，但强制保留 CHG_DISABLE=1 直至拔线或电芯回落至安全电压，绝不裸奔。';
    } else {
      const w10 = parseInt(state.chg_w || '0', 10);
      const proto = state.cvchg_proto && state.cvchg_proto !== '-' ? state.cvchg_proto + ' ' : '';
      const pwr = w10 > 0 ? `${(w10 / 10).toFixed(1)}W` : '充电中';
      msgEl.textContent = `检测到当前处于快充受控会话（${proto}${pwr}）。推荐仅还原调度与频率参数以保持充电稳定；若全部停用，将先平滑交还电流/电压给原厂再归零钩子，cvchg.ko 延后至拔线后卸载。`;
    }
  }
  sheet.classList.remove('hidden');
  return true;
}

$('#btnRestore').addEventListener('click', async () => {
  if (isChargingControlActive() && openRestoreSheet()) return;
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

$('#btnRestoreCancel')?.addEventListener('click', () => {
  $('#restoreSheet')?.classList.add('hidden');
});

$('#restoreSheet')?.addEventListener('click', (e) => {
  if (e.target.id === 'restoreSheet') $('#restoreSheet').classList.add('hidden');
});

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

  // 首屏优先渲染状态（单次探测即带回首屏数据），应用名称映射放后台异步加载不阻塞首屏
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

