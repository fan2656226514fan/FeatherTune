#!/usr/bin/env python3
"""End-to-end regressions for FeatherTune cvchg (multi-protocol CV + thermal PI closed-loop)."""
import os
import pathlib
import shutil
import stat
import struct
import subprocess
import sys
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


def write_u32_be(path: pathlib.Path, vals):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"".join(struct.pack(">I", v) for v in vals))


def write_text(path: pathlib.Path, text: str, mode=0o644):
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists():
        os.chmod(path, 0o644)
    path.write_text(text, encoding="utf-8")
    os.chmod(path, mode)


def read_text(path: pathlib.Path) -> str:
    return path.read_text(encoding="utf-8").strip()


class FakeOp15Env:
    """Simulates a real OnePlus 15 (PLK110, 7300mAh silicon_1 2S, ColorOS 17) charging sysfs/procfs."""

    def __init__(self, tmp: pathlib.Path, with_kmod=True):
        self.root = tmp
        self.sys = tmp / "sys"
        self.proc = tmp / "proc"
        self.dev = tmp / "dev"
        self.data = tmp / "data"
        self.mod = tmp / "mod"
        self.cpu = self.sys / "devices/system/cpu"
        self.cg = tmp / "cpuset"
        self.cpuctl = tmp / "cpuctl"
        for d in (self.sys, self.proc, self.dev, self.data, self.mod, self.cpu, self.cg, self.cpuctl):
            d.mkdir(parents=True, exist_ok=True)

        # Minimal CPU topology & cgroups so daemon starts cleanly
        pol = self.cpu / "cpufreq/policy0"
        pol.mkdir(parents=True, exist_ok=True)
        write_text(pol / "cpuinfo_max_freq", "3628800\n")
        write_text(pol / "cpuinfo_min_freq", "768000\n")
        write_text(pol / "scaling_max_freq", "3628800\n")
        write_text(pol / "scaling_min_freq", "768000\n")
        write_text(pol / "scaling_cur_freq", "1800000\n")
        write_text(pol / "scaling_governor", "walt\n")
        write_text(pol / "scaling_available_frequencies", "768000 1800000 2800000 3628800\n")
        write_text(pol / "related_cpus", "0 1\n")
        write_text(self.sys / "class/backlight/panel0-backlight/brightness", "500\n")
        for g in ("background", "system-background", "foreground", "top-app"):
            (self.cg / g).mkdir(parents=True, exist_ok=True)
            (self.cpuctl / g).mkdir(parents=True, exist_ok=True)
            write_text(self.cg / g / "cpus", "0-1\n")
            write_text(self.cg / g / "cgroup.procs", "")
            write_text(self.cpuctl / g / "cpu.uclamp.max", "max\n")

        # Real OnePlus 15 DT values (vbatt-ov=4600, fv=4530, ufcs_hw=4580, ufcs_third=4530, pps=4530)
        dt = self.sys / "firmware/devicetree/base/soc"
        write_u32_be(dt / "oplus,comm/oplus,batt_num", [2])
        write_u32_be(dt / "oplus,comm/oplus_spec,vbatt-ov-thr-mv", [4600])
        write_u32_be(dt / "oplus,comm/oplus_spec,fv-mv", [4520, 4530, 4500, 4130])
        write_u32_be(dt / "oplus,ufcs_charge/oplus,ufcs_full_normal_sw_vbat", [4570])
        write_u32_be(dt / "oplus,ufcs_charge/oplus,ufcs_full_normal_hw_vbat", [4580])
        write_u32_be(dt / "oplus,ufcs_charge/oplus,ufcs_full_normal_sw_vbat_third", [4530])
        write_u32_be(dt / "oplus,ufcs_charge/oplus,curr_max_ma", [10900])
        write_u32_be(dt / "oplus,pps_charge/oplus,pps_full_normal_sw_vbat", [4530])
        write_u32_be(dt / "oplus,pps_charge/oplus,curr_max_ma", [5000])

        # Power supply nodes
        ps = self.sys / "class/power_supply"
        write_text(ps / "battery/capacity", "55\n")
        write_text(ps / "battery/temp", "360\n")
        write_text(ps / "battery/status", "Charging\n")
        write_text(ps / "battery/voltage_now", "4200000\n")
        write_text(ps / "battery/current_now", "-4500000\n")
        write_text(ps / "usb/online", "1\n")

        # Oplus votables (force_active intentionally 0444 just like real ColorOS 17!)
        vot = self.proc / "oplus-votable"
        for name in (
            "UFCS_CURR", "PPS_CURR", "COOL_DOWN", "FV_MAX", "GAUGE_UPDATE",
            "UFCS_DISABLE", "VOOC_DISABLE", "PPS_DISABLE", "CHG_DISABLE",
            "VOOC_CURR", "WIRED_FCC", "WIRED_ICL", "PLC_FORCE_BUCK",
        ):
            write_text(vot / name / "force_active", "0\n", mode=0o444)
            write_text(vot / name / "force_val", "0\n", mode=0o644)
        write_text(vot / "UFCS_CURR/status", "UFCS_CURR: ADAPTER_IMAX_VOTER: en=1, v=10950\n")

        # Oplus battery_log + common
        ob = self.sys / "class/oplus_chg/battery"
        oc = self.sys / "class/oplus_chg/common"
        write_text(
            ob / "battery_log_head",
            "vbat_mv,ibat_ma,ui_soc,batt_soc,batt_temp,shell_temp,wired_online,charge_type,wired_vbus_mv,wired_ibus_ma\n",
        )
        write_text(ob / "mmi_charging_enable", "1\n")
        write_text(oc / "adapter_power", "100000\n")
        write_text(oc / "cpa_power", "100000\n")
        write_text(oc / "plc", "status=2\n")
        self.set_sample(vbat_mv=4200, ibat_ma=-4500, soc=55, temp01=360, online=1, chgtype=15, vbus_mv=9200)

        # Optional fake cvchg.ko parameters
        if with_kmod:
            kp = self.sys / "module/cvchg/parameters"
            write_text(kp / "full_hook", "N\n")
            write_text(kp / "ladder_hook", "0\n")
            write_text(kp / "ladder_vbat", "4545\n")
            write_text(kp / "warm_hook", "0\n")
            write_text(kp / "pdo_hook", "N\n")
            write_text(kp / "puc_stat", "0 0 1 0 1 1096 0 0\n")
            write_text(kp / "full_stat", "0 0 1\n")
            write_text(kp / "warm_stat", "1 0 0 440 1 0 0 440 0 0 0\n")
            write_text(kp / "pdo_stat", "1 620 24 500 9408 1 0 0 0\n")

        # shell_back thermal zone
        tz = self.sys / "class/thermal/thermal_zone66"
        write_text(tz / "type", "shell_back\n")
        write_text(tz / "temp", "36000\n")
        write_text(tz / "emul_temp", "0\n")

        # Default config (enable=1, cvchg_enable=0 initially)
        write_text(self.data / "config.ini", "enable=1\nmode=daily\ncvchg_enable=0\ncvchg_thermal_target=450\n")
        write_text(self.data / "games.conf", "")
        write_text(self.data / "rules.conf", "")
        write_text(self.data / "apps.conf", "")

    def set_sample(self, vbat_mv=4200, ibat_ma=-4500, soc=55, temp01=360, online=1, chgtype=15, vbus_mv=9200):
        write_text(
            self.sys / "class/oplus_chg/battery/battery_log_content",
            f"{vbat_mv},{ibat_ma},{soc},{soc},{temp01},{temp01},{online},{chgtype},{vbus_mv},3000\n",
        )
        write_text(self.sys / "class/power_supply/battery/capacity", f"{soc}\n")
        write_text(self.sys / "class/power_supply/battery/temp", f"{temp01}\n")
        write_text(self.sys / "class/power_supply/usb/online", f"{online}\n")

    def env(self, port=0):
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
            "FEATHER_HMBIRD_SYS": str(self.proc / "sys/hmbird_II"),
            "FEATHER_HTTP_PORT": str(port or (20000 + (os.getpid() % 10000))),
        })
        return e


class CvChgTests(unittest.TestCase):
    def setUp(self):
        self.bin = find_bin()
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="ft_cvchg_"))
        self.fake = FakeOp15Env(self.tmp)
        self.port = 24000 + (abs(hash(self._testMethodName)) % 5000)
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
            [self.bin, "run"],
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        sock = self.fake.data / "control.sock"
        for _ in range(50):
            if sock.exists():
                return
            time.sleep(0.05)
        self.fail("daemon did not bind control.sock")

    def cli(self, *args) -> str:
        out = subprocess.check_output([self.bin, *args], env=self.env, text=True, timeout=5)
        return out

    def kv(self, *args) -> dict:
        out = {}
        for line in self.cli(*args).splitlines():
            if "=" in line:
                k, v = line.split("=", 1)
                out[k.strip()] = v.strip()
        return out

    def vot_active(self, name: str) -> str:
        return read_text(self.fake.proc / "oplus-votable" / name / "force_active")

    def vot_val(self, name: str) -> str:
        return read_text(self.fake.proc / "oplus-votable" / name / "force_val")

    def kparam(self, name: str) -> str:
        return read_text(self.fake.sys / "module/cvchg/parameters" / name)

    def test_01_default_off_zero_writes(self):
        """With cvchg_enable=0 (default), daemon never touches votables or kmod hooks."""
        self.start_daemon()
        time.sleep(1.2)
        st = self.kv("status")
        self.assertEqual(st["cfg_cvchg_enable"], "0")
        self.assertEqual(st["cvchg_phase"], "off")
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.vot_active("COOL_DOWN"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(self.kparam("ladder_hook"), "0")
        self.assertEqual(self.kparam("pdo_hook"), "N")

    def test_02_op15_dt_calibration_and_ufcs_engage(self):
        """Enabling cvchg auto-calibrates OP15 4530/4555mV limits, engages UFCS, sets hooks, and restores on disable."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        time.sleep(0.3)
        st = self.kv("status")
        self.assertEqual(st["cvchg_engaged"], "1")
        self.assertEqual(st["cvchg_phase"], "engaged")
        self.assertEqual(st["cvchg_proto"], "UFCS")
        # OnePlus 15 safe DT auto calibration (NOT OP13's 4560/4575!)
        self.assertEqual(st["cvchg_setpoint_mv"], "4530")
        self.assertEqual(st["cvchg_failsafe_mv"], "4550")
        self.assertEqual(self.vot_active("UFCS_CURR"), "1")
        self.assertEqual(self.vot_active("COOL_DOWN"), "1")
        self.assertEqual(self.vot_active("FV_MAX"), "1")
        self.assertEqual(self.vot_val("FV_MAX"), "4535")
        # Verify 0444 original mode preserved on force_active
        mode = stat.S_IMODE(os.stat(self.fake.proc / "oplus-votable/UFCS_CURR/force_active").st_mode)
        self.assertEqual(mode, 0o444)
        # Hooks synced properly (ladder_vbat=4545, ladder=1, warm=1, pdo=1, full=0)
        self.assertEqual(self.kparam("ladder_vbat"), "4545")
        self.assertEqual(self.kparam("ladder_hook"), "1")
        self.assertEqual(self.kparam("warm_hook"), "1")
        self.assertEqual(self.kparam("pdo_hook"), "1")
        self.assertEqual(self.kparam("full_hook"), "N")

        # Disable cvchg -> immediate atomic restore of ALL votables & hooks
        self.cli("set", "cvchg_enable", "0")
        time.sleep(0.3)
        st2 = self.kv("status")
        self.assertEqual(st2["cvchg_engaged"], "0")
        self.assertEqual(st2["cvchg_phase"], "off")
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.vot_active("COOL_DOWN"), "0")
        self.assertEqual(self.vot_active("FV_MAX"), "0")
        self.assertEqual(self.kparam("ladder_hook"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(self.kparam("pdo_hook"), "0")
        self.assertEqual(self.kparam("ladder_vbat"), "4545")
        jtxt = (self.fake.data / ".restore.journal").read_text(encoding="utf-8") if (self.fake.data / ".restore.journal").exists() else ""
        self.assertNotIn("module/cvchg", jtxt)
        self.assertNotIn("ladder_vbat", jtxt)
        self.assertNotIn("oplus-votable", jtxt)

    def test_03_svooc_bypass_and_plc_yield(self):
        """SVOOC(14) is bypassed to stock; ColorOS PLC bypass (status=3) yields immediately."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        time.sleep(0.2)
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

        # Switch to ColorOS PLC bypass charging (status=3)
        write_text(self.fake.sys / "class/oplus_chg/common/plc", "status=3\n")
        self.cli("apply")
        st = self.kv("status")
        self.assertEqual(st["cvchg_phase"], "bypass")
        self.assertEqual(st["cvchg_engaged"], "0")
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(self.kparam("ladder_hook"), "0")

        # Exit PLC bypass (needs 2 debounce ticks)
        write_text(self.fake.sys / "class/oplus_chg/common/plc", "status=2\n")
        self.cli("apply")
        self.cli("apply")
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

        # Switch protocol to SVOOC(14) -> immediate release to stock
        self.fake.set_sample(vbat_mv=4200, ibat_ma=-8000, soc=55, temp01=380, online=1, chgtype=14, vbus_mv=10000)
        self.cli("apply")
        st_sv = self.kv("status")
        self.assertEqual(st_sv["cvchg_engaged"], "0")
        self.assertEqual(st_sv["cvchg_proto"], "SVOOC")
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")

    def test_04_high_temp_50c_handover_and_hysteresis(self):
        """At >=50.0C, all forces & hooks are released; stays held at 49.0C; resumes at <=48.0C."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

        # Hit 50.0C -> immediate handover to OEM
        self.fake.set_sample(vbat_mv=4250, ibat_ma=-4000, soc=60, temp01=500, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        st_ht = self.kv("status")
        self.assertEqual(st_ht["cvchg_phase"], "high_temp")
        self.assertEqual(st_ht["cvchg_engaged"], "0")
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.vot_active("COOL_DOWN"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(self.kparam("ladder_hook"), "0")

        # 49.0C -> still held (hysteresis <= 48.0C)
        self.fake.set_sample(vbat_mv=4250, ibat_ma=-4000, soc=60, temp01=490, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_phase"], "high_temp")

        # 48.0C -> resumes cleanly
        self.fake.set_sample(vbat_mv=4250, ibat_ma=-4000, soc=60, temp01=480, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

    def test_05_failsafe_instant_latch_and_recover(self):
        """Extreme overvoltage (>=4580mV on OP15) latches CHG_DISABLE=1 immediately and recovers <4200mV."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

        # Spike to 4580mV (>= instant_fs=4575, still 20mV below 4600 HW OV!)
        self.fake.set_sample(vbat_mv=4580, ibat_ma=-2000, soc=92, temp01=390, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        st_fs = self.kv("status")
        self.assertEqual(st_fs["cvchg_phase"], "failsafe")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "1")
        self.assertEqual(self.vot_val("CHG_DISABLE"), "1")
        # P0 #3: FAILSAFE latch MUST release UFCS_CURR / COOL_DOWN / FV_MAX forces!
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.vot_active("COOL_DOWN"), "0")
        self.assertEqual(self.vot_active("FV_MAX"), "0")
        self.assertEqual(self.kparam("ladder_hook"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")

        # Still 4300mV -> remains latched
        self.fake.set_sample(vbat_mv=4300, ibat_ma=0, soc=92, temp01=380, online=1, chgtype=15, vbus_mv=5000)
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_phase"], "failsafe")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "1")

        # Drops below 4200mV -> releases CHG_DISABLE
        self.fake.set_sample(vbat_mv=4180, ibat_ma=0, soc=90, temp01=370, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "0")

    def test_06_sigkill_journal_recovery_restores_0444_votables(self):
        """Even after SIGKILL, `feather journal-restore` clears 0444 force_active and hooks cleanly."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        self.assertEqual(self.vot_active("UFCS_CURR"), "1")
        self.assertEqual(self.kparam("ladder_hook"), "1")

        # Abrupt SIGKILL (simulating crash / OOM kill)
        self.proc.kill()
        self.proc.wait()

        # Run crash-recovery journal replay
        out = self.cli("journal-restore")
        self.assertIn("restored=", out)
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.vot_val("UFCS_CURR"), "0")
        self.assertEqual(self.vot_active("COOL_DOWN"), "0")
        self.assertEqual(self.vot_active("FV_MAX"), "0")
        self.assertEqual(self.kparam("ladder_hook"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(self.kparam("pdo_hook"), "0")
        self.assertEqual(self.kparam("ladder_vbat"), "4545")
        jtxt = (self.fake.data / ".restore.journal").read_text(encoding="utf-8") if (self.fake.data / ".restore.journal").exists() else ""
        self.assertNotIn("module/cvchg", jtxt)
        self.assertNotIn("ladder_vbat", jtxt)
        self.assertNotIn("oplus-votable", jtxt)

    def test_07_pps_pure_userspace_fallback_clamps_4480(self):
        """Without cvchg.ko, PPS setpoint is safely clamped to <=4480mV to avoid OEM 4500mV curve exit."""
        shutil.rmtree(self.fake.sys / "module/cvchg")
        self.fake.set_sample(vbat_mv=4150, ibat_ma=-3000, soc=50, temp01=360, online=1, chgtype=8, vbus_mv=8800)
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        st = self.kv("status")
        self.assertEqual(st["cvchg_engaged"], "1")
        self.assertEqual(st["cvchg_proto"], "PPS")
        self.assertEqual(st["cvchg_kmod"], "0")
        self.assertEqual(st["cvchg_setpoint_mv"], "4480")
        self.assertEqual(self.vot_active("PPS_CURR"), "1")

    def test_08_thermal_pi_derating_reduces_ceiling(self):
        """Battery temp above thermal target (45.0C) drives velocity-PI ceiling down cleanly."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        st0 = self.kv("status")
        ceil0 = int(st0["cvchg_ceiling_ma"])
        self.assertGreater(ceil0, 5000)

        # Simulate sustained temperature above target (47.0C = 470, err=+20 -> >=1.5C over target -> <= -80mA/s)
        self.fake.set_sample(vbat_mv=4250, ibat_ma=-6000, soc=60, temp01=470, online=1, chgtype=15, vbus_mv=9200)
        time.sleep(2.3)
        st1 = self.kv("status")
        ceil1 = int(st1["cvchg_ceiling_ma"])
        self.assertLess(ceil1, ceil0, f"expected ceiling to drop under 47.0C: before={ceil0} after={ceil1}")
        self.assertGreaterEqual(ceil1, 910)

    def test_09_all_protocols_disabled_fail_closed(self):
        """Disabling UFCS+VOOC+PPS simultaneously fails closed by keeping PPS_DISABLE=0."""
        self.start_daemon()
        self.cli("set", "cvchg_ufcs_enable", "0")
        self.cli("set", "cvchg_vooc_enable", "0")
        self.cli("set", "cvchg_pps_enable", "0")
        self.cli("set", "cvchg_enable", "1")
        self.assertEqual(self.vot_active("UFCS_DISABLE"), "1")
        self.assertEqual(self.vot_active("VOOC_DISABLE"), "1")
        self.assertEqual(self.vot_active("PPS_DISABLE"), "0")

    def test_10_removed_legacy_keys_rejected_while_cvchg_engaged(self):
        """Removed charge_ctrl / shell_inject / bypass_buck keys are rejected and never touch votables."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        time.sleep(0.3)
        st = self.kv("status")
        self.assertEqual(st["cvchg_engaged"], "1")
        self.assertNotIn("cfg_charge_ctrl", st)
        self.assertNotIn("cfg_cvchg_shell_inject", st)
        self.assertNotIn("cvchg_shell_on", st)
        self.assertNotIn("chg_last_pct", st)
        for key, val in (("charge_ctrl", "1"), ("cvchg_shell_inject", "1"), ("cvchg_bypass_buck", "1")):
            r = subprocess.run([self.bin, "set", key, val], env=self.env, text=True, capture_output=True, timeout=5)
            self.assertEqual(r.returncode, 1, f"{key}: {r.stdout}{r.stderr}")
            self.assertIn("err=unknown_key", r.stdout, f"{key}: {r.stdout}")

    def test_11_pd_bypass_no_hooks_and_unplug_cleans_artifacts(self):
        """PD(6) does not activate warm_hook; unplug clears protocol disables and hooks."""
        self.start_daemon()
        self.cli("set", "cvchg_vooc_enable", "0")
        # Plug in PD(6) charger
        self.fake.set_sample(vbat_mv=4100, ibat_ma=-2000, soc=50, temp01=360, online=1, chgtype=6, vbus_mv=9000)
        self.cli("set", "cvchg_enable", "1")
        st = self.kv("status")
        self.assertEqual(st["cvchg_engaged"], "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(read_text(self.fake.sys / "class/thermal/thermal_zone66/emul_temp"), "0")
        self.assertEqual(self.vot_active("VOOC_DISABLE"), "1")

        # Unplug from non-engaged PD state -> MUST clear VOOC_DISABLE too!
        self.fake.set_sample(vbat_mv=4100, ibat_ma=0, soc=50, temp01=360, online=0, chgtype=0, vbus_mv=0)
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_phase"], "unplugged")
        self.assertEqual(self.vot_active("VOOC_DISABLE"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")

    def test_12_voltage_mv_normalization_and_kmod_toggle(self):
        """status chg_mv/chg_ma are normalized to mV/mA; disabling cvchg_kmod_enable clears hooks immediately."""
        self.start_daemon()
        st0 = self.kv("status")
        # voltage_now in FakeEnv is 4200000 uV -> chg_mv MUST be 4200 mV (not 4200000!)
        self.assertEqual(st0["chg_mv"], "4200")
        self.assertEqual(st0["cvchg_nodes_ok"], "1")
        self.assertEqual(st0.get("cvchg_kmod_err", ""), "")

        self.cli("set", "cvchg_enable", "1")
        time.sleep(0.3)
        self.assertEqual(self.kparam("ladder_hook"), "1")
        self.assertEqual(self.kparam("warm_hook"), "1")
        self.assertEqual(self.kparam("pdo_hook"), "1")

        # Turn off cvchg_kmod_enable while engaged -> hooks immediately cleared, CV loop keeps running
        self.cli("set", "cvchg_kmod_enable", "0")
        time.sleep(0.3)
        st1 = self.kv("status")
        self.assertEqual(st1["cvchg_engaged"], "1")
        self.assertEqual(self.kparam("ladder_hook"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(self.kparam("pdo_hook"), "0")

    def test_13_thermal_49c_to_43c_80soc_recovers_power(self):
        """After thermal derating & cv_only at 80% SOC, cooling back to 43C (vbat=4505mV) unlatches cv_only and ramps power back up."""
        # Simulate a ~30W (3400mA cap) charging session at 80% SOC matching the user's real 49C -> 43C scenario
        write_text(self.fake.sys / "class/oplus_chg/common/adapter_power", "33000\n")
        write_text(self.fake.sys / "class/oplus_chg/common/cpa_power", "33000\n")
        self.start_daemon()
        self.cli("set", "cvchg_thermal_target", "480")
        self.fake.set_sample(vbat_mv=4320, ibat_ma=-3100, soc=80, temp01=440, online=1, chgtype=15, vbus_mv=9200)
        self.cli("set", "cvchg_enable", "1")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

        # Hit thermal wall (49.5C) + high-current voltage polarization (4535mV >= vbat_cv_only=4530mV)
        # so both cv_only latches and thermal/PID drive ceiling + target down toward 10W floor.
        for ib in (-2800, -2000, -1400, -1000):
            self.fake.set_sample(vbat_mv=4535, ibat_ma=ib, soc=80, temp01=495, online=1, chgtype=15, vbus_mv=9200)
            time.sleep(0.55)
        st_hot = self.kv("status")
        self.assertEqual(st_hot["cvchg_phase"], "cv_only", f"expected cv_only at 4535mV: {st_hot}")
        ceil_hot = int(st_hot["cvchg_ceiling_ma"])
        tgt_hot = int(st_hot["cvchg_target_ma"])

        # Cool back down to 43.0C at 80% SOC, light-load vbat=4505mV (< setpoint-15=4515mV, previously deadlocked!).
        # Pulse tiny vbat jitter (4505/4504) so gauge_fresh triggers every cycle as on real BQ/SGM fuel gauge.
        for step in range(8):
            vb = 4505 if step % 2 == 0 else 4504
            self.fake.set_sample(vbat_mv=vb, ibat_ma=-1000 - step * 10, soc=80, temp01=430, online=1, chgtype=15, vbus_mv=9200)
            time.sleep(0.55)

        st_cool = self.kv("status")
        self.assertEqual(st_cool["cvchg_phase"], "engaged", f"cv_only must unlatch after cooling to 43C @ 4505mV: {st_cool}")
        self.assertGreater(
            int(st_cool["cvchg_ceiling_ma"]),
            ceil_hot,
            f"thermal ceiling must recover when cooled to 43C: hot={ceil_hot} cool={st_cool['cvchg_ceiling_ma']}",
        )
        self.assertGreater(
            int(st_cool["cvchg_target_ma"]),
            tgt_hot + 150,
            f"target_current must climb out of 10W stall when cooled to 43C: hot={tgt_hot} cool={st_cool['cvchg_target_ma']}",
        )

    def test_14_restore_while_charging_soft_handover_and_failsafe_guard(self):
        """Calling restore during FAILSAFE overvoltage releases hooks/votables in safe order while retaining CHG_DISABLE=1 until unplugged."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

        # Trigger instant FAILSAFE latch (>= 4575mV)
        self.fake.set_sample(vbat_mv=4580, ibat_ma=-2000, soc=92, temp01=390, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_phase"], "failsafe")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "1")

        # User clicks "restore" while charger is still plugged and battery is still >= 4200mV (4480mV)
        self.fake.set_sample(vbat_mv=4480, ibat_ma=0, soc=92, temp01=385, online=1, chgtype=15, vbus_mv=9200)
        out = self.cli("restore")
        self.assertIn("ok=restored", out)
        st_rst = self.kv("status")
        self.assertEqual(st_rst["profile"], "off")
        self.assertEqual(st_rst["cvchg_phase"], "failsafe")
        # All charging control votables and kernel hooks cleared, EXCEPT CHG_DISABLE=1 overvoltage shield
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.vot_active("COOL_DOWN"), "0")
        self.assertEqual(self.vot_active("FV_MAX"), "0")
        self.assertEqual(self.kparam("ladder_hook"), "0")
        self.assertEqual(self.kparam("warm_hook"), "0")
        self.assertEqual(self.kparam("pdo_hook"), "0")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "1")
        self.assertEqual(self.vot_val("CHG_DISABLE"), "1")

        # Once user unplugs cable (usb/online=0), disabled-state monitor releases CHG_DISABLE=0 cleanly
        self.fake.set_sample(vbat_mv=4450, ibat_ma=0, soc=92, temp01=380, online=0, chgtype=0, vbus_mv=0)
        time.sleep(1.5)
        st_unplug = self.kv("status")
        self.assertEqual(st_unplug["cvchg_phase"], "off")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "0")

    def test_15_chglog_records_analyzes_downsamples_and_guards_delete(self):
        """Charging session logger records stock & cvchg charging, computes Ah/Wh/FCC KPIs, downsamples >180 rows, and blocks deleting active/invalid files."""
        self.start_daemon()
        # Even with cvchg_enable=0 (stock charging), active charging is recorded automatically
        time.sleep(1.3)
        lst = self.cli("chglog", "list")
        self.assertIn("RESULT=ok", lst)
        csv_lines = [l for l in lst.splitlines() if l.startswith("CSV=")]
        self.assertGreaterEqual(len(csv_lines), 1, f"expected active chglog CSV: {lst}")
        act_file = csv_lines[0].split("=", 1)[1].split("|")[0]
        self.assertTrue(act_file.startswith("chg_") and act_file.endswith(".csv"))

        # Active session cannot be deleted; path traversal is rejected (CLI returns exit 1 on err=*)
        r_inuse = subprocess.run([self.bin, "chglog", "del", act_file], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertEqual(r_inuse.returncode, 1)
        self.assertIn("err=csv_in_use", r_inuse.stdout)
        r_bad = subprocess.run([self.bin, "chglog", "del", "../config.ini"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertEqual(r_bad.returncode, 1)
        self.assertIn("err=bad_file", r_bad.stdout)

        # Enable cvchg to record an ENGAGE event and a second sample
        self.fake.set_sample(vbat_mv=4260, ibat_ma=-6200, soc=57, temp01=385, online=1, chgtype=15, vbus_mv=9200)
        self.cli("set", "cvchg_enable", "1")
        time.sleep(1.3)
        rd = self.cli("chglog", "read", "latest")
        self.assertIn("RESULT=ok", rd)
        self.assertIn("---BEGIN---", rd)
        self.assertIn("CELL_SERIES=2", rd)
        self.assertIn("PROTO=15", rd)

        # Synthetic 240-row historical session verifies trapezoidal Ah/Wh, EST_FCC_AH and <=195-point fidelity downsampling
        hist_file = "chg_20260101_120000.csv"
        hist_dir = self.fake.data / "chglogs"
        hist_dir.mkdir(parents=True, exist_ok=True)
        lines = ["ts,soc,vbat_mv,ibat_ma,temp01,vbus_mv,chgtype,target_ma,note"]
        base_ts = 1767268800
        for i in range(240):
            soc = 20 + int(i * 60 / 239)
            vbat = 3950 + int(i * 550 / 239)
            ibat = 6000 if i < 180 else 2500
            temp = 320 + int(i * 110 / 239)
            note = "ENGAGE" if i == 0 else ("CV_ONLY" if i == 180 else "PID")
            lines.append(f"{base_ts + i * 5},{soc},{vbat},{ibat},{temp},9200,15,{ibat},{note}")
        (hist_dir / hist_file).write_text("\n".join(lines) + "\n", encoding="utf-8")

        hist_out = self.cli("chglog", "read", hist_file)
        head_txt, body_txt = hist_out.split("---BEGIN---\n", 1)
        hkv = dict(l.split("=", 1) for l in head_txt.splitlines() if "=" in l)
        self.assertEqual(hkv["ROWS"], "240")
        self.assertEqual(hkv["START_SOC"], "20")
        self.assertEqual(hkv["END_SOC"], "80")
        self.assertNotEqual(hkv["EST_FCC_AH"], "NA")
        self.assertGreater(float(hkv["CHARGE_WH"]), 10.0)
        self.assertEqual(hkv["CV_ONLY_SOC"], "65")
        out_rows = [l for l in body_txt.splitlines() if l.strip()]
        self.assertLessEqual(len(out_rows), 195)
        self.assertGreaterEqual(len(out_rows), 160)

        # Historical non-active file can be deleted cleanly
        self.assertIn(f"ok=deleted:{hist_file}", self.cli("chglog", "del", hist_file))
        self.assertFalse((hist_dir / hist_file).exists())

    def test_16_unplugged_or_discharging_never_records_chglog_or_fake_charging(self):
        """Unplugged draw never triggers charging/CSV; PC USB slow/net-discharge reports plugged+charging+net_dischg without logging fake charge; fresh PC USB is not vetoed by stale battery_log_content."""
        ps = self.fake.sys / "class/power_supply"
        # 1. Unplugged high power consumption (10W discharge) + stale battery_log_content still claiming wired_online=1
        write_text(ps / "usb/online", "0\n")
        write_text(ps / "battery/status", "Discharging\n")
        write_text(ps / "battery/current_now", "1200000\n")
        write_text(
            self.fake.sys / "class/oplus_chg/battery/battery_log_content",
            "4100,-3500,60,60,350,350,1,15,9200,3000\n",
        )
        self.start_daemon()
        time.sleep(1.4)
        st0 = self.kv("status")
        self.assertEqual(st0["plugged"], "0")
        self.assertEqual(st0["charging"], "0")
        self.assertEqual(st0["chg_w"], "0")
        self.assertEqual(st0["chg_ma"], "0")
        self.assertEqual(st0["chglog_active"], "")
        self.assertEqual(st0["chglog_rows"], "0")
        lst0 = self.cli("chglog", "list")
        self.assertNotIn("CSV=", lst0, f"unplugged discharge must NOT create CSV: {lst0}")

        # 2. Plugged into PC USB (usb/online=1, usb/type=USB, status=Charging) while screen draw > USB input (net discharge +850mA)
        write_text(ps / "usb/online", "1\n")
        write_text(ps / "usb/type", "USB\n")
        write_text(ps / "battery/status", "Charging\n")
        write_text(
            self.fake.sys / "class/oplus_chg/battery/battery_log_content",
            "4050,850,59,59,360,360,1,1,5000,500\n",
        )
        time.sleep(1.4)
        st1 = self.kv("status")
        self.assertEqual(st1["plugged"], "1")
        self.assertEqual(st1["charging"], "1")
        self.assertEqual(st1["chg_net_dischg"], "1")
        self.assertEqual(st1["chg_proto"], "USB")
        self.assertEqual(st1["chg_w"], "0")
        self.assertGreater(int(st1["chg_dischg_w"]), 0)
        self.assertNotIn("CSV=", self.cli("chglog", "list"), "net discharging must NOT create fake charging CSV")

        # 2b. Freshly plugged PC USB (usb/online=1, status=Charging, current_now=-250mA) even while battery_log_content still has stale wired_online=0!
        write_text(ps / "battery/current_now", "-250000\n")
        write_text(
            self.fake.sys / "class/oplus_chg/battery/battery_log_content",
            "4100,400,59,59,355,355,0,0,0,0\n",
        )
        time.sleep(0.3)
        st1b = self.kv("status")
        self.assertEqual(st1b["plugged"], "1")
        self.assertEqual(st1b["charging"], "1")
        self.assertEqual(st1b["chg_net_dischg"], "0")
        self.assertEqual(st1b["chg_proto"], "USB")
        self.assertGreater(int(st1b["chg_w"]), 10)

        # 3. Genuine fast charging (usb/online=1, ibat_raw=-4500mA) -> records cleanly; unplug immediately stops charging status
        self.fake.set_sample(vbat_mv=4200, ibat_ma=-4500, soc=60, temp01=360, online=1, chgtype=15, vbus_mv=9200)
        write_text(ps / "battery/status", "Charging\n")
        time.sleep(1.4)
        st2 = self.kv("status")
        self.assertEqual(st2["plugged"], "1")
        self.assertEqual(st2["charging"], "1")
        self.assertEqual(st2["chg_net_dischg"], "0")
        self.assertGreater(int(st2["chg_w"]), 300)
        self.assertIn("CSV=", self.cli("chglog", "list"))

        write_text(ps / "usb/online", "0\n")
        write_text(ps / "battery/status", "Discharging\n")
        time.sleep(1.2)
        st3 = self.kv("status")
        self.assertEqual(st3["plugged"], "0")
        self.assertEqual(st3["charging"], "0")
        self.assertEqual(st3["chg_w"], "0")

    def test_17_thermal_voltage_coupled_derate_and_hysteresis_recovery(self):
        """High temperature (>=45/47/48.5C) dynamically tightens CV setpoint & FV_MAX without tripping FAILSAFE or mmi reset, and recovers smoothly with 1.0C hysteresis."""
        self.start_daemon()
        self.cli("set", "cvchg_thermal_target", "480")
        self.cli("set", "cvchg_enable", "1")
        st0 = self.kv("status")
        self.assertEqual(st0["cvchg_engaged"], "1")
        self.assertEqual(st0["cvchg_tv_derate_mv"], "0")
        self.assertEqual(st0["cvchg_setpoint_mv"], "4530")
        self.assertEqual(st0["cvchg_failsafe_mv"], "4550")
        self.assertEqual(self.vot_val("FV_MAX"), "4535")

        # 45.2C steady high power (reproduces real OP15 22:54:43 point): -15mV coupled derate, ZERO mmi=0 pulse!
        self.fake.set_sample(vbat_mv=4396, ibat_ma=-9168, soc=52, temp01=452, online=1, chgtype=15, vbus_mv=8977)
        self.cli("apply")
        st45 = self.kv("status")
        self.assertEqual(st45["cvchg_tv_derate_mv"], "15")
        self.assertEqual(st45["cvchg_setpoint_mv"], "4515")
        self.assertEqual(st45["cvchg_failsafe_mv"], "4550")
        self.assertEqual(self.vot_val("FV_MAX"), "4520")
        self.assertEqual(read_text(self.fake.sys / "class/oplus_chg/battery/mmi_charging_enable"), "1")

        # 47.2C -> -30mV (4500mV / FV_MAX 4505mV)
        self.fake.set_sample(vbat_mv=4420, ibat_ma=-7200, soc=55, temp01=472, online=1, chgtype=15, vbus_mv=9000)
        self.cli("apply")
        st47 = self.kv("status")
        self.assertEqual(st47["cvchg_tv_derate_mv"], "30")
        self.assertEqual(st47["cvchg_setpoint_mv"], "4500")
        self.assertEqual(self.vot_val("FV_MAX"), "4505")

        # 48.6C -> -45mV (4485mV / FV_MAX 4490mV)
        self.fake.set_sample(vbat_mv=4430, ibat_ma=-5500, soc=57, temp01=486, online=1, chgtype=15, vbus_mv=9000)
        self.cli("apply")
        st48 = self.kv("status")
        self.assertEqual(st48["cvchg_tv_derate_mv"], "45")
        self.assertEqual(st48["cvchg_setpoint_mv"], "4485")
        self.assertEqual(self.vot_val("FV_MAX"), "4490")
        self.assertEqual(st48["cvchg_failsafe_mv"], "4550")

        # Cool to 44.5C -> hysteresis holds -15mV (4515mV); cool to 44.0C -> restores 0mV (4530mV / FV_MAX 4535mV)
        self.fake.set_sample(vbat_mv=4400, ibat_ma=-5000, soc=58, temp01=445, online=1, chgtype=15, vbus_mv=9000)
        self.cli("apply")
        st_hyst = self.kv("status")
        self.assertEqual(st_hyst["cvchg_tv_derate_mv"], "15")
        self.assertEqual(st_hyst["cvchg_setpoint_mv"], "4515")

        self.fake.set_sample(vbat_mv=4400, ibat_ma=-5000, soc=58, temp01=440, online=1, chgtype=15, vbus_mv=9000)
        self.cli("apply")
        st_rec = self.kv("status")
        self.assertEqual(st_rec["cvchg_tv_derate_mv"], "0")
        self.assertEqual(st_rec["cvchg_setpoint_mv"], "4530")
        self.assertEqual(self.vot_val("FV_MAX"), "4535")

    def test_18_normal_cv_phase_no_false_unlatch_and_qc2_label(self):
        """Normal CV taper at 4510mV (without prior thermal derating) stays smoothly in cv_only; shell_back emul_temp is never written; type=11 reports QC2."""
        self.start_daemon()
        self.cli("set", "cvchg_thermal_target", "480")
        self.fake.set_sample(vbat_mv=4531, ibat_ma=-6200, soc=74, temp01=385, online=1, chgtype=15, vbus_mv=9160)
        self.cli("set", "cvchg_enable", "1")
        st0 = self.kv("status")
        self.assertEqual(st0["cvchg_phase"], "cv_only")

        # Reproduces real OP15 23:01:11-23:04:42: normal CV dips to 4510mV must NOT falsely unlatch CV_ONLY!
        for step in range(8):
            vb = 4510 if step % 2 == 0 else 4511
            self.fake.set_sample(vbat_mv=vb, ibat_ma=-5800 + step * 50, soc=74, temp01=384, online=1, chgtype=15, vbus_mv=9130)
            self.cli("apply")
        st_cv = self.kv("status")
        self.assertEqual(st_cv["cvchg_phase"], "cv_only", f"normal CV taper must stay latched at 4510mV: {st_cv}")
        self.assertEqual(read_text(self.fake.sys / "class/oplus_chg/battery/mmi_charging_enable"), "1")
        # 壳温注入已移除：受控期间绝不写 shell_back emul_temp
        self.assertEqual(read_text(self.fake.sys / "class/thermal/thermal_zone66/emul_temp"), "0")

        # Protocol fallback to QC2 (charge_type=11) reports QC2 cleanly and yields control
        self.fake.set_sample(vbat_mv=4120, ibat_ma=-1800, soc=55, temp01=360, online=1, chgtype=11, vbus_mv=8780)
        self.cli("apply")
        st_qc = self.kv("status")
        self.assertEqual(st_qc["cvchg_proto"], "QC2")
        self.assertEqual(st_qc["cvchg_engaged"], "0")

    def test_19_pre_engage_ov_guard_and_offline_failsafe_recovery(self):
        """P0-C2 & P0-C5: refuse ENGAGE at >=failsafe, instant-latch at >=instant_fs before ENGAGE, and unlock FAILSAFE when !s.online && vbat < 4200mV."""
        self.fake.set_sample(vbat_mv=4555, ibat_ma=-2000, soc=92, temp01=380, online=1, chgtype=15, vbus_mv=9200)
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        st0 = self.kv("status")
        self.assertEqual(st0["cvchg_engaged"], "0", f"must refuse ENGAGE at 4555mV >= failsafe(4550): {st0}")
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")
        self.assertEqual(self.vot_active("COOL_DOWN"), "0")

        # Instant OV while not yet engaged -> direct FAILSAFE latch with CHG_DISABLE=1
        self.fake.set_sample(vbat_mv=4580, ibat_ma=-1500, soc=93, temp01=380, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        st_fs = self.kv("status")
        self.assertEqual(st_fs["cvchg_phase"], "failsafe")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "1")
        self.assertEqual(self.vot_active("UFCS_CURR"), "0")

        # Charger goes wired_online=0 inside battery_log_content while usb/online=1 (due to CHG_DISABLE=1),
        # then battery voltage drops below 4200mV -> MUST release CHG_DISABLE cleanly!
        write_text(
            self.fake.sys / "class/oplus_chg/battery/battery_log_content",
            "4150,0,88,88,370,370,0,0,5000,0\n",
        )
        write_text(self.fake.sys / "class/power_supply/usb/online", "1\n")
        self.cli("apply")
        self.assertEqual(self.vot_active("CHG_DISABLE"), "0")
        self.assertNotEqual(self.kv("status")["cvchg_phase"], "failsafe")

    def test_20_high_temp_unplug_cleans_without_loop_and_chglog_records_terminal_failsafe(self):
        """P1 regressions: unplugging during high_temp_hold cleans RAM hold cleanly; chglog immediately flushes terminal FAILSAFE event."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")

        # Hit 50.0C -> high_temp_hold active
        self.fake.set_sample(vbat_mv=4250, ibat_ma=-4000, soc=60, temp01=500, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_phase"], "high_temp")
        self.assertTrue((self.fake.data / ".cvchg_ht_hold").exists())

        # Unplug -> transitions cleanly to unplugged, preserves disk .cvchg_ht_hold, no repeated release log loop
        self.fake.set_sample(vbat_mv=4200, ibat_ma=0, soc=60, temp01=490, online=0, chgtype=0, vbus_mv=0)
        self.cli("apply")
        self.assertEqual(self.kv("status")["cvchg_phase"], "unplugged")
        self.assertTrue((self.fake.data / ".cvchg_ht_hold").exists())
        log1 = (self.fake.data / "feather.log").read_text(encoding="utf-8")
        c1 = log1.count("检测到拔线，释放全部强控与钩子")
        self.cli("apply")
        log2 = (self.fake.data / "feather.log").read_text(encoding="utf-8")
        self.assertEqual(log2.count("检测到拔线，释放全部强控与钩子"), c1)

        # Replug cool -> start recording, then trigger FAILSAFE -> chglog captures FAILSAFE note
        self.fake.set_sample(vbat_mv=4200, ibat_ma=-4500, soc=60, temp01=370, online=1, chgtype=15, vbus_mv=9200)
        write_text(self.fake.sys / "class/power_supply/battery/status", "Charging\n")
        self.cli("apply")
        time.sleep(1.3)
        self.fake.set_sample(vbat_mv=4580, ibat_ma=-2000, soc=92, temp01=380, online=1, chgtype=15, vbus_mv=9200)
        self.cli("apply")
        rd = self.cli("chglog", "read", "latest")
        self.assertIn("FAILSAFE", rd)

    def test_21_ufcs_120w_fast_ramp_and_input_power_and_cell_balance_guard(self):
        """120W UFCS wide-margin start jumps to 80% cap and hits 10900mA in <3s, reports honest USB input power, and falls back to conservative ramp on >=60mV cell imbalance."""
        ob = self.fake.sys / "class/oplus_chg/battery"
        oc = self.fake.sys / "class/oplus_chg/common"
        write_text(oc / "adapter_power", "120000\n")
        write_text(oc / "cpa_power", "120000\n")
        write_text(
            ob / "battery_log_head",
            "vbat_mv,vbat_min_mv,ibat_ma,ui_soc,batt_soc,batt_temp,shell_temp,wired_online,charge_type,wired_vbus_mv,wired_ibus_ma\n",
        )
        def set_120w(vbat, vbat_min, ibat, ibus, soc=22, temp=330, vbus=9600):
            write_text(
                ob / "battery_log_content",
                f"{vbat},{vbat_min},{ibat},{soc},{soc},{temp},{temp},1,15,{vbus},{ibus}\n",
            )
            write_text(self.fake.sys / "class/power_supply/battery/capacity", f"{soc}\n")
            write_text(self.fake.sys / "class/power_supply/battery/temp", f"{temp}\n")
            write_text(self.fake.sys / "class/power_supply/usb/online", "1\n")

        set_120w(3980, 3978, -3200, 3400)
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        st0 = self.kv("status")
        self.assertEqual(st0["cvchg_engaged"], "1")
        self.assertEqual(st0["cvchg_cap_ma"], "10900")
        self.assertGreaterEqual(int(st0["cvchg_target_ma"]), 8700, f"expected 80% fast start: {st0}")
        self.assertEqual(st0["cvchg_vbat_diff_mv"], "2")

        # Advance 2.2s with fresh gauge ticks -> must climb smoothly past 85% cliff all the way to 10900mA!
        for step in range(4):
            set_120w(4020 + step * 35, 4018 + step * 35, -(8500 + step * 800), 8700 + step * 800)
            time.sleep(0.55)
        st1 = self.kv("status")
        self.assertEqual(st1["cvchg_target_ma"], "10900", f"must hit full 10900mA within 3s: {st1}")
        self.assertEqual(self.vot_val("UFCS_CURR"), "10900")
        self.assertEqual(st1["cvchg_peak_active"], "1")
        self.assertGreater(int(st1["chg_in_w"]), int(st1["chg_w"]), f"USB input power must exceed pack power: {st1}")

        # Energy-conservation guard: if wired_ibus_ma only reports buck branch (200mA) during 10.9A direct charge, chg_in_w MUST be 0 (not bogus 1.9W)
        set_120w(4150, 4148, -10800, 200)
        st_buck = self.kv("status")
        self.assertEqual(st_buck["chg_in_w"], "0")

        # Dual-cell imbalance guard (>=60mV): fresh engage with 80mV imbalance MUST NOT jump to 80% cap
        self.cli("set", "cvchg_enable", "0")
        set_120w(3980, 3900, -2800, 3000)
        self.cli("set", "cvchg_enable", "1")
        st_imbal = self.kv("status")
        self.assertEqual(st_imbal["cvchg_vbat_diff_mv"], "80")
        self.assertLessEqual(int(st_imbal["cvchg_target_ma"]), 3500, f"imbalanced cells must start conservatively: {st_imbal}")

    def _raw_sample(self, vbat_mv, ibat_ma, soc, temp01, online, chgtype, vbus_mv):
        write_text(
            self.fake.sys / "class/oplus_chg/battery/battery_log_content",
            f"{vbat_mv},{ibat_ma},{soc},{soc},{temp01},{temp01},{online},{chgtype},{vbus_mv},3000\n",
        )

    def test_23_glitch_offline_transient_keeps_session_and_svoc_fallback(self):
        """Pseudo-replug transient (!online / chgtype=0 while physically plugged) must not release the session, and SVOOC(14) right after a glitch is pulled back to UFCS via VOOC_DISABLE + mmi pulse."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        time.sleep(0.2)
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")
        # CV 段 79%：满足毛刺触发与回拉安全门禁（soc<80、temp<=42℃、vbat<setpoint-50mV）
        self.fake.set_sample(vbat_mv=4354, ibat_ma=-6480, soc=79, temp01=360, online=1, chgtype=15, vbus_mv=9175)
        self.cli("apply")
        st0 = self.kv("status")
        target0 = st0["cvchg_target_ma"]
        self.assertEqual(st0["cvchg_engaged"], "1")

        # 1) 毛刺进入：vbus 9.1V -> 5.2V、ibat -> 1s 级电流
        self.fake.set_sample(vbat_mv=4307, ibat_ma=-1085, soc=79, temp01=360, online=1, chgtype=15, vbus_mv=5244)
        self.cli("apply")
        log = (self.fake.data / "feather.log").read_text(encoding="utf-8")
        self.assertIn("检测到电源毛刺", log)
        st1 = self.kv("status")
        self.assertEqual(st1["cvchg_engaged"], "1")
        self.assertEqual(st1["cvchg_target_ma"], target0, "毛刺活跃期冻结目标电流，不升流")

        # 2) 断充瞬态：battery_log 里 online=0 / type=0 / vbus=0，但物理 usb/online 仍为 1（真拔线才会是 0）
        self._raw_sample(4307, 0, 79, 360, 0, 0, 0)
        self.cli("apply")
        self.cli("apply")
        st_mid = self.kv("status")
        self.assertEqual(st_mid["cvchg_engaged"], "1", "断充瞬态不得 release_session")
        self.assertNotEqual(st_mid["cvchg_phase"], "unplugged")
        self.assertNotIn("PROTO_LOST", (self.fake.data / "feather.log").read_text(encoding="utf-8"))

        # 3) 重协商回落到 SVOOC(14)（物理在线）：毛刺 active 结束但保留宽限窗，触发受控回拉脉冲
        self.fake.set_sample(vbat_mv=4307, ibat_ma=-2607, soc=79, temp01=360, online=1, chgtype=14, vbus_mv=9000)
        self.cli("apply")
        log = (self.fake.data / "feather.log").read_text(encoding="utf-8")
        self.assertIn("毛刺后协议落到 SVOOC(14)，第 1/2 次受控重握手拉回 UFCS", log)
        self.assertEqual(self.vot_active("VOOC_DISABLE"), "1", "回拉脉冲必须临时禁用 VOOC/SVOOC")
        self.assertEqual(read_text(self.fake.sys / "class/oplus_chg/battery/mmi_charging_enable"), "0", "应发起 mmi=0 脉冲")
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1", "回拉期间保持会话不释放")

        # 4) 脉冲（4s）结束后重协商回 UFCS：WaitRenego 判成功并保持接管
        time.sleep(4.4)
        self.cli("apply")  # 结束 PulseOff -> WaitRenego
        self.fake.set_sample(vbat_mv=4307, ibat_ma=-3000, soc=79, temp01=360, online=1, chgtype=15, vbus_mv=9100)
        self.cli("apply")  # WaitRenego 看到 UFCS -> renego_ok
        self.cli("apply")
        st_after = self.kv("status")
        self.assertEqual(st_after["cvchg_engaged"], "1")
        self.assertEqual(st_after["cvchg_proto"], "UFCS")
        self.assertEqual(read_text(self.fake.sys / "class/oplus_chg/battery/mmi_charging_enable"), "1")
        self.assertEqual(self.vot_active("VOOC_DISABLE"), "0", "回拉完成后应恢复 VOOC_DISABLE=0")
        self.assertNotIn("PROTO_LOST", (self.fake.data / "feather.log").read_text(encoding="utf-8"))

    def test_24_delayed_proto_lost_within_post_glitch_hold_keeps_session(self):
        """Real-device 00:18:58: 27s after glitch recovery (9s grace expired) a delayed type=0 / !online transient must NOT release the session or log PROTO_LOST; protocol returning UFCS keeps control."""
        self.start_daemon()
        self.cli("set", "cvchg_enable", "1")
        time.sleep(0.2)
        self.assertEqual(self.kv("status")["cvchg_engaged"], "1")
        self.fake.set_sample(vbat_mv=4354, ibat_ma=-6480, soc=60, temp01=360, online=1, chgtype=15, vbus_mv=9175)
        self.cli("apply")
        # 毛刺 Enter -> Recover（vbus 9.0V / ibat 3000mA）
        self.fake.set_sample(vbat_mv=4354, ibat_ma=-1085, soc=60, temp01=360, online=1, chgtype=15, vbus_mv=5244)
        self.cli("apply")
        self.assertIn("检测到电源毛刺", (self.fake.data / "feather.log").read_text(encoding="utf-8"))
        self.fake.set_sample(vbat_mv=4354, ibat_ma=-3000, soc=60, temp01=360, online=1, chgtype=15, vbus_mv=9000)
        self.cli("apply")
        self.assertIn("电源恢复", (self.fake.data / "feather.log").read_text(encoding="utf-8"))
        # 等待 9s 容错宽限窗真正过期（90s 会话保持窗仍在）
        time.sleep(9.6)

        # 延迟瞬态 A：battery_log 里 online=0 / type=0（物理 usb/online 仍为 1，非真拔线）
        self._raw_sample(4354, 0, 60, 360, 0, 0, 0)
        self.cli("apply")
        self.cli("apply")
        st_a = self.kv("status")
        self.assertEqual(st_a["cvchg_engaged"], "1", "宽限过期后 90s 保持窗内 !online 仍不得 release_session")
        self.assertNotEqual(st_a["cvchg_phase"], "unplugged")
        self.assertNotIn("PROTO_LOST", (self.fake.data / "feather.log").read_text(encoding="utf-8"))

        # 延迟瞬态 B：online=1 但 type=0（重协商中）
        self._raw_sample(4354, -3000, 60, 360, 1, 0, 9100)
        self.cli("apply")
        st_b = self.kv("status")
        self.assertEqual(st_b["cvchg_engaged"], "1", "保持窗内 type=0 不得交还原厂")
        self.assertNotIn("PROTO_LOST", (self.fake.data / "feather.log").read_text(encoding="utf-8"))

        # 协议回到 UFCS：继续接管，目标未丢
        self.fake.set_sample(vbat_mv=4354, ibat_ma=-3000, soc=60, temp01=360, online=1, chgtype=15, vbus_mv=9100)
        self.cli("apply")
        st_c = self.kv("status")
        self.assertEqual(st_c["cvchg_engaged"], "1")
        self.assertEqual(st_c["cvchg_proto"], "UFCS")
        self.assertGreater(int(st_c["cvchg_target_ma"]), 0)
        self.assertNotIn("PROTO_LOST", (self.fake.data / "feather.log").read_text(encoding="utf-8"))

    def test_22_peak_boost_config_and_status_fields(self):
        """cvchg_peak_boost defaults to 0, validates boolean values, and reports state in status/doctor."""
        self.start_daemon()
        st0 = self.kv("status")
        self.assertEqual(st0["cfg_cvchg_peak_boost"], "0")
        self.assertEqual(st0["cvchg_peak_boost_cnt"], "0")

        bad = subprocess.run([self.bin, "set", "cvchg_peak_boost", "2"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("err=bad_value", bad.stdout)

        self.cli("set", "cvchg_peak_boost", "1")
        st1 = self.kv("status")
        self.assertEqual(st1["cfg_cvchg_peak_boost"], "1")
        doc = self.cli("doctor")
        self.assertIn("peak_boost=1(cnt=0)", doc)


if __name__ == "__main__":
    unittest.main(verbosity=2)
