/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * scx_feather.h —— FeatherTune v5.0 sched_ext 共享 ABI（BPF <-> 用户态加载器）
 */
#ifndef __SCX_FEATHER_H
#define __SCX_FEATHER_H

#ifndef __VMLINUX_H__
#include <stdint.h>
typedef uint8_t  __ft_u8;
typedef uint32_t __ft_u32;
typedef uint64_t __ft_u64;
#else
typedef u8  __ft_u8;
typedef u32 __ft_u32;
typedef u64 __ft_u64;
#endif

#define SCX_FEATHER_MAX_CPUS 64

/* 任务分层 */
#define FT_TIER_CRIT 0
#define FT_TIER_FG   1
#define FT_TIER_BG   2

/* 场景模式 */
#define FT_MODE_DAILY   0
#define FT_MODE_BATTERY 1
#define FT_MODE_SLEEP   2
#define FT_MODE_GAME    3
#define FT_MODE_PERF    4
#define FT_MODE_CUSTOM  5

/* 自定义 vtime DSQ ID（避开内置 SCX_DSQ_* 高位标志） */
#define FT_DSQ_CRIT  1ULL
#define FT_DSQ_PERF  2ULL
#define FT_DSQ_PRIME 3ULL
#define FT_DSQ_BG    4ULL

/* 实时统计指标下标（PERCPU_ARRAY） */
enum ft_scx_stat_idx {
    FT_STAT_LOCAL = 0,
    FT_STAT_GLOBAL,
    FT_STAT_CRIT,
    FT_STAT_PERF,
    FT_STAT_PRIME,
    FT_STAT_BG,
    FT_STAT_PREEMPT,
    FT_STAT_STARVE,
    FT_STAT_CPUPERF,
    FT_STAT_PREEMPT_SKIP,  /* 命中 100us 抢占保护门槛暂缓打断次数 */
    FT_STAT_BG_ROTATE,     /* DSQ_BG 超过 33ms 防饥饿提升次数 */
    FT_STAT_TCTX_FALLBACK, /* task_storage 分配失败回落预分配池次数 */
    FT_STAT_MAX,
};

/* 用户态守护进程热更新至 BPF 的调度配置（单槽 ARRAY map） */
struct ft_scx_cfg {
    __ft_u64 perf_mask;         /* 性能/能效簇掩码（SM8850: 0x3f = CPU0..5） */
    __ft_u64 prime_mask;        /* 超大核簇掩码（SM8850: 0xc0 = CPU6..7；对称核为 0） */
    __ft_u64 bg_mask;           /* 后台受限核掩码（绝不含超大核，如 0x0f = CPU0..3） */
    __ft_u64 all_mask;          /* 全部在线核掩码 */

    __ft_u32 nr_cpus;           /* CPU 总数（<= 64） */
    __ft_u32 mode;              /* FT_MODE_* */
    __ft_u32 interactive;       /* 1 = 触控交互或启动窗口生效中 */
    __ft_u32 launching;         /* 1 = 应用启动首帧窗口生效中 */
    __ft_u32 fg_tgid;           /* 当前前台应用主进程 TGID */
    __ft_u32 sf_tgid;           /* SurfaceFlinger TGID */

    __ft_u32 slice_crit_ns;     /* 关键渲染/交互时间片（ns） */
    __ft_u32 slice_fg_ns;       /* 常规前台时间片（ns） */
    __ft_u32 slice_bg_ns;       /* 后台批处理时间片（ns） */

    __ft_u32 perf_cap;          /* 性能簇 cpuperf 上限（0..1024） */
    __ft_u32 prime_cap;         /* 超大核簇 cpuperf 上限（0..1024；0=屏蔽非必选超大核投放） */
    __ft_u32 bg_cap;            /* 仅跑后台任务时的 cpuperf 上限（0..1024） */
    __ft_u32 touch_floor;       /* 触控期关键任务 cpuperf 保底 */
    __ft_u32 launch_floor;      /* 启动期关键任务 cpuperf 保底 */
    __ft_u32 util_margin_pct;   /* EWMA 负载裕量百分比（如 120 = +20%） */

    __ft_u32 prime_util_thresh; /* 任务占空比达到该阈值（0..1024）才晋升超大核 */
    __ft_u32 compact_enable;    /* 1 = 性能簇紧凑装箱（优先低号核，放大簇级深睡占比） */
    __ft_u32 thermal_headroom;  /* 热裕量（0..100） */
    __ft_u32 preempt_crit;      /* 1 = 关键任务唤醒遇核忙时主动抢占后台/普通核 */
    __ft_u32 low_batt;          /* 1 = 低电量模式 */
    __ft_u32 perf_cpu_cap;      /* 性能簇 cpu_capacity（SM8850=762；0/缺省按 1024 折算） */
    __ft_u32 ime_tgid;          /* 当前活跃输入法主进程 TGID（与 fg_tgid 同享低时延保障，防止后台降档与优先级反转） */
};

#endif /* __SCX_FEATHER_H */
