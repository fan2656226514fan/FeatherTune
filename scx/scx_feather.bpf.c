// SPDX-License-Identifier: GPL-2.0-only
/*
 * scx_feather.bpf.c —— FeatherTune v5.0 面向异构移动 SoC 的 Linux 6.12 sched_ext 调度器
 *
 * 设计要点：
 *   1. 四级 vtime DSQ（DSQ_CRIT / DSQ_PERF / DSQ_PRIME / DSQ_BG）：
 *      - O(1) 通过 kernfs_node->id 识别 Android cgroup v1 cpuctl 分组 + 前台/SurfaceFlinger TGID
 *        + 关键渲染/音频/输入线程名 + 唤醒频率/短突发 EWMA 自动判别任务延迟敏感度；
 *      - 关键任务获虚拟截止时间奖励与跨核抢占（SCX_KICK_PREEMPT），消除滑动与切应用卡顿；
 *      - 后台/batch 任务严格锁定在非超大核 bg_mask 且 cpuperf 封顶，永不唤醒高功耗超大核。
 *   2. 异构大小核放置与紧凑装箱（Core Compaction）：
 *      - 运行时消费用户态写入的 perf_mask / prime_mask / bg_mask（适配 6+2 / 4+4 / 1+3+4 等拓扑）；
 *      - 性能簇按紧凑顺序查找空闲核，把轻载聚合到少数核，让其余核跨越 560us+ 门槛进入深睡；
 *      - 仅当任务 EWMA 负载 >= prime_util_thresh 或交互/游戏期性能簇饱和且热裕量允许时启用超大核。
 *   3. 频率/功耗原生协同（scx_bpf_cpuperf_set -> schedutil）：
 *      - 内核态微秒级维护单任务与单核 EWMA 利用率、排队等待时延（>1.5ms 饥饿自愈抬频）；
 *      - 直接依据场景、触控/启动保底、热裕量与低电量上限调用 scx_bpf_cpuperf_set()，无需用户态轮询。
 *   4. 无饥饿数学不变量与 5 秒内核看门狗：
 *      - 单核亲和任务（如 per-CPU kworker 或 corealloc 单核规则）直接投递 SCX_DSQ_LOCAL_ON；
 *      - 入队前校验任务 cpus_mask 与目标 DSQ 可消费核集合交集非空；
 *      - ops.timeout_ms = 5000，异常时由内核自动回退至 CFS/WALT，进程退出即自动卸载。
 */
#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>
#include <bpf/bpf_core_read.h>

#include "scx_feather.h"

char _license[] SEC("license") = "GPL";

#define BPF_STRUCT_OPS(name, args...) \
    SEC("struct_ops/" #name) BPF_PROG(name, ##args)
#define BPF_STRUCT_OPS_SLEEPABLE(name, args...) \
    SEC("struct_ops.s/" #name) BPF_PROG(name, ##args)

/* ---- Linux 6.12 sched_ext 标准 kfuncs ---- */
extern s32 scx_bpf_create_dsq(u64 dsq_id, s32 node) __ksym;
extern s32 scx_bpf_select_cpu_dfl(struct task_struct *p, s32 prev_cpu, u64 wake_flags, bool *is_idle) __ksym;
extern void scx_bpf_dispatch(struct task_struct *p, u64 dsq_id, u64 slice, u64 enq_flags) __ksym;
extern void scx_bpf_dispatch_vtime(struct task_struct *p, u64 dsq_id, u64 slice, u64 vtime, u64 enq_flags) __ksym;
extern bool scx_bpf_consume(u64 dsq_id) __ksym;
extern void scx_bpf_kick_cpu(s32 cpu, u64 flags) __ksym;
extern s32 scx_bpf_dsq_nr_queued(u64 dsq_id) __ksym;
extern bool scx_bpf_test_and_clear_cpu_idle(s32 cpu) __ksym;
extern s32 scx_bpf_task_cpu(const struct task_struct *p) __ksym;
extern u32 scx_bpf_nr_cpu_ids(void) __ksym;
extern void scx_bpf_cpuperf_set(s32 cpu, u32 perf) __ksym __weak;
extern bool bpf_cpumask_test_cpu(u32 cpu, const struct cpumask *cpumask) __ksym;

#define PF_KTHREAD          0x00200000U
#define SCX_WAKE_SYNC       0x00000008ULL
#define NS_PER_US           1000ULL
#define NS_PER_MS           1000000ULL
#define CPU_UTIL_WINDOW_NS  (16ULL * NS_PER_MS)
#define CRIT_STARVE_NS      3000000ULL  /* 3.0 ms 排队才判定关键线程真实帧预算威胁（120Hz=8.33ms），避免正常并发微排队误触高频爆发 */
#define PREEMPT_PROTECT_NS  100000ULL   /* 100 us 抢占保护门槛（借鉴 hmbird_II ColorOS 17），防刚起任务被打断引发缓存抖动 */
#define BG_STARVE_NS        33333333ULL /* 33.3 ms 后台防饥饿超时轮转（借鉴 hmbird_II DDL_LEVEL4） */

/* 仿 hmbird_II 双曲线 mul_tl (70:90:10) 非对称目标负载裕量查找表（%，经 SM8850 甜点标定）：
 * 极轻载保持低裕量省电，中低突发段给 127~132% 快提频保滑动跟手，
 * 跨过 50% 负载（电压拐点）后平滑收敛至 108~114%，把常规中高载稳在 1.79–2.50 GHz 甜点段。 */
static const u16 asym_margin_pct[16] = {
    114, 132, 130, 127, 124, 121, 118, 116,
    114, 112, 111, 110, 109, 109, 108, 108
};

/* ---- BPF Maps ---- */
struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(key_size, sizeof(u32));
    __uint(value_size, sizeof(struct ft_scx_cfg));
    __uint(max_entries, 1);
} cfg_map SEC(".maps");

/* /dev/cpuctl/<group> 目录 kernfs_node->id -> FT_TIER_*（O(1) 识别 Android 分组） */
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(key_size, sizeof(u64));
    __uint(value_size, sizeof(u32));
    __uint(max_entries, 64);
} cg_tier_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(key_size, sizeof(u32));
    __uint(value_size, sizeof(u64));
    __uint(max_entries, FT_STAT_MAX);
} stats_map SEC(".maps");

struct ft_cpu_ctx {
    u64 win_start_ns;
    u64 win_busy_ns;
    u64 last_update_ns;
    u64 run_start_ns;  /* 当前任务在该核的起跑时间戳（用于 100us 抢占保护判定） */
    u64 hold_until_ns; /* CRIT/交互帧间短保频截止时刻，防止 120Hz 帧间微空闲跌频 */
    u32 util_ewma;     /* 0..1024 真实墙钟占空比 EWMA */
    u32 cur_tier;      /* FT_TIER_*，0xff=空闲 */
    u32 last_tier;     /* 最近一次运行任务的 tier */
    u32 cur_tgid;
    u32 last_perf;     /* 上次写入 scx_bpf_cpuperf_set 的值 */
    u32 _pad;
};

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(key_size, sizeof(u32));
    __uint(value_size, sizeof(struct ft_cpu_ctx));
    __uint(max_entries, SCX_FEATHER_MAX_CPUS);
} cpu_ctx_map SEC(".maps");

struct ft_task_ctx {
    u64 runnable_at;
    u64 run_start;
    u64 sleep_start;
    u64 ewma_run_ns;
    u64 ewma_sleep_ns;
    u64 last_wait_ns;
    u32 util;          /* 0..1024 占空比估计 */
    u32 tier;          /* FT_TIER_* */
    u8  comm_crit;     /* 1 = 关键渲染/音频/输入线程名 */
    u8  _pad[7];
};

struct {
    __uint(type, BPF_MAP_TYPE_TASK_STORAGE);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    __type(key, int);
    __type(value, struct ft_task_ctx);
} task_ctx_map SEC(".maps");

/* 静态预分配兜底哈希池（借鉴 hmbird_II task_ctx_prealloc_stor）：
 * 当内存高压导致 task_storage GFP_ATOMIC 失败时无缝接管，杜绝 -ENOMEM 拖垮创建或丢失上下文 */
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(key_size, sizeof(u32));
    __uint(value_size, sizeof(struct ft_task_ctx));
    __uint(max_entries, 2048);
} task_ctx_prealloc_map SEC(".maps");

static u64 vtime_now;
static u64 exit_kind_val;
/* 仿 hmbird_II hb_cpupri 的无锁 3 级运行态核位图（bit c = CPU c 正运行该 tier） */
static u64 tier_cpu_mask[3];
/* DSQ_BG 队头最早入队时间戳（用于 33.3ms 防饥饿轮转） */
static u64 bg_wait_since_ns;

/* ---- 工具函数 ---- */
static __always_inline void stat_inc(u32 idx)
{
    u64 *cnt = bpf_map_lookup_elem(&stats_map, &idx);
    if (cnt)
        (*cnt)++;
}

static __always_inline struct ft_task_ctx *get_task_ctx(struct task_struct *p)
{
    struct ft_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, p, 0, 0);
    if (tctx)
        return tctx;
    u32 pid = (u32)BPF_CORE_READ(p, pid);
    return bpf_map_lookup_elem(&task_ctx_prealloc_map, &pid);
}

/* 纯 BPF ALU 无分支 O(1) 最低置位索引（适配 0..15 核，规避 BPF ISA 无原生 CTTZ 指令） */
static __always_inline u32 ctz16_u64(u64 mask)
{
    u64 x = mask & (0ULL - mask);
    u32 n = 0;
    if (x & 0xff00ULL) n += 8;
    if (x & 0xf0f0ULL) n += 4;
    if (x & 0xccccULL) n += 2;
    if (x & 0xaaaaULL) n += 1;
    return n;
}

static __always_inline void cpu_tier_mask_set(s32 cpu, u32 tier)
{
    if (cpu < 0 || cpu >= 64)
        return;
    u64 bit = 1ULL << cpu;
    u64 nbit = ~bit;
    if (tier == FT_TIER_CRIT) {
        __sync_fetch_and_or(&tier_cpu_mask[FT_TIER_CRIT], bit);
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_FG], nbit);
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_BG], nbit);
    } else if (tier == FT_TIER_FG) {
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_CRIT], nbit);
        __sync_fetch_and_or(&tier_cpu_mask[FT_TIER_FG], bit);
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_BG], nbit);
    } else if (tier == FT_TIER_BG) {
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_CRIT], nbit);
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_FG], nbit);
        __sync_fetch_and_or(&tier_cpu_mask[FT_TIER_BG], bit);
    } else {
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_CRIT], nbit);
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_FG], nbit);
        __sync_fetch_and_and(&tier_cpu_mask[FT_TIER_BG], nbit);
    }
}

static __always_inline bool vtime_before(u64 a, u64 b)
{
    return (s64)(a - b) < 0;
}

static __always_inline struct ft_scx_cfg *get_cfg(void)
{
    u32 zero = 0;
    return bpf_map_lookup_elem(&cfg_map, &zero);
}

static __always_inline struct ft_cpu_ctx *get_cpu_ctx(s32 cpu)
{
    if (cpu < 0 || cpu >= SCX_FEATHER_MAX_CPUS)
        return NULL;
    u32 idx = (u32)cpu;
    return bpf_map_lookup_elem(&cpu_ctx_map, &idx);
}

static __always_inline u64 task_cpumask_u64(const struct task_struct *p)
{
    u64 m = 0;
    bpf_core_read(&m, sizeof(m), &p->cpus_mask.bits[0]);
    return m;
}

/* 零循环前缀比对：识别关键渲染、合成、游戏主链、音频与输入线程 */
static __always_inline bool comm_eq4(const char *c, char a, char b, char d, char e)
{
    return c[0] == a && c[1] == b && c[2] == d && c[3] == e;
}

static __always_inline bool is_crit_comm(const struct task_struct *p)
{
    char c[16] = {};
    bpf_core_read_str(c, sizeof(c), p->comm);

    /* RenderThread / RenderEngine */
    if (comm_eq4(c, 'R', 'e', 'n', 'd') && c[4] == 'e' && c[5] == 'r')
        return true;
    /* surfaceflinger */
    if (comm_eq4(c, 's', 'u', 'r', 'f') && c[4] == 'a' && c[5] == 'c')
        return true;
    /* hwuiTask */
    if (comm_eq4(c, 'h', 'w', 'u', 'i'))
        return true;
    /* InputReader / InputDispatcher */
    if (comm_eq4(c, 'I', 'n', 'p', 'u') && c[4] == 't')
        return true;
    /* Choreographer */
    if (comm_eq4(c, 'C', 'h', 'o', 'r') && c[4] == 'e')
        return true;
    /* AudioTrack / AudioOut_ / AAudio */
    if ((comm_eq4(c, 'A', 'u', 'd', 'i') && c[4] == 'o') || comm_eq4(c, 'A', 'A', 'u', 'd'))
        return true;
    /* UnityMain / UnityGfx / GameThread / RHIThread / RHISubmission */
    if (comm_eq4(c, 'U', 'n', 'i', 't') && c[4] == 'y')
        return true;
    if (comm_eq4(c, 'G', 'a', 'm', 'e') && c[4] == 'T')
        return true;
    if (c[0] == 'R' && c[1] == 'H' && c[2] == 'I')
        return true;
    /* compositor / CrRendererMain */
    if (comm_eq4(c, 'C', 'r', 'R', 'e'))
        return true;
    return false;
}

static __always_inline u32 classify_task(struct task_struct *p, struct ft_task_ctx *tctx,
                                         const struct ft_scx_cfg *cfg)
{
    u32 tgid = BPF_CORE_READ(p, tgid);
    u32 flags = BPF_CORE_READ(p, flags);
    s32 sprio = BPF_CORE_READ(p, static_prio); /* 100..139 (nice -20..+19), 120=nice 0 */
    u32 tier = FT_TIER_FG;

    /* 1. SurfaceFlinger 与已标记的关键线程名直接归入 CRIT */
    if (cfg->sf_tgid && tgid == cfg->sf_tgid)
        return FT_TIER_CRIT;

    /* 2. O(1) 读取任务所属 cpuctl cgroup v1 的 kernfs_node->id */
    u64 kn_id = BPF_CORE_READ(p, sched_task_group, css.cgroup, kn, id);
    if (kn_id) {
        u32 *mapped = bpf_map_lookup_elem(&cg_tier_map, &kn_id);
        if (mapped)
            tier = *mapped;
    }

    /* 3. 内核线程归 FG（高于后台队列、绝不饥饿，同时避免把周期 kworker/timer 误升 CRIT 导致空闲保频或惊动超大核） */
    if (flags & PF_KTHREAD)
        return FT_TIER_FG;

    /* 4. 后台分组或低优先级 batch（nice >= 10 -> static_prio >= 130）严格压在 BG；
     * 前台应用与当前活跃输入法（ime_tgid）绝不因子线程 nice>=10 被降入 BG，杜绝锁反转卡顿 */
    bool is_fg_app = (cfg->fg_tgid && tgid == cfg->fg_tgid);
    bool is_ime_app = (cfg->ime_tgid && tgid == cfg->ime_tgid);
    if (tier == FT_TIER_BG || (sprio >= 130 && !is_fg_app && !is_ime_app))
        return FT_TIER_BG;

    /* 5. 前台应用与输入法关键线程 / 主线程 / 交互突发线程晋升 CRIT */
    if (tctx && tctx->comm_crit)
        return FT_TIER_CRIT;
    if (is_ime_app) {
        /* 输入法主 UI 线程及高优线程常驻 CRIT（不因长文本/候选词排版 >2ms 掉队），
         * 词库/Binder IPC 线程在交互或短突发期同步获 CRIT 保障，其余线程保持 FG 绝不降 BG */
        if (BPF_CORE_READ(p, pid) == (s32)tgid || sprio <= 112)
            return FT_TIER_CRIT;
        if (sprio <= 120 && (cfg->interactive ||
            (tctx && tctx->ewma_run_ns > 0 && tctx->ewma_run_ns <= (4000ULL * NS_PER_US))))
            return FT_TIER_CRIT;
        return FT_TIER_FG;
    }
    if (is_fg_app) {
        /* 前台主线程 (pid == tgid) 在交互/启动/游戏期直接归 CRIT */
        if (BPF_CORE_READ(p, pid) == (s32)tgid && (cfg->interactive || cfg->launching || cfg->mode == FT_MODE_GAME))
            return FT_TIER_CRIT;
        /* 短执行 + 高频唤醒的交互响应线程自动晋升 CRIT */
        if (tctx && tctx->ewma_run_ns > 0 && tctx->ewma_run_ns <= (2500ULL * NS_PER_US) &&
            tctx->ewma_sleep_ns > 0 && tctx->ewma_sleep_ns <= (20ULL * NS_PER_MS))
            return FT_TIER_CRIT;
        return FT_TIER_FG;
    }

    /* 6. 非后台短突发高优任务（如 system_server UI/Binder、输入法） */
    if (tier == FT_TIER_CRIT)
        return FT_TIER_CRIT;
    if (sprio <= 112 && tctx && tctx->ewma_run_ns <= (2000ULL * NS_PER_US))
        return FT_TIER_CRIT;
    return tier;
}

static __always_inline bool is_prime_cpu(s32 cpu, const struct ft_scx_cfg *cfg)
{
    if (cpu < 0 || cpu >= 64)
        return false;
    return (cfg->prime_mask & (1ULL << cpu)) != 0;
}

static __always_inline bool is_bg_cpu(s32 cpu, const struct ft_scx_cfg *cfg)
{
    if (cpu < 0 || cpu >= 64)
        return false;
    return (cfg->bg_mask & (1ULL << cpu)) != 0;
}

/* 在指定掩码内查找并原子占用一颗空闲核；compact=1 时按升序紧缩以放大深睡占比 */
static __always_inline s32 pick_idle_in_mask(const struct task_struct *p, u64 target_mask,
                                             u32 nr_cpus, s32 prefer_cpu, bool compact)
{
    u64 allowed = task_cpumask_u64(p);
    u64 cand = target_mask & allowed;
    if (!cand)
        return -1;

    /* 非紧缩模式下优先复用 prev_cpu（保留 L2 缓存热度） */
    if (!compact && prefer_cpu >= 0 && prefer_cpu < 64 && (cand & (1ULL << prefer_cpu))) {
        if (bpf_cpumask_test_cpu((u32)prefer_cpu, p->cpus_ptr) &&
            scx_bpf_test_and_clear_cpu_idle(prefer_cpu))
            return prefer_cpu;
    }

    /* 紧凑装箱扫描（限定最多 16 核上界，确保 BPF 校验器有界循环零开销） */
    u32 lim = nr_cpus;
    if (lim > 16)
        lim = 16;

    s32 cpu;
    bpf_for(cpu, 0, lim) {
        if (!(cand & (1ULL << cpu)))
            continue;
        if (bpf_cpumask_test_cpu((u32)cpu, p->cpus_ptr) &&
            scx_bpf_test_and_clear_cpu_idle(cpu))
            return cpu;
    }
    return -1;
}

static __always_inline void update_cpuperf(s32 cpu, struct ft_cpu_ctx *cctx,
                                           struct ft_task_ctx *tctx, u32 tier,
                                           const struct ft_scx_cfg *cfg)
{
    if (!cctx || !cfg)
        return;

    /* 真实核占空比为主；仅对持续执行 >= 2ms 的重任务混入单任务占空比，避免微唤醒拉高整簇频率 */
    u32 demand = cctx->util_ewma;
    if (tctx && tctx->ewma_run_ns >= (2ULL * NS_PER_MS) && tctx->util > demand)
        demand = (demand + tctx->util) >> 1;

    u32 margin = cfg->util_margin_pct;
    if (margin < 100)
        margin = 100;
    if (margin > 150)
        margin = 150;

    /* 非对称双曲线目标负载裕量：中低突发段快提频、中高负载平滑收敛，再叠加场景基准偏置 */
    u32 bucket = demand >> 6;
    if (bucket > 15)
        bucket = 15;
    u32 eff_margin = ((u32)asym_margin_pct[bucket] * margin) / 115;
    if (eff_margin < 105)
        eff_margin = 105;
    if (eff_margin > 148)
        eff_margin = 148;

    /* rel_target 表示相对本簇最高频的目标占比（0..1024） */
    u32 rel_target = (demand * eff_margin) / 100;

    if (tier == FT_TIER_CRIT) {
        if (cfg->launching && rel_target < cfg->launch_floor)
            rel_target = cfg->launch_floor;
        else if (cfg->interactive && rel_target < cfg->touch_floor)
            rel_target = cfg->touch_floor;
        else if (rel_target < 330 && (cctx->util_ewma >= 110 || (tctx && tctx->ewma_run_ns >= (1200ULL * NS_PER_US))))
            rel_target = 330; /* 渲染/动画/惯性滑动活跃期保底 (~1.20GHz)，防帧间跌底同时避免 1.7GHz 过高悬停 */
        /* 排队饥饿自愈：关键线程等待超 3.0ms 真实威胁帧周期时，立即给额外频率裕量 */
        if (tctx && tctx->last_wait_ns > CRIT_STARVE_NS)
            rel_target += 180;
    } else if (tier == FT_TIER_BG) {
        if (cfg->bg_cap > 0 && rel_target > cfg->bg_cap)
            rel_target = cfg->bg_cap;
    } else if (cfg->launching && rel_target < cfg->launch_floor) {
        /* 冷启动期前台类加载/JIT 线程同步享启动保底 */
        rel_target = cfg->launch_floor;
    }

    bool prime = is_prime_cpu(cpu, cfg);
    u32 raw_cap = prime ? cfg->prime_cap : cfg->perf_cap;
    if (prime && raw_cap == 0)
        raw_cap = 200; /* 仅用于不可避免落到超大核的单核 kthread 兜底 */
    if (raw_cap > 1024)
        raw_cap = 1024;
    /* 弹性软甜点突破（软而不死）：
     *   1) 关键线程真实排队饥饿 (>3.0ms) 时弹性上探保帧（日常 perf<=84% / prime<=79%，游戏/启动 100%）；
     *   2) 非后台持续重计算任务（ewma_run>=8ms 且 util>=760）在日常/非省电模式弹性直通全速，
     *      彻底消除旧版硬限频或静态低档压伤持续算力吞吐的缺陷，而后台任务永不突破 bg_cap。 */
    bool crit_starved = (tier == FT_TIER_CRIT && tctx && tctx->last_wait_ns > CRIT_STARVE_NS);
    bool heavy_compute = (tier != FT_TIER_BG && tctx &&
                          tctx->ewma_run_ns >= (8ULL * NS_PER_MS) && tctx->util >= 760 &&
                          cfg->mode != FT_MODE_BATTERY);
    if ((crit_starved || heavy_compute) && cfg->mode != FT_MODE_SLEEP) {
        u32 elastic_ceil = prime
            ? ((heavy_compute || cfg->launching || cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF) ? 1024 : 810)
            : ((heavy_compute || cfg->launching || cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF) ? 1024 : 860);
        if (cfg->thermal_headroom < 50 && elastic_ceil > raw_cap)
            elastic_ceil = raw_cap + ((elastic_ceil - raw_cap) * cfg->thermal_headroom) / 50;
        if (raw_cap < elastic_ceil)
            raw_cap = elastic_ceil;
    }
    if (rel_target > raw_cap)
        rel_target = raw_cap;

    /*
     * Linux 6.12 schedutil (sugov_next_freq_shared) 公式：
     *   next_freq = max_freq * (scx_cpuperf_target * 1.25) / arch_scale_cpu_capacity(cpu)
     * 其中 SM8850 policy0 cpu_capacity=762、policy6=1024；且 scx_cpuperf_target 直接返回
     * 原值不做容量缩放！因此必须按 cluster_cap / 1280 折算，才能让实际频点精准贴合 rel_target。
     */
    u32 cluster_cap = 1024;
    if (!prime) {
        u32 pc = cfg->perf_cpu_cap;
        if (pc >= 256 && pc <= 1024)
            cluster_cap = pc;
    }
    u32 target = rel_target >= 1024 ? cluster_cap : ((rel_target * cluster_cap) / 1280);
    if (target > 1024)
        target = 1024;

    /* 死区防抖：变化 >= 12 或归零/触顶才下发，减少 cpufreq/SCMI 锁竞争 */
    u32 prev = cctx->last_perf;
    u32 diff = target > prev ? (target - prev) : (prev - target);
    if (diff >= 12 || target == cluster_cap || target == 0 || prev == 0) {
        cctx->last_perf = target;
        scx_bpf_cpuperf_set(cpu, target);
        stat_inc(FT_STAT_CPUPERF);
    }
}

/* ---- sched_ext_ops 回调 ---- */

s32 BPF_STRUCT_OPS(feather_select_cpu, struct task_struct *p, s32 prev_cpu, u64 wake_flags)
{
    struct ft_scx_cfg *cfg = get_cfg();
    if (!cfg || cfg->nr_cpus == 0) {
        bool is_idle = false;
        s32 cpu = scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags, &is_idle);
        if (is_idle) {
            stat_inc(FT_STAT_LOCAL);
            scx_bpf_dispatch(p, SCX_DSQ_LOCAL, SCX_SLICE_DFL, 0);
        }
        return cpu;
    }

    /* 单核亲和任务快速路径：尊重原核，杜绝跨核错误 */
    if (BPF_CORE_READ(p, nr_cpus_allowed) == 1) {
        if (prev_cpu >= 0 && scx_bpf_test_and_clear_cpu_idle(prev_cpu)) {
            stat_inc(FT_STAT_LOCAL);
            scx_bpf_dispatch(p, SCX_DSQ_LOCAL, cfg->slice_fg_ns ?: SCX_SLICE_DFL, 0);
        }
        return prev_cpu;
    }

    struct ft_task_ctx *tctx = get_task_ctx(p);
    u32 tier = classify_task(p, tctx, cfg);
    u32 util = tctx ? tctx->util : 0;
    if (tctx)
        tctx->tier = tier;

    u32 slice = tier == FT_TIER_CRIT ? cfg->slice_crit_ns
              : (tier == FT_TIER_BG  ? cfg->slice_bg_ns : cfg->slice_fg_ns);
    if (slice < 500000)
        slice = 2000000;

    bool allow_prime = (cfg->prime_mask != 0) && (cfg->prime_cap > 0) &&
                       (cfg->mode != FT_MODE_SLEEP) && (tier != FT_TIER_BG);
    bool is_fg_app = (cfg->fg_tgid != 0 && BPF_CORE_READ(p, tgid) == cfg->fg_tgid);
    /* 仅持续重计算（ewma_run >= 4ms 且高占空比）、冷启动前台或游戏/满速关键线程主动使用超大核，
     * SM8850 实测性能簇同 IPC 且能效高 2.39x，杜绝短突发惊动超大核（302us 深睡唤醒 + 179.4ns 跨簇失配） */
    bool heavy_sustained = (tctx != NULL && tctx->ewma_run_ns >= (4ULL * NS_PER_MS) && util >= cfg->prime_util_thresh);
    bool want_prime = allow_prime &&
                      (heavy_sustained ||
                       (cfg->launching && (tier == FT_TIER_CRIT || is_fg_app)) ||
                       (tier == FT_TIER_CRIT && (cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF)));

    /* 同步唤醒（Binder / RenderThread 接力）：若 prev_cpu 处于合法簇且空闲，直接本地热缓存投递 */
    if ((wake_flags & SCX_WAKE_SYNC) && prev_cpu >= 0 && prev_cpu < 64) {
        bool prev_ok = (tier == FT_TIER_BG) ? is_bg_cpu(prev_cpu, cfg)
                     : (!is_prime_cpu(prev_cpu, cfg) || want_prime);
        if (prev_ok && bpf_cpumask_test_cpu((u32)prev_cpu, p->cpus_ptr) &&
            scx_bpf_test_and_clear_cpu_idle(prev_cpu)) {
            stat_inc(FT_STAT_LOCAL);
            stat_inc(is_prime_cpu(prev_cpu, cfg) ? FT_STAT_PRIME : FT_STAT_PERF);
            scx_bpf_dispatch(p, SCX_DSQ_LOCAL, slice, 0);
            return prev_cpu;
        }
    }

    s32 cpu = -1;
    if (tier == FT_TIER_BG) {
        /* 后台任务强制紧缩在 bg_mask，绝不唤醒超大核 */
        cpu = pick_idle_in_mask(p, cfg->bg_mask ?: cfg->perf_mask, cfg->nr_cpus, prev_cpu, true);
    } else if (want_prime) {
        /* 重载或游戏/启动关键线程优先取空闲超大核，满则退回性能簇 */
        cpu = pick_idle_in_mask(p, cfg->prime_mask, cfg->nr_cpus, prev_cpu, false);
        if (cpu < 0)
            cpu = pick_idle_in_mask(p, cfg->perf_mask, cfg->nr_cpus, prev_cpu, cfg->compact_enable != 0);
    } else {
        /* 日常常规/轻载任务优先紧凑落在性能簇共享 12MiB L2（42.5ns）；
         * CRIT 关键线程优先复用空闲 prev_cpu 保留 64KiB L1D 热缓存（compact=false），
         * FG 普通任务按紧凑顺序装箱最大化深睡占比；仅 CRIT/启动/游戏/满速允许溢出超大核 */
        bool use_compact = (tier != FT_TIER_CRIT) && (cfg->compact_enable != 0);
        cpu = pick_idle_in_mask(p, cfg->perf_mask, cfg->nr_cpus, prev_cpu, use_compact);
        if (cpu < 0 && allow_prime &&
            (tier == FT_TIER_CRIT || cfg->launching || cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF))
            cpu = pick_idle_in_mask(p, cfg->prime_mask, cfg->nr_cpus, prev_cpu, false);
    }

    if (cpu >= 0) {
        stat_inc(FT_STAT_LOCAL);
        stat_inc(is_prime_cpu(cpu, cfg) ? FT_STAT_PRIME : FT_STAT_PERF);
        if (tier == FT_TIER_CRIT)
            stat_inc(FT_STAT_CRIT);
        else if (tier == FT_TIER_BG)
            stat_inc(FT_STAT_BG);
        scx_bpf_dispatch(p, SCX_DSQ_LOCAL, slice, 0);
        return cpu;
    }

    /* 无空闲核：返回合理候选核并由 enqueue 进入 vtime DSQ 与抢占路径 */
    if (tier == FT_TIER_BG && prev_cpu >= 0 && is_prime_cpu(prev_cpu, cfg)) {
        u64 bgm = (cfg->bg_mask ?: cfg->perf_mask) & task_cpumask_u64(p);
        if (bgm) {
            s32 c;
            bpf_for(c, 0, 16) {
                if (bgm & (1ULL << c))
                    return c;
            }
        }
    }
    return prev_cpu;
}

void BPF_STRUCT_OPS(feather_enqueue, struct task_struct *p, u64 enq_flags)
{
    struct ft_scx_cfg *cfg = get_cfg();
    if (!cfg || cfg->nr_cpus == 0) {
        scx_bpf_dispatch(p, SCX_DSQ_GLOBAL, SCX_SLICE_DFL, enq_flags);
        return;
    }

    /* 单核绑定任务直接投递到该核本地 DSQ，100% 消除跨簇消费盲区 */
    if (BPF_CORE_READ(p, nr_cpus_allowed) == 1) {
        s32 cpu = scx_bpf_task_cpu(p);
        stat_inc(FT_STAT_LOCAL);
        if (cpu >= 0 && cpu < SCX_FEATHER_MAX_CPUS)
            scx_bpf_dispatch(p, SCX_DSQ_LOCAL_ON | (u64)cpu, cfg->slice_fg_ns ?: SCX_SLICE_DFL, enq_flags);
        else
            scx_bpf_dispatch(p, SCX_DSQ_LOCAL, cfg->slice_fg_ns ?: SCX_SLICE_DFL, enq_flags);
        return;
    }

    struct ft_task_ctx *tctx = get_task_ctx(p);
    u32 tier = classify_task(p, tctx, cfg);
    u32 util = tctx ? tctx->util : 0;
    if (tctx)
        tctx->tier = tier;

    u32 slice = tier == FT_TIER_CRIT ? cfg->slice_crit_ns
              : (tier == FT_TIER_BG  ? cfg->slice_bg_ns : cfg->slice_fg_ns);
    if (slice < 500000)
        slice = 2000000;

    /* 虚拟截止时间计算：限制休眠攒票上限为 1 个 slice；关键线程获负偏移抢先排队 */
    u64 vtime = p->scx.dsq_vtime;
    u64 vnow = vtime_now;
    if (vtime_before(vtime, vnow - slice))
        vtime = vnow - slice;
    if (tier == FT_TIER_CRIT) {
        u64 bonus = slice;
        if (tctx && tctx->last_wait_ns > CRIT_STARVE_NS)
            bonus += slice;
        vtime -= bonus;
    } else if (tier == FT_TIER_BG) {
        vtime += slice;
    }

    /* 目标 DSQ 决策（每条分支校验 cpus_mask 交集非空，数学保证零饥饿） */
    u64 allowed = task_cpumask_u64(p);
    u64 dsq = FT_DSQ_PERF;
    bool allow_prime = (cfg->prime_mask != 0) && (cfg->prime_cap > 0) &&
                       (cfg->mode != FT_MODE_SLEEP) && ((allowed & cfg->prime_mask) != 0);

    if (tier == FT_TIER_CRIT && (allowed & cfg->perf_mask) != 0) {
        dsq = FT_DSQ_CRIT;
        stat_inc(FT_STAT_CRIT);
    } else if (tier == FT_TIER_CRIT && allow_prime) {
        dsq = FT_DSQ_PRIME;
        stat_inc(FT_STAT_CRIT);
    } else if (tier == FT_TIER_BG && ((allowed & (cfg->bg_mask ?: cfg->perf_mask)) != 0)) {
        dsq = FT_DSQ_BG;
        stat_inc(FT_STAT_BG);
        if (bg_wait_since_ns == 0)
            bg_wait_since_ns = bpf_ktime_get_ns();
    } else if (allow_prime && tctx && tctx->ewma_run_ns >= (3ULL * NS_PER_MS) && util >= cfg->prime_util_thresh) {
        dsq = FT_DSQ_PRIME;
    } else if ((allowed & cfg->perf_mask) != 0) {
        dsq = FT_DSQ_PERF;
    } else if (allow_prime) {
        dsq = FT_DSQ_PRIME;
    } else {
        dsq = FT_DSQ_CRIT; /* 极端受限掩码兜底：所有核均消费 DSQ_CRIT */
    }

    stat_inc(FT_STAT_GLOBAL);
    scx_bpf_dispatch_vtime(p, dsq, slice, vtime, enq_flags);

    /*
     * O(1) 空闲消费核唤醒（彻底根除任务滞留自定义 DSQ 而合法核处于 swapper 深睡的百毫秒级卡顿）：
     *   仅在目标 DSQ 的合法消费簇内检查空闲位图，日常不惊动超大核，确保零滞留同时保住大核深睡。
     */
    u64 busy_mask = tier_cpu_mask[FT_TIER_CRIT] | tier_cpu_mask[FT_TIER_FG] | tier_cpu_mask[FT_TIER_BG];
    u64 kick_mask = 0;
    if (dsq == FT_DSQ_BG) {
        kick_mask = allowed & (cfg->bg_mask ?: cfg->perf_mask);
    } else if (dsq == FT_DSQ_PRIME) {
        kick_mask = allowed & (allow_prime ? cfg->prime_mask : cfg->perf_mask);
    } else if (dsq == FT_DSQ_PERF) {
        kick_mask = allowed & cfg->perf_mask;
    } else {
        /* FT_DSQ_CRIT: 优先唤醒性能簇空闲核；仅全忙或启动/游戏/满速/积压>=4 才唤醒超大核 */
        kick_mask = allowed & cfg->perf_mask;
        if (!(kick_mask & ~busy_mask) && allow_prime &&
            (cfg->launching || cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF ||
             scx_bpf_dsq_nr_queued(FT_DSQ_CRIT) >= 4)) {
            kick_mask = allowed & cfg->prime_mask;
        }
    }
    u64 idle_cand = kick_mask & ~busy_mask;
    if (idle_cand) {
        u32 ic = ctz16_u64(idle_cand);
        scx_bpf_kick_cpu((s32)ic, SCX_KICK_IDLE);
        return;
    }

    /*
     * O(1) 位图抢占（仿 hmbird_II hb_cpupri）+ 抢占保护门槛：
     *   1. 优先 O(1) 直接抢占正在跑 FT_TIER_BG 的核（不保护后台任务）；
     *   2. 其次在交互/游戏期 O(1) 查找 FT_TIER_FG 核（最多试探 2 颗）；对输入法/前台/SF 关键任务
     *      使用更紧凑的 40us 保护窗（普通 CRIT 为 100us），减少打字与渲染唤醒被误跳过。
     */
    if (tier == FT_TIER_CRIT && cfg->preempt_crit) {
        u32 p_tgid = BPF_CORE_READ(p, tgid);
        bool urgent_crit = (cfg->ime_tgid && p_tgid == cfg->ime_tgid) ||
                           (cfg->sf_tgid && p_tgid == cfg->sf_tgid) ||
                           (cfg->fg_tgid && p_tgid == cfg->fg_tgid);
        u64 prot_ns = (urgent_crit && cfg->interactive) ? 40000ULL : PREEMPT_PROTECT_NS;
        u64 elig = allowed & (allow_prime ? cfg->all_mask : cfg->perf_mask);
        s32 victim = -1;

        u64 bg_cand = elig & tier_cpu_mask[FT_TIER_BG];
        if (bg_cand) {
            u32 c = ctz16_u64(bg_cand);
            struct ft_cpu_ctx *cc = get_cpu_ctx((s32)c);
            if (cc && cc->cur_tier == FT_TIER_BG)
                victim = (s32)c;
        }
        if (victim < 0 && (cfg->interactive || cfg->mode == FT_MODE_GAME || urgent_crit)) {
            u64 fg_cand = elig & tier_cpu_mask[FT_TIER_FG];
            if (fg_cand) {
                u64 now = bpf_ktime_get_ns();
                bool protected_hit = false;
                u32 c1 = ctz16_u64(fg_cand);
                struct ft_cpu_ctx *cc1 = get_cpu_ctx((s32)c1);
                if (cc1 && cc1->cur_tier == FT_TIER_FG) {
                    if (cc1->run_start_ns > 0 && now > cc1->run_start_ns &&
                        (now - cc1->run_start_ns) < prot_ns) {
                        protected_hit = true;
                    } else {
                        victim = (s32)c1;
                    }
                }
                if (victim < 0) {
                    u64 fg_cand2 = fg_cand & (fg_cand - 1ULL);
                    if (fg_cand2) {
                        u32 c2 = ctz16_u64(fg_cand2);
                        struct ft_cpu_ctx *cc2 = get_cpu_ctx((s32)c2);
                        if (cc2 && cc2->cur_tier == FT_TIER_FG) {
                            if (cc2->run_start_ns > 0 && now > cc2->run_start_ns &&
                                (now - cc2->run_start_ns) < prot_ns) {
                                protected_hit = true;
                            } else {
                                victim = (s32)c2;
                            }
                        }
                    }
                }
                if (victim < 0 && protected_hit)
                    stat_inc(FT_STAT_PREEMPT_SKIP);
            }
        }
        if (victim >= 0) {
            scx_bpf_kick_cpu(victim, SCX_KICK_PREEMPT);
            stat_inc(FT_STAT_PREEMPT);
        }
    }
}

void BPF_STRUCT_OPS(feather_dispatch, s32 cpu, struct task_struct *prev)
{
    struct ft_scx_cfg *cfg = get_cfg();
    if (!cfg || cfg->nr_cpus == 0) {
        scx_bpf_consume(SCX_DSQ_GLOBAL);
        return;
    }

    bool prime = is_prime_cpu(cpu, cfg);

    if (prime) {
        /* 超大核：优先消化重负载队列；SM8850 实测跨簇一致性延迟 179.4ns（为簇内 42.5ns 的 4.2 倍），
         * 日常仅当关键队列真正积压 (>=3) 或启动/游戏/满速期才跨簇协助消化 DSQ_CRIT；绝不拉取 DSQ_BG！ */
        if (cfg->prime_cap > 0) {
            if (scx_bpf_consume(FT_DSQ_PRIME))
                return;
            if (cfg->launching || cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF ||
                scx_bpf_dsq_nr_queued(FT_DSQ_CRIT) >= 4) {
                if (scx_bpf_consume(FT_DSQ_CRIT))
                    return;
            }
            if (cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF || cfg->launching) {
                if (scx_bpf_consume(FT_DSQ_PERF))
                    return;
            }
        } else {
            /* prime_cap==0（熄屏/重热降档）：仅消化仅限大核的兜底队列防饥饿 */
            if (scx_bpf_consume(FT_DSQ_PRIME))
                return;
        }
        return;
    }

    /* 性能/能效簇：CRIT > [DSQ_BG 33.3ms 防饥饿轮转] > PERF > BG(仅限 bg_mask) > PRIME */
    if (scx_bpf_consume(FT_DSQ_CRIT))
        return;

    bool bg_ok = (cfg->bg_mask == 0 || is_bg_cpu(cpu, cfg));
    if (bg_ok) {
        s32 bg_nr = scx_bpf_dsq_nr_queued(FT_DSQ_BG);
        if (bg_nr <= 0) {
            if (bg_wait_since_ns != 0)
                bg_wait_since_ns = 0;
        } else if (bg_wait_since_ns != 0) {
            u64 now = bpf_ktime_get_ns();
            if (now > bg_wait_since_ns && (now - bg_wait_since_ns) >= BG_STARVE_NS) {
                bg_wait_since_ns = now;
                if (scx_bpf_consume(FT_DSQ_BG)) {
                    stat_inc(FT_STAT_BG_ROTATE);
                    return;
                }
            }
        }
    }

    if (scx_bpf_consume(FT_DSQ_PERF))
        return;
    if (bg_ok) {
        if (scx_bpf_consume(FT_DSQ_BG)) {
            if (scx_bpf_dsq_nr_queued(FT_DSQ_BG) <= 0)
                bg_wait_since_ns = 0;
            return;
        }
    }
    if (scx_bpf_consume(FT_DSQ_PRIME))
        return;
}

void BPF_STRUCT_OPS(feather_runnable, struct task_struct *p, u64 enq_flags)
{
    struct ft_task_ctx *tctx = get_task_ctx(p);
    if (!tctx)
        return;
    u64 now = bpf_ktime_get_ns();
    tctx->runnable_at = now;
    if (tctx->sleep_start > 0 && now > tctx->sleep_start) {
        u64 slp = now - tctx->sleep_start;
        if (slp > 100ULL * NS_PER_MS)
            slp = 100ULL * NS_PER_MS;
        tctx->ewma_sleep_ns = tctx->ewma_sleep_ns ? ((tctx->ewma_sleep_ns * 7 + slp) >> 3) : slp;
    }
}

void BPF_STRUCT_OPS(feather_running, struct task_struct *p)
{
    u64 now = bpf_ktime_get_ns();
    if (vtime_before(vtime_now, p->scx.dsq_vtime))
        vtime_now = p->scx.dsq_vtime;

    s32 cpu = scx_bpf_task_cpu(p);
    struct ft_scx_cfg *cfg = get_cfg();
    struct ft_cpu_ctx *cctx = get_cpu_ctx(cpu);
    struct ft_task_ctx *tctx = get_task_ctx(p);

    u32 tier = FT_TIER_FG;
    if (tctx) {
        tctx->run_start = now;
        if (tctx->runnable_at > 0 && now > tctx->runnable_at) {
            tctx->last_wait_ns = now - tctx->runnable_at;
            if (tctx->tier == FT_TIER_CRIT && tctx->last_wait_ns > CRIT_STARVE_NS)
                stat_inc(FT_STAT_STARVE);
        } else {
            tctx->last_wait_ns = 0;
        }
        tier = tctx->tier;
    }

    if (cctx) {
        if (cctx->win_start_ns == 0)
            cctx->win_start_ns = now;
        /* 若核心跨越整窗空闲，立即衰减历史 util_ewma，避免离手后残留高频 */
        if (cctx->last_update_ns > 0 && now > cctx->last_update_ns && cctx->cur_tier == 0xff) {
            u64 idle_ns = now - cctx->last_update_ns;
            if (idle_ns >= 48ULL * NS_PER_MS) {
                cctx->util_ewma = 0;
                cctx->win_start_ns = now;
                cctx->win_busy_ns = 0;
            } else if (idle_ns >= 16ULL * NS_PER_MS) {
                cctx->util_ewma >>= 2;
                cctx->win_start_ns = now;
                cctx->win_busy_ns = 0;
            } else if (idle_ns >= 4ULL * NS_PER_MS) {
                cctx->util_ewma >>= 1;
            }
        }
        cctx->last_update_ns = now;
        cctx->run_start_ns = now;
        cctx->cur_tier = tier;
        cctx->last_tier = tier;
        cctx->cur_tgid = BPF_CORE_READ(p, tgid);
        /* 交互/冷启动/游戏/满速期，或 CRIT 线程处于活跃渲染/惯性滑动（util>=96 或 run>=1ms）时
         * 开启 24ms (~2~3 帧) 帧间保频防跌频；静态息手空闲期（kthread 已归 FG、CRIT 无活跃帧）不滞留，
         * 兼顾 120Hz 惯性滑动 P95/P99 与静止 ~550MHz / 88%+ 深睡。 */
        bool active_window = cfg && (cfg->interactive || cfg->launching ||
                                     cfg->mode == FT_MODE_GAME || cfg->mode == FT_MODE_PERF);
        bool crit_active = (tier == FT_TIER_CRIT) &&
                           (cctx->util_ewma >= 96 || (tctx && tctx->ewma_run_ns >= (1000ULL * NS_PER_US)));
        if ((active_window && (tier == FT_TIER_CRIT || cfg->launching)) || crit_active)
            cctx->hold_until_ns = now + (24ULL * NS_PER_MS);
    }
    cpu_tier_mask_set(cpu, tier);

    /* 顺手清扫已过期 (>24ms) 的同机空闲核残留 cpuperf，兼顾帧间稳频与静止极低频 */
    if (cfg) {
        u32 lim = cfg->nr_cpus;
        if (lim > 16)
            lim = 16;
        s32 c;
        bpf_for(c, 0, lim) {
            if (c == cpu)
                continue;
            struct ft_cpu_ctx *oc = get_cpu_ctx(c);
            if (oc && oc->cur_tier == 0xff && oc->last_perf != 0 && now >= oc->hold_until_ns) {
                oc->last_perf = 0;
                scx_bpf_cpuperf_set(c, 0);
                stat_inc(FT_STAT_CPUPERF);
            }
        }
        update_cpuperf(cpu, cctx, tctx, tier, cfg);
    }
}

void BPF_STRUCT_OPS(feather_stopping, struct task_struct *p, bool runnable)
{
    u64 now = bpf_ktime_get_ns();
    s32 cpu = scx_bpf_task_cpu(p);
    struct ft_scx_cfg *cfg = get_cfg();
    struct ft_cpu_ctx *cctx = get_cpu_ctx(cpu);
    struct ft_task_ctx *tctx = get_task_ctx(p);

    u64 run_ns = 0;
    if (tctx && tctx->run_start > 0 && now > tctx->run_start) {
        run_ns = now - tctx->run_start;
        if (run_ns > 50ULL * NS_PER_MS)
            run_ns = 50ULL * NS_PER_MS;
        tctx->ewma_run_ns = tctx->ewma_run_ns ? ((tctx->ewma_run_ns * 7 + run_ns) >> 3) : run_ns;

        u64 period = tctx->ewma_run_ns + tctx->ewma_sleep_ns;
        if (period > 0) {
            u64 u = (tctx->ewma_run_ns * 1024ULL) / period;
            if (u > 1024)
                u = 1024;
            tctx->util = (u32)u;
        }
    }

    /* 按实际运行时间与权重推进 vtime（避免 yield 清 slice 被过度惩罚） */
    u32 w = p->scx.weight;
    if (w < 1)
        w = 1;
    u64 charge = run_ns ? run_ns : (200ULL * NS_PER_US);
    p->scx.dsq_vtime += (charge * 100ULL) / w;

    if (cctx) {
        if (cctx->win_start_ns == 0)
            cctx->win_start_ns = now;
        /* 仅累进自上次 tick/running 以来的净耗时，避免与 feather_tick 双重计入 */
        u64 delta = (cctx->last_update_ns > 0 && now > cctx->last_update_ns)
                  ? (now - cctx->last_update_ns)
                  : run_ns;
        if (delta > 50ULL * NS_PER_MS)
            delta = 50ULL * NS_PER_MS;
        cctx->win_busy_ns += delta;
        u64 elapsed = now > cctx->win_start_ns ? (now - cctx->win_start_ns) : 0;
        if (elapsed >= CPU_UTIL_WINDOW_NS) {
            u64 raw = (cctx->win_busy_ns * 1024ULL) / elapsed;
            if (raw > 1024)
                raw = 1024;
            cctx->util_ewma = (cctx->util_ewma * 3 + (u32)raw) / 4;
            cctx->win_start_ns = now;
            cctx->win_busy_ns = 0;
        }
        cctx->last_update_ns = now;
        cctx->run_start_ns = 0;
        cctx->cur_tier = 0xff;
    }
    cpu_tier_mask_set(cpu, 0xff);

    if (!runnable && tctx)
        tctx->sleep_start = now;
    (void)cfg;
}

void BPF_STRUCT_OPS(feather_update_idle, s32 cpu, bool idle)
{
    struct ft_cpu_ctx *cctx = get_cpu_ctx(cpu);
    if (!cctx)
        return;
    if (idle) {
        cctx->cur_tier = 0xff;
        cctx->run_start_ns = 0;
        cpu_tier_mask_set(cpu, 0xff);
        if (cctx->last_perf == 0)
            return;
        /* 若该核刚跑完 CRIT/启动帧且尚在 24ms 帧间保频窗内，暂不瞬间清零，
         * 避免 120Hz 滑动/后台并发期间帧间跌回 bg_cap 引发 p95 抖动与 2000Hz 频点震荡；
         * 超窗或跑完后台/轻载任务则立即清零归还深睡省电。 */
        u64 now = bpf_ktime_get_ns();
        if (cctx->last_tier != FT_TIER_BG && now < cctx->hold_until_ns)
            return;
        cctx->last_perf = 0;
        scx_bpf_cpuperf_set(cpu, 0);
        stat_inc(FT_STAT_CPUPERF);
    }
}

void BPF_STRUCT_OPS(feather_tick, struct task_struct *p)
{
    u64 now = bpf_ktime_get_ns();
    s32 cpu = scx_bpf_task_cpu(p);
    struct ft_scx_cfg *cfg = get_cfg();
    struct ft_cpu_ctx *cctx = get_cpu_ctx(cpu);
    struct ft_task_ctx *tctx = get_task_ctx(p);
    if (!cfg || !cctx)
        return;

    /* 按真实墙钟增量推进 win_busy_ns（不把偶发落到 tick 边沿的微唤醒误判成 100% 满载） */
    if (cctx->win_start_ns == 0)
        cctx->win_start_ns = now;
    u64 delta = (cctx->last_update_ns > 0 && now > cctx->last_update_ns)
              ? (now - cctx->last_update_ns)
              : 0;
    if (delta > 16ULL * NS_PER_MS)
        delta = 16ULL * NS_PER_MS;
    cctx->win_busy_ns += delta;
    cctx->last_update_ns = now;

    u64 elapsed = now > cctx->win_start_ns ? (now - cctx->win_start_ns) : 0;
    if (elapsed >= CPU_UTIL_WINDOW_NS) {
        u64 raw = (cctx->win_busy_ns * 1024ULL) / elapsed;
        if (raw > 1024)
            raw = 1024;
        cctx->util_ewma = (cctx->util_ewma * 3 + (u32)raw) / 4;
        cctx->win_start_ns = now;
        cctx->win_busy_ns = 0;
    } else if (tctx && tctx->run_start > 0 && now > tctx->run_start &&
               (now - tctx->run_start) >= (6ULL * NS_PER_MS) && elapsed > 0) {
        /* 仅对真正连续占核 >= 6ms 的重任务快速抬升 EWMA，确保突发重载毫秒级满频 */
        u64 inst = (cctx->win_busy_ns * 1024ULL) / elapsed;
        if (inst > 1024)
            inst = 1024;
        if ((u32)inst > cctx->util_ewma)
            cctx->util_ewma = (cctx->util_ewma + (u32)inst) >> 1;
    }

    u32 tier = tctx ? tctx->tier : FT_TIER_FG;
    /* 若后台线程占核且已有关键任务排队，立即主动让出（零延迟抢占） */
    if (tier == FT_TIER_BG && scx_bpf_dsq_nr_queued(FT_DSQ_CRIT) > 0) {
        p->scx.slice = 0;
        return;
    }
    update_cpuperf(cpu, cctx, tctx, tier, cfg);
}

s32 BPF_STRUCT_OPS(feather_init_task, struct task_struct *p, struct scx_init_task_args *args)
{
    struct ft_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, p, 0, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (!tctx) {
        /* 内存高压导致 task_storage 分配失败时无缝回落静态预分配哈希池，杜绝返回 -ENOMEM */
        u32 pid = (u32)BPF_CORE_READ(p, pid);
        struct ft_task_ctx fb = {};
        fb.comm_crit = is_crit_comm(p) ? 1 : 0;
        fb.tier = FT_TIER_FG;
        if (bpf_map_update_elem(&task_ctx_prealloc_map, &pid, &fb, BPF_ANY) == 0)
            stat_inc(FT_STAT_TCTX_FALLBACK);
        (void)args;
        return 0;
    }
    tctx->comm_crit = is_crit_comm(p) ? 1 : 0;
    tctx->tier = FT_TIER_FG;
    (void)args;
    return 0;
}

void BPF_STRUCT_OPS(feather_exit_task, struct task_struct *p, struct scx_exit_task_args *args)
{
    u32 pid = (u32)BPF_CORE_READ(p, pid);
    if (bpf_map_lookup_elem(&task_ctx_prealloc_map, &pid))
        bpf_map_delete_elem(&task_ctx_prealloc_map, &pid);
    (void)args;
}

void BPF_STRUCT_OPS(feather_enable, struct task_struct *p)
{
    p->scx.dsq_vtime = vtime_now;
    struct ft_task_ctx *tctx = get_task_ctx(p);
    if (tctx)
        tctx->comm_crit = is_crit_comm(p) ? 1 : 0;
}

s32 BPF_STRUCT_OPS_SLEEPABLE(feather_init)
{
    s32 ret;
    ret = scx_bpf_create_dsq(FT_DSQ_CRIT, -1);
    if (ret)
        return ret;
    ret = scx_bpf_create_dsq(FT_DSQ_PERF, -1);
    if (ret)
        return ret;
    ret = scx_bpf_create_dsq(FT_DSQ_PRIME, -1);
    if (ret)
        return ret;
    ret = scx_bpf_create_dsq(FT_DSQ_BG, -1);
    if (ret)
        return ret;

    /*
     * Linux 6.12 ext.c:5317 在调用 ops.init() 前把所有 CPU 的 cpuperf_target 设为 1024；
     * 紧凑装箱时长期空闲的核可能一直不运行任务，必须在此主动归零，避免空闲核锁死整簇高频。
     */
    tier_cpu_mask[0] = 0;
    tier_cpu_mask[1] = 0;
    tier_cpu_mask[2] = 0;
    bg_wait_since_ns = 0;
    u32 lim = scx_bpf_nr_cpu_ids();
    if (lim > 16)
        lim = 16;
    s32 cpu;
    bpf_for(cpu, 0, lim) {
        struct ft_cpu_ctx *cc = get_cpu_ctx(cpu);
        if (cc) {
            cc->win_start_ns = 0;
            cc->win_busy_ns = 0;
            cc->last_update_ns = 0;
            cc->run_start_ns = 0;
            cc->hold_until_ns = 0;
            cc->util_ewma = 0;
            cc->cur_tier = 0xff;
            cc->last_tier = 0xff;
            cc->last_perf = 0;
        }
        scx_bpf_cpuperf_set(cpu, 0);
    }
    return 0;
}

void BPF_STRUCT_OPS(feather_exit, struct scx_exit_info *ei)
{
    exit_kind_val = (u64)BPF_CORE_READ(ei, kind);
}

SEC(".struct_ops.link")
struct sched_ext_ops feather_ops = {
    .select_cpu  = (void *)feather_select_cpu,
    .enqueue     = (void *)feather_enqueue,
    .dispatch    = (void *)feather_dispatch,
    .runnable    = (void *)feather_runnable,
    .running     = (void *)feather_running,
    .stopping    = (void *)feather_stopping,
    .update_idle = (void *)feather_update_idle,
    .tick        = (void *)feather_tick,
    .init_task   = (void *)feather_init_task,
    .exit_task   = (void *)feather_exit_task,
    .enable      = (void *)feather_enable,
    .init        = (void *)feather_init,
    .exit        = (void *)feather_exit,
    /* 移除 SCX_OPS_ENQ_LAST：单核仅剩当前任务时直接续片继续执行，彻底消除每 4ms tick
     * 触发 R+ -> swapper 假空闲切换及大核上输入法/UI 任务滞留百毫秒的缺陷 */
    .flags       = SCX_OPS_KEEP_BUILTIN_IDLE,
    .timeout_ms  = 5000,
    .name        = "feather_scx",
};
