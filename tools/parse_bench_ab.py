#!/usr/bin/env python3
"""Parse OnePlus 15 A/B benchmark captures from tools/bench_scx_ab.sh (supports multi-iteration runs + dual-sensor P_tot)."""
import json
import pathlib
import re
import statistics
import sys


def parse_snap(path: pathlib.Path):
    kv = {}
    tis0, tis6 = {}, {}
    idle = {}
    section = None
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw.strip()
        if line in ("---TIS0---", "---TIS6---", "---IDLE---", "---SCHEDSTAT---"):
            section = line
            continue
        if section is None and "=" in line:
            k, v = line.split("=", 1)
            kv[k] = v
        elif section == "---TIS0---":
            p = line.split()
            if len(p) == 2 and p[0].isdigit():
                tis0[int(p[0])] = int(p[1])
        elif section == "---TIS6---":
            p = line.split()
            if len(p) == 2 and p[0].isdigit():
                tis6[int(p[0])] = int(p[1])
        elif section == "---IDLE---":
            p = line.split()
            if len(p) == 5 and p[0].startswith("cpu"):
                idle[int(p[0][3:])] = tuple(int(x) for x in p[1:])
    return {"kv": kv, "tis0": tis0, "tis6": tis6, "idle": idle}


def calc_ptot_w(kv: dict) -> float:
    """Dual-sensor total system power: P_usb + P_batt_2S (negative current_now = charging)."""
    vbus = int(kv.get("VBUS_UV", "0") or 0) / 1e6
    ibus = int(kv.get("IBUS_UA", "0") or 0) / 1e6
    vbat = int(kv.get("BATT_UV", "0") or 0) / 1e6
    ibat = int(kv.get("BATT_MA", "0") or 0) / 1e3  # mA -> A; + = discharging, - = charging
    return round(vbus * ibus + 2.0 * vbat * ibat, 3)


def delta_tis(a: dict, b: dict):
    tot = 0
    wsum = 0
    top_hi = 0
    max_f = max(b.keys()) if b else 1
    for f, v2 in b.items():
        d = max(0, v2 - a.get(f, 0))
        tot += d
        wsum += d * f
        if f >= int(max_f * 0.72):
            top_hi += d
    avg_mhz = (wsum / tot / 1000.0) if tot > 0 else 0.0
    hi_pct = (top_hi * 100.0 / tot) if tot > 0 else 0.0
    return avg_mhz, hi_pct, tot


def delta_idle(a: dict, b: dict, dt_us: float):
    if dt_us <= 0:
        return 0.0, 0.0, 0.0, 0.0, 0
    p0_wfi = p0_deep = p6_wfi = p6_deep = p6_u = 0
    for c in range(6):
        if c in a and c in b:
            p0_wfi += max(0, b[c][0] - a[c][0])
            p0_deep += max(0, b[c][2] - a[c][2])
    for c in (6, 7):
        if c in a and c in b:
            p6_wfi += max(0, b[c][0] - a[c][0])
            p6_deep += max(0, b[c][2] - a[c][2])
            p6_u += max(0, b[c][3] - a[c][3])
    return (
        min(100.0, p0_deep * 100.0 / (6.0 * dt_us)),
        min(100.0, p6_deep * 100.0 / (2.0 * dt_us)),
        min(100.0, p0_wfi * 100.0 / (6.0 * dt_us)),
        min(100.0, p6_wfi * 100.0 / (2.0 * dt_us)),
        p6_u,
    )


def parse_gfx(path: pathlib.Path):
    if not path.exists():
        return {}
    txt = path.read_text(encoding="utf-8", errors="replace")
    def grab(pat):
        m = re.search(pat, txt)
        return m.group(1) if m else "-"
    return {
        "total": grab(r"Total frames rendered:\s*(\d+)"),
        "janky": grab(r"Janky frames:\s*([0-9]+\s*\([^)]+\))"),
        "p50": grab(r"50th percentile:\s*(\d+ms)"),
        "p90": grab(r"90th percentile:\s*(\d+ms)"),
        "p95": grab(r"95th percentile:\s*(\d+ms)"),
        "p99": grab(r"99th percentile:\s*(\d+ms)"),
        "hi_in": grab(r"Number High input latency:\s*(\d+)"),
        "slow_ui": grab(r"Number Slow UI thread:\s*(\d+)"),
    }


def pct(vals, q):
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(len(s) * q)))
    return s[idx]


def parse_ftrace(path: pathlib.Path):
    if not path.exists():
        return {}
    re_line = re.compile(r"^\s*.+?\s+\[(\d+)\]\s+\S+\s+(\d+\.\d+):\s+(\w+):\s+(.*)$")
    re_pid = re.compile(r"\bpid=(\d+)\b")
    re_next = re.compile(r"\bnext_comm=(.*?)\s+next_pid=(\d+)\b")
    re_mig = re.compile(r"orig_cpu=(\d+)\s+dest_cpu=(\d+)")

    wake_ts = {}
    all_lat_us = []
    ui_lat_us = []
    mig_total = 0
    mig_cross = 0
    freq_events = 0
    switches = 0
    first_ts = last_ts = None

    ui_keys = ("RenderThread", "surfaceflinger", "ndroid.settings", "InputDispatcher", "InputReader", "Choreographer", "hwuiTask")

    with path.open("r", encoding="utf-8", errors="replace") as f:
        for line in f:
            if line.startswith("#"):
                continue
            m = re_line.match(line)
            if not m:
                continue
            ts = float(m.group(2))
            if first_ts is None:
                first_ts = ts
            last_ts = ts
            ev = m.group(3)
            args = m.group(4)
            if ev == "sched_wakeup":
                mp = re_pid.search(args)
                if mp:
                    wake_ts[int(mp.group(1))] = ts
            elif ev == "sched_switch":
                switches += 1
                mn = re_next.search(args)
                if mn:
                    ncomm = mn.group(1)
                    npid = int(mn.group(2))
                    wt = wake_ts.pop(npid, None)
                    if wt is not None and ts >= wt:
                        lat = (ts - wt) * 1e6
                        if lat < 500_000:
                            all_lat_us.append(lat)
                            if any(k in ncomm for k in ui_keys):
                                ui_lat_us.append(lat)
            elif ev == "sched_migrate_task":
                mig_total += 1
                mm = re_mig.search(args)
                if mm:
                    o, d = int(mm.group(1)), int(mm.group(2))
                    if (o >= 6) != (d >= 6):
                        mig_cross += 1
            elif ev == "cpu_frequency":
                freq_events += 1

    dur = max(0.001, (last_ts - first_ts) if (first_ts is not None and last_ts is not None) else 0.0)
    return {
        "dur_s": round(dur, 2),
        "switches_per_s": round(switches / dur, 1),
        "wake_n": len(all_lat_us),
        "wake_p50_us": round(pct(all_lat_us, 0.50)),
        "wake_p95_us": round(pct(all_lat_us, 0.95)),
        "wake_p99_us": round(pct(all_lat_us, 0.99)),
        "ui_wake_n": len(ui_lat_us),
        "ui_wake_p50_us": round(pct(ui_lat_us, 0.50)),
        "ui_wake_p95_us": round(pct(ui_lat_us, 0.95)),
        "ui_wake_p99_us": round(pct(ui_lat_us, 0.99)),
        "mig_total": mig_total,
        "mig_cross": mig_cross,
        "freq_per_s": round(freq_events / dur, 1),
    }


def parse_launch(path: pathlib.Path):
    out = {}
    cur_pkg = None
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.search(r"PKG=(\S+)", line)
        if m:
            cur_pkg = m.group(1)
        m2 = re.search(r"TotalTime:\s*(\d+)", line)
        if m2 and cur_pkg:
            out.setdefault(cur_pkg, []).append(int(m2.group(1)))
    return out


def summarize(root: pathlib.Path, label: str):
    rec = {"label": label, "phases": {}}
    print(f"\n================ {label} ({root}) ================")
    if (root / "meta.txt").exists():
        first = (root / "meta.txt").read_text(encoding="utf-8", errors="replace").splitlines()[0]
        rec["boot"] = first
        print(first)

    for phase in ("idle", "scroll", "contention", "compute"):
        sp1, sp2 = root / f"{phase}_start.snap", root / f"{phase}_end.snap"
        if not (sp1.exists() and sp2.exists()):
            continue
        s1, s2 = parse_snap(sp1), parse_snap(sp2)
        dt_ms = max(1, int(s2["kv"].get("TS_MS", "0")) - int(s1["kv"].get("TS_MS", "0")))
        p0_mhz, p0_hi, _ = delta_tis(s1["tis0"], s2["tis0"])
        p6_mhz, p6_hi, _ = delta_tis(s1["tis6"], s2["tis6"])
        d0, d6, w0, w6, p6u = delta_idle(s1["idle"], s2["idle"], dt_ms * 1000.0)
        sh1 = int(s1["kv"].get("SHELL_MC", "0") or 0) / 1000.0
        sh2 = int(s2["kv"].get("SHELL_MC", "0") or 0) / 1000.0
        c1 = int(s1["kv"].get("CPU0_MC", "0") or 0) / 1000.0
        c2 = int(s2["kv"].get("CPU0_MC", "0") or 0) / 1000.0
        ma1 = int(s1["kv"].get("BATT_MA", "0") or 0)
        ma2 = int(s2["kv"].get("BATT_MA", "0") or 0)
        pt1 = calc_ptot_w(s1["kv"])
        pt2 = calc_ptot_w(s2["kv"])
        max0 = s2["kv"].get("MAX0", "-")
        max6 = s2["kv"].get("MAX6", "-")
        bgc = s2["kv"].get("CPUSET_BG", "-")

        pinfo = {
            "dt_s": round(dt_ms / 1000.0, 2),
            "p0_mhz": round(p0_mhz, 1),
            "p0_hi_pct": round(p0_hi, 1),
            "p0_deep_pct": round(d0, 1),
            "p6_mhz": round(p6_mhz, 1),
            "p6_deep_pct": round(d6, 1),
            "p6_wake": p6u,
            "shell_c": [round(sh1, 1), round(sh2, 1)],
            "cpu0_c": [round(c1, 1), round(c2, 1)],
            "ibat_ma": [ma1, ma2],
            "p_tot_w": [pt1, pt2],
            "max_freq": [max0, max6],
            "bg_cpuset": bgc,
        }
        print(
            f"[{phase:10s}] dt={dt_ms/1000:.2f}s | P0={p0_mhz:6.1f}MHz (hi={p0_hi:4.1f}% deep={d0:4.1f}%) "
            f"| P6={p6_mhz:6.1f}MHz (deep={d6:4.1f}% wake={p6u}) "
            f"| Ptot={pt1:.2f}->{pt2:.2f}W | shell={sh1:.1f}->{sh2:.1f}C cpu0={c1:.1f}->{c2:.1f}C "
            f"| max={max0}/{max6} bg={bgc}"
        )
        if phase in ("scroll", "contention"):
            gfx = parse_gfx(root / f"{phase}_gfx.txt")
            tr = parse_ftrace(root / f"{phase}_trace.txt")
            pinfo["gfx"] = gfx
            pinfo["ftrace"] = tr
            print(
                f"   gfx: total={gfx.get('total')} janky={gfx.get('janky')} p50={gfx.get('p50')} p90={gfx.get('p90')} "
                f"p95={gfx.get('p95')} p99={gfx.get('p99')} hi_in={gfx.get('hi_in')} slow_ui={gfx.get('slow_ui')}"
            )
            if tr:
                print(
                    f"   ftrace({tr['dur_s']:.2f}s): wake_all p50={tr['wake_p50_us']}us p95={tr['wake_p95_us']}us p99={tr['wake_p99_us']}us (n={tr['wake_n']}) | "
                    f"wake_UI p50={tr['ui_wake_p50_us']}us p95={tr['ui_wake_p95_us']}us p99={tr['ui_wake_p99_us']}us (n={tr['ui_wake_n']}) | "
                    f"mig={tr['mig_total']}(cross={tr['mig_cross']}) freq/s={tr['freq_per_s']:.1f}"
                )
        rec["phases"][phase] = pinfo

    if (root / "idle_samples.csv").exists():
        rows = [l.split(",") for l in (root / "idle_samples.csv").read_text().splitlines() if l.strip()]
        if rows:
            f0s = [int(r[1]) / 1000.0 for r in rows if len(r) > 4 and r[1].isdigit()]
            f6s = [int(r[2]) / 1000.0 for r in rows if len(r) > 4 and r[2].isdigit()]
            mas = [int(r[4]) for r in rows if len(r) > 4 and r[4].lstrip("-").isdigit()]
            pts = []
            for r in rows:
                if len(r) >= 9 and r[3].isdigit() and r[7].isdigit():
                    vbat = int(r[3]) / 1e6
                    ibat = int(r[4]) / 1e3
                    vbus = int(r[7]) / 1e6
                    ibus = int(r[8]) / 1e6
                    pts.append(vbus * ibus + 2.0 * vbat * ibat)
            pt_avg = round(statistics.mean(pts), 3) if pts else 0.0
            rec["idle_samples"] = {
                "f0_med_mhz": round(statistics.median(f0s), 1) if f0s else 0.0,
                "f6_med_mhz": round(statistics.median(f6s), 1) if f6s else 0.0,
                "ibat_avg_ma": round(statistics.mean(mas), 1) if mas else 0.0,
                "p_tot_avg_w": pt_avg,
            }
            print(
                f"[idle_samp ] f0_med={rec['idle_samples']['f0_med_mhz']:.1f}MHz f6_med={rec['idle_samples']['f6_med_mhz']:.1f}MHz "
                f"ibat_avg={rec['idle_samples']['ibat_avg_ma']:.1f}mA Ptot_avg={pt_avg:.3f}W (samples={len(rows)})"
            )

    if (root / "launch.txt").exists():
        la = parse_launch(root / "launch.txt")
        rec["launch"] = {}
        for pkg, vals in la.items():
            rec["launch"][pkg] = {"runs": vals, "median_ms": round(statistics.median(vals)), "avg_ms": round(statistics.mean(vals), 1)}
            print(f"[launch    ] {pkg}: runs={vals} median={statistics.median(vals):.0f}ms avg={statistics.mean(vals):.1f}ms")

    if (root / "compute.txt").exists():
        ct = (root / "compute.txt").read_text().strip()
        m = re.search(r"(\d+)", ct)
        rec["compute_ms"] = int(m.group(1)) if m else 0
        print(f"[compute   ] {ct}")

    if (root / "handoff.txt").exists():
        rec["handoff"] = (root / "handoff.txt").read_text(encoding="utf-8", errors="replace").strip()
        print("--- handoff ---")
        print(rec["handoff"])
    return rec


if __name__ == "__main__":
    args = sys.argv[1:]
    json_out = None
    if "--json" in args:
        idx = args.index("--json")
        json_out = pathlib.Path(args[idx + 1])
        args = args[:idx] + args[idx + 2:]
    base = pathlib.Path(args[0])
    modes = args[1:] if len(args) > 1 else [p.name[4:] for p in sorted(base.glob("out_*")) if p.is_dir()]
    summary = {}
    for mode in modes:
        d = base / f"out_{mode}"
        if d.exists():
            summary[mode] = summarize(d, mode.upper())
    if json_out is not None:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")
