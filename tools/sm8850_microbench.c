// SPDX-License-Identifier: GPL-2.0-only
/*
 * sm8850_microbench.c —— Snapdragon SM8850 (ARM64) 精密 CPU 微基准测试套件
 *
 * 子命令：
 *   compute  <cpu_list> <iters_m>         纯计算密集型（INT64+FP64 FMA 混合，单位 GOPS）
 *   latency  <cpu> <kb> <steps>           Sattolo 随机单环指针追逐（测 L1/L2/SLC/DRAM 延迟 ns）
 *   stream   <cpu_list> <mb> <passes>     64B 对齐 STREAM Triad 内存带宽（单位 GB/s）
 *   mixed    <cpu_list> <iters_k>         计算 + 4MB 随机访问 + 流式拷贝混合负载（单位 Kops/s）
 *   pingpong <cpu_a> <cpu_b> <roundtrips> 跨核 64B 缓存行原子乒乓（单程一致性延迟 ns）
 *   burn     <cpu_list> <dur_ms>          定长满载计算（用于 DVFS 频点扫描吞吐与稳态功耗采集）
 *
 * 编译（WSL 静态 AArch64）：
 *   aarch64-linux-gnu-gcc -O3 -static -pthread -march=armv8.2-a sm8850_microbench.c -o sm8850_microbench
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static inline uint64_t now_ns(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC_RAW, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int pin_cpu(int cpu)
{
    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(cpu, &set);
    return sched_setaffinity(0, sizeof(set), &set);
}

static int parse_cpulist(const char *s, int *out, int max_n)
{
    int n = 0;
    const char *p = s;
    while (*p && n < max_n) {
        char *end = NULL;
        long a = strtol(p, &end, 10);
        if (end == p)
            break;
        if (*end == '-') {
            char *end2 = NULL;
            long b = strtol(end + 1, &end2, 10);
            if (end2 == end + 1)
                break;
            for (long c = a; c <= b && n < max_n; c++)
                out[n++] = (int)c;
            p = (*end2 == ',') ? end2 + 1 : end2;
        } else {
            out[n++] = (int)a;
            p = (*end == ',') ? end + 1 : end;
        }
    }
    return n;
}

/* ---- 1. Compute-Intensive (INT64 + FP64 FMA, 32 ops / inner step) ---- */
struct compute_arg {
    int cpu;
    uint64_t iters;      /* 0 => timed burn */
    uint64_t dur_ns;
    pthread_barrier_t *bar;
    double elapsed_ms;
    uint64_t ops_done;
    double sink;
};

static void *compute_worker(void *vp)
{
    struct compute_arg *a = (struct compute_arg *)vp;
    pin_cpu(a->cpu);
    pthread_barrier_wait(a->bar);

    uint64_t t0 = now_ns();
    double f0 = 1.000001 + a->cpu * 0.001, f1 = 1.000002, f2 = 1.000003, f3 = 1.000004;
    double f4 = 0.999999, f5 = 0.999998, f6 = 0.999997, f7 = 0.999996;
    const double c0 = 1.0000001, c1 = 0.9999999;
    uint64_t x0 = 0x123456789abcdef0ULL ^ (uint64_t)a->cpu;
    uint64_t x1 = 0xfedcba9876543210ULL + (uint64_t)a->cpu;
    uint64_t x2 = 0x0f0f0f0f0f0f0f0fULL;
    uint64_t x3 = 0xa5a5a5a5a5a5a5a5ULL;

    uint64_t total_steps = 0;
    if (a->iters > 0) {
        uint64_t lim = a->iters;
        for (uint64_t i = 0; i < lim; i++) {
            /* 8 FP64 FMAs (16 FLOPs) + 16 INT64 ALU ops = 32 ops/iter */
            f0 = f0 * c0 + f4; f1 = f1 * c1 + f5;
            f2 = f2 * c0 + f6; f3 = f3 * c1 + f7;
            f4 = f4 * c1 + f0; f5 = f5 * c0 + f1;
            f6 = f6 * c1 + f2; f7 = f7 * c0 + f3;
            x0 ^= (x0 << 13); x0 += x1; x1 ^= (x1 >> 7); x1 += x2;
            x2 ^= (x2 << 17); x2 += x3; x3 ^= (x3 >> 11); x3 += x0;
            x0 += 0x9e3779b97f4a7c15ULL; x1 ^= x0;
            x2 += 0xbf58476d1ce4e5b9ULL; x3 ^= x2;
        }
        total_steps = lim;
    } else {
        uint64_t deadline = t0 + a->dur_ns;
        while (now_ns() < deadline) {
            for (uint64_t i = 0; i < 200000ULL; i++) {
                f0 = f0 * c0 + f4; f1 = f1 * c1 + f5;
                f2 = f2 * c0 + f6; f3 = f3 * c1 + f7;
                f4 = f4 * c1 + f0; f5 = f5 * c0 + f1;
                f6 = f6 * c1 + f2; f7 = f7 * c0 + f3;
                x0 ^= (x0 << 13); x0 += x1; x1 ^= (x1 >> 7); x1 += x2;
                x2 ^= (x2 << 17); x2 += x3; x3 ^= (x3 >> 11); x3 += x0;
                x0 += 0x9e3779b97f4a7c15ULL; x1 ^= x0;
                x2 += 0xbf58476d1ce4e5b9ULL; x3 ^= x2;
            }
            total_steps += 200000ULL;
            /* Keep floats bounded */
            if (f0 > 1e100 || f0 < -1e100) { f0 = 1.001; f1 = 1.002; f2 = 1.003; f3 = 1.004; f4 = 0.999; f5 = 0.998; f6 = 0.997; f7 = 0.996; }
        }
    }
    uint64_t t1 = now_ns();
    a->elapsed_ms = (double)(t1 - t0) / 1e6;
    a->ops_done = total_steps * 32ULL;
    a->sink = f0 + f1 + f2 + f3 + (double)(x0 ^ x1 ^ x2 ^ x3);
    return NULL;
}

static int run_compute_or_burn(const char *cpustr, uint64_t param, int is_burn)
{
    int cpus[16];
    int n = parse_cpulist(cpustr, cpus, 16);
    if (n <= 0)
        return 2;
    pthread_t th[16];
    struct compute_arg args[16];
    pthread_barrier_t bar;
    pthread_barrier_init(&bar, NULL, (unsigned)n);
    for (int i = 0; i < n; i++) {
        memset(&args[i], 0, sizeof(args[i]));
        args[i].cpu = cpus[i];
        args[i].iters = is_burn ? 0 : (param * 1000000ULL);
        args[i].dur_ns = is_burn ? (param * 1000000ULL) : 0;
        args[i].bar = &bar;
        pthread_create(&th[i], NULL, compute_worker, &args[i]);
    }
    double max_ms = 0, min_ms = 1e18, sink = 0;
    uint64_t tot_ops = 0;
    for (int i = 0; i < n; i++) {
        pthread_join(th[i], NULL);
        if (args[i].elapsed_ms > max_ms) max_ms = args[i].elapsed_ms;
        if (args[i].elapsed_ms < min_ms) min_ms = args[i].elapsed_ms;
        tot_ops += args[i].ops_done;
        sink += args[i].sink;
    }
    pthread_barrier_destroy(&bar);
    double gops = (double)tot_ops / (max_ms * 1e6);
    printf("mode=%s cpus=%s n=%d wall_ms=%.3f min_ms=%.3f gops=%.3f sink=%.1f\n",
           is_burn ? "burn" : "compute", cpustr, n, max_ms, min_ms, gops, sink == 0.0 ? 0.0 : 1.0);
    return 0;
}

/* ---- 2. Pointer-Chasing Latency (64B Cache-Line Sattolo Random Cycle) ---- */
static uint64_t xorshift64(uint64_t *s)
{
    uint64_t x = *s;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *s = x;
    return x;
}

static int run_latency(int cpu, size_t kb, uint64_t steps)
{
    pin_cpu(cpu);
    size_t bytes = kb * 1024ULL;
    size_t n_lines = bytes / 64;
    if (n_lines < 4)
        n_lines = 4;

    void **buf = NULL;
    if (posix_memalign((void **)&buf, 4096, n_lines * 64) != 0 || !buf)
        return 1;
    memset(buf, 0, n_lines * 64);

    /* Sattolo's algorithm: guaranteed single Hamiltonian cycle over all n_lines cache lines */
    size_t *perm = (size_t *)malloc(n_lines * sizeof(size_t));
    if (!perm) {
        free(buf);
        return 1;
    }
    for (size_t i = 0; i < n_lines; i++)
        perm[i] = i;
    uint64_t rng = 0xdeadbeefcafebabeULL ^ (uint64_t)kb ^ ((uint64_t)cpu << 32);
    for (size_t i = n_lines - 1; i > 0; i--) {
        size_t j = (size_t)(xorshift64(&rng) % i);
        size_t tmp = perm[i];
        perm[i] = perm[j];
        perm[j] = tmp;
    }
    /* Each cache line is 8 pointers (64 bytes); store next pointer at offset 0 of line */
    for (size_t i = 0; i < n_lines; i++) {
        size_t cur = perm[i];
        size_t nxt = perm[(i + 1) % n_lines];
        buf[cur * 8] = (void *)&buf[nxt * 8];
    }
    free(perm);

    /* Warmup */
    void **p = (void **)&buf[0];
    size_t warm = n_lines < 262144 ? n_lines * 2 : n_lines;
    for (size_t i = 0; i < warm; i++)
        p = (void **)(*p);

    uint64_t chunks = steps / 16;
    if (chunks < 1000) chunks = 1000;
    uint64_t t0 = now_ns();
    for (uint64_t i = 0; i < chunks; i++) {
        p = (void **)(*p); p = (void **)(*p); p = (void **)(*p); p = (void **)(*p);
        p = (void **)(*p); p = (void **)(*p); p = (void **)(*p); p = (void **)(*p);
        p = (void **)(*p); p = (void **)(*p); p = (void **)(*p); p = (void **)(*p);
        p = (void **)(*p); p = (void **)(*p); p = (void **)(*p); p = (void **)(*p);
    }
    uint64_t t1 = now_ns();
    double ns_per = (double)(t1 - t0) / (double)(chunks * 16ULL);
    printf("mode=latency cpu=%d kb=%zu lines=%zu steps=%llu ns=%.3f wall_ms=%.3f sink=%p\n",
           cpu, kb, n_lines, (unsigned long long)(chunks * 16ULL), ns_per, (double)(t1 - t0) / 1e6, (void *)p);
    free(buf);
    return 0;
}

/* ---- 2b. Anti-DMP Index-Chasing Latency (XOR-obfuscated indices defeat hardware DMP!) ---- */
static int run_latidx(int cpu, size_t kb, uint64_t steps)
{
    pin_cpu(cpu);
    size_t bytes = kb * 1024ULL;
    size_t n_lines = bytes / 64;
    if (n_lines < 4)
        n_lines = 4;

    uint32_t *buf = NULL;
    if (posix_memalign((void **)&buf, 4096, n_lines * 64) != 0 || !buf)
        return 1;
    memset(buf, 0, n_lines * 64);

    size_t *perm = (size_t *)malloc(n_lines * sizeof(size_t));
    if (!perm) {
        free(buf);
        return 1;
    }
    for (size_t i = 0; i < n_lines; i++)
        perm[i] = i;
    uint64_t rng = 0x13579bdf2468ace0ULL ^ (uint64_t)kb ^ ((uint64_t)cpu << 32);
    for (size_t i = n_lines - 1; i > 0; i--) {
        size_t j = (size_t)(xorshift64(&rng) % i);
        size_t tmp = perm[i];
        perm[i] = perm[j];
        perm[j] = tmp;
    }
    const uint32_t mask = 0xa5a55a5aU;
    for (size_t i = 0; i < n_lines; i++) {
        size_t cur = perm[i];
        size_t nxt = perm[(i + 1) % n_lines];
        /* Store XOR-obfuscated cache-line index (not a valid pointer => defeats DMP!) */
        buf[cur * 16] = (uint32_t)nxt ^ mask;
    }
    free(perm);

    uint32_t idx = 0;
    size_t warm = n_lines < 262144 ? n_lines * 2 : n_lines;
    for (size_t i = 0; i < warm; i++)
        idx = buf[(size_t)idx * 16] ^ mask;

    uint64_t chunks = steps / 16;
    if (chunks < 1000) chunks = 1000;
    uint64_t t0 = now_ns();
    for (uint64_t i = 0; i < chunks; i++) {
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
        idx = buf[(size_t)idx * 16] ^ mask; idx = buf[(size_t)idx * 16] ^ mask;
    }
    uint64_t t1 = now_ns();
    double ns_per = (double)(t1 - t0) / (double)(chunks * 16ULL);
    printf("mode=latidx cpu=%d kb=%zu lines=%zu steps=%llu ns=%.3f wall_ms=%.3f sink=%u\n",
           cpu, kb, n_lines, (unsigned long long)(chunks * 16ULL), ns_per, (double)(t1 - t0) / 1e6, idx);
    free(buf);
    return 0;
}

/* ---- 3. STREAM Triad (Memory Bandwidth GB/s) ---- */
struct stream_arg {
    int cpu;
    double *a, *b, *c;
    size_t start, count;
    int passes;
    pthread_barrier_t *bar;
    double elapsed_ms;
};

static void *stream_worker(void *vp)
{
    struct stream_arg *s = (struct stream_arg *)vp;
    pin_cpu(s->cpu);
    const double scalar = 3.14159265358979;
    /* Touch own slice first (first-touch page fault before timing) */
    for (size_t i = s->start; i < s->start + s->count; i++) {
        s->a[i] = 0.0;
        s->b[i] = 1.5;
        s->c[i] = 2.5;
    }
    pthread_barrier_wait(s->bar);
    uint64_t t0 = now_ns();
    for (int p = 0; p < s->passes; p++) {
        double *restrict a = s->a + s->start;
        const double *restrict b = s->b + s->start;
        const double *restrict c = s->c + s->start;
        size_t cnt = s->count;
        for (size_t i = 0; i < cnt; i++)
            a[i] = b[i] + scalar * c[i];
    }
    uint64_t t1 = now_ns();
    s->elapsed_ms = (double)(t1 - t0) / 1e6;
    return NULL;
}

static int run_stream(const char *cpustr, size_t mb_per_arr, int passes)
{
    int cpus[16];
    int n = parse_cpulist(cpustr, cpus, 16);
    if (n <= 0)
        return 2;
    size_t elems = (mb_per_arr * 1024ULL * 1024ULL) / sizeof(double);
    double *a = NULL, *b = NULL, *c = NULL;
    if (posix_memalign((void **)&a, 4096, elems * sizeof(double)) ||
        posix_memalign((void **)&b, 4096, elems * sizeof(double)) ||
        posix_memalign((void **)&c, 4096, elems * sizeof(double))) {
        free(a); free(b); free(c);
        return 1;
    }
    pthread_t th[16];
    struct stream_arg args[16];
    pthread_barrier_t bar;
    pthread_barrier_init(&bar, NULL, (unsigned)n);
    size_t chunk = elems / (size_t)n;
    for (int i = 0; i < n; i++) {
        args[i].cpu = cpus[i];
        args[i].a = a; args[i].b = b; args[i].c = c;
        args[i].start = (size_t)i * chunk;
        args[i].count = (i == n - 1) ? (elems - args[i].start) : chunk;
        args[i].passes = passes;
        args[i].bar = &bar;
        pthread_create(&th[i], NULL, stream_worker, &args[i]);
    }
    double max_ms = 0;
    for (int i = 0; i < n; i++) {
        pthread_join(th[i], NULL);
        if (args[i].elapsed_ms > max_ms) max_ms = args[i].elapsed_ms;
    }
    pthread_barrier_destroy(&bar);
    /* STREAM Triad moves 3 arrays (2 reads + 1 write = 24 bytes/elem, excluding write-allocate) */
    double total_gb = (double)elems * 24.0 * (double)passes / 1e9;
    double gbps = total_gb / (max_ms / 1000.0);
    printf("mode=stream cpus=%s n=%d arr_mb=%zu passes=%d wall_ms=%.3f gbps=%.3f sink=%.1f\n",
           cpustr, n, mb_per_arr, passes, max_ms, gbps, a[elems / 2]);
    free(a); free(b); free(c);
    return 0;
}

/* ---- 4. Mixed Workload (Random L2/DRAM Chase + ALU + Copy) ---- */
struct mixed_arg {
    int cpu;
    uint64_t iters;
    pthread_barrier_t *bar;
    double elapsed_ms;
    uint64_t sink;
};

static void *mixed_worker(void *vp)
{
    struct mixed_arg *m = (struct mixed_arg *)vp;
    pin_cpu(m->cpu);
    const size_t n_idx = 1 << 18; /* 262144 x 64B = 16 MiB per thread (spills L2 into SLC/DRAM) */
    uint32_t *ring = NULL;
    if (posix_memalign((void **)&ring, 4096, n_idx * 64) != 0 || !ring)
        return NULL;
    uint64_t rng = 0x55aa123456789abcULL ^ (uint64_t)m->cpu;
    for (size_t i = 0; i < n_idx; i++)
        ring[i * 16] = (uint32_t)(xorshift64(&rng) & (n_idx - 1));
    uint64_t scratch[64];
    for (int i = 0; i < 64; i++) scratch[i] = (uint64_t)i * 7 + 1;

    pthread_barrier_wait(m->bar);
    uint64_t t0 = now_ns();
    uint32_t idx = 0;
    uint64_t acc = 1;
    double fp = 1.01;
    for (uint64_t it = 0; it < m->iters; it++) {
        /* 8 random cache-line hops + 16 ALU/FP + 512B local copy */
        for (int k = 0; k < 8; k++) {
            idx = ring[(size_t)idx * 16];
            acc = (acc * 6364136223846793005ULL + idx) ^ (acc >> 19);
            fp = fp * 1.0000003 + (double)(idx & 15);
        }
        for (int j = 0; j < 32; j++)
            scratch[j + 32] = scratch[j] ^ acc;
        if (fp > 1e50) fp = 1.01;
    }
    uint64_t t1 = now_ns();
    m->elapsed_ms = (double)(t1 - t0) / 1e6;
    m->sink = acc ^ scratch[63] ^ (uint64_t)fp;
    free(ring);
    return NULL;
}

static int run_mixed(const char *cpustr, uint64_t iters_k)
{
    int cpus[16];
    int n = parse_cpulist(cpustr, cpus, 16);
    if (n <= 0)
        return 2;
    pthread_t th[16];
    struct mixed_arg args[16];
    pthread_barrier_t bar;
    pthread_barrier_init(&bar, NULL, (unsigned)n);
    for (int i = 0; i < n; i++) {
        args[i].cpu = cpus[i];
        args[i].iters = iters_k * 1000ULL;
        args[i].bar = &bar;
        args[i].elapsed_ms = 0;
        args[i].sink = 0;
        pthread_create(&th[i], NULL, mixed_worker, &args[i]);
    }
    double max_ms = 0;
    uint64_t sink = 0;
    for (int i = 0; i < n; i++) {
        pthread_join(th[i], NULL);
        if (args[i].elapsed_ms > max_ms) max_ms = args[i].elapsed_ms;
        sink ^= args[i].sink;
    }
    pthread_barrier_destroy(&bar);
    double kops = (double)(iters_k * (uint64_t)n) / (max_ms / 1000.0);
    printf("mode=mixed cpus=%s n=%d iters_k=%llu wall_ms=%.3f kops_s=%.2f sink=%llu\n",
           cpustr, n, (unsigned long long)iters_k, max_ms, kops, (unsigned long long)(sink & 1));
    return 0;
}

/* ---- 5. Inter-Core Cache-Line Ping-Pong Coherency Latency ---- */
struct pp_shared {
    _Alignas(64) atomic_uint flag;
    _Alignas(64) int cpu_b;
    uint64_t roundtrips;
    pthread_barrier_t bar;
};

static void *pp_slave(void *vp)
{
    struct pp_shared *s = (struct pp_shared *)vp;
    pin_cpu(s->cpu_b);
    pthread_barrier_wait(&s->bar);
    for (uint64_t i = 0; i < s->roundtrips; i++) {
        while (atomic_load_explicit(&s->flag, memory_order_acquire) != 1)
            __asm__ volatile("yield" ::: "memory");
        atomic_store_explicit(&s->flag, 0, memory_order_release);
    }
    return NULL;
}

static int run_pingpong(int cpu_a, int cpu_b, uint64_t roundtrips)
{
    struct pp_shared s;
    atomic_init(&s.flag, 0);
    s.cpu_b = cpu_b;
    s.roundtrips = roundtrips;
    pthread_barrier_init(&s.bar, NULL, 2);

    pthread_t th;
    pthread_create(&th, NULL, pp_slave, &s);
    pin_cpu(cpu_a);
    pthread_barrier_wait(&s.bar);

    /* Warmup 5000 roundtrips */
    uint64_t warm = roundtrips > 20000 ? 5000 : 1000;
    for (uint64_t i = 0; i < warm; i++) {
        atomic_store_explicit(&s.flag, 1, memory_order_release);
        while (atomic_load_explicit(&s.flag, memory_order_acquire) != 0)
            __asm__ volatile("yield" ::: "memory");
    }
    uint64_t t0 = now_ns();
    for (uint64_t i = warm; i < roundtrips; i++) {
        atomic_store_explicit(&s.flag, 1, memory_order_release);
        while (atomic_load_explicit(&s.flag, memory_order_acquire) != 0)
            __asm__ volatile("yield" ::: "memory");
    }
    uint64_t t1 = now_ns();
    pthread_join(th, NULL);
    pthread_barrier_destroy(&s.bar);

    uint64_t measured_rt = roundtrips - warm;
    double oneway_ns = (double)(t1 - t0) / (double)(measured_rt * 2ULL);
    printf("mode=pingpong cpu_a=%d cpu_b=%d rt=%llu oneway_ns=%.2f rtt_ns=%.2f\n",
           cpu_a, cpu_b, (unsigned long long)measured_rt, oneway_ns, oneway_ns * 2.0);
    return 0;
}

int main(int argc, char **argv)
{
    if (argc < 3) {
        fprintf(stderr, "usage: sm8850_microbench <compute|burn|latency|stream|mixed|pingpong> ...\n");
        return 2;
    }
    if (strcmp(argv[1], "compute") == 0 && argc >= 4)
        return run_compute_or_burn(argv[2], strtoull(argv[3], NULL, 10), 0);
    if (strcmp(argv[1], "burn") == 0 && argc >= 4)
        return run_compute_or_burn(argv[2], strtoull(argv[3], NULL, 10), 1);
    if (strcmp(argv[1], "latency") == 0 && argc >= 5)
        return run_latency(atoi(argv[2]), (size_t)strtoull(argv[3], NULL, 10), strtoull(argv[4], NULL, 10));
    if (strcmp(argv[1], "latidx") == 0 && argc >= 5)
        return run_latidx(atoi(argv[2]), (size_t)strtoull(argv[3], NULL, 10), strtoull(argv[4], NULL, 10));
    if (strcmp(argv[1], "stream") == 0 && argc >= 5)
        return run_stream(argv[2], (size_t)strtoull(argv[3], NULL, 10), atoi(argv[4]));
    if (strcmp(argv[1], "mixed") == 0 && argc >= 4)
        return run_mixed(argv[2], strtoull(argv[3], NULL, 10));
    if (strcmp(argv[1], "pingpong") == 0 && argc >= 5)
        return run_pingpong(atoi(argv[2]), atoi(argv[3]), strtoull(argv[4], NULL, 10));
    fprintf(stderr, "bad args\n");
    return 2;
}
