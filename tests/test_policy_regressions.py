#!/usr/bin/env python3
"""v2 守护进程的定向回归：私有假文件树 + 真二进制。

    FEATHER_TEST_BIN=/path/feather python3 tests/test_policy_regressions.py
"""
from __future__ import annotations

import os
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def wait_for(check, timeout=8.0, message="condition"):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if check():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {message}")


class PolicyRegressions(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.build = tempfile.TemporaryDirectory(prefix="feather-policy-build-")
        env_bin = os.environ.get("FEATHER_TEST_BIN")
        if env_bin:
            cls.binary = Path(env_bin)
        else:
            cls.binary = Path(cls.build.name) / "feather"
            rustc = shutil.which("rustc") or str(Path.home() / ".cargo/bin/rustc")
            subprocess.run([rustc, "--edition", "2021", "-O", str(ROOT / "rust/main.rs"), "-o", str(cls.binary)], check=True)

    @classmethod
    def tearDownClass(cls):
        cls.build.cleanup()

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="feather-policy-")
        self.root = Path(self.temp.name)
        self.fake = self.root / "fake"
        subprocess.run(["sh", str(ROOT / "tests/mkfake.sh"), str(self.fake)], check=True, stdout=subprocess.DEVNULL)
        self.data = self.root / "data"
        self.data.mkdir()
        for name in ("config.ini", "games.conf", "rules.conf", "apps.conf", "labels.conf"):
            shutil.copy(ROOT / "module/etc" / name, self.data / name)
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
        for t in ("dumpsys", "settings", "getprop", "pm"):
            (fakebin / t).write_text("#!/bin/sh\nexit 0\n")
            (fakebin / t).chmod(0o755)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        self.env = dict(os.environ,
                        FEATHER_DATA=str(self.data), FEATHER_MODDIR=str(self.moddir),
                        FEATHER_CPU_ROOT=str(self.fake / "sys/devices/system/cpu"),
                        FEATHER_CGROUP_ROOT=str(self.cg), FEATHER_CPUCTL_ROOT=str(self.cg),
                        FEATHER_SYS_ROOT=str(self.fake / "sys"), FEATHER_PROC_ROOT=str(self.fake / "proc"),
                        FEATHER_DEV_ROOT=str(self.root / "nodev"),
                        FEATHER_HMBIRD_SYS=str(self.fake / "proc/sys/hmbird_II"),
                        FEATHER_HTTP_PORT=str(port),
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

    # ----------------------------------------------------------- helpers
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
        out = b""
        while True:
            part = s.recv(65536)
            if not part:
                break
            out += part
        s.close()
        return out.decode(errors="replace")

    def status(self):
        try:
            return dict(l.split("=", 1) for l in self.cmd("status").splitlines() if "=" in l)
        except OSError:
            return {}

    def fg(self, *pids):
        (self.cg / "top-app/cgroup.procs").write_text("\n".join(str(p) for p in pids) + "\n")

    def caps(self):
        return tuple((self.cpu / p / "scaling_max_freq").read_text().strip() for p in ("policy0", "policy6"))

    def uclamp(self, group):
        return (self.cg / group / "cpu.uclamp.max").read_text().strip()

    # ------------------------------------------------------------- tests
    def test_socket_flood_does_not_shorten_hysteresis(self):
        self.start()
        self.fg(1111, 5555)
        for _ in range(20):
            self.cmd("status")
        time.sleep(0.3)
        self.assertEqual(self.status().get("profile"), "game", "离开游戏必须满 3 秒迟滞，命令流量不能计时")
        wait_for(lambda: self.status().get("profile") == "daily", 7, "daily")

    def test_game_entry_releases_even_when_readback_is_thermally_lower(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.caps()[0] == "2611200", 4, "daily cap")
        (self.cpu / "policy0/scaling_max_freq").write_text("1555200")  # 温控压低有效值
        self.fg(1111, 4242)
        wait_for(lambda: self.status().get("profile") == "game", 3, "game")
        self.assertEqual(self.caps(), ("3628800", "4608000"))

    def test_restore_and_stop_only_target_daemon(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.uclamp("background") == "30.00", 4, "uclamp applied")
        r = subprocess.run([str(self.binary), "restore"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertIn("ok=restored", r.stdout)
        wait_for(lambda: self.status().get("profile") == "off", 3, "off")
        self.assertEqual(self.caps(), ("3628800", "4608000"))
        self.assertEqual(self.uclamp("background"), "max")
        self.assertFalse((self.data / ".restore.journal").exists())
        r = subprocess.run([str(self.binary), "stop"], env=self.env, capture_output=True, text=True, timeout=8)
        self.assertEqual(r.returncode, 0)
        self.daemon.wait(timeout=4)
        # 复用 PID：pid 文件指向测试进程本身，stop 不能误杀
        (self.data / "featherd-daemon.pid").write_text(str(os.getpid()))
        subprocess.run([str(self.binary), "stop"], env=self.env, check=True, timeout=8)
        os.kill(os.getpid(), 0)

    def test_disable_marker_restores_then_exits(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.caps()[0] == "2611200", 4, "daily cap")
        (self.moddir / "disable").write_text("")
        self.daemon.wait(timeout=4)
        self.assertEqual(self.caps(), ("3628800", "4608000"))
        self.assertEqual(self.uclamp("foreground"), "max")

    def test_raw_uclamp_interface_round_trips(self):
        for g in ("background", "system-background", "foreground", "top-app"):
            (self.cg / g / "cpu.uclamp.max").write_text("1024\n")
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.uclamp("background") == "307", 4, "raw 30%")
        self.assertEqual(self.uclamp("foreground"), "563")
        self.fg(1111, 4242)
        wait_for(lambda: self.status().get("profile") == "game", 3, "game")
        self.assertEqual(self.uclamp("background"), "1024", "official 游戏必须还原原值")

    def test_enable_zero_releases_everything_and_resumes(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.caps()[0] == "2611200", 4, "daily cap")
        self.assertIn("applied=", self.cmd("set enable 0"))
        wait_for(lambda: self.caps() == ("3628800", "4608000"), 3, "released")
        self.cmd("set enable 1")
        wait_for(lambda: self.caps()[0] == "2611200", 4, "re-applied")

    def test_app_rule_custom_caps(self):
        (self.data / "apps.conf").write_text("com.test.app custom 50 40 0 0\n")
        self.fg(1111, 5555)
        self.start("custom")
        wait_for(lambda: self.caps() == ("1555200", "1555200"), 4, "custom caps 50/40")

    def test_custom_app_edit_applies_immediately(self):
        self.fg(1111, 5555)
        self.start("daily")
        self.assertIn("ok=app:", self.cmd("app set com.test.app custom 50 40 0 0"))
        self.assertEqual(self.caps(), ("1555200", "1555200"))
        self.assertIn("ok=app:", self.cmd("app set com.test.app custom 75 65 0 0"))
        self.assertEqual(self.caps(), ("2611200", "2880000"))
        self.assertIn("ok=deleted:", self.cmd("app del com.test.app"))
        self.assertEqual(self.status().get("profile"), "daily")

    def test_charge_suspend_does_not_oscillate_when_status_changes(self):
        ps = self.fake / "sys/class/power_supply/battery"
        usb = self.fake / "sys/class/power_supply/usb"
        self.fg(1111, 5555)
        self.start("daily")
        self.cmd("set charge_ctrl 1")
        (usb / "online").write_text("1\n")
        (ps / "capacity").write_text("50\n")
        (ps / "temp").write_text("540\n")
        (ps / "status").write_text("Charging\n")
        wait_for(lambda: (ps / "input_suspend").read_text().strip() == "1", 4, "input_suspend=1")
        # 模拟驱动在 input_suspend=1 后把 battery/status 改为 Not charging（线未拔）
        (ps / "status").write_text("Not charging\n")
        time.sleep(2.3)
        self.assertEqual((ps / "input_suspend").read_text().strip(), "1", "线未拔且温度未降，不能振荡解除暂停")
        self.assertEqual(self.status().get("chg_suspend"), "1")
        # 拔线（usb/online=0）后必须立刻还原
        (usb / "online").write_text("0\n")
        wait_for(lambda: (ps / "input_suspend").read_text().strip() == "0", 4, "unplug restores suspend")
        self.assertEqual((ps / "constant_charge_current_max").read_text().strip(), "6000000")

    def test_charge_tick_respects_enable_zero(self):
        ps = self.fake / "sys/class/power_supply/battery"
        self.fg(1111, 5555)
        self.start("daily")
        self.cmd("set charge_ctrl 1")
        (ps / "capacity").write_text("50\n")
        (ps / "temp").write_text("500\n")
        (ps / "status").write_text("Charging\n")
        wait_for(lambda: (ps / "constant_charge_current_max").read_text().strip() == "4500000", 4, "75% limit")
        self.assertIn("ok=restored", self.cmd("restore"))
        self.assertEqual((ps / "constant_charge_current_max").read_text().strip(), "6000000")
        time.sleep(2.3)
        self.assertEqual((ps / "constant_charge_current_max").read_text().strip(), "6000000", "enable=0 时不能再次限流")

    def test_screen_off_drops_caps_even_with_screen_off_saver_zero(self):
        self.fg(1111, 5555)
        self.start("daily")
        self.cmd("set screen_off_saver 0")
        self.cmd("set boost_ms 5000")
        # 切应用触发启动放开窗口
        p6 = self.fake / "proc/6666"
        (p6 / "task/6666").mkdir(parents=True)
        (p6 / "cmdline").write_text("com.test.other")
        (p6 / "oom_score_adj").write_text("0")
        self.fg(1111, 6666)
        wait_for(lambda: self.caps() == ("3628800", "4608000"), 3, "launch boost lifted")
        (self.fake / "sys/class/backlight/panel0-backlight/brightness").write_text("0\n")
        wait_for(lambda: self.caps()[0] == "2611200", 3, "screen off tightens caps even with saver=0")

    def test_hmbird_mode_transitions_clean_up_stale_nodes(self):
        hm = self.fake / "proc/sys/hmbird_II"
        self.start("game")
        self.cmd("set hmbird_tune 1")
        self.cmd("set game_mode aggressive")
        wait_for(lambda: (hm / "coefficient").read_text().strip() == "1152,1024", 3, "aggressive coeff")
        self.assertEqual((hm / "frame_per_sec").read_text().strip(), "165")
        self.assertEqual((self.cpu / "policy0/scaling_min_freq").read_text().strip(), "1555200")
        self.assertGreater(int(self.status().get("threads", "0")), 0)
        # aggressive -> light：必须清理实验系数、地板、线程属性，保留 frame_per_sec
        self.cmd("set game_mode light")
        self.assertEqual((hm / "coefficient").read_text().strip(), "1024,1024")
        self.assertEqual((self.cpu / "policy0/scaling_min_freq").read_text().strip(), "384000")
        self.assertEqual(self.status().get("threads"), "0")
        self.assertEqual((hm / "frame_per_sec").read_text().strip(), "165")
        # 关闭 frame_per_sec 对齐：必须还原
        self.cmd("set hmbird_frame_per_sec -1")
        self.assertEqual((hm / "frame_per_sec").read_text().strip(), "120")

    def test_external_config_edit_not_swallowed_by_status_poll(self):
        self.fg(1111, 5555)
        self.start("daily")
        wait_for(lambda: self.caps()[0] == "2611200", 4, "daily cap")
        conf = self.data / "config.ini"
        text = conf.read_text(encoding="utf-8").replace("intensity=50", "intensity=80")
        conf.write_text(text, encoding="utf-8")
        st = conf.stat()
        os.utime(conf, (st.st_atime, st.st_mtime + 2))
        # 紧接着读 status（模拟 WebUI 抢在 inotify 前触发 cfg_load）
        self.assertEqual(self.status().get("cfg_intensity"), "80")
        wait_for(lambda: self.caps()[0] == "1900800", 2, "external config change still applied")

    def test_startup_with_disable_marker_does_not_touch_hardware(self):
        self.fg(1111, 5555)
        (self.moddir / "disable").write_text("")
        r = subprocess.run([str(self.binary), "run"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertEqual(r.returncode, 0)
        self.assertEqual(self.caps(), ("3628800", "4608000"))
        self.assertEqual(self.uclamp("background"), "max")
        self.assertFalse((self.data / ".restore.journal").exists())

    def test_lock_helper_and_service_restart_re_enables_after_restore(self):
        lockf = self.data / ".test.lock"
        # 1. feather _lock 独占锁 + -n 非阻塞冲突返回 75
        holder = subprocess.Popen(
            [str(self.binary), "_lock", str(lockf), "sh", "-c", "sleep 1.2"],
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_for(lambda: subprocess.run(
                [str(self.binary), "_lock", "-n", str(lockf), "true"],
                env=self.env,
                capture_output=True,
                timeout=3,
            ).returncode == 75, 2.0, "non-blocking _lock returns 75 while held")
        finally:
            holder.wait(timeout=4)
        r_ok = subprocess.run(
            [str(self.binary), "_lock", "-n", str(lockf), "true"],
            env=self.env,
            capture_output=True,
            timeout=3,
        )
        self.assertEqual(r_ok.returncode, 0)

        # 1b. feather _pid-is 不使用 toybox tr：能精准识别自有进程、拒绝无关/已退出 PID，且 service.sh 不再含 tr /proc 管道
        svc_src = (ROOT / "module/service.sh").read_text(encoding="utf-8")
        svc_code = "\n".join(l for l in svc_src.splitlines() if not l.lstrip().startswith("#"))
        self.assertNotIn("tr '\\000'", svc_code, "service.sh 严禁使用 toybox tr 读取 /proc/cmdline")
        self.assertEqual(
            subprocess.run([str(self.binary), "_pid-is", str(os.getpid()), "daemon", str(self.moddir)], env=self.env, timeout=3).returncode,
            1,
        )
        self.assertEqual(
            subprocess.run([str(self.binary), "_pid-is", "999999", "daemon", str(self.moddir)], env=self.env, timeout=3).returncode,
            1,
        )

        # 2. 完整模拟：通过 service.sh start 启动，restore 写入 enable=0 后，
        #    service.sh restart 不再报 flock EBADF 且自动恢复 enable=1 并拉起 daily 调度
        self.fg(1111, 5555)
        getprop = self.root / "bin/getprop"
        getprop.write_text('#!/bin/sh\n[ "$1" = "sys.boot_completed" ] && echo 1\nexit 0\n', encoding="utf-8")
        getprop.chmod(0o755)

        shutil.copy(ROOT / "module/service.sh", self.moddir / "service.sh")
        (self.moddir / "service.sh").chmod(0o755)
        (self.moddir / "bin").mkdir(exist_ok=True)
        shutil.copy(self.binary, self.moddir / "bin/feather")
        (self.moddir / "bin/feather").chmod(0o755)
        shutil.copytree(ROOT / "module/etc", self.moddir / "etc", dirs_exist_ok=True)

        try:
            r_start = subprocess.run(
                ["sh", str(self.moddir / "service.sh"), "start"],
                env=self.env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(r_start.returncode, 0, r_start.stdout + r_start.stderr)
            wait_for(lambda: (self.data / "control.sock").exists(), 5, "service.sh start socket")
            wait_for(lambda: self.status().get("profile") == "daily", 5, "daily profile after service.sh start")
            wait_for(lambda: self.caps()[0] == "2611200", 4, "daily cap before restore")

            self.assertIn("ok=restored", self.cmd("restore"))
            wait_for(lambda: self.status().get("profile") == "off", 3, "off after restore")
            self.assertIn("enable=0", (self.data / "config.ini").read_text(encoding="utf-8"))

            r_rst = subprocess.run(
                ["sh", str(self.moddir / "service.sh"), "restart"],
                env=self.env,
                capture_output=True,
                text=True,
                timeout=12,
            )
            self.assertEqual(r_rst.returncode, 0, r_rst.stdout + r_rst.stderr)
            self.assertNotIn("Bad file descriptor", r_rst.stdout + r_rst.stderr)
            self.assertIn("enable=1", (self.data / "config.ini").read_text(encoding="utf-8"))
            wait_for(lambda: (self.data / "control.sock").exists() and self.status().get("profile") == "daily", 6, "daily resumed after service.sh restart")
            wait_for(lambda: self.caps()[0] == "2611200", 4, "daily cap re-applied after restart")
        finally:
            subprocess.run(
                ["sh", str(self.moddir / "service.sh"), "stop"],
                env=self.env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
            )

    def test_uninstall_removes_data_dir_and_keeps_safety_guard(self):
        shutil.copy(ROOT / "module/service.sh", self.moddir / "service.sh")
        shutil.copy(ROOT / "module/uninstall.sh", self.moddir / "uninstall.sh")
        (self.moddir / "bin").mkdir(exist_ok=True)
        shutil.copy(self.binary, self.moddir / "bin/feather")
        (self.moddir / "bin/feather").chmod(0o755)
        (self.data / "webui.token").write_text("deadbeef\n", encoding="utf-8")
        r = subprocess.run(
            ["sh", str(self.moddir / "uninstall.sh")],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertFalse(self.data.exists(), "uninstall.sh 必须彻底清理 $DATA 目录")
        uninstall_src = (ROOT / "module/uninstall.sh").read_text(encoding="utf-8")
        self.assertIn('"/data/adb"', uninstall_src)

    def test_restore_sched_releases_cpu_keeps_charging_and_resumes(self):
        ps = self.fake / "sys/class/power_supply/battery"
        usb = self.fake / "sys/class/power_supply/usb"
        self.fg(1111, 5555)
        self.start("daily")
        self.cmd("set charge_ctrl 1")
        (usb / "online").write_text("1\n")
        (ps / "capacity").write_text("50\n")
        (ps / "temp").write_text("500\n")
        (ps / "status").write_text("Charging\n")
        wait_for(lambda: self.caps()[0] == "2611200", 4, "daily cap")
        wait_for(lambda: (ps / "constant_charge_current_max").read_text().strip() == "4500000", 4, "charge limit active")

        # 仅还原调度：CPU/uclamp 必须立即放开并持续保持 sched_off，但充电控制不被打断
        self.assertIn("ok=restored_sched", self.cmd("restore-sched"))
        self.assertEqual(self.status().get("profile"), "sched_off")
        self.assertEqual(self.caps(), ("3628800", "4608000"))
        self.assertEqual(self.uclamp("background"), "max")
        self.assertEqual((ps / "constant_charge_current_max").read_text().strip(), "4500000")

        time.sleep(2.2)
        self.assertEqual(self.status().get("profile"), "sched_off", "周期 tick 不应擅自重新接管已暂停的调度")
        self.assertEqual(self.caps(), ("3628800", "4608000"))
        self.assertEqual((ps / "constant_charge_current_max").read_text().strip(), "4500000")

        # 一键恢复启用 -> 立即回到 daily
        self.cmd("set enable 1")
        wait_for(lambda: self.status().get("profile") == "daily", 3, "daily resumed")
        wait_for(lambda: self.caps()[0] == "2611200", 3, "daily cap resumed")

    def test_legacy_charge_ctrl_49c_to_43c_restores_full_power(self):
        ps = self.fake / "sys/class/power_supply/battery"
        usb = self.fake / "sys/class/power_supply/usb"
        self.fg(1111, 5555)
        self.start("daily")
        self.cmd("set charge_ctrl 1")
        self.cmd("set charge_temp_wall 49")
        self.cmd("set charge_resume_temp 45")
        (usb / "online").write_text("1\n")
        (ps / "capacity").write_text("80\n")
        (ps / "temp").write_text("490\n")
        (ps / "status").write_text("Charging\n")
        wait_for(lambda: int(self.status().get("chg_last_pct", "100")) < 100, 4, "49C throttled")

        # 降温回 43°C（<= charge_resume_temp=45）：应直接恢复 100%，不被 42:66 温控曲线卡死
        (ps / "temp").write_text("430\n")
        wait_for(lambda: self.status().get("chg_last_pct") == "100", 4, "43C recovers to 100%")
        self.assertEqual((ps / "constant_charge_current_max").read_text().strip(), "6000000")

    def test_ephemeral_props_boot_toggle_restore_and_uninstall(self):
        """Memory-only resetprop -n lifecycle: boot-props adoption, orig restore, -d unset delete, SIGKILL journal-restore, never -p/persist.*."""
        prop_db = self.root / "fake_props.db"
        prop_db.write_text("debug.hwui.use_hint_manager=false\n", encoding="utf-8")
        fake_rp = self.root / "bin/resetprop"
        fake_rp.write_text(
            f"""#!/usr/bin/env python3
import pathlib, sys
db = pathlib.Path({str(prop_db)!r})
args = sys.argv[1:]
if "-p" in args or "--persistent" in args:
    sys.stderr.write("forbidden persistent flag\\n")
    sys.exit(99)
non_flag = [a for a in args if not a.startswith("-")]
if any(a.startswith("persist.") for a in non_flag):
    sys.stderr.write("forbidden persist prop\\n")
    sys.exit(98)
kv = {{}}
if db.exists():
    for l in db.read_text(encoding="utf-8").splitlines():
        if "=" in l:
            k, v = l.split("=", 1)
            kv[k] = v
if "-d" in args or "--delete" in args:
    kv.pop(non_flag[0], None)
    db.write_text("".join(f"{{k}}={{v}}\\n" for k, v in sorted(kv.items())), encoding="utf-8")
    sys.exit(0)
if len(non_flag) == 1:
    if non_flag[0] in kv:
        print(kv[non_flag[0]])
        sys.exit(0)
    sys.exit(1)
if len(non_flag) == 2:
    kv[non_flag[0]] = non_flag[1]
    db.write_text("".join(f"{{k}}={{v}}\\n" for k, v in sorted(kv.items())), encoding="utf-8")
    sys.exit(0)
sys.exit(2)
""",
            encoding="utf-8",
        )
        fake_rp.chmod(0o755)

        def read_db():
            out = {}
            for l in prop_db.read_text(encoding="utf-8").splitlines():
                if "=" in l:
                    k, v = l.split("=", 1)
                    out[k] = v
            return out

        env = dict(self.env, FEATHER_RESETPROP=str(fake_rp))
        # 1. Configure prop_sf_adpf=1 and prop_hwui_hint=1, simulate post-fs-data.sh early boot injection
        conf = (self.data / "config.ini").read_text(encoding="utf-8")
        conf += "\nprop_sf_adpf=1\nprop_hwui_hint=1\nprop_adreno_no_aff=0\n"
        (self.data / "config.ini").write_text(conf, encoding="utf-8")
        shutil.copy(ROOT / "module/post-fs-data.sh", self.moddir / "post-fs-data.sh")
        (self.moddir / "post-fs-data.sh").chmod(0o755)
        (self.moddir / "bin").mkdir(exist_ok=True)
        shutil.copy(self.binary, self.moddir / "bin/feather")
        (self.moddir / "bin/feather").chmod(0o755)

        r_boot = subprocess.run(["sh", str(self.moddir / "post-fs-data.sh")], env=env, capture_output=True, text=True, timeout=8)
        self.assertEqual(r_boot.returncode, 0, r_boot.stdout + r_boot.stderr)
        d0 = read_db()
        self.assertEqual(d0.get("debug.sf.enable_adpf_cpu_hint"), "true")
        self.assertEqual(d0.get("debug.hwui.use_hint_manager"), "true")
        self.assertNotIn("debug.adreno.disable_backend_affinity", d0)
        self.assertTrue((self.data / ".prop.journal").exists())

        # 2. Start daemon: must adopt boot journal cleanly (prop_sf_boot=1) without wiping early boot props
        self.env = env
        self.fg(1111, 5555)
        self.start("daily")
        st0 = self.status()
        self.assertEqual(st0.get("prop_sf_boot"), "1")
        self.assertEqual(st0.get("prop_sf_live"), "true")
        self.assertEqual(st0.get("prop_hwui_live"), "true")
        self.assertEqual(st0.get("prop_journal"), "2")

        # 3. Turn OFF prop_hwui_hint -> restores EXACT original value "false"; turn ON prop_adreno_no_aff -> sets "true"
        self.cmd("set prop_hwui_hint 0")
        self.cmd("set prop_adreno_no_aff 1")
        d1 = read_db()
        self.assertEqual(d1.get("debug.hwui.use_hint_manager"), "false")
        self.assertEqual(d1.get("debug.adreno.disable_backend_affinity"), "true")
        self.assertEqual(d1.get("debug.sf.enable_adpf_cpu_hint"), "true")

        # 4. restore-sched deletes originally-unset props cleanly and clears .prop.journal
        self.assertIn("ok=restored_sched", self.cmd("restore-sched"))
        d2 = read_db()
        self.assertNotIn("debug.sf.enable_adpf_cpu_hint", d2)
        self.assertNotIn("debug.adreno.disable_backend_affinity", d2)
        self.assertEqual(d2.get("debug.hwui.use_hint_manager"), "false")
        self.assertFalse((self.data / ".prop.journal").exists())

        # 5. Re-enable, SIGKILL daemon, and run journal-restore (simulating crash/uninstall) -> 100% restored
        self.cmd("set enable 1")
        wait_for(lambda: read_db().get("debug.adreno.disable_backend_affinity") == "true", 3, "props re-applied")
        self.daemon.kill()
        self.daemon.wait(timeout=4)
        self.daemon = None
        r_jr = subprocess.run([str(self.binary), "journal-restore"], env=env, capture_output=True, text=True, timeout=8)
        self.assertEqual(r_jr.returncode, 0, r_jr.stdout + r_jr.stderr)
        d3 = read_db()
        self.assertNotIn("debug.sf.enable_adpf_cpu_hint", d3)
        self.assertNotIn("debug.adreno.disable_backend_affinity", d3)
        self.assertEqual(d3.get("debug.hwui.use_hint_manager"), "false")
        self.assertFalse((self.data / ".prop.journal").exists())

    def test_oplus_synergy_fqm_doctor_bouncing_and_gameopt_restore(self):
        """P0 fqm_dump attribution in doctor + P1 bouncing_guard + P2a game_opt_unlimit strict scene gating, screen-off restore, and SIGKILL journal recovery."""
        b_dir = self.fake / "sys/module/cpufreq_bouncing/parameters"
        b_dir.mkdir(parents=True, exist_ok=True)
        b_en = b_dir / "enable"
        b_en.write_text("1\n", encoding="utf-8")
        (b_dir / "trace").write_text("0,1,2361600,3628800,3610460\n", encoding="utf-8")
        msm_dir = self.fake / "sys/kernel/msm_performance/parameters"
        msm_dir.mkdir(parents=True, exist_ok=True)
        (msm_dir / "cpu_max_freq").write_text("0:3033600 6:3129600\n", encoding="utf-8")
        go_dir = self.fake / "proc/game_opt"
        go_dir.mkdir(parents=True, exist_ok=True)
        go_unlim = go_dir / "disable_cpufreq_limit"
        go_unlim.write_text("0\n", encoding="utf-8")
        (go_dir / "game_pid").write_text("game_pid=-1\n", encoding="utf-8")
        fqm_dir = self.fake / "proc/oplus_freqreq_monitor"
        fqm_dir.mkdir(parents=True, exist_ok=True)
        (fqm_dir / "fqm_dump").write_text(
            "cnt, 3\n"
            "req, index, timestamp, cluster, pid, larget_min, smallest_max, min, max, max_cluster, comm, utc, stack\n"
            "19640, 2, 200, 0, 2331, 0, 2745600, 0, 3033600, 1, UrccWorker, 2026-12-21 14:07:22.770, freq_qos_update_request<-set_cpu_max_freq [msm_performance]<-sysfs_kf_write\n"
            "51416, 1, 200, 1, 2331, 0, 3129600, 0, 3129600, 1, UrccWorker, 2026-12-21 14:07:22.770, freq_qos_update_request<-set_cpu_max_freq [msm_performance]<-sysfs_kf_write\n"
            "81152, 2, 250, 1, 372, 0, 2438400, 0, 4608000, 1, kworker/4:1H, 2026-12-21 14:13:01.744, freq_qos_update_request<-cb_do_boundary_change_work [cpufreq_bouncing]\n",
            encoding="utf-8",
        )

        # Start in daily mode with defaults (bouncing_guard=0, game_opt_unlimit=0)
        self.fg(1111, 5555)
        self.start("daily")
        doc = self.cmd("doctor")
        self.assertIn("fqm_caps=cluster0:3033600[URCC/msm_performance] | cluster1:3129600[URCC/msm_performance]", doc)
        self.assertIn("msm_perf_cpu_max_freq=0:3033600 6:3129600", doc)
        self.assertEqual(b_en.read_text().strip(), "1")
        self.assertEqual(go_unlim.read_text().strip(), "0")

        # Enable both optional synergies -> daily MUST keep stock bouncing=1 and game_opt_unlimit=0
        self.cmd("set bouncing_guard 1")
        self.cmd("set game_opt_unlimit 1")
        self.assertEqual(b_en.read_text().strip(), "1")
        self.assertEqual(go_unlim.read_text().strip(), "0")

        # Switch to perf mode -> bouncing suppressed (0), game_opt_unlimit still untouched (0)
        self.cmd("mode perf")
        self.assertEqual(b_en.read_text().strip(), "0")
        self.assertEqual(go_unlim.read_text().strip(), "0")
        self.assertEqual(self.status().get("oplus_bouncing_act"), "1")
        self.assertEqual(self.status().get("oplus_gameopt_act"), "0")

        # Enter game in official mode -> BOTH restored immediately (never fights stock hmbird)
        self.fg(1111, 4242)
        self.cmd("mode auto")
        wait_for(lambda: self.status().get("profile") == "game", 4, "enter game official")
        self.assertEqual(b_en.read_text().strip(), "1")
        self.assertEqual(go_unlim.read_text().strip(), "0")

        # Switch game_mode=adpf -> BOTH engage cleanly
        self.cmd("set game_mode adpf")
        self.assertEqual(b_en.read_text().strip(), "0")
        self.assertEqual(go_unlim.read_text().strip(), "1")
        st_g = self.status()
        self.assertEqual(st_g.get("oplus_bouncing_act"), "1")
        self.assertEqual(st_g.get("oplus_gameopt_act"), "1")

        # Screen off (even with screen_off_saver=0) -> BOTH restored immediately; screen on -> re-engaged
        self.cmd("set screen_off_saver 0")
        (self.fake / "sys/class/backlight/panel0-backlight/brightness").write_text("0\n")
        self.cmd("apply")
        self.assertEqual(b_en.read_text().strip(), "1")
        self.assertEqual(go_unlim.read_text().strip(), "0")
        (self.fake / "sys/class/backlight/panel0-backlight/brightness").write_text("500\n")
        self.cmd("apply")
        self.assertEqual(b_en.read_text().strip(), "0")
        self.assertEqual(go_unlim.read_text().strip(), "1")

        # SIGKILL + journal-restore -> 100% restored to original values
        self.daemon.kill()
        self.daemon.wait(timeout=4)
        self.daemon = None
        r_jr = subprocess.run([str(self.binary), "journal-restore"], env=self.env, capture_output=True, text=True, timeout=8)
        self.assertEqual(r_jr.returncode, 0, r_jr.stdout + r_jr.stderr)
        self.assertEqual(b_en.read_text().strip(), "1")
        self.assertEqual(go_unlim.read_text().strip(), "0")


if __name__ == "__main__":
    unittest.main(verbosity=2)
