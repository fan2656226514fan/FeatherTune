#!/usr/bin/env python3
"""End-to-end regression tests for Scene-style CPU Core Allocation (global 4-group
cpuset + per-app whole-process isolated cpuset, zero thread rules)."""
import os
import pathlib
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent


def find_bin() -> str:
    env_bin = os.environ.get("FEATHER_TEST_BIN")
    if env_bin and os.path.exists(env_bin):
        return env_bin
    for rel in ("target/release/feather", "target/debug/feather"):
        p = ROOT / rel
        if p.exists():
            return str(p)
    raise RuntimeError("feather binary not found; build first or set FEATHER_TEST_BIN")


def write_text(path: pathlib.Path, content: str):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def read_text(path: pathlib.Path) -> str:
    return path.read_text(encoding="utf-8").strip() if path.exists() else ""


class FakeSm8850Env:
    def __init__(self, tmp: pathlib.Path):
        self.tmp = tmp
        self.data = tmp / "data"
        self.mod = tmp / "mod"
        self.sys = tmp / "sys"
        self.cpu = self.sys / "devices/system/cpu"
        self.proc = tmp / "proc"
        self.cg = tmp / "cpuset"
        self.cpuctl = tmp / "cpuctl"
        self.dev = tmp / "dev"
        self.hm = self.proc / "sys/hmbird_II"
        for d in (self.data, self.mod, self.cpu, self.proc, self.cg, self.cpuctl, self.dev, self.hm):
            d.mkdir(parents=True, exist_ok=True)

        write_text(self.proc / "sys/kernel/random/boot_id", "scene-boot-0001\n")
        write_text(self.sys / "class/backlight/panel0-backlight/brightness", "128\n")
        write_text(self.sys / "class/power_supply/battery/capacity", "85\n")
        write_text(self.sys / "class/power_supply/battery/temp", "320\n")
        write_text(self.sys / "class/power_supply/battery/status", "Discharging\n")

        write_text(self.cpu / "cpufreq/policy0/affected_cpus", "0 1 2 3 4 5\n")
        write_text(self.cpu / "cpufreq/policy0/cpuinfo_max_freq", "3628800\n")
        write_text(self.cpu / "cpufreq/policy0/cpuinfo_min_freq", "384000\n")
        write_text(self.cpu / "cpufreq/policy0/scaling_max_freq", "3628800\n")
        write_text(self.cpu / "cpufreq/policy0/scaling_min_freq", "384000\n")
        write_text(self.cpu / "cpufreq/policy0/scaling_cur_freq", "1440000\n")
        write_text(self.cpu / "cpufreq/policy0/scaling_governor", "walt\n")
        write_text(self.cpu / "cpu0/cpu_capacity", "762\n")

        write_text(self.cpu / "cpufreq/policy6/affected_cpus", "6 7\n")
        write_text(self.cpu / "cpufreq/policy6/cpuinfo_max_freq", "4608000\n")
        write_text(self.cpu / "cpufreq/policy6/cpuinfo_min_freq", "768000\n")
        write_text(self.cpu / "cpufreq/policy6/scaling_max_freq", "4608000\n")
        write_text(self.cpu / "cpufreq/policy6/scaling_min_freq", "768000\n")
        write_text(self.cpu / "cpufreq/policy6/scaling_cur_freq", "1132800\n")
        write_text(self.cpu / "cpufreq/policy6/scaling_governor", "walt\n")
        write_text(self.cpu / "cpu6/cpu_capacity", "1024\n")
        write_text(self.cpu / "core_ctl_isolated", "\n")

        write_text(self.cg / "mems", "0\n")
        for g in ("top-app", "foreground", "background", "system-background"):
            write_text(self.cg / g / "cpus", "0-7\n")
            write_text(self.cg / g / "mems", "0\n")
            write_text(self.cg / g / "cgroup.procs", "")
            write_text(self.cpuctl / g / "cpu.uclamp.max", "max\n")

        write_text(self.data / "config.ini", "enable=1\nmode=auto\ndaemon_pin=0\nscx_enable=0\ncore_alloc=0\ncore_alloc_game_yield=1\n")
        write_text(self.data / "games.conf", "com.tencent.tmgp.sgame\n")
        write_text(self.data / "apps.conf", "")
        write_text(self.data / "labels.conf", "")
        write_text(self.data / "corealloc.conf", "@top-app=0-7\n@foreground=0-5\n@background=0-3\n@system-background=0-3\n")

    def set_fg_app(self, pid: int, pkg: str):
        pdir = self.proc / str(pid)
        write_text(pdir / "cmdline", pkg + "\0")
        write_text(pdir / "oom_score_adj", "0\n")
        write_text(pdir / "cgroup", "3:cpuset:/top-app\n")
        write_text(pdir / "stat", f"{pid} (main) S 1 1 1 0 -1 4194304 0 0 0 0 10 10 0 0 20 0 1 0 100 0 0\n")
        write_text(self.cg / "top-app/cgroup.procs", f"{pid}\n")

    def env(self):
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
        })
        return e


class SceneCoreAllocTests(unittest.TestCase):
    def setUp(self):
        self.bin = find_bin()
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="ft_scene_ca_"))
        self.fake = FakeSm8850Env(self.tmp)
        self.env = self.fake.env()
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
        self.proc = subprocess.Popen([self.bin, "run"], env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        sock = self.fake.data / "control.sock"
        for _ in range(60):
            if sock.exists():
                return
            time.sleep(0.05)
        self.fail("daemon did not bind control.sock")

    def cli(self, *args) -> str:
        return subprocess.check_output([self.bin, *args], env=self.env, text=True, timeout=6)

    def cli_raw(self, *args) -> str:
        return subprocess.run([self.bin, *args], env=self.env, capture_output=True, text=True, timeout=6).stdout

    def kv(self, *args) -> dict:
        return dict(l.split("=", 1) for l in self.cli(*args).splitlines() if "=" in l)

    def test_01_default_off_zero_writes(self):
        self.fake.set_fg_app(5000, "com.tencent.mm")
        self.start_daemon()
        time.sleep(0.3)
        st = self.kv("status")
        self.assertEqual(st["cfg_core_alloc"], "0")
        self.assertEqual(st["core_alloc_mode"], "off")
        self.assertEqual(read_text(self.fake.cg / "background/cpus"), "0-7")
        self.assertFalse((self.fake.cg / "feathertune").exists())

    def test_02_scene_global_groups_and_presets_restore_cleanly(self):
        self.fake.set_fg_app(5001, "com.tencent.mm")
        self.start_daemon()
        self.cli("set", "core_alloc", "1")
        self.assertEqual(read_text(self.fake.cg / "top-app/cpus"), "0-7")
        self.assertEqual(read_text(self.fake.cg / "foreground/cpus"), "0-5")
        self.assertEqual(read_text(self.fake.cg / "background/cpus"), "0-3")
        self.assertEqual(read_text(self.fake.cg / "system-background/cpus"), "0-3")

        # Apply Scene 'eco' preset -> top-app=0-5, fg=0-3, bg=0-1
        self.assertIn("ok=preset:eco", self.cli("corealloc", "preset", "eco"))
        self.assertEqual(read_text(self.fake.cg / "top-app/cpus"), "0-5")
        self.assertEqual(read_text(self.fake.cg / "foreground/cpus"), "0-3")
        self.assertEqual(read_text(self.fake.cg / "background/cpus"), "0-1")

        # Custom group override
        self.assertIn("ok=group:background=0-2", self.cli("corealloc", "group", "background", "0-2"))
        self.assertEqual(read_text(self.fake.cg / "background/cpus"), "0-2")

        # Disable restores every group back to factory 0-7
        self.cli("set", "core_alloc", "0")
        for g in ("top-app", "foreground", "background", "system-background"):
            self.assertEqual(read_text(self.fake.cg / g / "cpus"), "0-7", g)

    def test_03_per_app_whole_process_cpuset_and_sigkill_journal_restore(self):
        self.fake.set_fg_app(6200, "com.ss.android.ugc.aweme")
        self.start_daemon()
        self.cli("set", "core_alloc", "1")
        self.assertIn("ok=app:com.ss.android.ugc.aweme=0-5", self.cli("corealloc", "set", "com.ss.android.ugc.aweme", "0-5"))
        info = self.cli("corealloc", "app", "com.ss.android.ugc.aweme")
        self.assertIn("found=1", info)
        self.assertIn("cpus=0-5", info)
        self.assertIn("6200", read_text(self.fake.cg / "feathertune/0-5/cgroup.procs").splitlines())
        self.assertTrue((self.fake.data / ".corealloc.journal").exists())

        # Abrupt SIGKILL -> journal-restore returns pid 6200 to top-app and restores global cpusets
        self.proc.kill()
        self.proc.wait()
        self.proc = None
        out = self.cli("journal-restore")
        self.assertIn("restored=", out)
        self.assertIn("6200", read_text(self.fake.cg / "top-app/cgroup.procs").splitlines())
        self.assertFalse((self.fake.data / ".corealloc.journal").exists())
        self.assertEqual(read_text(self.fake.cg / "background/cpus"), "0-7")

    def test_04_game_official_yields_to_hmbird_and_parked_core_filtering(self):
        self.fake.set_fg_app(7001, "com.tencent.tmgp.sgame")
        self.start_daemon()
        self.cli("set", "core_alloc", "1")
        st = self.kv("status")
        self.assertEqual(st["core_alloc_mode"], "yield_hmbird")
        self.assertEqual(read_text(self.fake.cg / "background/cpus"), "0-7")

        # Switch to non-game app with CPU7 parked in core_ctl_isolated
        write_text(self.fake.cpu / "core_ctl_isolated", "7\n")
        self.fake.set_fg_app(7002, "com.tencent.mm")
        self.cli("mode", "daily")
        self.cli("corealloc", "set", "com.tencent.mm", "6-7")
        self.assertEqual(read_text(self.fake.cg / "feathertune/6/cpus"), "6")

    def test_05_rejects_thread_syntax_and_bad_specs(self):
        self.start_daemon()
        self.assertIn("err=bad_pkg", self.cli_raw("corealloc", "set", "com.a{RenderThread}", "0-5"))
        self.assertIn("err=bad_spec", self.cli_raw("corealloc", "set", "com.tencent.mm", "auto(5:low)"))
        self.assertIn("err=bad_group", self.cli_raw("corealloc", "group", "unknown", "0-3"))
        self.assertIn("err=bad_preset", self.cli_raw("corealloc", "preset", "unity_dual"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
