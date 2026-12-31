#!/usr/bin/env python3
"""End-to-end regressions for FeatherTune v5.0 Linux 6.12 sched_ext (scx_feather) engine."""
import os
import pathlib
import shutil
import socket
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent


def find_bin():
    for cand in [
        os.environ.get("FEATHER_BIN", ""),
        os.environ.get("FEATHER_TEST_BIN", ""),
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


def wait_for(check, timeout=8.0, message="condition"):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if check():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {message}")


MOCK_SCX_SCRIPT = r"""#!/usr/bin/env python3
import os, pathlib, sys

state_p = pathlib.Path(os.environ["MOCK_SCX_STATE"])
log_p = pathlib.Path(os.environ["MOCK_SCX_LOG"])
attached = False

def log(line: str):
    with log_p.open("a", encoding="utf-8") as f:
        f.write(line + "\n")

sys.stdout.write("ok=ready\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    log(line)
    if line.startswith("cg "):
        parts = line.split()
        if len(parts) == 3 and int(parts[1]) > 0 and 0 <= int(parts[2]) <= 2:
            sys.stdout.write("ok=cg\n")
        else:
            sys.stdout.write("err=bad_cg\n")
    elif line.startswith("cfg "):
        parts = line.split()[1:]
        if 24 <= len(parts) <= 26:
            sys.stdout.write("ok=cfg\n")
        else:
            sys.stdout.write("err=bad_cfg\n")
    elif line == "attach":
        cur = state_p.read_text(encoding="utf-8").strip() if state_p.exists() else "disabled"
        if cur == "enabled" and not attached:
            sys.stdout.write("err=busy\n")
        else:
            attached = True
            state_p.write_text("enabled\n", encoding="utf-8")
            sys.stdout.write("ok=attached\n")
    elif line == "detach":
        if attached:
            attached = False
            state_p.write_text("disabled\n", encoding="utf-8")
        sys.stdout.write("ok=detached\n")
    elif line == "stats":
        cur = state_p.read_text(encoding="utf-8").strip() if state_p.exists() else "disabled"
        a = 1 if (attached and cur == "enabled") else 0
        sys.stdout.write(
            f"ok=stats attached={a} local=4200 global=310 crit=640 perf=3950 prime=120 bg=440 preempt=18 starve=2 cpuperf=2100\n"
        )
    elif line == "quit":
        if attached:
            attached = False
            state_p.write_text("disabled\n", encoding="utf-8")
        sys.stdout.write("ok=bye\n")
        sys.stdout.flush()
        break
    else:
        sys.stdout.write("err=unknown\n")
    sys.stdout.flush()
"""


class FakeScxEnv:
    def __init__(self, tmp: pathlib.Path, with_scx_kernel: bool = True):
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

        # SM8850 6+2 topology: policy0 cap=762, policy6 cap=1024
        for name, cpus, maxf, minf, cap in [
            ("policy0", "0 1 2 3 4 5", 3628800, 384000, 762),
            ("policy6", "6 7", 4608000, 768000, 1024),
        ]:
            p = self.cpu / "cpufreq" / name
            p.mkdir(parents=True, exist_ok=True)
            write_text(p / "cpuinfo_max_freq", f"{maxf}\n")
            write_text(p / "cpuinfo_min_freq", f"{minf}\n")
            write_text(p / "scaling_max_freq", f"{maxf}\n")
            write_text(p / "scaling_min_freq", f"{minf}\n")
            write_text(p / "scaling_cur_freq", "1113600\n")
            write_text(p / "scaling_governor", "walt\n")
            write_text(p / "scaling_available_governors", "walt schedutil performance\n")
            write_text(p / "scaling_available_frequencies", f"{minf} 1113600 1900800 2611200 {maxf}\n")
            write_text(p / "related_cpus", f"{cpus}\n")
            write_text(p / "affected_cpus", f"{cpus}\n")
            write_text(p / "schedutil/rate_limit_us", "1000\n")
            for c in cpus.split():
                write_text(self.cpu / f"cpu{c}/cpu_capacity", f"{cap}\n")

        write_text(self.cpu / "present", "0-7\n")
        write_text(self.cpu / "online", "0-7\n")
        write_text(self.sys / "class/backlight/panel0-backlight/brightness", "500\n")
        write_text(self.sys / "class/power_supply/battery/capacity", "82\n")
        write_text(self.sys / "class/power_supply/battery/temp", "310\n")
        write_text(self.sys / "class/power_supply/battery/status", "Discharging\n")

        # Thermal zones (shell_back + cpu-0-0)
        write_text(self.sys / "class/thermal/thermal_zone62/type", "shell_back\n")
        write_text(self.sys / "class/thermal/thermal_zone62/temp", "34000\n")
        write_text(self.sys / "class/thermal/thermal_zone62/emul_temp", "0\n")
        write_text(self.sys / "class/thermal/thermal_zone10/type", "cpu-0-0\n")
        write_text(self.sys / "class/thermal/thermal_zone10/temp", "46000\n")

        # sched_ext + BTF
        self.scx_state = self.sys / "kernel/sched_ext/state"
        if with_scx_kernel:
            write_text(self.scx_state, "disabled\n")
            write_text(self.sys / "kernel/btf/vmlinux", "BTF_STUB")

        # Android cpuset & cpuctl v1 groups
        for g in ("display", "touch", "top-app", "foreground", "background", "system-background"):
            (self.cg / g).mkdir(parents=True, exist_ok=True)
            (self.cpuctl / g).mkdir(parents=True, exist_ok=True)
            write_text(self.cg / g / "cgroup.procs", "")
            write_text(self.cpuctl / g / "cpu.uclamp.max", "max\n")

        write_text(self.proc / "sys/kernel/random/boot_id", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n")
        # SurfaceFlinger & active IME process
        write_text(self.proc / "900/comm", "surfaceflinger\n")
        write_text(self.proc / "900/cmdline", "/system/bin/surfaceflinger\0")
        write_text(self.proc / "900/oom_score_adj", "-1000\n")
        write_text(self.proc / "950/comm", "method.sogouoem\n")
        write_text(self.proc / "950/cmdline", "com.sohu.inputmethod.sogouoem\0")
        write_text(self.proc / "950/oom_score_adj", "100\n")

        # Mock scx_feather binary
        self.scx_log = tmp / "scx_mock.log"
        write_text(self.scx_log, "")
        self.scx_bin = tmp / "mock_scx_feather"
        write_text(self.scx_bin, MOCK_SCX_SCRIPT)
        self.scx_bin.chmod(0o755)

        # Fake CLI tools
        self.fakebin = tmp / "fakebin"
        self.fakebin.mkdir()
        for t in ("dumpsys", "getprop", "pm"):
            p = self.fakebin / t
            write_text(p, "#!/bin/sh\nexit 0\n")
            p.chmod(0o755)
        sp = self.fakebin / "settings"
        write_text(sp, '#!/bin/sh\n[ "$3" = "default_input_method" ] && echo "com.sohu.inputmethod.sogouoem/.SogouIME"\nexit 0\n')
        sp.chmod(0o755)

        # Default v6.0 configs (no rules.conf)
        for name in ("config.ini", "games.conf", "corealloc.conf", "apps.conf", "labels.conf"):
            shutil.copy(ROOT / "module/etc" / name, self.data / name)
        cfg = read_text(self.data / "config.ini")
        cfg = cfg.replace("boost_ms=3000", "boost_ms=500").replace("daemon_pin=1", "daemon_pin=0")
        write_text(self.data / "config.ini", cfg + "\n")
        with (self.data / "games.conf").open("a", encoding="utf-8") as f:
            f.write("\ncom.test.game\n")

    def set_fg(self, pid: int, pkg: str):
        pdir = self.proc / str(pid)
        write_text(pdir / "cmdline", pkg + "\0")
        write_text(pdir / "comm", pkg[:15] + "\n")
        write_text(pdir / "oom_score_adj", "0\n")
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
            "FEATHER_SCX_BIN": str(self.scx_bin),
            "MOCK_SCX_STATE": str(self.scx_state),
            "MOCK_SCX_LOG": str(self.scx_log),
            "PATH": str(self.fakebin) + os.pathsep + os.environ.get("PATH", ""),
        })
        return e


class ScxRegressions(unittest.TestCase):
    def setUp(self):
        self.bin = find_bin()
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="ft_scx_"))
        self.fake = FakeScxEnv(self.tmp, with_scx_kernel=True)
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
        self.proc = subprocess.Popen(
            [self.bin, "run"], env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        sock = self.fake.data / "control.sock"
        wait_for(lambda: sock.exists(), 6.0, "control.sock")

    def cli(self, *args) -> str:
        return subprocess.check_output([self.bin, *args], env=self.env, text=True, timeout=6)

    def kv(self, *args) -> dict:
        out = {}
        for line in self.cli(*args).splitlines():
            if "=" in line:
                k, v = line.split("=", 1)
                out[k.strip()] = v.strip()
        return out

    def last_cfg_fields(self):
        lines = [l for l in read_text(self.fake.scx_log).splitlines() if l.startswith("cfg ")]
        self.assertTrue(lines, "no cfg lines pushed to scx_feather")
        return lines[-1].split()[1:]

    def test_01_attach_schedutil_cgroup_inodes_topology_and_scx_cli(self):
        """Daily startup attaches scx_feather, pushes cgroup inodes & SM8850 perf_cpu_cap=762, switches governor walt->schedutil, serves scx over UNIX socket, and logs to feather.md."""
        self.fake.set_fg(5001, "com.tencent.mm")
        self.start_daemon()
        wait_for(lambda: self.kv("status").get("scx_active") == "1", 5.0, "scx_active=1")

        st = self.kv("status")
        self.assertEqual(st["scx_engine"], "scx_feather")
        self.assertEqual(st["scx_reason"], "active")
        self.assertEqual(read_text(self.fake.scx_state), "enabled")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "schedutil")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy6/scaling_governor"), "schedutil")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/schedutil/rate_limit_us"), "2000")

        # Verify journal recorded original walt governor and zero scaling_max_freq writes
        jtxt = read_text(self.fake.data / ".restore.journal")
        self.assertIn("policy0/scaling_governor\twalt", jtxt)
        self.assertIn("policy6/scaling_governor\twalt", jtxt)
        self.assertNotIn("scaling_max_freq", jtxt)
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_max_freq"), "3628800")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy6/scaling_max_freq"), "4608000")

        # Verify cgroup inodes & SM8850 masks/capacity pushed to BPF
        log_lines = read_text(self.fake.scx_log).splitlines()
        self.assertTrue(any(l.startswith("cg ") and l.endswith(" 0") for l in log_lines), log_lines)
        self.assertTrue(any(l.startswith("cg ") and l.endswith(" 2") for l in log_lines), log_lines)
        fields = self.last_cfg_fields()
        self.assertEqual(fields[0], "3f")    # perf_mask CPU0..5
        self.assertEqual(fields[1], "c0")    # prime_mask CPU6..7
        self.assertEqual(fields[2], "f")     # bg_mask CPU0..3
        self.assertEqual(fields[4], "8")     # nr_cpus
        self.assertEqual(fields[24], "762")  # perf_cpu_cap SM8850 policy0
        self.assertEqual(fields[25], "950")  # active IME tgid (com.sohu.inputmethod.sogouoem)

        # UNIX socket scx command works; no webui.token created; feather.md records SCX attach
        body = self.cli("scx")
        self.assertIn("engine=scx_feather", body)
        self.assertIn("local=4200", body)
        self.assertFalse((self.fake.data / "webui.token").exists())
        md_log = read_text(self.fake.data / "feather.md")
        self.assertIn("`scx`", md_log)
        r_adpf = subprocess.run([self.bin, "adpf"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertIn("err=unknown_cmd", r_adpf.stdout)

    def test_02_game_official_yields_to_hmbird_and_game_scx_attaches(self):
        """game_mode=official detaches scx_feather and restores walt; game_mode=scx keeps scx_feather active in mode=3."""
        self.fake.set_fg(5001, "com.tencent.mm")
        self.start_daemon()
        wait_for(lambda: self.kv("status").get("scx_active") == "1", 5.0, "daily scx active")

        # Enter game (default game_mode=official) -> immediate yield & walt restored
        self.fake.set_fg(6001, "com.test.game")
        wait_for(lambda: self.kv("status").get("profile") == "game", 5.0, "enter game")
        st_off = self.kv("status")
        self.assertEqual(st_off["scx_active"], "0")
        self.assertEqual(st_off["scx_engine"], "yield_hmbird")
        self.assertEqual(read_text(self.fake.scx_state), "disabled")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "walt")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy6/scaling_governor"), "walt")

        # Switch game_mode=scx -> re-attaches scx_feather in game mode (mode=3, full 1024/1024 caps)
        self.cli("set", "game_mode", "scx")
        wait_for(lambda: self.kv("status").get("scx_active") == "1", 5.0, "game scx active")
        fields = self.last_cfg_fields()
        self.assertEqual(fields[5], "3")     # FT_MODE_GAME
        self.assertEqual(fields[13], "1024") # perf_cap
        self.assertEqual(fields[14], "1024") # prime_cap
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "schedutil")

    def test_03_camera_and_external_scx_yield_cleanly(self):
        """Camera scene yields (yield_camera) and already-enabled external sched_ext yields (yield_external) without fighting."""
        self.fake.set_fg(5001, "com.tencent.mm")
        self.start_daemon()
        wait_for(lambda: self.kv("status").get("scx_active") == "1", 5.0, "scx active")

        self.fake.set_fg(6100, "com.oplus.camera")
        wait_for(lambda: self.kv("status").get("profile") == "camera", 5.0, "camera profile")
        st_cam = self.kv("status")
        self.assertEqual(st_cam["scx_active"], "0")
        self.assertEqual(st_cam["scx_engine"], "yield_camera")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "walt")

        # Simulate external vendor sched_ext (e.g. multimedia_ops) attached before returning to daily
        write_text(self.fake.scx_state, "enabled\n")
        self.fake.set_fg(5001, "com.tencent.mm")
        wait_for(lambda: self.kv("status").get("profile") == "daily", 7.0, "back to daily")
        st_ext = self.kv("status")
        self.assertEqual(st_ext["scx_active"], "0")
        self.assertEqual(st_ext["scx_engine"], "yield_external")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "walt")

    def test_04_thermal_headroom_emul_temp_skip_and_low_battery_sleep_updates(self):
        """Thermal headroom skips shell_back with emul_temp>0, reacts to genuine skin rise, and pushes sleep/low_batt configs."""
        self.fake.set_fg(5001, "com.tencent.mm")
        self.start_daemon()
        wait_for(lambda: self.kv("status").get("scx_active") == "1", 5.0, "scx active")

        # Inject fake emul_temp=45000 on shell_back (simulating OP15Charge): must be SKIPPED -> headroom stays 100!
        write_text(self.fake.sys / "class/thermal/thermal_zone62/emul_temp", "45000\n")
        write_text(self.fake.sys / "class/thermal/thermal_zone62/temp", "45000\n")
        self.cli("doctor")  # forces immediate thermal refresh
        self.assertEqual(self.kv("status")["scx_headroom"], "100")

        # Remove emul_temp, wait for 500ms launch boost to settle, then raise real shell_back=44000 (44C -> headroom=25%)
        time.sleep(0.6)
        self.cli("apply")
        fields_cool = self.last_cfg_fields()
        write_text(self.fake.sys / "class/thermal/thermal_zone62/emul_temp", "0\n")
        write_text(self.fake.sys / "class/thermal/thermal_zone62/temp", "44000\n")
        self.cli("doctor")
        self.cli("apply")
        self.assertEqual(self.kv("status")["scx_headroom"], "25")
        fields_hot = self.last_cfg_fields()
        self.assertLess(int(fields_hot[14]), int(fields_cool[14])) # prime_soft_cap tightened vs cool baseline
        self.assertLessEqual(int(fields_hot[14]), 700)             # hr=25% -> 67% thermal scaling (<= 686 on T3_BURST)
        self.assertGreater(int(fields_hot[19]), int(fields_cool[19])) # prime_util_thresh raised
        self.assertGreater(int(fields_hot[19]), 650)
        self.assertEqual(fields_hot[21], "25")                     # thermal_headroom

        # Screen off -> sleep mode sets prime_cap=0 (blocks prime wakeups while sleeping)
        write_text(self.fake.sys / "class/backlight/panel0-backlight/brightness", "0\n")
        wait_for(lambda: self.kv("status").get("profile") == "sleep", 6.0, "sleep mode")
        fields_slp = self.last_cfg_fields()
        self.assertEqual(fields_slp[5], "2")  # FT_MODE_SLEEP
        self.assertEqual(fields_slp[14], "0") # prime_cap=0

    def test_05_scx_disable_and_non_scx_kernel_fallback_to_walt(self):
        """Disabling scx_enable=0 or missing kernel sched_ext falls back cleanly to WALT/EAS without errors."""
        self.fake.set_fg(5001, "com.tencent.mm")
        self.start_daemon()
        wait_for(lambda: self.kv("status").get("scx_active") == "1", 5.0, "scx active")

        self.cli("set", "scx_enable", "0")
        st = self.kv("status")
        self.assertEqual(st["scx_active"], "0")
        self.assertEqual(st["scx_engine"], "fallback_walt")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "walt")
        self.assertEqual(read_text(self.fake.scx_state), "disabled")

        # Separate non-SCX kernel environment
        tmp2 = pathlib.Path(tempfile.mkdtemp(prefix="ft_noscx_"))
        try:
            f2 = FakeScxEnv(tmp2, with_scx_kernel=False)
            f2.set_fg(5001, "com.tencent.mm")
            e2 = f2.env()
            pr2 = subprocess.Popen([self.bin, "run"], env=e2, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                wait_for(lambda: (f2.data / "control.sock").exists(), 6.0, "noscx sock")
                out = subprocess.check_output([self.bin, "status"], env=e2, text=True, timeout=6)
                kv2 = dict(l.split("=", 1) for l in out.splitlines() if "=" in l)
                self.assertEqual(kv2["scx_active"], "0")
                self.assertEqual(kv2["scx_engine"], "fallback_walt")
                self.assertEqual(kv2["scx_reason"], "no_sched_ext")
                self.assertEqual(read_text(f2.cpu / "cpufreq/policy0/scaling_governor"), "walt")
            finally:
                pr2.terminate()
                pr2.wait(timeout=4)
        finally:
            shutil.rmtree(tmp2, ignore_errors=True)

    def test_06_sigkill_journal_restore_and_adpf_purge(self):
        """SIGKILL + journal-restore restores walt governor; all removed Google ADPF keys/commands are rejected."""
        self.fake.set_fg(5001, "com.tencent.mm")
        self.start_daemon()
        wait_for(lambda: self.kv("status").get("scx_active") == "1", 5.0, "scx active")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "schedutil")

        # Verify ADPF completely purged
        for key in ("adpf_enable", "adpf_target_fps", "adpf_worker_max", "prop_sf_adpf", "prop_hwui_hint"):
            r = subprocess.run([self.bin, "set", key, "1"], env=self.env, capture_output=True, text=True, timeout=5)
            self.assertIn("err=unknown_key", r.stdout, key)
        r_gm = subprocess.run([self.bin, "set", "game_mode", "adpf"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertIn("err=bad_value", r_gm.stdout)
        r_cmd = subprocess.run([self.bin, "adpf"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertIn("err=unknown_cmd", r_cmd.stdout)

        # SIGKILL daemon -> mock child sees stdin EOF and detaches, journal-restore restores walt + rate_limit_us
        self.proc.kill()
        self.proc.wait()
        self.proc = None
        out = self.cli("journal-restore")
        self.assertIn("restored=", out)
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/scaling_governor"), "walt")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy6/scaling_governor"), "walt")
        self.assertEqual(read_text(self.fake.cpu / "cpufreq/policy0/schedutil/rate_limit_us"), "1000")
        self.assertFalse((self.fake.data / ".restore.journal").exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
