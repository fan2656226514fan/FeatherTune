#!/usr/bin/env python3
"""Validate release guards without starting the daemon or touching device nodes."""
import importlib.util
import pathlib
import struct
import sys
import tempfile
import unittest
ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
import build

def elf(machine=183, interpreter=False):
    data = bytearray(120)
    data[:6] = b'\x7fELF\x02\x01'
    struct.pack_into('<H', data, 18, machine)
    struct.pack_into('<Q', data, 32, 64)
    struct.pack_into('<HH', data, 54, 56, 1)
    struct.pack_into('<I', data, 64, 3 if interpreter else 1)
    return bytes(data)

class Packaging(unittest.TestCase):
    def test_static_aarch64(self):
        build.validate('bin/feather', elf())
        build.validate('bin/scx_feather', elf())
    def test_wrong_architecture(self):
        with self.assertRaises(SystemExit): build.validate('bin/feather', elf(62))
        with self.assertRaises(SystemExit): build.validate('bin/scx_feather', elf(62))
    def test_interpreter_rejected(self):
        with self.assertRaises(SystemExit): build.validate('bin/feather', elf(interpreter=True))
        with self.assertRaises(SystemExit): build.validate('bin/scx_feather', elf(interpreter=True))
    def test_invalid_program_header(self):
        with self.assertRaises(SystemExit): build.validate('bin/feather', elf()[:70])
    def test_missing_elf(self):
        with self.assertRaises(SystemExit): build.validate('bin/feather', b'#!/bin/sh\n')
    def test_text_normalization(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / 'sample.sh'
            path.write_bytes(b'\xef\xbb\xbf#!/system/bin/sh\r\nexit 0\r\n')
            data, changed = build.load('sample.sh', path)
            self.assertTrue(changed)
            self.assertEqual(data, b'#!/system/bin/sh\nexit 0\n')
    def test_rust_sources_bound(self):
        from tools import build_info
        self.assertEqual(len(build_info.source_digest()), 64)
        self.assertEqual(len(build_info.scx_source_digest()), 64)
    def test_update_json_matches_module_prop(self):
        import json
        v, c = build.version()
        prop = (ROOT / 'module/module.prop').read_text(encoding='utf-8')
        self.assertIn('updateJson=https://raw.githubusercontent.com/fan2656226514fan/FeatherTune/main/update.json', prop)
        upd = json.loads((ROOT / 'update.json').read_text(encoding='utf-8'))
        self.assertEqual(upd['version'], v)
        self.assertEqual(upd['versionCode'], int(c))
        self.assertTrue(upd['zipUrl'].endswith(f'/releases/download/{v}/FeatherTune_{v}.zip'))
        self.assertTrue(upd['changelog'].endswith('/CHANGELOG.md'))
    def test_cross_file_version_sync_and_clean_layout(self):
        v, c = build.version()
        build.check_version_sync(str(ROOT), v, c)
        self.assertFalse((ROOT / 'module/bin/featherd-daemon.sh').exists())
        self.assertFalse((ROOT / 'module/bin/sample.sh').exists())
        self.assertTrue((ROOT / 'tools/sample.sh').exists())
        # 零硬限频 + 零线程分配 + 零充电 + 零 ADPF + 零多余模块硬边界
        for removed in (
            'kmod', 'module/bin/cvchg.ko', 'rust/cvchg.rs', 'rust/chglog.rs',
            'rust/charge.rs', 'rust/uevent.rs', 'docs/CVCHG_OP15.md',
            'tools/build_ko.sh', 'tools/verify_ko.py',
            'rust/adpf.rs', 'docs/ADPF_v3.md', 'tests/test_adpf_regressions.py',
            'rust/freq.rs', 'rust/props.rs', 'rust/icon.rs', 'module/etc/rules.conf',
        ):
            self.assertFalse((ROOT / removed).exists(), removed)
        for required in (
            'rust/battery.rs', 'rust/hub.rs', 'rust/scx.rs', 'rust/corealloc.rs',
            'scx/scx_feather.h', 'scx/scx_feather.bpf.c', 'scx/scx_loader.c',
            'module/bin/scx_feather', 'tests/test_scx_regressions.py',
        ):
            self.assertTrue((ROOT / required).exists(), required)
        build.validate('bin/scx_feather', (ROOT / 'module/bin/scx_feather').read_bytes())
        cfg = (ROOT / 'module/etc/config.ini').read_text(encoding='utf-8')
        for forbidden in (
            'cvchg_enable', 'charge_ctrl', 'charge_curve', 'battery_cells',
            'adpf_enable', 'adpf_target_fps', 'prop_sf_adpf', 'prop_hwui_hint',
            'game_min_pct', 'thread_opt', 'kill_boost', 'io_tune', 'hmbird_tune',
            'prop_adreno_no_aff', 'bouncing_guard', 'game_opt_unlimit', 'core_alloc_skip_self',
        ):
            self.assertNotIn(forbidden, cfg)
        self.assertIn('scx_enable=1', cfg)
        self.assertIn('hub_dynamic=1', cfg)
        # 零硬限频守卫：rust/ 全仓可执行代码不得存在写入 scaling_max_freq / scaling_min_freq
        for rs in (ROOT / 'rust').glob('*.rs'):
            code_lines = [l.split('//', 1)[0] for l in rs.read_text(encoding='utf-8').splitlines()]
            code = '\n'.join(code_lines)
            self.assertNotIn('wrl(&path', code, rs.name)
            if rs.name not in ('topo.rs', 'tune.rs'):
                self.assertNotIn('scaling_max_freq', code, rs.name)
                self.assertNotIn('scaling_min_freq', code, rs.name)
        # 零网络端口控制面与 Markdown 日志体系硬边界断言
        net_rs = (ROOT / 'rust/net.rs').read_text(encoding='utf-8')
        self.assertNotIn('TcpListener', net_rs)
        self.assertNotIn('FEATHER_HTTP_PORT', net_rs)
        idx_html = (ROOT / 'module/webroot/index.html').read_text(encoding='utf-8')
        self.assertIn("connect-src 'none'", idx_html)
        self.assertNotIn('127.0.0.1', idx_html)
        act_sh = (ROOT / 'module/action.sh').read_text(encoding='utf-8')
        self.assertNotIn('127.0.0.1', act_sh)
        state_rs = (ROOT / 'rust/state.rs').read_text(encoding='utf-8')
        self.assertIn('feather.md', state_rs)
        with self.assertRaises(SystemExit):
            build.validate('bin/cvchg.ko', b'\x7fELF\x02\x01' + b'\x00' * 64)

    def test_noactive_sync_script_detection_merge_safety_and_restore(self):
        import json, os, stat, subprocess
        if os.name != 'posix':
            self.skipTest('POSIX shell required')
        with tempfile.TemporaryDirectory(prefix='ft-noactive-') as td:
            root = pathlib.Path(td)
            sys_base = root / 'system'
            sys_base.mkdir()
            fakebin = root / 'bin'
            fakebin.mkdir()
            (fakebin / 'pm').write_text(
                '#!/bin/sh\n'
                'if [ "$3" = "-3" ]; then\n'
                '  echo "package:com.sohu.inputmethod.sogouoem uid:10391"\n'
                '  echo "package:com.xiaomi.smarthome uid:10432"\n'
                '  echo "package:com.heytap.themestore uid:10363"\n'
                '  echo "package:com.tencent.mm uid:10423"\n'
                '  echo "package:com.omarea.vtools uid:10405"\n'
                'elif [ "$3" = "-s" ]; then\n'
                '  echo "package:com.heytap.market"\n'
                '  echo "package:com.android.systemui"\n'
                'fi\n', encoding='utf-8'
            )
            (fakebin / 'settings').write_text('#!/bin/sh\necho "com.sohu.inputmethod.sogouoem/.SogouIME"\n', encoding='utf-8')
            (fakebin / 'ime').write_text('#!/bin/sh\necho "com.sohu.inputmethod.sogouoem/.SogouIME"\n', encoding='utf-8')
            for f in fakebin.iterdir():
                f.chmod(0o755)
            env = dict(os.environ,
                       FEATHER_NOACTIVE_BASE=str(sys_base),
                       FEATHER_NOACTIVE_POLICY=str(ROOT / 'module/etc/noactive_policy.conf'),
                       PATH=str(fakebin) + ':' + os.environ.get('PATH', ''))
            script = str(ROOT / 'module/bin/noactive_sync.sh')

            # 1) NoActive 不存在时静默跳过且不创建目录
            r0 = subprocess.run(['sh', script, '--install'], env=env, capture_output=True, text=True, check=True)
            self.assertIn('跳过', r0.stdout)
            self.assertEqual(list(sys_base.iterdir()), [])

            # 2) 动态目录 NoActive_Ab12Cd34 存在时：备份 + 增量合并 + 保留未知键 + 过滤系统/未装应用 + 保持 0600
            cfg_dir = sys_base / 'NoActive_Ab12Cd34/config'
            cfg_dir.mkdir(parents=True)
            orig_mc = {
                'backgroundOptimize': False, 'commandInject': False, 'customUserFlag': True,
                'dozeType': 'screenOff', 'freezeBinder': False, 'memoryOptimize': False,
                'netLink': 0, 'rotationInterval': 360, 'rotationThaw': False,
                'skipLockedApp': False, 'skipXposed': True, 'startLimit': True,
                'systemAppSet': [], 'userAppSet': ['com.heytap.market']
            }
            orig_fc = {'autoStartUidSet': [10423], 'freezeMode': 'v2', 'netTransUidSet': [],
                       'ongoingUidSet': [], 'packetUidSet': [10423], 'playUidSet': [], 'whiteUidSet': [10405]}
            orig_mm = {'freeRAM': 0, 'freeSWAP': 0, 'highPriorityUidSet': [], 'lowPriorityUidSet': [], 'mediumPriorityUidSet': []}
            for name, obj in [('MasterConfig.json', orig_mc), ('FreezerConfig.json', orig_fc), ('MemConfig.json', orig_mm)]:
                p = cfg_dir / name
                p.write_text(json.dumps(obj, indent=2) + '\n', encoding='utf-8')
                p.chmod(0o600)

            r1 = subprocess.run(['sh', script, 'apply'], env=env, capture_output=True, text=True, check=True)
            self.assertIn('释放完成', r1.stdout)
            mc = json.loads((cfg_dir / 'MasterConfig.json').read_text(encoding='utf-8'))
            fc = json.loads((cfg_dir / 'FreezerConfig.json').read_text(encoding='utf-8'))
            mm = json.loads((cfg_dir / 'MemConfig.json').read_text(encoding='utf-8'))
            # 保留未知自定义键
            self.assertTrue(mc.get('customUserFlag'))
            self.assertTrue(mc['backgroundOptimize'])
            self.assertTrue(mc['skipLockedApp'])
            self.assertFalse(mc['freezeBinder'])
            # 输入法自动受保护；系统应用 com.heytap.market 与未安装应用被严格剔除；仅保留已装非关键用户应用
            self.assertIn('com.sohu.inputmethod.sogouoem', mc['systemAppSet'])
            self.assertNotIn('com.sohu.inputmethod.sogouoem', mc['userAppSet'])
            self.assertNotIn('com.heytap.market', mc['userAppSet'])
            self.assertNotIn('com.tencent.mm', mc['userAppSet'])
            self.assertEqual(set(mc['userAppSet']), {'com.xiaomi.smarthome', 'com.heytap.themestore'})
            self.assertIn(10391, fc['whiteUidSet'])
            self.assertIn(10405, fc['whiteUidSet'])
            self.assertIn(10391, mm['highPriorityUidSet'])
            self.assertEqual(stat.S_IMODE((cfg_dir / 'MasterConfig.json').stat().st_mode), 0o600)

            # 3) 一键还原恢复原文件与原值
            subprocess.run(['sh', script, 'restore'], env=env, capture_output=True, text=True, check=True)
            mc_restored = json.loads((cfg_dir / 'MasterConfig.json').read_text(encoding='utf-8'))
            self.assertFalse(mc_restored['backgroundOptimize'])
            self.assertEqual(mc_restored['systemAppSet'], [])

if __name__ == '__main__': unittest.main(verbosity=2)
