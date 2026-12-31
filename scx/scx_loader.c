// SPDX-License-Identifier: GPL-2.0-only
/*
 * scx_loader.c —— FeatherTune v5.0 静态 AArch64 sched_ext BPF 加载与控制桥
 *
 * 设计要点：
 *   - 内嵌 scx_feather_bpf_o[] 字节数组（零外部 .bpf.o 文件路径依赖）；
 *   - 通过 libbpf CO-RE 针对 /sys/kernel/btf/vmlinux 完成重定位并挂载 struct_ops link；
 *   - 启用 PR_SET_PDEATHSIG(SIGTERM) + stdin EOF 监听：无论主守护进程正常退出还是被 SIGKILL
 *     强杀，本进程立即关闭 bpf_link fd，Linux 内核原子卸载 sched_ext 并退回 CFS/WALT；
 *   - 行协议（stdin -> stdout，纯文本无缓冲）：
 *       cfg <22 个十进制/十六进制无符号整数>   -> 更新 cfg_map[0]
 *       cg <kn_id> <tier>                     -> 写入 cg_tier_map[kn_id] = tier
 *       attach                                -> 挂载 struct_ops（幂等）
 *       detach                                -> 卸载 struct_ops（幂等）
 *       stats                                 -> 汇总所有在线核 PERCPU 统计
 *       quit                                  -> 卸载并退出
 */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <unistd.h>

#include <bpf/bpf.h>
#include <bpf/libbpf.h>

#include "scx_feather.h"
#include "scx_feather_bpf_embed.h"

static volatile sig_atomic_t g_stop = 0;

static void on_sig(int sig)
{
    (void)sig;
    g_stop = 1;
}

static int libbpf_silent_print(enum libbpf_print_level level, const char *fmt, va_list args)
{
    if (level == LIBBPF_WARN)
        return vfprintf(stderr, fmt, args);
    return 0;
}

static void bump_memlock(void)
{
    struct rlimit rl = { RLIM_INFINITY, RLIM_INFINITY };
    setrlimit(RLIMIT_MEMLOCK, &rl);
}

static int read_scx_enabled_state(void)
{
    FILE *f = fopen("/sys/kernel/sched_ext/state", "r");
    if (!f)
        return -1;
    char buf[32] = {0};
    int ret = -1;
    if (fgets(buf, sizeof(buf), f)) {
        if (strncmp(buf, "enabled", 7) == 0)
            ret = 1;
        else if (strncmp(buf, "disabled", 8) == 0)
            ret = 0;
    }
    fclose(f);
    return ret;
}

static void reply(const char *s)
{
    fputs(s, stdout);
    fflush(stdout);
}

int main(int argc, char **argv)
{
    bool oneshot_probe = (argc > 1 && strcmp(argv[1], "--probe") == 0);
    if (oneshot_probe) {
        printf("scx_feather_loader=1 btf=%d scx_sys=%d bpf_bytes=%zu\n",
               access("/sys/kernel/btf/vmlinux", R_OK) == 0 ? 1 : 0,
               access("/sys/kernel/sched_ext/state", R_OK) == 0 ? 1 : 0,
               (size_t)scx_feather_bpf_o_len);
        return 0;
    }

    prctl(PR_SET_NAME, "feather-scx", 0, 0, 0);
    prctl(PR_SET_PDEATHSIG, SIGTERM, 0, 0, 0);
    if (getppid() == 1 && !(argc > 1 && strcmp(argv[1], "--standalone") == 0))
        return 0;

    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);
    signal(SIGHUP, on_sig);
    signal(SIGPIPE, SIG_IGN);

    bump_memlock();
    libbpf_set_print(libbpf_silent_print);

    struct bpf_object_open_opts open_opts = { .sz = sizeof(open_opts) };
    struct bpf_object *obj = bpf_object__open_mem(scx_feather_bpf_o, scx_feather_bpf_o_len, &open_opts);
    if (!obj) {
        fprintf(stderr, "scx_feather: bpf_object__open_mem failed: %d\n", errno);
        reply("err=open_failed\n");
        return 1;
    }

    int err = bpf_object__load(obj);
    if (err) {
        fprintf(stderr, "scx_feather: bpf_object__load failed: %d (%s)\n", err, strerror(-err));
        bpf_object__close(obj);
        reply("err=load_failed\n");
        return 1;
    }

    struct bpf_map *ops_map = bpf_object__find_map_by_name(obj, "feather_ops");
    struct bpf_map *cfg_map = bpf_object__find_map_by_name(obj, "cfg_map");
    struct bpf_map *cg_map  = bpf_object__find_map_by_name(obj, "cg_tier_map");
    struct bpf_map *st_map  = bpf_object__find_map_by_name(obj, "stats_map");

    if (!ops_map || !cfg_map || !cg_map || !st_map) {
        fprintf(stderr, "scx_feather: missing required BPF maps\n");
        bpf_object__close(obj);
        reply("err=missing_maps\n");
        return 1;
    }

    int cfg_fd = bpf_map__fd(cfg_map);
    int cg_fd  = bpf_map__fd(cg_map);
    int st_fd  = bpf_map__fd(st_map);
    int ncpus  = libbpf_num_possible_cpus();
    if (ncpus <= 0 || ncpus > SCX_FEATHER_MAX_CPUS)
        ncpus = SCX_FEATHER_MAX_CPUS;

    struct bpf_link *link = NULL;
    reply("ok=ready\n");

    char line[1024];
    while (!g_stop) {
        struct pollfd pfd = { .fd = STDIN_FILENO, .events = POLLIN };
        int pr = poll(&pfd, 1, 1000);
        if (pr < 0) {
            if (errno == EINTR)
                continue;
            break;
        }
        if (pr == 0) {
            /* 定期检查内核是否因 watchdog 退出了我们的 struct_ops */
            if (link && read_scx_enabled_state() == 0) {
                bpf_link__destroy(link);
                link = NULL;
            }
            continue;
        }
        if (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) {
            if (!(pfd.revents & POLLIN))
                break;
        }
        if (!fgets(line, sizeof(line), stdin))
            break;

        size_t len = strlen(line);
        while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r'))
            line[--len] = '\0';
        if (len == 0)
            continue;

        if (strncmp(line, "cfg ", 4) == 0) {
            struct ft_scx_cfg c;
            memset(&c, 0, sizeof(c));
            c.perf_cpu_cap = 1024;
            int n = sscanf(
                line + 4,
                "%llx %llx %llx %llx %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u",
                (unsigned long long *)&c.perf_mask,
                (unsigned long long *)&c.prime_mask,
                (unsigned long long *)&c.bg_mask,
                (unsigned long long *)&c.all_mask,
                &c.nr_cpus, &c.mode, &c.interactive, &c.launching,
                &c.fg_tgid, &c.sf_tgid,
                &c.slice_crit_ns, &c.slice_fg_ns, &c.slice_bg_ns,
                &c.perf_cap, &c.prime_cap, &c.bg_cap,
                &c.touch_floor, &c.launch_floor, &c.util_margin_pct,
                &c.prime_util_thresh, &c.compact_enable,
                &c.thermal_headroom, &c.preempt_crit, &c.low_batt,
                &c.perf_cpu_cap, &c.ime_tgid
            );
            if (n < 24 || n > 26) {
                reply("err=bad_cfg\n");
                continue;
            }
            if (c.perf_cpu_cap < 256 || c.perf_cpu_cap > 1024)
                c.perf_cpu_cap = 1024;
            uint32_t zero = 0;
            if (bpf_map_update_elem(cfg_fd, &zero, &c, BPF_ANY) == 0)
                reply("ok=cfg\n");
            else
                reply("err=cfg_update\n");
        } else if (strncmp(line, "cg ", 3) == 0) {
            unsigned long long kn_id = 0;
            unsigned int tier = 1;
            if (sscanf(line + 3, "%llu %u", &kn_id, &tier) != 2 || kn_id == 0 || tier > 2) {
                reply("err=bad_cg\n");
                continue;
            }
            uint64_t k = (uint64_t)kn_id;
            uint32_t v = (uint32_t)tier;
            if (bpf_map_update_elem(cg_fd, &k, &v, BPF_ANY) == 0)
                reply("ok=cg\n");
            else
                reply("err=cg_update\n");
        } else if (strcmp(line, "attach") == 0) {
            if (link) {
                if (read_scx_enabled_state() == 1) {
                    reply("ok=attached\n");
                    continue;
                }
                bpf_link__destroy(link);
                link = NULL;
            }
            if (read_scx_enabled_state() == 1) {
                reply("err=busy\n");
                continue;
            }
            link = bpf_map__attach_struct_ops(ops_map);
            if (!link) {
                int e = errno;
                fprintf(stderr, "scx_feather: attach_struct_ops failed: %d (%s)\n", e, strerror(e));
                if (e == EBUSY)
                    reply("err=busy\n");
                else
                    reply("err=attach_failed\n");
            } else {
                reply("ok=attached\n");
            }
        } else if (strcmp(line, "detach") == 0) {
            if (link) {
                bpf_link__destroy(link);
                link = NULL;
            }
            reply("ok=detached\n");
        } else if (strcmp(line, "stats") == 0) {
            uint64_t vals[SCX_FEATHER_MAX_CPUS];
            uint64_t sums[FT_STAT_MAX] = {0};
            for (uint32_t i = 0; i < FT_STAT_MAX; i++) {
                memset(vals, 0, sizeof(vals));
                if (bpf_map_lookup_elem(st_fd, &i, vals) == 0) {
                    for (int c = 0; c < ncpus; c++)
                        sums[i] += vals[c];
                }
            }
            int attached = (link != NULL && read_scx_enabled_state() == 1) ? 1 : 0;
            printf("ok=stats attached=%d local=%llu global=%llu crit=%llu perf=%llu prime=%llu bg=%llu preempt=%llu starve=%llu cpuperf=%llu pskip=%llu bgrot=%llu tctxfb=%llu\n",
                   attached,
                   (unsigned long long)sums[FT_STAT_LOCAL],
                   (unsigned long long)sums[FT_STAT_GLOBAL],
                   (unsigned long long)sums[FT_STAT_CRIT],
                   (unsigned long long)sums[FT_STAT_PERF],
                   (unsigned long long)sums[FT_STAT_PRIME],
                   (unsigned long long)sums[FT_STAT_BG],
                   (unsigned long long)sums[FT_STAT_PREEMPT],
                   (unsigned long long)sums[FT_STAT_STARVE],
                   (unsigned long long)sums[FT_STAT_CPUPERF],
                   (unsigned long long)sums[FT_STAT_PREEMPT_SKIP],
                   (unsigned long long)sums[FT_STAT_BG_ROTATE],
                   (unsigned long long)sums[FT_STAT_TCTX_FALLBACK]);
            fflush(stdout);
        } else if (strcmp(line, "quit") == 0) {
            reply("ok=bye\n");
            break;
        } else {
            reply("err=unknown\n");
        }
    }

    if (link) {
        bpf_link__destroy(link);
        link = NULL;
    }
    bpf_object__close(obj);
    return 0;
}
