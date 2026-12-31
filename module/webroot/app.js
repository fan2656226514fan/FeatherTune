/* ============================================================================
   羽量调校 · ColorOS 17 Living Flow WebUI 逻辑  (v5.0.1 · 零网络端口纯原生版)
   ---------------------------------------------------------------------------
   通道策略：
     - 纯原生 KernelSU / SukiSU / APatch `ksu.exec()` -> `feather` -> 本地 0600 UNIX Socket
     - 彻底移除 TCP/HTTP 网络监听端口与令牌，CSP 锁定 `connect-src 'none'`
   性能优化：
     - DOM 差量更新（setText/setWidth/setSegIdx），3s 轮询 0 无效回流
     - 长列表分片渲染（scheduler.yield 回退）+ content-visibility: auto
     - Markdown 日志表格纯 DOM 可视化渲染，全程零 innerHTML（严格防 DOM XSS）
   ========================================================================== */
'use strict';

const MODID = 'feather_tune';
const CTL   = `/data/adb/modules/${MODID}/bin/ctl.sh`;
const BIN   = `/data/adb/modules/${MODID}/bin/feather`;
const DEMO  = new URLSearchParams(location.search).get('mock') === '1';

const MOCK_STATE = {
  mode: 'auto', profile: 'daily', screen: '1', fg: 'com.tencent.mm', game: '0',
  battery: '76', temp: '36', batt_status: 'Discharging', cap_perf: '2496000', cap_prime: '2668800',
  max_perf: '3628800', max_prime: '4608000', gov_perf: 'schedutil',
  gov_prime: 'schedutil', hmbird: '1', hmbird_live: '0',
  intensity: '50', interactive: '0', no_hard_clamp: '1',
  runner: 'running', market: 'OnePlus 15', model: 'PLK110', android: '17', sdk: '37',
  cfg_enable: '1', cfg_mode: 'auto', cfg_intensity: '50', cfg_auto_game: '1',
  cfg_screen_off: '1', cfg_touch_aware: '1', cfg_launch_boost: '1', cfg_game_mode: 'official',
  cfg_hub_dynamic: '1', cfg_hub_starve_guard: '1',
  hub_tier: 'T1_LIGHT', hub_reason: 'fg_light_activity', hub_fg_load: '18', hub_crit_load: '12',
  hub_heavy: '0', hub_starve_rate: '0', hub_guard: '0', hub_guard_hits: '0',
  cfg_scx_enable: '1', cfg_scx_compaction: '1', cfg_scx_prime_bias: '50', cfg_scx_preempt: '1', cfg_scx_thermal_guard: '1',
  scx_active: '1', scx_engine: 'scx_feather', scx_reason: 'active',
  scx_kernel: '1', scx_btf: '1', scx_loader: '1', scx_headroom: '96',
  scx_local: '18420', scx_global: '3120', scx_crit: '4210', scx_prime: '640', scx_bg: '1890', scx_preempt: '128', scx_starve: '2', scx_cpuperf: '940',
  cfg_core_alloc: '0', cfg_core_alloc_game_yield: '1',
  core_alloc_mode: 'off', core_alloc_top: '0-7', core_alloc_fg: '0-5', core_alloc_bg: '0-3', core_alloc_sbg: '0-3',
  core_alloc_pkg: '', core_alloc_pkg_cpus: '', core_alloc_apps: '1', core_alloc_parked: '0x0',
  games: '328'
};
const MOCK_CA_RULES = `@top-app=0-7
@foreground=0-5
@background=0-3
@system-background=0-3
com.ss.android.ugc.aweme=0-5`;

let TRANSPORT = '';        // 'exec' | 'demo'
let initialStatusTxt = '';
let hasLoadedOnce = false;
let consecutiveFails = 0;
let refreshInFlight = false;
let refreshQueued = false;
let mutateGen = 0;
let lastProbeReason = '';
let lastLogRaw = '';
let logShowRaw = false;
const sliderDragging = { intensity: false, scxPrimeBias: false };

/* ------------------------------------------------------------------ 通道 */
let execCallbackCounter = 0;
function hasKsuExec() {
  return !!(window.ksu && typeof window.ksu.exec === 'function');
}
function isValidStatus(txt) {
  return typeof txt === 'string'
    && txt.length > 0
    && !/^err=/m.test(txt)
    && /^(?:runner|profile|mode)=/m.test(txt);
}
function isReadOnlyCmd(cmd) {
  return cmd === 'status' || cmd === 'doctor' || cmd === 'hub' || cmd === 'scx'
    || cmd === 'corealloc' || cmd === 'corealloc status' || cmd === 'corealloc rules' || cmd.startsWith('corealloc app ')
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

async function execApi(cmd) {
  return ksuExecOnce(ctlCommand(cmd));
}

/* ------------------------------------------------------------------ 统一  */
async function api(cmd) {
  if (TRANSPORT === 'demo') return null;
  if (TRANSPORT === 'exec') return execApi(cmd);
  return null;
}

function operationFailed(result) {
  const reason = '操作失败：' + ((result || '原生命令通道不可用，请确认管理器已授权 WebUI 高级 API').trim());
  toast(reason);
  showOutput('操作失败', reason);
  return false;
}
async function mutate(cmd) {
  mutateGen++;
  const result = await api(cmd);
  if (result === null || !result || /^err=/m.test(result)) return operationFailed(result);
  return true;
}

let probePromise = null;
async function bootstrapKsuExec() {
  for (let attempt = 0; attempt < 2; attempt++) {
    const raw = await ksuExecOnce(ctlCommand('status'), attempt === 0 ? 4500 : 6000);
    const trimmed = typeof raw === 'string' ? raw.trim() : '';
    if (isValidStatus(trimmed)) return trimmed;
    if (raw && /^err=exec_failed/m.test(raw)) {
      lastProbeReason = '管理器拒绝了 WebUI shell 调用（请到 设置 → 超级用户 允许 WebUI 高级 API）。';
      return '';
    }
    if (attempt === 0) await new Promise((r) => setTimeout(r, 250));
  }
  return '';
}

function probe() {
  if (probePromise) return probePromise;
  probePromise = (async () => {
    lastProbeReason = '';

    if (hasKsuExec()) {
      const stTxt = await bootstrapKsuExec();
      if (stTxt) {
        initialStatusTxt = stTxt;
        TRANSPORT = 'exec';
        return TRANSPORT;
      }
    } else if (!DEMO) {
      lastProbeReason = '未检测到 KernelSU / SukiSU / APatch WebUI 接口；网络端口通道已移除，请在管理器 WebUI 中打开或使用命令行 ctl.sh。';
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
const TRANSPORT_CN = { exec: '内核接口', demo: '演示', '': '未连接' };
function transportLabel() {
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
      consecutiveFails++;
      if (hasLoadedOnce && consecutiveFails < 3) return;
      probePromise = null;
      TRANSPORT = '';
      const errMsg = '命令已发出但未获得有效状态。请确认模块守护进程已运行，且在管理器「设置 → 超级用户」允许 WebUI 调用 shell。';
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

  // 守护状态与中枢三胶囊
  const rEl = $('#stRunner');
  if (rEl) { setText(rEl, running ? '运行中' : '已停止'); rEl.classList.toggle('ok', running); }
  const hEl = $('#stHubTier');
  const tierName = state.hub_tier || 'T2_BALANCED';
  if (hEl) {
    setText(hEl, tierName);
    hEl.classList.toggle('on', tierName === 'T2_BALANCED' || tierName === 'T3_BURST');
  }
  const tc = $('#stTransport');
  if (tc) {
    setText(tc, transportLabel());
    tc.classList.toggle('on', !!TRANSPORT && TRANSPORT !== 'demo');
  }

  // 全部开关同步
  const map = {
    hub_dynamic: state.cfg_hub_dynamic,
    hub_starve_guard: state.cfg_hub_starve_guard,
    scx_enable: state.cfg_scx_enable,
    scx_compaction: state.cfg_scx_compaction,
    scx_preempt: state.cfg_scx_preempt,
    scx_thermal_guard: state.cfg_scx_thermal_guard,
    auto_game: state.cfg_auto_game,
    screen_off_saver: state.cfg_screen_off,
    launch_boost: state.cfg_launch_boost,
    touch_aware: state.cfg_touch_aware,
    core_alloc: state.cfg_core_alloc,
    core_alloc_game_yield: state.cfg_core_alloc_game_yield
  };
  $$('.cos-switch input').forEach((el) => {
    const k = el.dataset.key;
    if (k in map && map[k] !== undefined) {
      const v = map[k] === '1';
      if (el.checked !== v) el.checked = v;
    }
  });

  // 调度中枢实时遥测文案
  const fgL = state.hub_fg_load || '0', crL = state.hub_crit_load || '0', sr = state.hub_starve_rate || '0';
  setText($('#hubSub'), state.cfg_hub_dynamic === '0'
    ? '静态按场景分档（动态负载感知已关闭）'
    : `当前 ${tierName}（${state.hub_reason || 'active'}）· 前台 ${fgL}% · 关键线程 ${crL}% · 零硬限频`);
  setText($('#hubGuardSub'), state.cfg_hub_starve_guard === '0'
    ? '流畅度饥饿守卫已关闭'
    : `饥饿速率 ${sr}/s · 累计保护 ${state.hub_guard_hits || '0'} 次${state.hub_guard === '1' ? ' · 保护生效中' : ''}`);

  // Scene 风格 CPU 核心分配实时状态与 8 核可视化分组矩阵
  const caSub = $('#caSub');
  if (caSub) {
    const caEn = state.cfg_core_alloc === '1';
    const caMode = state.core_alloc_mode || (caEn ? 'groups' : 'off');
    const caPkg = state.core_alloc_pkg || '';
    const caPkgCpus = state.core_alloc_pkg_cpus || '';
    const caApps = parseInt(state.core_alloc_apps || '0', 10);
    setText(caSub, !caEn
      ? '默认关闭；按分组与单应用整进程分配物理核（零线程规则，原生兼容 sched_ext，退出自动还原）'
      : caMode === 'yield_hmbird'
        ? `当前游戏 official 档已自动让渡一加风驰（零冲突 · 单应用规则 ${caApps} 条）`
        : caMode === 'app' && caPkg
          ? `单应用隔离 · ${caPkg} → ${caPkgCpus}（全局 4 组已生效）`
          : `全局 4 组生效中 · top:${state.core_alloc_top || '-'} fg:${state.core_alloc_fg || '-'} bg:${state.core_alloc_bg || '-'}（单应用 ${caApps} 条）`);
  }
  renderSceneCoreGroups();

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
  auto:    '零硬限频架构：中枢根据前台负载、触控与 BPF 反馈动态切换 SM8850 四档软甜点。',
  daily:   '锁定日常：动态在 T0_ECO..T3_BURST 间平滑切换，触控与饥饿 0ms 瞬时提档。',
  battery: '锁定省电：常驻低频甜点段并收紧后台 uclamp，兼顾基础流畅与续航。',
  game:    '锁定游戏：默认让渡一加风驰引擎，也可切 SCX 低时延游戏档。',
  perf:    '锁定满速：中枢常驻 T3_BURST 软目标全放开。'
};
const GAME_MODE_DESC = {
  official: '默认「风驰让渡」：进游戏自动卸载 scx_feather 并还原 walt，完整交还一加风驰引擎，零冲突。',
  scx:      '「SCX 接管」：由 scx_feather 游戏低时延档接管（1.5ms 关键片 + 双超大核分流 + 后台强隔离）。'
};

let lastSceneKey = '';
function renderSceneTable(iv, curProfile, gameMode) {
  const gm = gameMode || state.cfg_game_mode || 'official';
  const key = `${iv}|${curProfile}|${gm}|${state.hub_tier || ''}`;
  if (key === lastSceneKey) return;
  lastSceneKey = key;
  const shift = (v) => Math.max(32, Math.min(100, v + Math.trunc((50 - iv) * 7 / 25)));
  const rows = [
    ['T0_ECO',      'T0 极省电甜点', `性能 ${shift(48)}% (~1.44G) / 超大 ${shift(35)}% (~1.50G)`],
    ['T1_LIGHT',    'T1 轻载浏览甜点', `性能 ${shift(60)}% (~2.11G) / 超大 ${shift(48)}% (~2.23G)`],
    ['T2_BALANCED', 'T2 黄金均衡甜点', `性能 ${shift(69)}% (~2.50G) · 交互 100% / 超大 79% (3.65G 避悬崖)`],
    ['T3_BURST',    'T3 突发/饥饿自愈', gm === 'scx' ? '双簇 100% 软释放（含 SCX 游戏与冷启动）' : '双簇 100% 软释放（游戏 official 让渡风驰）']
  ];
  const host = $('#sceneRows');
  if (!host) return;
  const frag = document.createDocumentFragment();
  rows.forEach(([k, name, desc]) => {
    const row = dom('div', 'srow' + ((state.hub_tier || '') === k ? ' cur' : ''));
    row.appendChild(dom('span', 'sn', name));
    row.appendChild(dom('span', 'sv', desc));
    frag.appendChild(row);
  });
  replaceDom(host, frag);
}

/* ------------------------------------------- Scene 风格 8 核可视化选择器 */
function parseCpuMask(spec) {
  const s = String(spec || '').trim();
  if (!s || s === '-') return 0;
  let m = 0;
  s.split(',').forEach((part) => {
    const p = part.trim();
    if (!p) return;
    const dash = p.indexOf('-');
    if (dash > 0) {
      const a = parseInt(p.slice(0, dash), 10), b = parseInt(p.slice(dash + 1), 10);
      if (!Number.isNaN(a) && !Number.isNaN(b)) {
        for (let c = Math.max(0, a); c <= Math.min(7, b); c++) m |= (1 << c);
      }
    } else {
      const c = parseInt(p, 10);
      if (!Number.isNaN(c) && c >= 0 && c <= 7) m |= (1 << c);
    }
  });
  return m;
}
function maskToCpuList(mask) {
  const out = [];
  let i = 0;
  while (i < 8) {
    if ((mask & (1 << i)) === 0) { i++; continue; }
    const start = i;
    while (i + 1 < 8 && (mask & (1 << (i + 1))) !== 0) i++;
    out.push(start === i ? String(start) : `${start}-${i}`);
    i++;
  }
  return out.join(',');
}

const SCENE_GROUPS = [
  ['top-app', '前台应用 (top-app)', 'core_alloc_top'],
  ['foreground', '前台服务 (foreground)', 'core_alloc_fg'],
  ['background', '后台任务 (background)', 'core_alloc_bg'],
  ['system-background', '系统后台 (system-bg)', 'core_alloc_sbg']
];
let lastCoreGroupKey = '';
function renderSceneCoreGroups() {
  const box = $('#coreGroupsBox');
  if (!box) return;
  const sig = SCENE_GROUPS.map(([, , sk]) => state[sk] || '-').join('|');
  if (sig === lastCoreGroupKey) return;
  lastCoreGroupKey = sig;
  const frag = document.createDocumentFragment();
  SCENE_GROUPS.forEach(([gkey, label, sk]) => {
    const curSpec = state[sk] || '-';
    const mask = parseCpuMask(curSpec);
    const row = dom('div', 'core-group-row');
    const head = dom('div', 'core-group-head');
    head.appendChild(dom('span', '', label));
    head.appendChild(dom('code', '', curSpec === '-' ? '默认' : curSpec));
    row.appendChild(head);
    const grid = dom('div', 'core-grid');
    for (let c = 0; c < 8; c++) {
      const on = mask ? ((mask & (1 << c)) !== 0) : false;
      const btn = dom('button', 'core-btn' + (c >= 6 ? ' prime' : '') + (on ? ' on' : ''), 'C' + c);
      btn.type = 'button';
      btn.dataset.group = gkey;
      btn.dataset.cpu = String(c);
      btn.addEventListener('click', async () => {
        const curM = parseCpuMask(state[sk] || '') || 0xff;
        const nextM = curM ^ (1 << c);
        if (nextM === 0) { toast('每组至少保留 1 颗核心'); return; }
        const list = maskToCpuList(nextM);
        if (!await mutate(`corealloc group ${gkey} ${list}`)) return;
        state[sk] = list;
        lastCoreGroupKey = '';
        renderSceneCoreGroups();
        toast(`${gkey} → ${list}`);
        setTimeout(refresh, 400);
      });
      grid.appendChild(btn);
    }
    row.appendChild(grid);
    frag.appendChild(row);
  });
  replaceDom(box, frag);
}

$('#scenePresetBar')?.addEventListener('click', async (e) => {
  const b = e.target.closest('button');
  if (!b || !b.dataset.caPreset) return;
  const id = b.dataset.caPreset;
  if (!await mutate(`corealloc preset ${id}`)) return;
  lastCoreGroupKey = '';
  toast('已套用方案：' + b.textContent);
  setTimeout(refresh, 400);
});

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
  if (name === 'apps' && !appsLoaded) { loadApps(); loadCoreAllocRules(); }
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
const PKG_RE = /^[A-Za-z0-9_]+(?:\.[A-Za-z0-9_]+)+$/;
function appIcon(pkg) {
  if (!PKG_RE.test(pkg)) return '';
  if (hasKsuIcon()) return `ksu://icon/${pkg}`;
  return '';
}

function bindIconImg(img) {
  img.addEventListener('error', () => {
    img.style.display = 'none';
    if (img.parentNode) img.parentNode.classList.add('ph');
  });
  if (!img.getAttribute('src') && img.parentNode) {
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
    const tagCls = lhs.startsWith('@') ? 'tag t-auto' : 'tag';
    row.appendChild(dom('span', tagCls, rhs || '—'));
    if (!lhs.startsWith('@')) {
      const del = dom('button', 'ca-del-btn', '清除');
      del.type = 'button';
      del.addEventListener('click', async () => {
        if (!await mutate(`corealloc set ${lhs} clear`)) return;
        toast('已清除应用核心分配');
        loadCoreAllocRules();
        setTimeout(refresh, 400);
      });
      row.appendChild(del);
    }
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

// ---- 应用策略底部弹层（按真实 apprule & Scene 8 核核心分配回填，未改不落盘）
let sheetCoreMask = 0; // 0 表示跟随全局，非 0 表示选中的物理核心掩码 (bit0..7)

function setSheetSliders(perf, prime) {
  const sp = $('#sPerf'), sm = $('#sPrime');
  if (sp) { sp.value = String(perf); syncSliderTrack(sp); }
  if (sm) { sm.value = String(prime); syncSliderTrack(sm); }
  setText($('#vPerf'), perf + '%');
  setText($('#vPrime'), prime + '%');
}
function renderSheetCorePicker(mask) {
  sheetCoreMask = mask & 0xff;
  const list = sheetCoreMask ? maskToCpuList(sheetCoreMask) : '';
  setText($('#sheetCoreHint'), list ? `独立分配：${list}` : '跟随全局');
  const grid = $('#sheetCoreGrid');
  if (grid) {
    const frag = document.createDocumentFragment();
    for (let c = 0; c < 8; c++) {
      const on = (sheetCoreMask & (1 << c)) !== 0;
      const btn = dom('button', 'core-btn' + (c >= 6 ? ' prime' : '') + (on ? ' on' : ''), 'C' + c);
      btn.type = 'button';
      btn.dataset.cpu = String(c);
      btn.addEventListener('click', () => {
        const base = sheetCoreMask || 0xff;
        const next = base ^ (1 << c);
        if (next === 0) { toast('至少保留 1 颗核心，或点「跟随全局」'); return; }
        renderSheetCorePicker(next);
      });
      frag.appendChild(btn);
    }
    replaceDom(grid, frag);
  }
  $$('#sheetCoreQuick button').forEach((b) => {
    const q = b.dataset.caQuick;
    const on = (q === 'clear' && sheetCoreMask === 0) || (q !== 'clear' && list === q);
    b.classList.toggle('on', on);
  });
}
function readSheetSnapshot() {
  return {
    mode: ($('#sheetMode')?.dataset?.cur) || 'follow',
    perf: +($('#sPerf')?.value || 100),
    prime: +($('#sPrime')?.value || 100),
    coreMask: sheetCoreMask
  };
}
function openSheet(pkg) {
  sheetPkg = pkg;
  const reqSeq = ++sheetReqSeq;
  const rec = appListCache.find((a) => a.pkg === pkg) || { pkg, mode: 'follow', game: false };
  setText($('#sheetPkg'), pkg + (rec.game && rec.mode === 'follow' ? ' · 游戏名单' : ''));
  const initMode = rec.mode || 'follow';
  setSheetMode(initMode);
  setSheetSliders(100, 100);
  renderSheetCorePicker(0);
  sheetInitial = { mode: initMode, perf: 100, prime: 100, coreMask: 0 };
  $('#appSheet')?.classList.remove('hidden');

  if (TRANSPORT !== 'demo' && initMode !== 'follow') {
    api(`apprule ${pkg}`).then((raw) => {
      if (reqSeq !== sheetReqSeq || sheetPkg !== pkg || !raw || /^err=/m.test(raw)) return;
      const kv = parseKV(raw);
      if (kv.found !== '1') return;
      const m = kv.mode || initMode;
      const perf = Math.max(32, Math.min(100, parseInt(kv.perf || '100', 10) || 100));
      const prime = Math.max(32, Math.min(100, parseInt(kv.prime || '100', 10) || 100));
      setSheetMode(m);
      setSheetSliders(perf, prime);
      sheetInitial = { ...sheetInitial, mode: m, perf, prime };
    }).catch(() => {});
  }
  if (TRANSPORT !== 'demo') {
    api(`corealloc app ${pkg}`).then((raw) => {
      if (reqSeq !== sheetReqSeq || sheetPkg !== pkg || !raw || /^err=/m.test(raw)) return;
      const kv = parseKV(raw);
      const cm = kv.found === '1' ? parseCpuMask(kv.cpus || '') : 0;
      renderSheetCorePicker(cm);
      if (sheetInitial) sheetInitial = { ...sheetInitial, coreMask: cm };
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
async function saveApp(pkg, mode, perf, prime) {
  if (mode === 'follow') return mutate(`app del ${pkg}`);
  return mutate(`app set ${pkg} ${mode} ${perf} ${prime}`);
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
$('#sheetCoreQuick')?.addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (!b || !b.dataset.caQuick) return;
  const q = b.dataset.caQuick;
  renderSheetCorePicker(q === 'clear' ? 0 : parseCpuMask(q));
});
['sPerf', 'sPrime'].forEach((id) => {
  const el = document.getElementById(id);
  if (!el) return;
  syncSliderTrack(el);
  el.addEventListener('input', () => {
    syncSliderTrack(el);
    setText(document.getElementById(id === 'sPerf' ? 'vPerf' : 'vPrime'), el.value + '%');
  });
});
$('#sheetCancel')?.addEventListener('click', () => {
  $('#appSheet')?.classList.add('hidden');
});
$('#sheetClose')?.addEventListener('click', async () => {
  const cur = readSheetSnapshot();
  const appSame = sheetInitial
    && cur.mode === sheetInitial.mode
    && (cur.mode !== 'custom' || (cur.perf === sheetInitial.perf && cur.prime === sheetInitial.prime));
  const caSame = !sheetInitial || cur.coreMask === sheetInitial.coreMask;
  if (appSame && caSame) {
    $('#appSheet')?.classList.add('hidden');
    return;
  }
  if (!appSame) {
    if (!await saveApp(sheetPkg, cur.mode, cur.perf, cur.prime)) return;
    const rec = appListCache.find((a) => a.pkg === sheetPkg);
    if (rec) rec.mode = cur.mode;
  }
  if (!caSame) {
    const spec = cur.coreMask ? maskToCpuList(cur.coreMask) : 'clear';
    if (!await mutate(`corealloc set ${sheetPkg} ${spec}`)) return;
    loadCoreAllocRules();
  }
  $('#appSheet')?.classList.add('hidden');
  renderApps();
  toast((cur.mode === 'follow' && !cur.coreMask) ? '已恢复跟随场景' : '已保存');
});
$('#sheetReset')?.addEventListener('click', async () => {
  if (!await saveApp(sheetPkg, 'follow', 100, 100)) return;
  if (sheetInitial && sheetInitial.coreMask) {
    await mutate(`corealloc set ${sheetPkg} clear`);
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
function showOutput(title, txt) {
  const box = $('#outputBox');
  if (!box) return;
  box.hidden = false;
  const bar = $('#outputBar');
  const vis = $('#logVisual');
  const pre = $('#output');
  if (bar) bar.hidden = true;
  if (vis) { vis.hidden = true; vis.textContent = ''; }
  if (pre) { pre.hidden = false; setText(pre, `# ${title}\n` + txt); }
  box.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
}

function splitMdRow(line) {
  // 按未转义的 `|` 分割标准 GFM 表格行，并还原 `\|` -> `|`
  const inner = line.trim().replace(/^\|/, '').replace(/\|$/, '');
  const cells = [];
  let cur = '';
  for (let i = 0; i < inner.length; i++) {
    if (inner[i] === '\\' && i + 1 < inner.length && inner[i + 1] === '|') {
      cur += '|';
      i++;
    } else if (inner[i] === '|') {
      cells.push(cur.trim());
      cur = '';
    } else {
      cur += inner[i];
    }
  }
  cells.push(cur.trim());
  return cells;
}

function stripBackticks(s) {
  return String(s || '').replace(/`/g, '').trim();
}

function levelClass(lvlText) {
  const u = String(lvlText || '').toUpperCase();
  if (u.includes('ERR')) return 'err';
  if (u.includes('WARN')) return 'warn';
  if (u.includes('SCX')) return 'scx';
  if (u.includes('CORE')) return 'core';
  if (u.includes('SCENE')) return 'scene';
  if (u.includes('SAFE')) return 'safe';
  return 'info';
}

function renderMarkdownLog(mdText) {
  const box = $('#outputBox');
  const bar = $('#outputBar');
  const vis = $('#logVisual');
  const pre = $('#output');
  if (!box || !vis || !pre) return;
  lastLogRaw = String(mdText || '');
  box.hidden = false;
  if (bar) bar.hidden = false;
  setText($('#outputTitle'), '运行日志 · /data/adb/feather/feather.md');
  const rawBtn = $('#btnLogRaw');
  if (rawBtn) {
    rawBtn.classList.toggle('on', logShowRaw);
    setText(rawBtn, logShowRaw ? '可视化视图' : '原始 Markdown');
  }
  if (logShowRaw) {
    vis.hidden = true;
    pre.hidden = false;
    setText(pre, lastLogRaw || '(空)');
    box.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
    return;
  }

  const frag = document.createDocumentFragment();
  let rowCount = 0;
  lastLogRaw.split('\n').forEach((raw) => {
    const l = raw.trim();
    if (!l || l.startsWith('# ') || l.startsWith('| 时间') || l.startsWith('| :---')) return;
    if (l.startsWith('## ')) {
      frag.appendChild(dom('div', 'md-log-session', stripBackticks(l.slice(3))));
      return;
    }
    if (l.startsWith('> ')) {
      frag.appendChild(dom('div', 'md-log-quote', stripBackticks(l.slice(2).replace(/\*\*/g, ''))));
      return;
    }
    if (l.startsWith('|')) {
      const cells = splitMdRow(l);
      if (cells.length >= 4) {
        rowCount++;
        const row = dom('div', 'md-log-row');
        row.appendChild(dom('span', 'md-ts', stripBackticks(cells[0])));
        const lvl = stripBackticks(cells[1]);
        row.appendChild(dom('span', 'md-lvl ' + levelClass(lvl), lvl));
        row.appendChild(dom('span', 'md-mod', stripBackticks(cells[2])));
        row.appendChild(dom('div', 'md-msg', cells.slice(3).join(' | ')));
        frag.appendChild(row);
      }
    }
  });
  if (rowCount === 0) {
    vis.hidden = true;
    pre.hidden = false;
    setText(pre, lastLogRaw || '（暂无运行日志）');
  } else {
    replaceDom(vis, frag);
    vis.hidden = false;
    pre.hidden = true;
  }
  box.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
}

$('#btnLogRaw')?.addEventListener('click', () => {
  logShowRaw = !logShowRaw;
  renderMarkdownLog(lastLogRaw);
});

$('#btnHub')?.addEventListener('click', async () => {
  showOutput('读取中…', '…');
  const r = await api('hub');
  showOutput('调度中枢遥测 (Hub)', r || '（通道不可用）');
});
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
  logShowRaw = false;
  renderMarkdownLog(r || '（通道不可用）');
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
    toast('未检测到原生执行通道，请在终端运行 ctl.sh restart');
    return;
  }
  const r = await execApi('restart');
  if (r === null || /^err=/m.test(r)) { operationFailed(r); return; }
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
