#!/usr/bin/env python3
"""Regression tests for zero-hard-clamp policy, Hub dynamic tiers, hysteresis,
cgroups uclamp, service/uninstall lifecycle, and pure-scheduling boundaries."""
import os
import pathlib
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent


def wait_for(predicate, timeout=6.0, step=0.05, message="condition"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(step)
    raise AssertionError(f"timed out waiting for {message}")


def build_binary(dest: pathlib.Path) -> pathlib.Path:
    ext = os.environ.get("FEATHER_TEST_BIN")
    if ext:
        return pathlib.Path(ext)
    rustc = shutil.which("rustc") or str(pathlib.Path.home() / ".cargo/bin/rustc")
    subprocess.run([rustc, "--edition", "2021", "-O", str(ROOT / "rust/main.rs"), "-o", str(dest)], check=True)
    return dest


class PolicyRegressions(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="feather-reg-")
        self.root = pathlib.Path(self.temp.name)
        self.fake = self.root / "fake"
        subprocess.run(["sh", str(ROOT / "tests/mkfake.sh"), str(self.fake)], check=True, stdout=subprocess.DEVNULL)
        self.binary = build_binary(self.root / "feather")
        self.data = self.root / "data"
        self.data.mkdir()
        for f in ("config.ini", "games.conf", "corealloc.conf", "apps.conf", "labels.conf"):
            shutil.copy(ROOT / "module/etc" / f, self.data / f)
        with (self.data / "games.conf").open("a") as f:
            f.write("\ncom.test.game\n")
        cfg = (self.data / "config.ini").read_text(encoding="utf-8")
        cfg = cfg.replace("boost_ms=3000", "boost_ms=600").replace("daemon_pin=1", "daemon_pin=0")
        (self.data / "config.ini").write_text(cfg, encoding="utf-8")
        self.moddir = self.root / "module"
        self.moddir.mkdir()
        self.cg = self.fake / "sys/fs/cgroup"
        self.cpu = self.fake / "sys/devices/system/cpu/cpufreq"
        fakebin = self.root / "bin"
        fakebin.mkdir()
        for t in ("dumpsys", "settings", "pm"):
            (fakebin / t).write_text("#!/bin/sh\nexit 0\n")
            (fakebin / t).chmod(0o755)
        (fakebin / "getprop").write_text('#!/bin/sh\n[ "$1" = "sys.boot_completed" ] && echo 1\nexit 0\n')
        (fakebin / "getprop").chmod(0o755)
        self.trace = self.data / "wr.trace"
        self.env = dict(os.environ,
                        FEATHER_DATA=str(self.data), FEATHER_MODDIR=str(self.moddir),
                        FEATHER_CPU_ROOT=str(self.fake / "sys/devices/system/cpu"),
                        FEATHER_CGROUP_ROOT=str(self.cg), FEATHER_CPUCTL_ROOT=str(self.cg),
                        FEATHER_SYS_ROOT=str(self.fake / "sys"), FEATHER_PROC_ROOT=str(self.fake / "proc"),
                        FEATHER_DEV_ROOT=str(self.root / "nodev"),
                        FEATHER_HMBIRD_SYS=str(self.fake / "proc/sys/hmbird_II"),
                        FEATHER_WR_TRACE=str(self.trace),
                        PATH=str(fakebin) + os.pathsep + os.environ.get("PATH", ""))
        self.daemon = None

    def tearDown(self):
        if self.daemon is not None and self.daemon.poll() is None:
            self.daemon.send_signal(signal.SIGTERM)
            try:
                self.daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.daemon.kill()
                self.daemon.wait()
        self.temp.cleanup()

    def start(self, profile="game"):
        self.daemon = subprocess.Popen([str(self.binary), "run"], env=self.env, stdout=subprocess.DEVNULL,
                                       stderr=subprocess.DEVNULL, start_new_session=True)
        wait_for(lambda: (self.data / "control.sock").exists(), message="socket")
        wait_for(lambda: self.status().get("profile") == profile, message=f"profile {profile}")

    def cmd(self, line):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(str(self.data / "control.sock"))
        s.sendall((line + "\n").encode())
        s.shutdown(socket.SHUT_WR)
        chunks = []
        while True:
            b = s.recv(4096)
            if not b:
                break
            chunks.append(b)
        s.close()
        return b"".join(chunks).decode("utf-8", "replace")

    def status(self):
        return dict(line.split("=", 1) for line in self.cmd("status").splitlines() if "=" in line)

    def fg(self, *pids):
        (self.cg / "top-app/cgroup.procs").write_text("\n".join(str(p) for p in pids) + "\n")

    def uclamp(self, group):
        return (self.cg / f"{group}/cpu.uclamp.max").read_text().strip()

    def max_freqs(self):
        return tuple((self.cpu / p / "scaling_max_freq").read_text().strip() for p in ("policy0", "policy6"))

    def assert_zero_freq_writes(self):
        if self.trace.exists():
            txt = self.trace.read_text(encoding="utf-8", errors="replace")
            self.assertNotIn("scaling_max_freq <-", txt)
            self.assertNotIn("scaling_min_freq <-", txt)

    def test_zero_hard_clamp_across_all_profiles_and_modes(self):
        self.fg(1111, 5555)
        self.start("daily")
        for mode in ("battery", "daily", "perf", "sleep", "auto"):
            self.cmd(f"mode {mode}")
            self.assertEqual(self.max_freqs(), ("3628800", "4608000"), mode)
        self.assert_zero_freq_writes()
        st = self.status()
        self.assertEqual(st["no_hard_clamp"], "1")
        self.assertIn("hub no_hard_clamp=1", self.cmd("hub"))

    def test_socket_flood_does_not_shorten_hysteresis(self):
        self.start("game")
        self.fg(1111, 5555)
        for _ in range(10):
            self.status()
            time.sleep(0.1)
        self.assertEqual(self.status()["profile"], "game")
        wait_for(lambda: self.status().get("profile") == "daily", timeout=4.5, message="game exit hysteresis")

    def test_restore_and_stop_only_target_daemon(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.uclamp("background") == "30.00", 4, message="uclamp applied")
        r = subprocess.run([str(self.binary), "restore"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertIn("ok=restored", r.stdout)
        wait_for(lambda: self.uclamp("background") == "max", 4, message="uclamp restored")
        self.assertEqual(self.status()["profile"], "off")
        r2 = subprocess.run([str(self.binary), "stop"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertEqual(r2.returncode, 0)
        wait_for(lambda: self.daemon.poll() is not None, 5, message="daemon exit")

    def test_disable_marker_restores_then_exits(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.uclamp("background") == "30.00", 4, message="uclamp applied")
        (self.moddir / "disable").write_text("")
        wait_for(lambda: self.daemon.poll() is not None, 4, message="exit on disable")
        self.assertEqual(self.uclamp("background"), "max")
        self.assertFalse((self.data / ".restore.journal").exists())

    def test_raw_uclamp_interface_round_trips(self):
        for g in ("background", "system-background", "foreground", "top-app"):
            (self.cg / f"{g}/cpu.uclamp.max").write_text("1024\n")
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.uclamp("background") == "307", 4, message="raw uclamp written")
        self.cmd("restore")
        wait_for(lambda: self.uclamp("background") == "1024", 4, message="raw uclamp restored")

    def test_enable_zero_releases_everything_and_resumes(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.uclamp("background") == "30.00", 4, message="uclamp active")
        self.cmd("set enable 0")
        wait_for(lambda: self.status().get("profile") == "off", 4, message="off")
        self.assertEqual(self.uclamp("background"), "max")
        self.cmd("set enable 1")
        wait_for(lambda: self.status().get("profile") == "daily", 4, message="resumed")
        wait_for(lambda: self.uclamp("background") == "30.00", 4, message="reapplied")

    def test_app_rule_custom_soft_targets_zero_hard_clamp(self):
        (self.data / "apps.conf").write_text("com.test.app custom 68 55\n")
        self.fg(1111, 5555)
        self.start("custom")
        st = self.status()
        self.assertEqual(st["profile"], "custom")
        self.assertEqual(st["cap_perf_pct"], "68")
        self.assertEqual(st["cap_prime_pct"], "55")
        self.assertEqual(self.max_freqs(), ("3628800", "4608000"))
        self.assert_zero_freq_writes()

    def test_removed_legacy_keys_and_commands_rejected(self):
        self.fg(1111, 5555)
        self.start("daily")
        for key in ("game_min_pct", "thread_opt", "kill_boost", "io_tune", "hmbird_tune",
                    "prop_adreno_no_aff", "bouncing_guard", "game_opt_unlimit", "core_alloc_skip_self",
                    "charge_ctrl", "cvchg_enable", "adpf_enable"):
            self.assertIn("err=unknown_key", self.cmd(f"set {key} 1"), key)
        for cmd in ("charge", "adpf", "rules", "boost", "icon"):
            self.assertIn("err=unknown_cmd", self.cmd(cmd), cmd)

    def test_startup_with_disable_marker_does_not_touch_hardware(self):
        (self.moddir / "disable").write_text("")
        r = subprocess.run([str(self.binary), "run"], env=self.env, capture_output=True, text=True, timeout=6)
        self.assertEqual(r.returncode, 0)
        self.assertEqual(self.uclamp("background"), "max")
        self.assertEqual(self.max_freqs(), ("3628800", "4608000"))

    def test_lock_helper_and_service_restart_re_enables_after_restore(self):
        shutil.copy(ROOT / "module/service.sh", self.moddir / "service.sh")
        (self.moddir / "bin").mkdir(exist_ok=True)
        shutil.copy(self.binary, self.moddir / "bin/feather")
        (self.moddir / "bin/feather").chmod(0o755)
        self.fg(1111, 5555)
        self.start("daily")
        self.cmd("restore")
        wait_for(lambda: self.status().get("profile") == "off", 4, message="off after restore")
        self.daemon.terminate()
        self.daemon.wait(timeout=5)
        self.daemon = None
        r = subprocess.run(["sh", str(self.moddir / "service.sh"), "restart"], env=self.env,
                           capture_output=True, text=True, timeout=15)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        try:
            wait_for(lambda: (self.data / "control.sock").exists(), 8, message="restarted sock")
            wait_for(lambda: self.status().get("profile") == "daily", 8, message="re-enabled daily")
        finally:
            subprocess.run(["sh", str(self.moddir / "service.sh"), "stop"], env=self.env,
                           capture_output=True, text=True, timeout=15)

    def test_uninstall_removes_data_dir_and_keeps_safety_guard(self):
        shutil.copy(ROOT / "module/service.sh", self.moddir / "service.sh")
        shutil.copy(ROOT / "module/uninstall.sh", self.moddir / "uninstall.sh")
        (self.moddir / "bin").mkdir(exist_ok=True)
        shutil.copy(self.binary, self.moddir / "bin/feather")
        (self.moddir / "bin/feather").chmod(0o755)
        (self.data / "feather.md").write_text("# test log\n", encoding="utf-8")
        r = subprocess.run(["sh", str(self.moddir / "uninstall.sh")], env=self.env,
                           capture_output=True, text=True, timeout=10)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertFalse(self.data.exists())

    def test_fqm_doctor_readonly_attribution(self):
        fqm = self.fake / "proc/oplus_freqreq_monitor/fqm_dump"
        fqm.parent.mkdir(parents=True, exist_ok=True)
        fqm.write_text("cluster: 0\nreq type=MAX val=3033600 comm=UrccWorker\n  cpu_max_freq_store+0x40\n")
        self.fg(1111, 5555)
        self.start("daily")
        doc = self.cmd("doctor")
        self.assertIn("URCC/msm_performance", doc)
        self.assertIn("hub no_hard_clamp=1", doc)


if __name__ == "__main__":
    unittest.main(verbosity=2)
