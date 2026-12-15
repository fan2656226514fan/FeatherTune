#!/usr/bin/env python3
"""Strict 5-gate offline ELF/ABI/CRC/kCFI verifier for out-of-tree AArch64 Linux 6.12 GKI .ko."""
import struct, sys, os

# Verified against live OnePlus 15 (PLK110) ColorOS 17 (6.12.69-android16-6) vendor .ko modules
EXPECT_THIS_MODULE_SIZE = 0x640
EXPECT_INIT_OFF = 0x188
EXPECT_EXIT_OFF = 0x5f8
EXPECT_VERMAGIC_FLAGS = "SMP preempt mod_unload modversions aarch64"

EXPECT_KCFI = {
    "init_module": 0x6fbb3035,
    "cleanup_module": 0xe5c47d60,
    "kprobe_pre": 0xc073bc77,
    "param_set": 0xdcf05a8a,
    "param_get": 0x38f99aad,
}

EXPECT_CRCS = {
    "module_layout": 0x797f2b3e,
    "_printk": 0x16b5b21d,
    "kstrtoint": 0x8a4521ee,
    "param_ops_bool": 0xd0f4936b,
    "param_ops_int": 0xd0f4936b,
    "param_get_int": 0xfcce88f1,
    "param_set_int": 0xd9a53919,
    "register_kprobe": 0xcca4d86f,
    "unregister_kprobe": 0x1d045bd3,
    "alt_cb_patch_nops": 0xb8c8345a,
    "memset": 0x110f4d3a,
    "memcpy": 0x8a7493b2,
    "__stack_chk_fail": 0xd272d446,
    "__arch_copy_from_user": 0x1f42c609,
}

def parse_elf(path):
    data = open(path, 'rb').read()
    if data[:6] != b'\x7fELF\x02\x01' or struct.unpack_from('<H', data, 18)[0] != 183:
        raise ValueError("not an AArch64 little-endian ELF64")
    e_shoff = struct.unpack_from('<Q', data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from('<HHH', data, 58)
    shdrs = []
    for i in range(e_shnum):
        sh = struct.unpack_from('<IIQQQQIIQQ', data, e_shoff + i * e_shentsize)
        shdrs.append({
            'idx': i, 'name_off': sh[0], 'type': sh[1], 'flags': sh[2],
            'offset': sh[4], 'size': sh[5], 'link': sh[6], 'info': sh[7],
        })
    shstr = data[shdrs[e_shstrndx]['offset']:shdrs[e_shstrndx]['offset']+shdrs[e_shstrndx]['size']]
    def gs(tbl, o): return tbl[o:tbl.find(b'\0', o)].decode('utf-8', 'replace')
    by_name = {}
    for s in shdrs:
        s['name'] = gs(shstr, s['name_off'])
        by_name[s['name']] = s
    symtab = by_name['.symtab']
    strtab = data[by_name['.strtab']['offset']:by_name['.strtab']['offset']+by_name['.strtab']['size']]
    syms = []
    for off in range(symtab['offset'], symtab['offset']+symtab['size'], 24):
        st_name, st_info, st_other, st_shndx, st_val, st_sz = struct.unpack_from('<IBBHQQ', data, off)
        syms.append({
            'name': gs(strtab, st_name),
            'bind': st_info >> 4, 'type': st_info & 0xf,
            'shndx': st_shndx, 'val': st_val, 'size': st_sz,
        })
    return data, shdrs, by_name, syms

def read_relas(data, by_name, syms, sec_name):
    rsec = by_name.get('.rela' + sec_name)
    if not rsec:
        return []
    out = []
    for off in range(rsec['offset'], rsec['offset']+rsec['size'], 24):
        r_off, r_info, r_add = struct.unpack_from('<QQq', data, off)
        out.append((r_off, r_info & 0xffffffff, syms[r_info >> 32], r_add))
    return out

def cfi_word(data, shdrs, shndx, val):
    sec = shdrs[shndx]
    if val < 4 or val > sec['size']:
        return None
    return struct.unpack_from('<I', data, sec['offset'] + val - 4)[0]

def main():
    if len(sys.argv) < 2:
        print("usage: verify_ko.py <path/to/cvchg.ko> [extra_symvers]")
        sys.exit(2)
    ko_path = sys.argv[1]
    symvers = dict(EXPECT_CRCS)
    if len(sys.argv) >= 3 and os.path.exists(sys.argv[2]):
        for line in open(sys.argv[2], encoding='utf-8'):
            parts = line.strip().split()
            if len(parts) >= 2 and parts[0].startswith('0x'):
                symvers[parts[1]] = int(parts[0], 16)

    data, shdrs, by_name, syms = parse_elf(ko_path)
    errors = []

    # Gate 1: .modinfo vermagic flags
    print("[Gate 1] .modinfo vermagic:")
    mi_sec = by_name.get('.modinfo')
    vermagic = None
    if not mi_sec:
        errors.append("missing .modinfo")
    else:
        for item in data[mi_sec['offset']:mi_sec['offset']+mi_sec['size']].split(b'\0'):
            if item.startswith(b'vermagic='):
                vermagic = item.decode('utf-8', 'replace').split('=', 1)[1]
    print(f"  vermagic = {vermagic}")
    if not vermagic or ' ' not in vermagic:
        errors.append(f"invalid vermagic: {vermagic}")
    else:
        flags = vermagic.split(' ', 1)[1].strip()
        if flags != EXPECT_VERMAGIC_FLAGS:
            errors.append(f"vermagic flags mismatch: got '{flags}', want '{EXPECT_VERMAGIC_FLAGS}'")

    # Gate 2: .gnu.linkonce.this_module size & init/exit offsets
    print("[Gate 2] .gnu.linkonce.this_module:")
    tm = by_name.get('.gnu.linkonce.this_module')
    if not tm:
        errors.append("missing .gnu.linkonce.this_module")
    else:
        print(f"  size = {hex(tm['size'])} (expect {hex(EXPECT_THIS_MODULE_SIZE)})")
        if tm['size'] != EXPECT_THIS_MODULE_SIZE:
            errors.append(f"this_module size {hex(tm['size'])} != {hex(EXPECT_THIS_MODULE_SIZE)}")
        tm_relas = {ro: s['name'] for ro, _, s, _ in read_relas(data, by_name, syms, '.gnu.linkonce.this_module')}
        print(f"  relas = { {hex(k): v for k, v in tm_relas.items()} }")
        if tm_relas.get(EXPECT_INIT_OFF) != 'init_module':
            errors.append(f"init_module not at +{hex(EXPECT_INIT_OFF)}: {tm_relas}")
        if tm_relas.get(EXPECT_EXIT_OFF) != 'cleanup_module':
            errors.append(f"cleanup_module not at +{hex(EXPECT_EXIT_OFF)}: {tm_relas}")

    # Gate 3: Undefined symbols & BOTH __versions + __version_ext_crcs/__version_ext_names
    print("[Gate 3] Undefined symbols & MODVERSIONS CRCs:")
    undef = sorted({s['name'] for s in syms if s['shndx'] == 0 and s['name']})
    print(f"  undefined ({len(undef)}): {', '.join(undef)}")

    v_basic = {}
    if '__versions' in by_name:
        v = by_name['__versions']
        if v['size'] == 0 or v['size'] % 64 != 0:
            errors.append(f"bad __versions size {v['size']}")
        for off in range(v['offset'], v['offset']+v['size'], 64):
            crc = struct.unpack_from('<Q', data, off)[0]
            name = data[off+8:off+64].split(b'\0', 1)[0].decode('utf-8', 'replace')
            v_basic[name] = crc
    else:
        errors.append("missing __versions section")

    v_ext = {}
    if '__version_ext_crcs' in by_name and '__version_ext_names' in by_name:
        vc = by_name['__version_ext_crcs']
        vn = by_name['__version_ext_names']
        names = [n.decode('utf-8', 'replace') for n in data[vn['offset']:vn['offset']+vn['size']].split(b'\0') if n]
        n_crcs = vc['size'] // 4
        if n_crcs != len(names):
            errors.append(f"__version_ext count mismatch: crcs={n_crcs} names={len(names)}")
        for i in range(min(n_crcs, len(names))):
            v_ext[names[i]] = struct.unpack_from('<I', data, vc['offset'] + i*4)[0]
    else:
        errors.append("missing __version_ext_crcs or __version_ext_names (CONFIG_EXTENDED_MODVERSIONS=y required!)")

    for name in sorted(set(undef) | {'module_layout'}):
        cb = v_basic.get(name)
        ce = v_ext.get(name)
        exp = symvers.get(name)
        print(f"  {name:24s} basic={hex(cb) if cb is not None else 'MISS':12s} ext={hex(ce) if ce is not None else 'MISS':12s} exp={hex(exp) if exp is not None else 'UNKNOWN'}")
        if cb is None or cb == 0:
            errors.append(f"__versions missing/zero CRC for {name}")
        if ce is None or ce == 0:
            errors.append(f"__version_ext missing/zero CRC for {name}")
        if exp is None:
            errors.append(f"unexpected symbol '{name}' not verified against device CRC table")
        else:
            if cb is not None and (cb & 0xffffffff) != exp:
                errors.append(f"basic CRC mismatch for {name}: got {hex(cb)}, expect {hex(exp)}")
            if ce is not None and ce != exp:
                errors.append(f"ext CRC mismatch for {name}: got {hex(ce)}, expect {hex(exp)}")

    # Gate 4 + Gate 5: Strict kCFI preamble hashes AND ARM64 PAC/BTI prologue on ALL indirect targets
    print("[Gate 4] Strict kCFI preamble hashes:")
    VALID_PROLOGUES = {0xd503233f, 0xd503237f, 0xd503245f, 0xd50324df}
    bti_targets = []
    sym_by_name = {s['name']: s for s in syms if s['name'] and s['shndx'] != 0}
    for fname in ('init_module', 'cleanup_module'):
        s = sym_by_name.get(fname)
        if not s:
            errors.append(f"missing symbol {fname}")
            continue
        cw = cfi_word(data, shdrs, s['shndx'], s['val'])
        ok = cw == EXPECT_KCFI[fname]
        print(f"  {fname:24s} cfi={hex(cw) if cw is not None else None} expect={hex(EXPECT_KCFI[fname])} {'OK' if ok else 'FAIL'}")
        bti_targets.append((fname, s['shndx'], s['val']))
        if not ok:
            errors.append(f"kCFI mismatch on {fname}: got {hex(cw) if cw else None}, expect {hex(EXPECT_KCFI[fname])}")

    # Check all kprobe pre_handlers (any local symbol ending in _pre referenced in .rela.data)
    checked_pre = 0
    for ro, _, s, ad in read_relas(data, by_name, syms, '.data'):
        if s['shndx'] == 0:
            continue
        tval = s['val'] + ad
        fn_sym = None
        for cand in syms:
            if cand['shndx'] == s['shndx'] and cand['val'] == tval and cand['name'] and cand['type'] == 2:
                fn_sym = cand
                break
        if fn_sym and fn_sym['name'].endswith('_pre'):
            cw = cfi_word(data, shdrs, fn_sym['shndx'], fn_sym['val'])
            ok = cw == EXPECT_KCFI['kprobe_pre']
            print(f"  kprobe {fn_sym['name']:18s} cfi={hex(cw) if cw is not None else None} expect={hex(EXPECT_KCFI['kprobe_pre'])} {'OK' if ok else 'FAIL'}")
            bti_targets.append((fn_sym['name'], fn_sym['shndx'], fn_sym['val']))
            checked_pre += 1
            if not ok:
                errors.append(f"kCFI mismatch on kprobe {fn_sym['name']}: got {hex(cw) if cw else None}")
    if checked_pre < 7:
        errors.append(f"expected >=7 kprobe pre_handlers checked, got {checked_pre}")

    # Check all local kernel_param_ops .set and .get via __param
    psec = by_name.get('__param')
    checked_param = 0
    if psec:
        ops_targets = set()
        for ro, _, s, ad in read_relas(data, by_name, syms, '__param'):
            if ro % 40 == 16 and s['shndx'] != 0:
                ops_targets.add((s['shndx'], s['val'] + ad))
        for shndx, off in sorted(ops_targets):
            sec = shdrs[shndx]
            for ro, _, s, ad in read_relas(data, by_name, syms, sec['name']):
                if ro in (off + 8, off + 16) and s['shndx'] != 0:
                    kind = 'param_set' if ro == off + 8 else 'param_get'
                    tval = s['val'] + ad
                    fname = s['name']
                    for cand in syms:
                        if cand['shndx'] == s['shndx'] and cand['val'] == tval and cand['name'] and cand['type'] == 2:
                            fname = cand['name']
                            break
                    cw = cfi_word(data, shdrs, s['shndx'], tval)
                    ok = cw == EXPECT_KCFI[kind]
                    print(f"  {kind:10s} {fname:14s} cfi={hex(cw) if cw is not None else None} expect={hex(EXPECT_KCFI[kind])} {'OK' if ok else 'FAIL'}")
                    bti_targets.append((fname, s['shndx'], tval))
                    checked_param += 1
                    if not ok:
                        errors.append(f"kCFI mismatch on {kind} {fname}: got {hex(cw) if cw else None}, expect {hex(EXPECT_KCFI[kind])}")
    if checked_param < 10:
        errors.append(f"expected >=10 param_ops callbacks checked, got {checked_param}")

    # Gate 5: Check ARM64 PAC/BTI prologue on EVERY indirect call target
    print(f"[Gate 5] ARM64 PAC/BTI prologue ({len(bti_targets)} indirect targets):")
    for fname, shndx, val in bti_targets:
        sec = shdrs[shndx]
        entry = struct.unpack_from('<I', data, sec['offset'] + val)[0]
        ok = entry in VALID_PROLOGUES
        if not ok:
            print(f"  FAIL {fname}: entry={hex(entry)}")
            errors.append(f"missing PAC/BTI prologue on {fname}: {hex(entry)}")
    if not any("PAC/BTI" in e for e in errors):
        print(f"  all {len(bti_targets)} indirect targets have valid PAC/BTI prologues OK")

    print()
    if errors:
        print(f"FAIL: {len(errors)} gate error(s):")
        for e in errors:
            print(f"  - {e}")
        sys.exit(1)
    print("ALL 5 GATES PASSED: vermagic, this_module(0x640), MODVERSIONS+EXT CRCs, kCFI hashes, PAC/BTI!")
    sys.exit(0)

if __name__ == '__main__':
    main()
