#!/usr/bin/env python3
"""End-to-end regressions for FeatherTune Core Allocation dual-engine."""
import http.client
import os
import pathlib
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent


def find_bin():
    for cand in [
        os.environ.get("FEATHER_BIN", ""),
        str(ROOT / "target/debug/feather"),
        str(ROOT / "target/release/feather"),
    ]:
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand
    raise SystemExit("FEATHER_BIN not built; run cargo build first")


def write_text(path: pathlib.Path, text: str):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def read_text(path: pathlib.Path) -> str:
    return path.read_text(encoding="utf-8").strip() if path.exists() else ""


class FakeSm8850Env:
    """Simulates a Snapdragon SM8850 (6+2, policy0=0..5, policy6=6..7) topology with fake proc/cpuset/hmbird."""

    def __init__(self, tmp: pathlib.Path):
        self.root = tmp
        self.sys = tmp / "sys"
        self.proc = tmp / "proc"
        self.dev = tmp / "dev"
        self.data = tmp / "data"
        self.mod = tmp / "mod"
        self.cpu = self.sys / "devices/system/cpu"
        self.cg = tmp / "cpuset"
        self.cpuctl = tmp / "cpuctl"
        self.hm = self.proc / "sys/hmbird_II"
        for d in (self.sys, self.proc, self.dev, self.data, self.mod, self.cpu, self.cg, self.cpuctl, self.hm):
            d.mkdir(parents=True, exist_ok=True)

        # 6+2 topology: policy0 = 0..5 (perf, cap 700), policy6 = 6..7 (prime, cap 1024)
        for name, cpus, maxf, cap in [
            ("policy0", "0 1 2 3 4 5", 3628800, 700),
            ("policy6", "6 7", 4608000, 1024),
        ]:
            p = self.cpu / "cpufreq" / name
            p.mkdir(parents=True, exist_ok=True)
            write_text(p / "cpuinfo_max_freq", f"{maxf}\n")
            write_text(p / "cpuinfo_min_freq", "768000\n")
            write_text(p / "scaling_max_freq", f"{maxf}\n")
            write_text(p / "scaling_min_freq", "768000\n")
            write_text(p / "scaling_cur_freq", "1800000\n")
            write_text(p / "scaling_governor", "walt\n")
            write_text(p / "scaling_available_frequencies", f"768000 1800000 2800000 {maxf}\n")
            write_text(p / "related_cpus", f"{cpus}\n")
            write_text(p / "affected_cpus", f"{cpus}\n")
            for c in cpus.split():
                write_text(self.cpu / f"cpu{c}/cpu_capacity", f"{cap}\n")

        write_text(self.cpu / "present", "0-7\n")
        write_text(self.cpu / "online", "0-7\n")
        write_text(self.sys / "class/backlight/panel0-backlight/brightness", "500\n")
        write_text(self.sys / "class/power_supply/battery/capacity", "80\n")
        write_text(self.sys / "class/power_supply/battery/temp", "320\n")
        write_text(self.sys / "class/power_supply/battery/status", "Discharging\n")

        # Fake cpuset root & Android groups
        write_text(self.cg / "cpus", "0-7\n")
        write_text(self.cg / "mems", "0\n")
        for g in ("background", "system-background", "foreground", "top-app"):
            (self.cg / g).mkdir(parents=True, exist_ok=True)
            (self.cpuctl / g).mkdir(parents=True, exist_ok=True)
            write_text(self.cg / g / "cpus", "0-7\n")
            write_text(self.cg / g / "mems", "0\n")
            write_text(self.cg / g / "cgroup.procs", "")
            write_text(self.cg / g / "tasks", "")
            write_text(self.cpuctl / g / "cpu.uclamp.max", "max\n")

        # Fake boot_id & /proc/stat
        write_text(self.proc / "sys/kernel/random/boot_id", "11111111-2222-3333-4444-555555555555\n")
        self.set_cpu_stat([100] * 8, [1000] * 8)

        # Fake hmbird_II task prop nodes
        for n in ("prefer_cpu", "prefer_cluster", "prefer_preempt", "prefer_idle", "set_uclamp"):
            write_text(self.hm / n, "")

        # Configs
        write_text(
            self.data / "config.ini",
            "enable=1\nmode=auto\nadpf_enable=0\ncore_alloc=0\ncore_alloc_cpuset=1\ncore_alloc_game_yield=1\n",
        )
        write_text(self.data / "games.conf", "com.tencent.tmgp.sgame\ncom.netease.yyslscn\n")
        write_text(self.data / "rules.conf", "")
        write_text(self.data / "corealloc.conf", "")
        write_text(self.data / "apps.conf", "")

    def set_cpu_stat(self, busy_list, total_list):
        lines = ["cpu  0 0 0 0 0 0 0 0"]
        for i, (b, t) in enumerate(zip(busy_list, total_list)):
            idle = max(0, t - b)
            lines.append(f"cpu{i} {b} 0 0 {idle} 0 0 0 0")
        write_text(self.proc / "stat", "\n".join(lines) + "\n")

    def set_fg_app(self, pid: int, pkg: str, threads):
        """threads: list of (tid, comm, utime, starttime, cpu, cpuset_rel)"""
        pdir = self.proc / str(pid)
        write_text(pdir / "cmdline", pkg + "\0")
        write_text(pdir / "comm", pkg[:15] + "\n")
        write_text(pdir / "oom_score_adj", "0\n")
        write_text(pdir / "cpuset", "/top-app\n")
        for tid, comm, utime, stime, cpu, cs in threads:
            tdir = pdir / "task" / str(tid)
            write_text(tdir / "comm", comm + "\n")
            write_text(tdir / "cpuset", cs + "\n")
            # Build valid Linux /proc/<pid>/task/<tid>/stat (fields 1..39)
            # f3..f13 (11 fields), f14=utime, f15=stime(0), f16..f21 (6 fields), f22=starttime, f23..f38 (16 fields), f39=processor
            f3_13 = ["S"] + ["0"] * 10
            f16_21 = ["0"] * 6
            f23_38 = ["0"] * 16
            stat_line = f"{tid} ({comm}) " + " ".join(f3_13 + [str(utime), "0"] + f16_21 + [str(stime)] + f23_38 + [str(cpu)]) + "\n"
            write_text(tdir / "stat", stat_line)
        write_text(self.cg / "top-app/cgroup.procs", f"{pid}\n")

    def env(self, port: int):
        e = os.environ.copy()
        e.update({
            "FEATHER_DATA": str(self.data),
            "FEATHER_MODDIR": str(self.mod),
            "FEATHER_CPU_ROOT": str(self.cpu),
            "FEATHER_CGROUP_ROOT": str(self.cg),
            "FEATHER_CPUCTL_ROOT": str(self.cpuctl),
            "FEATHER_SYS_ROOT": str(self.sys),
            "FEATHER_PROC_ROOT": str(self.proc),
            "FEATHER_DEV_ROOT": str(self.dev),
            "FEATHER_HMBIRD_SYS": str(self.hm),
            "FEATHER_HTTP_PORT": str(port),
        })
        return e


class CoreAllocTests(unittest.TestCase):
    def setUp(self):
        self.bin = find_bin()
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="ft_ca_"))
        self.fake = FakeSm8850Env(self.tmp)
        self.port = 26000 + (abs(hash(self._testMethodName)) % 4000)
        self.env = self.fake.env(self.port)
        self.proc = None

    def tearDown(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def start_daemon(self):
        self.proc = subprocess.Popen(
            [self.bin, "run"], env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        sock = self.fake.data / "control.sock"
        for _ in range(60):
            if sock.exists():
                return
            time.sleep(0.05)
        self.fail("daemon did not bind control.sock")

    def cli(self, *args) -> str:
        return subprocess.check_output([self.bin, *args], env=self.env, text=True, timeout=6)

    def kv(self, *args) -> dict:
        out = {}
        for line in self.cli(*args).splitlines():
            if "=" in line:
                k, v = line.split("=", 1)
                out[k.strip()] = v.strip()
        return out

    def http_req(self, path: str, token: str = ""):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=6)
        try:
            hdrs = {"X-Feather-Token": token} if token else {}
            conn.request("GET", path, headers=hdrs)
            resp = conn.getresponse()
            return resp.status, resp.read().decode("utf-8", errors="replace")
        finally:
            conn.close()

    def test_01_default_off_zero_writes(self):
        """With core_alloc=0 (default), no /feathertune cpuset dirs or journal are created."""
        self.fake.set_fg_app(5000, "com.tencent.mm", [(5000, "com.tencent.mm", 10, 1001, 0, "/top-app")])
        write_text(self.fake.data / "corealloc.conf", "com.tencent.mm=perf\n")
        self.start_daemon()
        time.sleep(0.4)
        st = self.kv("status")
        self.assertEqual(st["cfg_core_alloc"], "0")
        self.assertEqual(st["core_alloc_mode"], "off")
        self.assertEqual(st["core_alloc_leased"], "0")
        self.assertFalse((self.fake.cg / "feathertune").exists())
        self.assertFalse((self.fake.data / ".corealloc.journal").exists())

    def test_02_static_pkg_and_thread_rules_cpuset_isolation_and_restore(self):
        """Static package fallback + thread glob moves threads into isolated cpuset, persists dual-baseline journal, and restores cleanly to /top-app."""
        self.fake.set_fg_app(
            5000,
            "com.tencent.mm",
            [
                (5000, "com.tencent.mm", 10, 1001, 0, "/top-app"),
                (5001, "RenderThread", 20, 1002, 6, "/top-app"),
                (5002, "Worker-1", 5, 1003, 1, "/top-app"),
            ],
        )
        self.start_daemon()
        self.cli("corealloc", "add", "com.tencent.mm=perf")
        self.cli("corealloc", "add", "com.tencent.mm{RenderThread}=prime")
        self.cli("set", "core_alloc", "1")
        time.sleep(0.25)

        st = self.kv("status")
        self.assertEqual(st["core_alloc_mode"], "static")
        self.assertEqual(st["core_alloc_backend"], "cpuset+affinity")
        self.assertEqual(st["core_alloc_leased"], "3")
        self.assertEqual(read_text(self.fake.cg / "feathertune/0-5/cpus"), "0-5")
        self.assertEqual(read_text(self.fake.cg / "feathertune/6-7/cpus"), "6-7")
        t_perf = read_text(self.fake.cg / "feathertune/0-5/tasks").splitlines()
        t_prime = read_text(self.fake.cg / "feathertune/6-7/tasks").splitlines()
        self.assertIn("5000", t_perf)
        self.assertIn("5002", t_perf)
        self.assertIn("5001", t_prime)

        jtxt = read_text(self.fake.data / ".corealloc.journal")
        self.assertIn("5000\t5001\t1002\t", jtxt)
        self.assertIn("\t/top-app", jtxt)

        # Disable core_alloc -> threads restored back to /top-app/tasks, feathertune cpuset & journal cleaned
        self.cli("set", "core_alloc", "0")
        time.sleep(0.2)
        st2 = self.kv("status")
        self.assertEqual(st2["core_alloc_leased"], "0")
        self.assertFalse((self.fake.cg / "feathertune").exists())
        self.assertFalse((self.fake.data / ".corealloc.journal").exists())
        restored_top = read_text(self.fake.cg / "top-app/tasks").splitlines()
        self.assertIn("5000", restored_top)
        self.assertIn("5001", restored_top)
        self.assertIn("5002", restored_top)

    def test_03_hmbird_game_official_yield_and_explicit_override(self):
        """Game in official mode yields to OnePlus hmbird_II by default; explicit game rule uses prefer_cpu/prefer_cluster and cleans up on disable."""
        write_text(self.fake.cpu / "cpufreq/policy0/scaling_governor", "hmbird_II\n")
        write_text(self.fake.cpu / "cpufreq/policy6/scaling_governor", "hmbird_II\n")
        self.fake.set_fg_app(
            6000,
            "com.tencent.tmgp.sgame",
            [
                (6000, "UnityMain", 50, 2001, 7, "/top-app"),
                (6001, "Job.worker 0", 30, 2002, 2, "/top-app"),
                (6002, "AudioOut_1", 5, 2003, 0, "/top-app"),
            ],
        )
        self.start_daemon()
        # Only global wildcard rule present -> official game MUST yield to hmbird_II!
        self.cli("corealloc", "add", "*{AudioOut_*}=low")
        self.cli("set", "core_alloc", "1")
        st_y = self.kv("status")
        self.assertEqual(st_y["profile"], "game")
        self.assertEqual(st_y["core_alloc_mode"], "yield_hmbird")
        self.assertEqual(st_y["core_alloc_leased"], "0")
        self.assertEqual(read_text(self.fake.hm / "prefer_cpu"), "")

        # Now add explicit game rules -> hmbird backend writes single-core prefer_cpu and multi-core prefer_cluster
        # (including wildcard *{AudioOut_*}=low now that explicit game rules opt out of yield_hmbird -> 3 leased threads)!
        self.cli("corealloc", "add", "com.tencent.tmgp.sgame{UnityMain}=prime1")
        self.cli("corealloc", "add", "com.tencent.tmgp.sgame{Job.worker*}=perf")
        st_o = self.kv("status")
        self.assertEqual(st_o["core_alloc_backend"], "hmbird")
        self.assertEqual(st_o["core_alloc_leased"], "3")
        self.assertEqual(read_text(self.fake.hm / "prefer_cpu"), "6000 0x80")
        self.assertIn(read_text(self.fake.hm / "prefer_cluster"), ("6001 0x1", "6002 0x1"))
        self.assertFalse((self.fake.cg / "feathertune").exists())

        # Disable -> clears hmbird props cleanly ("<tid> 0")
        self.cli("set", "core_alloc", "0")
        self.assertEqual(read_text(self.fake.hm / "prefer_cpu"), "6000 0")
        self.assertTrue(read_text(self.fake.hm / "prefer_cluster").endswith(" 0"))

    def test_04_core_ctl_isolated_parked_core_filtering(self):
        """Parked CPU7 in core_ctl_isolated is never targeted; prime1 safely widens to unparked CPU6 in same cluster."""
        write_text(self.fake.cpu / "core_ctl_isolated", "7\n")
        self.fake.set_fg_app(7000, "com.test.park", [(7000, "MainThread", 10, 3001, 6, "/top-app")])
        self.start_daemon()
        self.cli("corealloc", "add", "com.test.park{MainThread}=prime1")
        self.cli("set", "core_alloc", "1")
        st = self.kv("status")
        self.assertEqual(st["core_alloc_parked"], "0x80")
        self.assertEqual(st["core_alloc_leased"], "1")
        self.assertTrue((self.fake.cg / "feathertune/6/tasks").exists())
        self.assertFalse((self.fake.cg / "feathertune/7").exists())

    def test_05_dynamic_top2_and_auto_load_allocation(self):
        """top2:Thread- isolates top 2 heavy anonymous threads to prime1/prime2; Auto allocates heavy thread while exempting AudioOut."""
        self.fake.set_fg_app(
            8000,
            "com.netease.yyslscn",
            [
                (8001, "Thread-1", 100, 4001, 6, "/top-app"),
                (8002, "Thread-2", 100, 4002, 7, "/top-app"),
                (8003, "Thread-3", 100, 4003, 1, "/top-app"),
                (8004, "AudioOut_2", 100, 4004, 0, "/top-app"),
            ],
        )
        self.start_daemon()
        self.cli("corealloc", "add", "com.netease.yyslscn{top2:Thread-}=prime1|prime2")
        self.cli("set", "core_alloc", "1")
        time.sleep(0.35)
        # Advance utime ticks: Thread-1 (+70 ticks), Thread-2 (+50 ticks), Thread-3 (+1 tick), AudioOut_2 (+80 ticks, exempt!)
        self.fake.set_fg_app(
            8000,
            "com.netease.yyslscn",
            [
                (8001, "Thread-1", 170, 4001, 6, "/top-app"),
                (8002, "Thread-2", 150, 4002, 7, "/top-app"),
                (8003, "Thread-3", 101, 4003, 1, "/top-app"),
                (8004, "AudioOut_2", 180, 4004, 0, "/top-app"),
            ],
        )
        self.cli("apply")
        st = self.kv("status")
        self.assertEqual(st["core_alloc_mode"], "dynamic")
        self.assertIn("8001", read_text(self.fake.cg / "feathertune/7/tasks").splitlines())
        self.assertIn("8002", read_text(self.fake.cg / "feathertune/6/tasks").splitlines())
        self.assertEqual(st["core_alloc_leased"], "2")

        # Switch to Auto app with custom tiers
        self.fake.set_fg_app(
            8100,
            "com.test.autoapp",
            [
                (8101, "HeavyWorker", 100, 4101, 7, "/top-app"),
                (8102, "AudioOut_3", 100, 4102, 0, "/top-app"),
            ],
        )
        self.cli("corealloc", "set", "com.test.autoapp", "auto(5:low|30:perf|60:prime)")
        time.sleep(0.35)
        self.fake.set_fg_app(
            8100,
            "com.test.autoapp",
            [
                (8101, "HeavyWorker", 180, 4101, 7, "/top-app"),
                (8102, "AudioOut_3", 180, 4102, 0, "/top-app"),
            ],
        )
        self.cli("apply")
        st_a = self.kv("status")
        self.assertEqual(st_a["core_alloc_mode"], "auto")
        self.assertIn("8101", read_text(self.fake.cg / "feathertune/6-7/tasks").splitlines())
        self.assertEqual(st_a["core_alloc_leased"], "1")  # AudioOut_3 exempted!

    def test_06_sigkill_journal_restore_and_cpuset_toggle(self):
        """After abrupt SIGKILL, `feather journal-restore` migrates leased threads back to /top-app and cleans /feathertune; disabling core_alloc_cpuset switches cleanly to affinity backend."""
        self.fake.set_fg_app(9000, "com.test.crash", [(9000, "Main", 10, 5001, 0, "/top-app")])
        self.start_daemon()
        self.cli("corealloc", "set", "com.test.crash", "perf")
        self.cli("set", "core_alloc", "1")
        self.assertTrue((self.fake.cg / "feathertune/0-5/tasks").exists())
        self.assertTrue((self.fake.data / ".corealloc.journal").exists())

        # Toggle core_alloc_cpuset -> 0 switches cleanly to pure affinity and cleans cpuset dir
        self.cli("set", "core_alloc_cpuset", "0")
        st_aff = self.kv("status")
        self.assertEqual(st_aff["core_alloc_backend"], "affinity")
        self.assertFalse((self.fake.cg / "feathertune").exists())
        self.assertIn("9000", read_text(self.fake.cg / "top-app/tasks").splitlines())

        # Re-enable cpuset, then SIGKILL daemon and verify offline journal-restore
        self.cli("set", "core_alloc_cpuset", "1")
        self.assertTrue((self.fake.cg / "feathertune/0-5/tasks").exists())
        write_text(self.fake.cg / "top-app/tasks", "")
        self.proc.kill()
        self.proc.wait()

        out = self.cli("journal-restore")
        self.assertIn("restored=", out)
        self.assertIn("9000", read_text(self.fake.cg / "top-app/tasks").splitlines())
        self.assertFalse((self.fake.cg / "feathertune").exists())
        self.assertFalse((self.fake.data / ".corealloc.journal").exists())

    def test_07_http_auth_and_rule_crud_validation(self):
        """All /corealloc HTTP endpoints require X-Feather-Token and reject invalid/unsafe rules."""
        self.start_daemon()
        token = read_text(self.fake.data / "webui.token")
        for p in (
            "/corealloc",
            "/corealloc/rules",
            "/corealloc/app?p=com.test.a",
            "/corealloc/set?p=com.test.a&s=perf",
            "/corealloc/add?r=com.test.a%3Dperf",
            "/corealloc/del?r=com.test.a%3Dperf",
        ):
            code, body = self.http_req(p)
            self.assertEqual(code, 403, p)
            self.assertIn("err=unauthorized", body)

        # Authenticated CRUD + validation
        code, body = self.http_req("/corealloc/add?r=*%3Dlow", token)
        self.assertIn("err=bad_rule", body)
        code, body = self.http_req("/corealloc/add?r=com.test.a%3Dperf", token)
        self.assertEqual(code, 200)
        self.assertIn("ok=added:com.test.a=perf", body)
        code, body = self.http_req("/corealloc/app?p=com.test.a", token)
        self.assertIn("found=1", body)
        self.assertIn("mode=perf", body)
        code, body = self.http_req("/corealloc/del?r=com.test.a%3Dperf", token)
        self.assertIn("ok=deleted:com.test.a=perf", body)
        code, body = self.http_req("/corealloc/app?p=com.test.a", token)
        self.assertIn("found=0", body)

    def test_08_presets_apply_clear_and_fd_lru_hits(self):
        """One-click game presets require auth, suggest per-pkg profile, apply/clear atomically, and FdLru reuses fds with zero leak on restore."""
        import re

        self.fake.set_fg_app(
            9500,
            "com.tencent.tmgp.dfm",
            [
                (9501, "RenderThread 1", 40, 6001, 7, "/top-app"),
                (9502, "GameThread", 35, 6002, 6, "/top-app"),
                (9503, "Worker-0", 10, 6003, 1, "/top-app"),
            ],
        )
        self.start_daemon()
        token = read_text(self.fake.data / "webui.token")

        for p in ("/corealloc/presets", "/corealloc/preset?p=com.tencent.tmgp.dfm&id=ue_render"):
            code, body = self.http_req(p)
            self.assertEqual(code, 403, p)
            self.assertIn("err=unauthorized", body)

        code, body = self.http_req("/corealloc/presets", token)
        self.assertEqual(code, 200)
        self.assertIn("PRESET=ue_render|", body)
        self.assertIn("PRESET=anon_top2|", body)

        # Suggested preset is reported even before any rule exists
        code, app_before = self.http_req("/corealloc/app?p=com.tencent.tmgp.dfm", token)
        self.assertIn("found=0", app_before)
        self.assertIn("suggested=ue_render", app_before)

        # Invalid preset rejected
        code, bad_resp = self.http_req("/corealloc/preset?p=com.tencent.tmgp.dfm&id=nonexistent", token)
        self.assertIn("err=bad_preset", bad_resp)

        # Apply ue_render preset & enable core_alloc
        self.cli("set", "core_alloc", "1")
        code, body = self.http_req("/corealloc/preset?p=com.tencent.tmgp.dfm&id=ue_render", token)
        self.assertEqual(code, 200)
        self.assertIn("ok=preset:com.tencent.tmgp.dfm:ue_render:3", body)

        code, app_after = self.http_req("/corealloc/app?p=com.tencent.tmgp.dfm", token)
        self.assertIn("found=1", app_after)
        self.assertIn("mode=perf", app_after)
        self.assertIn("thread_rules=2", app_after)
        self.assertIn("preset=ue_render", app_after)

        self.assertIn("9501", read_text(self.fake.cg / "feathertune/7/tasks").splitlines())
        self.assertIn("9502", read_text(self.fake.cg / "feathertune/6/tasks").splitlines())
        self.assertIn("9503", read_text(self.fake.cg / "feathertune/0-5/tasks").splitlines())

        # Multiple apply ticks must hit FdLru cache (hits > 0, open > 0)
        self.cli("apply")
        self.cli("apply")
        doc_live = self.cli("corealloc", "status")
        m_live = re.search(r"fd_lru=(\d+)/(\d+)\((\d+)\)", doc_live)
        self.assertIsNotNone(m_live, doc_live)
        self.assertGreater(int(m_live.group(1)), 0, doc_live)
        self.assertGreater(int(m_live.group(3)), 0, doc_live)

        # Clearing preset removes all rules, restores leases, and closes every cached fd (open == 0)
        code, clr_body = self.http_req("/corealloc/preset?p=com.tencent.tmgp.dfm&id=clear", token)
        self.assertEqual(code, 200)
        self.assertIn("ok=preset_cleared:com.tencent.tmgp.dfm", clr_body)
        st_clr = self.kv("status")
        self.assertEqual(st_clr["core_alloc_leased"], "0")
        self.assertFalse((self.fake.cg / "feathertune").exists())
        doc_clr = self.cli("corealloc", "status")
        m_clr = re.search(r"fd_lru=(\d+)/(\d+)\((\d+)\)", doc_clr)
        self.assertIsNotNone(m_clr, doc_clr)
        self.assertEqual(int(m_clr.group(3)), 0, doc_clr)

    def test_09_skip_gameself_setaffinity_lifecycle_and_journal_restore(self):
        """P2b: core_alloc_skip_self activates /proc/game_opt/skip_gameself_setaffinity ONLY when leasing a game and restores cleanly on disable or SIGKILL journal-restore."""
        skip_node = self.fake.proc / "game_opt/skip_gameself_setaffinity"
        write_text(skip_node, "0\n")
        write_text(self.fake.proc / "game_opt/game_pid", "game_pid=9600\n")

        # 1. Non-game app leased -> skip_gameself_setaffinity MUST remain 0
        self.fake.set_fg_app(9601, "com.tencent.mm", [(9601, "Main", 10, 7001, 0, "/top-app")])
        self.start_daemon()
        self.cli("corealloc", "set", "com.tencent.mm", "perf")
        self.cli("set", "core_alloc", "1")
        self.cli("set", "core_alloc_skip_self", "1")
        self.assertEqual(read_text(skip_node), "0")

        # 2. Switch to game with explicit rule -> leased -> skip_gameself_setaffinity flips to 1
        self.fake.set_fg_app(
            9600,
            "com.netease.yyslscn",
            [(9600, "Main", 30, 7002, 7, "/top-app")],
        )
        self.cli("corealloc", "set", "com.netease.yyslscn", "perf")
        self.cli("apply")
        self.assertEqual(read_text(skip_node), "1")
        self.assertEqual(self.kv("status").get("oplus_skipaff_act"), "1")

        # 3. Disable core_alloc_skip_self -> immediately restores 0
        self.cli("set", "core_alloc_skip_self", "0")
        self.assertEqual(read_text(skip_node), "0")

        # 4. Re-enable, SIGKILL daemon, and verify journal-restore resets skip_gameself_setaffinity back to 0
        self.cli("set", "core_alloc_skip_self", "1")
        self.assertEqual(read_text(skip_node), "1")
        self.proc.kill()
        self.proc.wait()
        self.proc = None
        out = self.cli("journal-restore")
        self.assertIn("restored=", out)
        self.assertEqual(read_text(skip_node), "0")


if __name__ == "__main__":
    unittest.main(verbosity=2)
