#!/usr/bin/env python3
"""End-to-end regressions for FeatherTune v3.0 Google ADPF-paradigm primary scheduler."""
import os
import pathlib
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
BIN = os.environ.get("FEATHER_BIN") or os.environ.get("FEATHER_TEST_BIN") or str(ROOT / "target/release/feather")


def wr(path: pathlib.Path, text: str):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def rd(path: pathlib.Path) -> str:
    return path.read_text(encoding="utf-8").strip() if path.exists() else ""


class FakeAdpfEnv:
    def __init__(self, base: pathlib.Path):
        self.base = base
        self.data = base / "data"
        self.mod = base / "mod"
        self.sys = base / "sys"
        self.proc = base / "proc"
        self.cg = base / "cg"
        self.dev = base / "dev"
        self.hm = base / "hm"
        for d in (self.data, self.mod, self.sys, self.proc, self.cg, self.dev, self.hm):
            d.mkdir(parents=True, exist_ok=True)

        # Two cpufreq policies: policy0 (perf 6 cores), policy6 (prime 2 cores)
        for pol, cpus, cap, freqs in [
            ("policy0", "0 1 2 3 4 5", "700", "787200 1555200 2227200 2611200 3225600 3628800"),
            ("policy6", "6 7", "1024", "768000 1862400 2611200 3648000 4608000"),
        ]:
            p = self.sys / "devices/system/cpu/cpufreq" / pol
            fmax = freqs.split()[-1]
            fmin = freqs.split()[0]
            wr(p / "related_cpus", cpus)
            wr(p / "scaling_available_frequencies", freqs)
            wr(p / "cpuinfo_max_freq", fmax)
            wr(p / "cpuinfo_min_freq", fmin)
            wr(p / "scaling_max_freq", fmax)
            wr(p / "scaling_min_freq", fmin)
            wr(p / "scaling_governor", "walt")
            for c in cpus.split():
                wr(self.sys / f"devices/system/cpu/cpu{c}/cpu_capacity", cap)

        # Backlight + battery + shell_back thermal zone
        wr(self.sys / "class/backlight/panel0-backlight/brightness", "1200")
        wr(self.sys / "class/power_supply/battery/capacity", "80")
        wr(self.sys / "class/power_supply/battery/temp", "320")
        wr(self.sys / "class/power_supply/battery/status", "Discharging")
        wr(self.sys / "class/thermal/thermal_zone58/type", "shell_back")
        wr(self.sys / "class/thermal/thermal_zone58/temp", "30000")

        # cgroups
        for g in ("background", "system-background", "foreground", "top-app"):
            wr(self.cg / g / "cpu.uclamp.max", "max")
            wr(self.cg / g / "cpus", "0-7")
            wr(self.cg / g / "cgroup.procs", "")

        wr(self.proc / "sys/kernel/sched_schedstats", "1")
        wr(self.proc / "sys/kernel/random/boot_id", "adpf-test-boot-0001")

        # SurfaceFlinger (pid 900)
        self.add_proc(900, "surfaceflinger", adj=-1000, threads=[
            (900, "surfaceflinger", 0),
            (901, "RenderEngine", 0),
        ])
        # App A (pid 2001): UI main + RenderThread + normal AsyncTask worker + RT AudioOut + non-RT AudioTrack + SCHED_DEADLINE
        self.add_proc(2001, "com.example.feed", adj=0, threads=[
            (2001, "com.example.fee", 0),
            (2002, "RenderThread", 0),
            (2003, "AsyncTask #1", 0),
            (2004, "AudioOut_1", 1),      # SCHED_FIFO RT thread -> untouched
            (2005, "AudioTrack", 0),      # latency-sensitive non-RT audio -> NOT clamped as worker
            (2006, "Worker_DL", 6),       # SCHED_DEADLINE -> untouched
        ])
        # App B (pid 2050)
        self.add_proc(2050, "com.example.reader", adj=0, threads=[
            (2050, "com.example.rea", 0),
            (2051, "RenderThread", 0),
            (2052, "OkHttp Dispatcher", 0),
        ])
        # Game (pid 3001)
        self.add_proc(3001, "com.miHoYo.Yuanshen", adj=0, threads=[
            (3001, "UnityMain", 0),
            (3002, "UnityGfxDeviceW", 0),
            (3003, "Job.worker 0", 0),
        ])

        self.set_top_app([900, 2001])
        wr(self.data / "games.conf", "com.miHoYo.Yuanshen\n")
        wr(self.data / "config.ini", "enable=1\nmode=auto\nadpf_enable=1\nadpf_target_fps=120\nadpf_uclamp_min_max=640\nadpf_worker_max=512\n")

    def add_proc(self, pid: int, pkg: str, adj: int, threads):
        p = self.proc / str(pid)
        wr(p / "cmdline", pkg + "\0")
        wr(p / "comm", threads[0][1])
        wr(p / "oom_score_adj", str(adj))
        for tid, comm, pol in threads:
            tp = p / "task" / str(tid)
            wr(tp / "comm", comm)
            # /proc/<pid>/task/<tid>/stat: 22nd field (index 19 after ')') = starttime = tid * 100
            fields_after_comm = ["S"] + ["0"] * 18 + [str(tid * 100)]
            wr(tp / "stat", f"{tid} ({comm}) " + " ".join(fields_after_comm))
            wr(tp / "schedstat", "1000000 0 10")
            wr(tp / "uclamp_mock", f"0 1024 {pol}")

    def set_top_app(self, pids):
        wr(self.cg / "top-app/cgroup.procs", "\n".join(str(x) for x in pids) + "\n")

    def set_schedstat(self, pid: int, tid: int, exec_ns: int, delay_ns: int, pcount: int):
        wr(self.proc / f"{pid}/task/{tid}/schedstat", f"{exec_ns} {delay_ns} {pcount}")

    def get_mock_uclamp(self, pid: int, tid: int):
        parts = rd(self.proc / f"{pid}/task/{tid}/uclamp_mock").split()
        return int(parts[0]), int(parts[1]), int(parts[2])

    def set_mock_uclamp(self, pid: int, tid: int, mn: int, mx: int, pol: int = 0):
        wr(self.proc / f"{pid}/task/{tid}/uclamp_mock", f"{mn} {mx} {pol}")

    def env(self):
        e = os.environ.copy()
        e.update({
            "FEATHER_DATA": str(self.data),
            "FEATHER_MODDIR": str(self.mod),
            "FEATHER_CPU_ROOT": str(self.sys / "devices/system/cpu"),
            "FEATHER_CGROUP_ROOT": str(self.cg),
            "FEATHER_CPUCTL_ROOT": str(self.cg),
            "FEATHER_SYS_ROOT": str(self.sys),
            "FEATHER_PROC_ROOT": str(self.proc),
            "FEATHER_DEV_ROOT": str(self.dev),
            "FEATHER_HMBIRD_SYS": str(self.hm),
            "FEATHER_HTTP_PORT": "0",
        })
        return e


class AdpfTests(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="ft_adpf_"))
        self.fake = FakeAdpfEnv(self.tmp)
        self.proc_d = None

    def tearDown(self):
        if self.proc_d and self.proc_d.poll() is None:
            try:
                self.cli("stop")
                self.proc_d.wait(timeout=4)
            except Exception:
                self.proc_d.kill()
                self.proc_d.wait(timeout=2)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def start_daemon(self):
        self.proc_d = subprocess.Popen(
            [BIN, "run"],
            env=self.fake.env(),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 5.0
        while time.time() < deadline:
            if (self.fake.data / "control.sock").exists():
                return
            time.sleep(0.05)
        self.fail("daemon did not create control.sock")

    def cli(self, *args) -> str:
        r = subprocess.run([BIN, *args], env=self.fake.env(), capture_output=True, text=True, timeout=6)
        return r.stdout

    def kv(self, cmd="status") -> dict:
        out = {}
        for line in self.cli(cmd).splitlines():
            if "=" in line:
                k, v = line.split("=", 1)
                out[k.strip()] = v.strip()
        return out

    def test_01_default_on_classifies_threads_and_protects_rt(self):
        """ADPF is enabled by default, clamps normal worker uclamp_max, and never clamps RT threads."""
        self.start_daemon()
        time.sleep(0.25)
        st = self.kv("status")
        self.assertEqual(st["cfg_adpf_enable"], "1")
        self.assertEqual(st["adpf_active"], "1")
        self.assertEqual(st["adpf_mode"], "daily")
        self.assertGreaterEqual(int(st["adpf_crit_tids"]), 4)  # main + RenderThread + SF + RenderEngine
        self.assertGreaterEqual(int(st["adpf_work_tids"]), 1)

        # Normal worker AsyncTask #1 gets POWER_EFFICIENCY uclamp_max <= 512
        w_min, w_max, _ = self.fake.get_mock_uclamp(2001, 2003)
        self.assertEqual(w_min, 0)
        self.assertEqual(w_max, 512)

        # RT AudioOut_1 (policy=1), non-RT AudioTrack (2005), and SCHED_DEADLINE (2006) stay unclamped (1024)
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2004), (0, 1024, 1))
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2005), (0, 1024, 0))
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2006), (0, 1024, 6))

    def test_02_schedstat_starvation_drives_asymmetric_pid_and_hboost(self):
        """Sustained run_delay on RenderThread raises uclamp_min via PidPo, escalates jank, and lifts freq cap."""
        self.start_daemon()
        time.sleep(0.2)
        ex, dl, pc = 1_000_000, 0, 10
        # Inject heavy runnable queueing delay on RenderThread over several windows
        for _ in range(5):
            ex += 30_000_000   # 30ms exec
            dl += 25_000_000   # 25ms runnable stall -> delay_ratio ~45%
            pc += 10
            self.fake.set_schedstat(2001, 2002, ex, dl, pc)
            time.sleep(0.22)
            self.cli("apply")

        st = self.kv("status")
        umin = int(st["adpf_uclamp_min"])
        self.assertGreater(umin, 100)
        self.assertIn(st["adpf_jank"], ("moderate", "severe"))
        # Critical thread received uclamp_min boost; global perf cap automatically lifted to 100%
        c_min, c_max, _ = self.fake.get_mock_uclamp(2001, 2002)
        self.assertEqual(c_min, umin)
        self.assertEqual(c_max, 1024)
        self.assertEqual(st["cap_perf_pct"], "100")

        # Now feed smooth low-delay execution -> PidPu gently decays uclamp_min and jank returns to light
        peak = umin
        for _ in range(10):
            ex += 5_000_000
            dl += 50_000
            pc += 20
            self.fake.set_schedstat(2001, 2002, ex, dl, pc)
            time.sleep(0.16)
            self.cli("apply")
        st2 = self.kv("status")
        self.assertLess(int(st2["adpf_uclamp_min"]), peak)
        self.assertEqual(st2["adpf_jank"], "light")

    def test_03_native_adpf_coexistence_never_undercuts_external_min(self):
        """If OEM PowerHAL sets higher uclamp_min (750), FeatherTune preserves it during boost and restore."""
        self.start_daemon()
        time.sleep(0.2)
        # Simulate native PowerHAL boosting RenderThread to uclamp_min=750
        self.fake.set_mock_uclamp(2001, 2002, 750, 1024, 0)
        self.cli("apply")
        time.sleep(0.2)
        c_min, _, _ = self.fake.get_mock_uclamp(2001, 2002)
        self.assertGreaterEqual(c_min, 750)

        # Disabling ADPF must restore our worker clamp (512 -> 1024) without wiping native 750
        self.cli("set", "adpf_enable", "0")
        time.sleep(0.2)
        c_min2, _, _ = self.fake.get_mock_uclamp(2001, 2002)
        w_min2, w_max2, _ = self.fake.get_mock_uclamp(2001, 2003)
        self.assertGreaterEqual(c_min2, 750)
        self.assertEqual((w_min2, w_max2), (0, 1024))

    def test_04_thermal_headroom_tightens_worker_max(self):
        """Rising shell_back temperature drops headroom_pct and tightens worker uclamp_max smoothly."""
        self.start_daemon()
        time.sleep(0.2)
        st_cool = self.kv("status")
        self.assertEqual(st_cool["adpf_headroom"], "100")
        wmax_cool = int(st_cool["adpf_worker_max"])

        # Raise skin temp to 45.0C (near 46C ceiling -> headroom ~12%)
        wr(self.fake.sys / "class/thermal/thermal_zone58/temp", "45000")
        # Force busy thermal cadence (2s) via set_config/wait
        time.sleep(5.15)
        self.cli("apply")
        st_hot = self.kv("status")
        self.assertLessEqual(int(st_hot["adpf_headroom"]), 20)
        self.assertLess(int(st_hot["adpf_worker_max"]), wmax_cool)

    def test_05_game_official_yields_and_game_adpf_takes_over(self):
        """game_mode=official yields completely (zero uclamp touch); game_mode=adpf activates game closed-loop."""
        self.start_daemon()
        time.sleep(0.2)
        # Enter game under default game_mode=official
        self.fake.set_top_app([900, 3001])
        self.cli("apply")
        time.sleep(0.2)
        st_off = self.kv("status")
        self.assertEqual(st_off["profile"], "game")
        self.assertEqual(st_off["adpf_active"], "0")
        self.assertEqual(st_off["adpf_mode"], "off")
        # Previous app's worker was cleanly restored
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[:2], (0, 1024))
        self.assertEqual(self.fake.get_mock_uclamp(3001, 3003)[:2], (0, 1024))

        # Switch to game_mode=adpf -> ADPF engages game threads while keeping freq unlocked
        self.cli("set", "game_mode", "adpf")
        time.sleep(0.2)
        st_adpf = self.kv("status")
        self.assertEqual(st_adpf["profile"], "game")
        self.assertEqual(st_adpf["adpf_active"], "1")
        self.assertEqual(st_adpf["adpf_mode"], "game-adpf")
        self.assertEqual(st_adpf["cap_perf_pct"], "100")
        # Game Job.worker clamped via POWER_EFFICIENCY while UnityMain stays unclamped on max
        self.assertLess(self.fake.get_mock_uclamp(3001, 3003)[1], 1024)
        self.assertEqual(self.fake.get_mock_uclamp(3001, 3001)[1], 1024)

    def test_06_app_switch_and_stop_restore_zero_residue(self):
        """Switching foreground app restores old app threads & fires CPU_LOAD_RESET; stop leaves zero residue."""
        self.start_daemon()
        time.sleep(0.2)
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[1], 512)

        # Switch to App B (pid 2050)
        self.fake.set_top_app([900, 2050])
        self.cli("apply")
        # App A's worker restored immediately; App B's RenderThread got launch CPU_LOAD_RESET boost
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[:2], (0, 1024))
        self.assertGreaterEqual(self.fake.get_mock_uclamp(2050, 2051)[0], 512)
        self.assertEqual(self.fake.get_mock_uclamp(2050, 2052)[1], 512)

        # Stop daemon -> App B threads restored to (0, 1024)
        self.cli("stop")
        self.proc_d.wait(timeout=4)
        self.assertEqual(self.fake.get_mock_uclamp(2050, 2051)[:2], (0, 1024))
        self.assertEqual(self.fake.get_mock_uclamp(2050, 2052)[:2], (0, 1024))

    def test_07_cli_adpf_and_doctor_outputs(self):
        """`feather adpf` and `feather doctor` expose complete ADPF diagnostics."""
        self.start_daemon()
        time.sleep(0.2)
        out_adpf = self.cli("adpf")
        out_doc = self.cli("doctor")
        for out in (out_adpf, out_doc):
            self.assertIn("adpf enable=1 active=1 mode=daily", out)
            self.assertIn("schedstats=1", out)
            self.assertIn("headroom=100%", out)
            self.assertIn("native_keep=", out)

    def test_08_idle_micro_wakeup_never_false_triggers_jank_or_cap_lift(self):
        """P0-1 regression: tiny C-state wakeup (0.25ms exec + 0.1ms delay) must NOT trigger PID or lift idle cap."""
        wr(self.fake.data / "config.ini", "enable=1\nmode=auto\nboost_ms=500\nadpf_enable=1\nadpf_target_fps=120\nadpf_uclamp_min_max=640\nadpf_worker_max=512\n")
        self.start_daemon()
        time.sleep(0.75)  # Wait out initial 600ms launch boost & 500ms burst_ms
        ex, dl, pc = 1_000_000, 0, 10
        for _ in range(5):
            ex += 250_000   # 0.25ms micro wakeup (clock tick / cursor blink)
            dl += 120_000   # 0.12ms C-state exit delay (delay_ratio=32% if unfiltered!)
            pc += 2
            self.fake.set_schedstat(2001, 2002, ex, dl, pc)
            time.sleep(0.15)
            self.cli("apply")
        st = self.kv("status")
        self.assertEqual(st["adpf_uclamp_min"], "0")
        self.assertEqual(st["adpf_jank"], "light")
        self.assertEqual(st["cap_perf_pct"], "72")

    def test_09_sigkill_adpf_journal_restores_uclamp_and_respects_starttime(self):
        """P0-4 & P1-2 regression: after SIGKILL, journal-restore resets touched TIDs & skips reused TIDs."""
        import signal
        self.start_daemon()
        time.sleep(0.25)
        # Worker 2003 clamped to 512 and persisted in .adpf.journal
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[1], 512)
        self.assertTrue((self.fake.data / ".adpf.journal").exists())

        # Hard kill daemon (bypasses restore_all)
        self.proc_d.send_signal(signal.SIGKILL)
        self.proc_d.wait(timeout=3)
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[1], 512)

        # Replay via journal-restore -> must cleanly reset worker 2003 back to 1024 and remove .adpf.journal
        out = self.cli("journal-restore")
        self.assertIn("restored=", out)
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[:2], (0, 1024))
        self.assertFalse((self.fake.data / ".adpf.journal").exists())

    def test_10_screen_off_even_with_saver_zero_releases_adpf(self):
        """P1-4 regression: screen off MUST stop ADPF and release all threads even when screen_off_saver=0."""
        self.start_daemon()
        self.cli("set", "screen_off_saver", "0")
        time.sleep(0.2)
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[1], 512)

        # Turn screen off
        wr(self.fake.sys / "class/backlight/panel0-backlight/brightness", "0")
        self.cli("apply")
        st = self.kv("status")
        self.assertEqual(st["screen"], "0")
        self.assertEqual(st["adpf_active"], "0")
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2003)[:2], (0, 1024))

    def test_11_native_transient_boost_release_never_resurrects_on_restore(self):
        """P0-3 regression: native PowerHAL transient 750 -> 0 must NEVER be resurrected on ADPF restore."""
        self.start_daemon()
        time.sleep(0.2)
        # Native boosts RenderThread to 750 during a tick
        self.fake.set_mock_uclamp(2001, 2002, 750, 1024, 0)
        self.cli("apply")
        # Native ends session and drops RenderThread back to 0
        self.fake.set_mock_uclamp(2001, 2002, 0, 1024, 0)
        self.cli("set", "adpf_enable", "0")
        # RenderThread MUST remain 0 (never resurrected back to 750!)
        self.assertEqual(self.fake.get_mock_uclamp(2001, 2002)[:2], (0, 1024))

    def test_12_rescan_eviction_and_sf_disable_restore_dropped_tids(self):
        """P1-3 regression: disabling adpf_sf_enable or worker rename restores evicted live threads immediately."""
        self.start_daemon()
        # Switch to App B to trigger launch boost on SF too, then disable SF protection
        self.fake.set_top_app([900, 2050])
        self.cli("apply")
        self.assertGreaterEqual(self.fake.get_mock_uclamp(900, 900)[0], 512)
        self.cli("set", "adpf_sf_enable", "0")
        self.assertEqual(self.fake.get_mock_uclamp(900, 900)[:2], (0, 1024))

    def test_13_ue5_thread_classification_and_audio_worker_exemption(self):
        """UE4/UE5 critical threads (RHISubmissionTh/RHIInterruptThr/ForegroundWorke/TaskGraphHP) get MIN boost; BackgroundWorke/AsyncLoadingThr/PoolThread/HTTPThread get MAX clamp; AudioWorker/FMOD_Worker are exempt."""
        self.fake.add_proc(
            3500,
            "com.kurogame.mingchao",
            0,
            [
                (3500, "main", 0),
                (3501, "GameThread", 0),
                (3502, "RenderThread 1", 0),
                (3503, "RHIThread", 0),
                (3504, "RHISubmissionTh", 0),
                (3505, "RHIInterruptThr", 0),
                (3506, "ForegroundWorke", 0),
                (3507, "TaskGraphHP", 0),
                (3508, "BackgroundWorke", 0),
                (3509, "AsyncLoadingThr", 0),
                (3510, "PoolThread 0", 0),
                (3511, "HTTPThread", 0),
                (3512, "AudioWorker", 0),
                (3513, "FMOD_Worker", 0),
            ],
        )
        wr(self.fake.data / "games.conf", "com.kurogame.mingchao\n")
        self.start_daemon()
        self.cli("set", "game_mode", "adpf")
        self.fake.set_top_app([900, 3500])
        self.cli("apply")
        time.sleep(0.2)

        # All UE5 critical rendering threads receive MIN-axis boost (>0) and NEVER get MAX-clamped (1024)
        for tid in (3501, 3502, 3503, 3504, 3505, 3506, 3507):
            mn, mx, _ = self.fake.get_mock_uclamp(3500, tid)
            self.assertGreater(mn, 0, f"UE5 critical tid={tid} should get MIN boost")
            self.assertEqual(mx, 1024, f"UE5 critical tid={tid} must never be MAX-clamped")

        # UE5 background streaming/pool/HTTP workers get MAX-axis power-efficiency clamp (<1024) and MIN==0
        for tid in (3508, 3509, 3510, 3511):
            mn, mx, _ = self.fake.get_mock_uclamp(3500, tid)
            self.assertEqual(mn, 0, f"UE5 worker tid={tid} must not get MIN boost")
            self.assertLess(mx, 1024, f"UE5 worker tid={tid} should be MAX-clamped")

        # AudioWorker / FMOD_Worker MUST be strictly exempt even though comm contains "Worker"
        for tid in (3512, 3513):
            mn, mx, _ = self.fake.get_mock_uclamp(3500, tid)
            self.assertEqual((mn, mx), (0, 1024), f"Audio worker tid={tid} must remain strictly exempt")

    def test_14_owned_min_steps_down_after_boost_and_renderworker_exempt(self):
        """P0-D1 regression: owned uclamp.min MUST step DOWN after launch boost expires in game-adpf (no one-way ratchet), and RenderWorker/CompositorTile remain exempt."""
        self.fake.add_proc(
            3600,
            "com.test.ratchetgame",
            0,
            [
                (3600, "main", 0),
                (3601, "GameThread", 0),
                (3602, "RenderThread", 0),
                (3603, "GfxRenderWorker", 0),
                (3604, "CompositorTile", 0),
                (3605, "BackgroundWorke", 0),
            ],
        )
        wr(self.fake.data / "games.conf", "com.test.ratchetgame\n")
        self.start_daemon()
        self.cli("set", "game_mode", "adpf")
        self.fake.set_top_app([900, 3600])
        self.cli("apply")

        # Immediately after launch, CPU_LOAD_RESET raises GameThread to >= 512
        mn_boost, mx_boost, _ = self.fake.get_mock_uclamp(3600, 3601)
        self.assertGreaterEqual(mn_boost, 512, f"expected launch boost >= 512, got {mn_boost}")
        self.assertEqual(mx_boost, 1024)
        # RenderWorker and CompositorTile must NOT be MAX-clamped
        self.assertEqual(self.fake.get_mock_uclamp(3600, 3603)[:2], (0, 1024))
        self.assertEqual(self.fake.get_mock_uclamp(3600, 3604)[:2], (0, 1024))
        self.assertLess(self.fake.get_mock_uclamp(3600, 3605)[1], 1024)

        # Wait out 600ms launch boost; game-adpf idle floor (~224) is lower than 512 -> MUST step down!
        time.sleep(0.75)
        self.cli("apply")
        mn_after, _, _ = self.fake.get_mock_uclamp(3600, 3601)
        self.assertLess(mn_after, mn_boost, f"P0-D1 ratchet bug: uclamp.min stayed stuck at {mn_after} (was {mn_boost})")
        self.assertGreater(mn_after, 0)

    def test_15_fd_lru_hits_and_zero_leak_on_disable(self):
        """ADPF FdLru reuses open /proc/<pid>/task/<tid>/{stat,schedstat} fds on hot ticks and closes all on disable."""
        import re

        self.start_daemon()
        time.sleep(0.2)
        for i in range(3):
            self.fake.set_schedstat(2001, 2002, 2_000_000 + i * 5_000_000, 50_000, 10 + i)
            time.sleep(0.15)
            self.cli("apply")
        out_live = self.cli("adpf")
        m_live = re.search(r"fd_lru=(\d+)/(\d+)\((\d+)\)", out_live)
        self.assertIsNotNone(m_live, out_live)
        self.assertGreater(int(m_live.group(1)), 0, out_live)
        self.assertGreater(int(m_live.group(3)), 0, out_live)

        self.cli("set", "adpf_enable", "0")
        out_off = self.cli("adpf")
        m_off = re.search(r"fd_lru=(\d+)/(\d+)\((\d+)\)", out_off)
        self.assertIsNotNone(m_off, out_off)
        self.assertEqual(int(m_off.group(3)), 0, out_off)


if __name__ == "__main__":
    unittest.main(verbosity=2)
