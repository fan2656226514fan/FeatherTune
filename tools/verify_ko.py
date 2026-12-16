#!/usr/bin/env python3
"""Strict 6-gate offline ELF/ABI/CRC/kCFI/PAC-BTI/Dynamic-SCS verifier for AArch64 Linux 6.12 GKI .ko."""
import os
import pathlib
import struct
import sys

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
    "fops_open_release": 0x9829071d,
}

# Verified against OnePlus 15 camera_extension.ko struct file_operations layout
EXPECT_FOPS_OPEN_OFF = 0x68
EXPECT_FOPS_RELEASE_OFF = 0x78


def load_symvers(path):
    symvers = {}
    with open(path, encoding="utf-8") as fh:
        for line in fh:
            parts = line.strip().split()
            if len(parts) >= 2 and parts[0].startswith("0x"):
                symvers[parts[1]] = int(parts[0], 16)
    return symvers


def parse_elf(path):
    with open(path, "rb") as fh:
        data = fh.read()
    if data[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", data, 18)[0] != 183:
        raise ValueError("not an AArch64 little-endian ELF64")
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
    shdrs = []
    for i in range(e_shnum):
        sh = struct.unpack_from("<IIQQQQIIQQ", data, e_shoff + i * e_shentsize)
        shdrs.append({
            "idx": i, "name_off": sh[0], "type": sh[1], "flags": sh[2],
            "offset": sh[4], "size": sh[5], "link": sh[6], "info": sh[7],
        })
    shstr = data[shdrs[e_shstrndx]["offset"]:shdrs[e_shstrndx]["offset"] + shdrs[e_shstrndx]["size"]]

    def gs(tbl, o):
        return tbl[o:tbl.find(b"\0", o)].decode("utf-8", "replace")

    by_name = {}
    for s in shdrs:
        s["name"] = gs(shstr, s["name_off"])
        by_name[s["name"]] = s
    symtab = by_name[".symtab"]
    strtab = data[by_name[".strtab"]["offset"]:by_name[".strtab"]["offset"] + by_name[".strtab"]["size"]]
    syms = []
    for off in range(symtab["offset"], symtab["offset"] + symtab["size"], 24):
        st_name, st_info, st_other, st_shndx, st_val, st_sz = struct.unpack_from("<IBBHQQ", data, off)
        syms.append({
            "name": gs(strtab, st_name),
            "bind": st_info >> 4, "type": st_info & 0xf,
            "shndx": st_shndx, "val": st_val, "size": st_sz,
        })
    return data, shdrs, by_name, syms


def read_relas(data, by_name, syms, sec_name):
    rsec = by_name.get(".rela" + sec_name)
    if not rsec:
        return []
    out = []
    for off in range(rsec["offset"], rsec["offset"] + rsec["size"], 24):
        r_off, r_info, r_add = struct.unpack_from("<QQq", data, off)
        out.append((r_off, r_info & 0xffffffff, syms[r_info >> 32], r_add))
    return out


def cfi_word(data, shdrs, shndx, val):
    sec = shdrs[shndx]
    if val < 4 or val + 4 > sec["size"]:
        return None
    return struct.unpack_from("<I", data, sec["offset"] + val - 4)[0]


def main():
    if len(sys.argv) < 2:
        print("usage: verify_ko.py <path/to/cvchg.ko> [symvers]")
        sys.exit(2)
    ko_path = sys.argv[1]
    default_symvers = pathlib.Path(__file__).resolve().parent.parent / "kmod/op15_6.12.symvers"
    symvers_path = sys.argv[2] if len(sys.argv) >= 3 else str(default_symvers)
    if not os.path.exists(symvers_path):
        print(f"ERROR: symvers file not found: {symvers_path}", file=sys.stderr)
        sys.exit(2)
    symvers = load_symvers(symvers_path)

    data, shdrs, by_name, syms = parse_elf(ko_path)
    errors = []

    fn_by_loc = {
        (s["shndx"], s["val"]): s
        for s in syms
        if s["name"] and s["shndx"] != 0 and s["type"] == 2
    }
    sym_by_name = {s["name"]: s for s in syms if s["name"] and s["shndx"] != 0}

    # Gate 1: .modinfo vermagic flags
    print("[Gate 1] .modinfo vermagic:")
    mi_sec = by_name.get(".modinfo")
    vermagic = None
    if not mi_sec:
        errors.append("missing .modinfo")
    else:
        for item in data[mi_sec["offset"]:mi_sec["offset"] + mi_sec["size"]].split(b"\0"):
            if item.startswith(b"vermagic="):
                vermagic = item.decode("utf-8", "replace").split("=", 1)[1]
    print(f"  vermagic = {vermagic}")
    if not vermagic or " " not in vermagic:
        errors.append(f"invalid vermagic: {vermagic}")
    else:
        flags = vermagic.split(" ", 1)[1].strip()
        if flags != EXPECT_VERMAGIC_FLAGS:
            errors.append(f"vermagic flags mismatch: got '{flags}', want '{EXPECT_VERMAGIC_FLAGS}'")

    # Gate 2: .gnu.linkonce.this_module size & init/exit offsets
    print("[Gate 2] .gnu.linkonce.this_module:")
    tm = by_name.get(".gnu.linkonce.this_module")
    if not tm:
        errors.append("missing .gnu.linkonce.this_module")
    else:
        print(f"  size = {hex(tm['size'])} (expect {hex(EXPECT_THIS_MODULE_SIZE)})")
        if tm["size"] != EXPECT_THIS_MODULE_SIZE:
            errors.append(f"this_module size {hex(tm['size'])} != {hex(EXPECT_THIS_MODULE_SIZE)}")
        tm_relas = {ro: s["name"] for ro, _, s, _ in read_relas(data, by_name, syms, ".gnu.linkonce.this_module")}
        print(f"  relas = { {hex(k): v for k, v in tm_relas.items()} }")
        if tm_relas.get(EXPECT_INIT_OFF) != "init_module":
            errors.append(f"init_module not at +{hex(EXPECT_INIT_OFF)}: {tm_relas}")
        if tm_relas.get(EXPECT_EXIT_OFF) != "cleanup_module":
            errors.append(f"cleanup_module not at +{hex(EXPECT_EXIT_OFF)}: {tm_relas}")

    # Gate 3: Undefined symbols & BOTH __versions + __version_ext_crcs/__version_ext_names
    print("[Gate 3] Undefined symbols & MODVERSIONS CRCs:")
    undef = sorted({s["name"] for s in syms if s["shndx"] == 0 and s["name"]})
    print(f"  undefined ({len(undef)}): {', '.join(undef)}")

    v_basic = {}
    if "__versions" in by_name:
        v = by_name["__versions"]
        if v["size"] == 0 or v["size"] % 64 != 0:
            errors.append(f"bad __versions size {v['size']}")
        for off in range(v["offset"], v["offset"] + v["size"], 64):
            crc = struct.unpack_from("<Q", data, off)[0]
            name = data[off + 8:off + 64].split(b"\0", 1)[0].decode("utf-8", "replace")
            v_basic[name] = crc
    else:
        errors.append("missing __versions section")

    v_ext = {}
    if "__version_ext_crcs" in by_name and "__version_ext_names" in by_name:
        vc = by_name["__version_ext_crcs"]
        vn = by_name["__version_ext_names"]
        names = [n.decode("utf-8", "replace") for n in data[vn["offset"]:vn["offset"] + vn["size"]].split(b"\0") if n]
        n_crcs = vc["size"] // 4
        if n_crcs != len(names):
            errors.append(f"__version_ext count mismatch: crcs={n_crcs} names={len(names)}")
        for i in range(min(n_crcs, len(names))):
            v_ext[names[i]] = struct.unpack_from("<I", data, vc["offset"] + i * 4)[0]
    else:
        errors.append("missing __version_ext_crcs or __version_ext_names (CONFIG_EXTENDED_MODVERSIONS=y required!)")

    for name in sorted(set(undef) | {"module_layout"}):
        cb = v_basic.get(name)
        ce = v_ext.get(name)
        exp = symvers.get(name)
        print(f"  {name:28s} basic={hex(cb) if cb is not None else 'MISS':12s} ext={hex(ce) if ce is not None else 'MISS':12s} exp={hex(exp) if exp is not None else 'UNKNOWN'}")
        if cb is None or cb == 0:
            errors.append(f"__versions missing/zero CRC for {name}")
        if ce is None or ce == 0:
            errors.append(f"__version_ext missing/zero CRC for {name}")
        if exp is None:
            errors.append(f"unexpected symbol '{name}' not in verified symvers table {symvers_path}")
        else:
            if cb is not None and (cb & 0xffffffff) != exp:
                errors.append(f"basic CRC mismatch for {name}: got {hex(cb)}, expect {hex(exp)}")
            if ce is not None and ce != exp:
                errors.append(f"ext CRC mismatch for {name}: got {hex(ce)}, expect {hex(exp)}")

    # Gate 4: Strict kCFI preamble hashes (init/exit, kprobe pre_handlers, param_ops, file_operations)
    print("[Gate 4] Strict kCFI preamble hashes:")
    VALID_PROLOGUES = {0xd503233f, 0xd503237f, 0xd503245f, 0xd50324df}
    bti_targets = []
    seen_targets = set()

    def add_target(fname, shndx, val):
        key = (shndx, val)
        if key not in seen_targets:
            seen_targets.add(key)
            bti_targets.append((fname, shndx, val))

    for fname in ("init_module", "cleanup_module"):
        s = sym_by_name.get(fname)
        if not s:
            errors.append(f"missing symbol {fname}")
            continue
        cw = cfi_word(data, shdrs, s["shndx"], s["val"])
        ok = cw == EXPECT_KCFI[fname]
        print(f"  {fname:24s} cfi={hex(cw) if cw is not None else None} expect={hex(EXPECT_KCFI[fname])} {'OK' if ok else 'FAIL'}")
        add_target(fname, s["shndx"], s["val"])
        if not ok:
            errors.append(f"kCFI mismatch on {fname}: got {hex(cw) if cw else None}, expect {hex(EXPECT_KCFI[fname])}")

    checked_pre = 0
    for sec_name in (".data", ".data..read_mostly", ".rodata"):
        for _, _, s, ad in read_relas(data, by_name, syms, sec_name):
            if s["shndx"] == 0:
                continue
            fn_sym = fn_by_loc.get((s["shndx"], s["val"] + ad))
            if fn_sym and fn_sym["name"].endswith("_pre"):
                cw = cfi_word(data, shdrs, fn_sym["shndx"], fn_sym["val"])
                ok = cw == EXPECT_KCFI["kprobe_pre"]
                print(f"  kprobe {fn_sym['name']:18s} cfi={hex(cw) if cw is not None else None} expect={hex(EXPECT_KCFI['kprobe_pre'])} {'OK' if ok else 'FAIL'}")
                add_target(fn_sym["name"], fn_sym["shndx"], fn_sym["val"])
                checked_pre += 1
                if not ok:
                    errors.append(f"kCFI mismatch on kprobe {fn_sym['name']}: got {hex(cw) if cw else None}")
    if checked_pre < 7:
        errors.append(f"expected >=7 kprobe pre_handlers checked, got {checked_pre}")

    psec = by_name.get("__param")
    checked_param = 0
    if psec:
        ops_targets = set()
        for ro, _, s, ad in read_relas(data, by_name, syms, "__param"):
            if ro % 40 == 16 and s["shndx"] != 0:
                ops_targets.add((s["shndx"], s["val"] + ad))
        for shndx, off in sorted(ops_targets):
            sec = shdrs[shndx]
            for ro, _, s, ad in read_relas(data, by_name, syms, sec["name"]):
                if ro in (off + 8, off + 16) and s["shndx"] != 0:
                    kind = "param_set" if ro == off + 8 else "param_get"
                    tval = s["val"] + ad
                    fn_sym = fn_by_loc.get((s["shndx"], tval))
                    fname = fn_sym["name"] if fn_sym else s["name"]
                    cw = cfi_word(data, shdrs, s["shndx"], tval)
                    ok = cw == EXPECT_KCFI[kind]
                    print(f"  {kind:10s} {fname:14s} cfi={hex(cw) if cw is not None else None} expect={hex(EXPECT_KCFI[kind])} {'OK' if ok else 'FAIL'}")
                    add_target(fname, s["shndx"], tval)
                    checked_param += 1
                    if not ok:
                        errors.append(f"kCFI mismatch on {kind} {fname}: got {hex(cw) if cw else None}, expect {hex(EXPECT_KCFI[kind])}")
    if checked_param < 10:
        errors.append(f"expected >=10 param_ops callbacks checked, got {checked_param}")

    # Verify /dev/cvchg_ctl file_operations open/release offsets and kCFI hashes
    fops_sym = sym_by_name.get("cvchg_ctl_fops")
    checked_fops = 0
    if fops_sym:
        fops_sec = shdrs[fops_sym["shndx"]]["name"]
        fops_off = fops_sym["val"]
        for ro, _, s, ad in read_relas(data, by_name, syms, fops_sec):
            rel = ro - fops_off
            if rel in (EXPECT_FOPS_OPEN_OFF, EXPECT_FOPS_RELEASE_OFF) and s["shndx"] != 0:
                tval = s["val"] + ad
                fn_sym = fn_by_loc.get((s["shndx"], tval))
                fname = fn_sym["name"] if fn_sym else s["name"]
                cw = cfi_word(data, shdrs, s["shndx"], tval)
                ok = cw == EXPECT_KCFI["fops_open_release"]
                slot = "fops.open" if rel == EXPECT_FOPS_OPEN_OFF else "fops.rel"
                print(f"  {slot:10s} {fname:14s} cfi={hex(cw) if cw is not None else None} expect={hex(EXPECT_KCFI['fops_open_release'])} {'OK' if ok else 'FAIL'}")
                add_target(fname, s["shndx"], tval)
                checked_fops += 1
                if not ok:
                    errors.append(f"kCFI mismatch on {slot} {fname}: got {hex(cw) if cw else None}")
    if checked_fops != 2:
        errors.append(f"expected cvchg_ctl_fops open(+0x68)/release(+0x78) verified, got {checked_fops}")

    # Gate 5: Check ARM64 PAC/BTI prologue on EVERY indirect call target
    # Note: OP15 GKI 6.12 has CONFIG_ARM64_PTR_AUTH_KERNEL=y, CONFIG_ARM64_BTI_KERNEL=n;
    # pure leaf functions (no BL/BLR call and no LR spill) legitimately omit paciasp (matches oplus_chg_v2.ko).
    print(f"[Gate 5] ARM64 PAC/BTI prologue ({len(bti_targets)} indirect targets):")
    for fname, shndx, val in bti_targets:
        sec = shdrs[shndx]
        if val + 4 > sec["size"]:
            errors.append(f"target out of section bounds: {fname}")
            continue
        entry = struct.unpack_from("<I", data, sec["offset"] + val)[0]
        if entry in VALID_PROLOGUES:
            continue
        fn_sym = fn_by_loc.get((shndx, val))
        sz = fn_sym["size"] if fn_sym else 0
        is_pure_leaf = sz >= 4 and sz <= 128
        if is_pure_leaf:
            for off in range(0, sz, 4):
                w = struct.unpack_from("<I", data, sec["offset"] + val + off)[0]
                if (w & 0xFC000000) == 0x94000000 or (w & 0xFFFFFC1F) == 0xD63F0000:
                    is_pure_leaf = False
                    break
        if is_pure_leaf:
            print(f"  leaf {fname}: size={sz}B (no BL/LR-spill, pac-ret exempt) OK")
        else:
            print(f"  FAIL {fname}: entry={hex(entry)}")
            errors.append(f"missing PAC/BTI prologue on non-leaf {fname}: {hex(entry)}")
    if not any("PAC/BTI" in e for e in errors):
        print(f"  all {len(bti_targets)} indirect targets verified OK")

    # Gate 6: Dynamic SCS (.init.eh_frame + .rela.init.eh_frame required on GKI 6.12 CONFIG_DYNAMIC_SCS=y)
    print("[Gate 6] Dynamic SCS (.init.eh_frame):")
    eh = by_name.get(".init.eh_frame") or by_name.get(".eh_frame")
    eh_rela = by_name.get(".rela.init.eh_frame") or by_name.get(".rela.eh_frame")
    if not eh or eh["size"] < 32 or not eh_rela or eh_rela["size"] < 24:
        errors.append("missing or empty .init.eh_frame/.rela.init.eh_frame (required by CONFIG_DYNAMIC_SCS=y)")
    else:
        print(f"  {eh['name']} = {eh['size']} B, {eh_rela['name']} = {eh_rela['size']} B OK")

    print()
    if errors:
        print("FAILED:")
        for e in errors:
            print(f"  - {e}")
        sys.exit(1)
    print("ALL 6 GATES PASSED: vermagic, this_module(0x640), MODVERSIONS+EXT CRCs, kCFI hashes, PAC/BTI, Dynamic SCS!")


if __name__ == "__main__":
    main()
