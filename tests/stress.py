#!/usr/bin/env python3
"""Stress test imitating production: ~150 fMP4 recorders writing through the mount
while the destination disk is slow and players read.

Runs as root on Linux (needs FUSE, loop devices and cgroup v2 `io` for the slow disk).

    python3 tests/stress.py --bin target/release/spillway --label branch
    python3 tests/stress.py --bin /work/main/target/release/spillway --label main

Phases: baseline (disk normal) -> slow (cgroup io.max throttles the destination
loop devices; the page cache is dropped so lookups/listings/reads really hit
the disk) -> recovery. Reports p50/p99/max latency per operation and phase,
FUSE threads stuck in D, pending FUSE requests, tmpfs growth, and then checks
every byte written against what reached the disks.
"""
import argparse
import hashlib
import json
import multiprocessing as mp
import os
import random
import shutil
import signal
import struct
import subprocess
import threading
import time
import urllib.request

LAB = "/root/st"
MNT = f"{LAB}/videos"
SPOOL = f"{LAB}/ram"
API = "http://127.0.0.1:7170"
FIX = "/root/spw/fixtures/frag.mp4"
CG = "/sys/fs/cgroup/spillst"
OLD_DAY = "2026-11-27"
NEW_DAY = "2026-11-29"


def sh(cmd, check=True):
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True)
    if check and r.returncode != 0:
        raise RuntimeError(f"{cmd}: {r.stderr.strip()}")
    return r.stdout.strip()


def api(path, method="GET", body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(API + path, data=data, method=method)
    if data is not None:
        req.add_header("content-type", "application/json")
    with urllib.request.urlopen(req, timeout=10) as r:
        t = r.read()
        try:
            return json.loads(t)
        except ValueError:
            return t.decode()


CONFIG = """
[mount]
path = "{mnt}"
threads = 16

[ram]
spool_dir = "{spool}"
thief_max_gb = {thief}
thief_resume_pct = 70.0
hard_limit_pct = 120.0
settle_secs = 2.0

[mover]
fail_streak = 3
avoid_secs = 10.0
shutdown_flush_secs = 60.0

[web]
listen = "127.0.0.1:7170"

[hooks.moved]
outbox_dir = "{lab}/outbox"

[cluster]
token = "st-token"

[[destination]]
id = "d1"
path = "{lab}/d1"
expect_mount = true

[[destination]]
id = "d2"
path = "{lab}/d2"
expect_mount = true
"""

# ------------------------------------------------------------------ data

FIXDATA = None


def fixture():
    global FIXDATA
    if FIXDATA is None:
        FIXDATA = open(FIX, "rb").read()
    return FIXDATA


POOL = None


def pool():
    global POOL
    if POOL is None:
        POOL = random.Random(1234).randbytes(8 << 20)
    return POOL


def seg_parts(seed, nparts, part_bytes):
    """Yields the chunks of one segment: init (ftyp+moov) then moof+mdat parts."""
    fx = fixture()
    p = pool()
    yield fx[:3699]
    rnd = random.Random(seed)
    for _ in range(nparts):
        n = max(1024, int(part_bytes * rnd.uniform(0.7, 1.3)))
        off = rnd.randrange(0, len(p) - n)
        yield fx[3699:4463] + struct.pack(">I4s", 8 + n, b"mdat") + p[off:off + n]


# ------------------------------------------------------------------ writers / readers

def writer_proc(idx, cams, t_end, bitrates, out_path, result_q):
    lat = {"open": [], "write": [], "close": []}
    files, errs = [], []
    lock = threading.Lock()

    def cam_thread(cam, mbps):
        rnd = random.Random(hash(cam) & 0xFFFFFFFF)
        n = 0
        part_s = 0.2
        part_bytes = int(mbps * 1e6 / 8 * part_s)
        while time.time() < t_end:
            n += 1
            seg_s = rnd.choice([1.0, 1.5, 2.0])
            nparts = int(seg_s / part_s)
            name = f"{cam}/{NEW_DAY}/{time.strftime('%H-%M-%S')}-{n:06d}.mp4"
            path = f"{MNT}/{name}"
            seed = rnd.getrandbits(48)
            h = hashlib.sha256()
            size = 0
            try:
                os.makedirs(os.path.dirname(path), exist_ok=True)
                t0 = time.perf_counter()
                fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
                with lock:
                    lat["open"].append((time.time(), time.perf_counter() - t0))
                try:
                    nxt = time.time()
                    for chunk in seg_parts(seed, nparts, part_bytes):
                        t0 = time.perf_counter()
                        mv = memoryview(chunk)
                        while mv:
                            w = os.write(fd, mv)
                            mv = mv[w:]
                        with lock:
                            lat["write"].append((time.time(), time.perf_counter() - t0))
                        h.update(chunk)
                        size += len(chunk)
                        nxt += part_s
                        d = nxt - time.time()
                        if d > 0:
                            time.sleep(d)
                finally:
                    t0 = time.perf_counter()
                    os.close(fd)
                    with lock:
                        lat["close"].append((time.time(), time.perf_counter() - t0))
                with lock:
                    files.append((name, h.hexdigest(), size))
            except OSError as e:
                with lock:
                    errs.append((time.time(), name, str(e)))
                time.sleep(0.2)

    ths = [threading.Thread(target=cam_thread, args=(c, b)) for c, b in zip(cams, bitrates)]
    for t in ths:
        t.start()
    for t in ths:
        t.join()
    json.dump({"lat": lat, "files": files, "errs": errs}, open(out_path, "w"))
    result_q.put(idx)


def reader_proc(idx, cams, t_end, out_path, result_q):
    lat = {"ls": [], "lookup": [], "ropen": [], "rread_old": [], "rread_live": []}
    errs = []
    rnd = random.Random(900 + idx)
    while time.time() < t_end:
        cam = rnd.choice(cams)
        try:
            t0 = time.perf_counter()
            ents = os.listdir(f"{MNT}/{cam}/{OLD_DAY}")
            lat["ls"].append((time.time(), time.perf_counter() - t0))
            op = rnd.random()
            if op < 0.35 and ents:  # playback of a recorded file
                nm = rnd.choice(ents)
                t0 = time.perf_counter()
                fd = os.open(f"{MNT}/{cam}/{OLD_DAY}/{nm}", os.O_RDONLY)
                lat["ropen"].append((time.time(), time.perf_counter() - t0))
                try:
                    t0 = time.perf_counter()
                    os.read(fd, 65536)
                    lat["rread_old"].append((time.time(), time.perf_counter() - t0))
                    if rnd.random() < 0.3:  # the rest of the file
                        while os.read(fd, 1 << 20):
                            pass
                finally:
                    os.close(fd)
            elif op < 0.65:  # negative lookups (new names, nothing there)
                t0 = time.perf_counter()
                try:
                    os.stat(f"{MNT}/{cam}/{OLD_DAY}/nope-{rnd.getrandbits(32)}.mp4")
                except FileNotFoundError:
                    pass
                lat["lookup"].append((time.time(), time.perf_counter() - t0))
            else:  # the segment being written right now
                t0 = time.perf_counter()
                new = sorted(os.listdir(f"{MNT}/{cam}/{NEW_DAY}"))
                lat["ls"].append((time.time(), time.perf_counter() - t0))
                if new:
                    t0 = time.perf_counter()
                    fd = os.open(f"{MNT}/{cam}/{NEW_DAY}/{new[-1]}", os.O_RDONLY)
                    lat["ropen"].append((time.time(), time.perf_counter() - t0))
                    try:
                        t0 = time.perf_counter()
                        os.read(fd, 1 << 20)
                        lat["rread_live"].append((time.time(), time.perf_counter() - t0))
                    finally:
                        os.close(fd)
        except FileNotFoundError:
            pass
        except OSError as e:
            errs.append((time.time(), cam, str(e)))
        time.sleep(rnd.uniform(0.0, 0.05))
    json.dump({"lat": lat, "errs": errs}, open(out_path, "w"))
    result_q.put(idx)


# ------------------------------------------------------------------ lab

def mount_dests(size_mb):
    for d in ("d1", "d2"):
        p = f"{LAB}/{d}"
        os.makedirs(p, exist_ok=True)
        if sh(f"mountpoint -q {p} && echo y || echo n") == "n":
            img = f"{LAB}/{d}.img"
            if not os.path.exists(img):
                sh(f"truncate -s {size_mb}M {img} && mkfs.ext4 -q -F {img}")
            sh(f"mount -o loop {img} {p}")


def loop_devs():
    out = []
    for d in ("d1", "d2"):
        dev = sh(f"findmnt -n -o SOURCE {LAB}/{d}")
        out.append(sh(f"cat /sys/class/block/{os.path.basename(dev)}/dev"))
    return out


def wipe():
    for d in ("d1", "d2"):
        for e in os.listdir(f"{LAB}/{d}"):
            if e != "lost+found":
                p = f"{LAB}/{d}/{e}"
                shutil.rmtree(p) if os.path.isdir(p) else os.remove(p)
    shutil.rmtree(f"{LAB}/outbox", ignore_errors=True)


def prepopulate(cams, per_cam, size):
    """Old recordings straight on the disks (what playback reads)."""
    p = pool()
    n = 0
    for i, cam in enumerate(cams):
        d = f"{LAB}/{'d1' if i % 2 == 0 else 'd2'}/{cam}/{OLD_DAY}"
        os.makedirs(d, exist_ok=True)
        for k in range(per_cam):
            off = random.randrange(0, len(p) - size)
            with open(f"{d}/10-{k:02d}-00-{k:06d}.mp4", "wb") as f:
                f.write(fixture()[:3699])
                f.write(fixture()[3699:4463])
                f.write(struct.pack(">I4s", 8 + size, b"mdat") + p[off:off + size])
            n += 1
    return n


master = None


def start_master(binp, thief, env=None):
    global master
    os.makedirs(SPOOL, exist_ok=True)
    os.makedirs(MNT, exist_ok=True)
    open(f"{LAB}/st.toml", "w").write(CONFIG.format(mnt=MNT, spool=SPOOL, lab=LAB, thief=thief))
    log = open(f"{LAB}/master.log", "ab")
    master = subprocess.Popen([binp, "master", "-c", f"{LAB}/st.toml"], stdout=log, stderr=log, start_new_session=True,
                              env={**os.environ, **(env or {})})
    t0 = time.time()
    while time.time() - t0 < 20:
        try:
            if sh(f"mountpoint -q {MNT} && echo y || echo n") == "y" and api("/healthz") == "ok":
                break
        except Exception:  # noqa: BLE001
            pass
        time.sleep(0.2)
    else:
        raise RuntimeError("master did not come up")
    # into the throttle cgroup (so its disk I/O is what io.max limits)
    os.makedirs(CG, exist_ok=True)
    open(f"{CG}/cgroup.procs", "w").write(str(master.pid))


def stop_master(sig=signal.SIGINT, timeout=90):
    global master
    if master and master.poll() is None:
        master.send_signal(sig)
        try:
            master.wait(timeout)
        except subprocess.TimeoutExpired:
            master.kill()
            master.wait()
    master = None
    sh(f"umount -l {MNT}", check=False)


def kill_all():
    sh("pkill -INT -f 'spillway master'", check=False)
    for _ in range(100):
        if sh("pgrep -f 'spillway master' || true") == "":
            break
        time.sleep(0.3)
    sh("pkill -9 -f 'spillway master'", check=False)
    time.sleep(0.3)
    sh(f"umount -l {MNT}", check=False)
    sh(f"umount -l {SPOOL}", check=False)


def throttle(devs, on, riops=2, wiops=2):
    for mm in devs:
        if on:
            line = f"{mm} riops={riops} wiops={wiops}"
        else:
            line = f"{mm} riops=max wiops=max rbps=max wbps=max"
        open(f"{CG}/io.max", "w").write(line)


# ------------------------------------------------------------------ sampling

def sampler(stop, out, pid_fn):
    conn = os.minor(os.stat(MNT).st_dev)
    while not stop.is_set():
        s = {"t": time.time()}
        try:
            s["waiting"] = int(open(f"/sys/fs/fuse/connections/{conn}/waiting").read())
        except Exception:  # noqa: BLE001
            s["waiting"] = -1
        pid = pid_fn()
        d = tot = 0
        dn = []
        try:
            for t in os.listdir(f"/proc/{pid}/task"):
                try:
                    st = open(f"/proc/{pid}/task/{t}/stat").read()
                    comm = st[st.index("(") + 1:st.rindex(")")]
                    state = st[st.rindex(")") + 2]
                    tot += 1
                    if state == "D":
                        d += 1
                        dn.append(comm)
                except OSError:
                    pass
            s["rss"] = int([l for l in open(f"/proc/{pid}/status") if l.startswith("VmRSS")][0].split()[1]) // 1024
        except OSError:
            pass
        s["D"], s["threads"], s["Dnames"] = d, tot, dn
        try:
            s["spool_mb"] = shutil.disk_usage(SPOOL).used // (1 << 20)
        except OSError:
            s["spool_mb"] = -1
        try:
            o = api("/api/overview")
            s["ram_files"] = o["ram"]["files"]
            s["moved"] = o["totals"]["moved_files"]
        except Exception:  # noqa: BLE001
            pass
        out.append(s)
        time.sleep(0.5)


# ------------------------------------------------------------------ stats

def pct(v, p):
    if not v:
        return float("nan")
    v = sorted(v)
    return v[min(len(v) - 1, int(len(v) * p))]


def summarize(lat_all, phases):
    rows = []
    for op, vals in lat_all.items():
        for name, a, b in phases:
            v = [d for (t, d) in vals if a <= t < b]
            if v:
                rows.append((op, name, len(v), pct(v, .5) * 1000, pct(v, .99) * 1000, max(v) * 1000))
    return rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--label", default="run")
    ap.add_argument("--writers", type=int, default=150)
    ap.add_argument("--readers", type=int, default=16)
    ap.add_argument("--base", type=float, default=15)
    ap.add_argument("--slow", type=float, default=30)
    ap.add_argument("--recover", type=float, default=15)
    ap.add_argument("--riops", type=int, default=2)
    ap.add_argument("--wiops", type=int, default=2)
    ap.add_argument("--thief", type=float, default=6.0)
    ap.add_argument("--min-mbps", type=float, default=2)
    ap.add_argument("--max-mbps", type=float, default=6)
    ap.add_argument("--procs", type=int, default=6)
    ap.add_argument("--disk-mb", type=int, default=12000)
    ap.add_argument("--prepop", type=int, default=24)
    ap.add_argument("--no-verify", action="store_true")
    ap.add_argument("--crash", action="store_true", help="kill -9 the master with files still in RAM, restart, check nothing was lost")
    a = ap.parse_args()

    kill_all()
    os.makedirs(LAB, exist_ok=True)
    mount_dests(a.disk_mb)
    wipe()
    shutil.rmtree(f"{LAB}/res", ignore_errors=True)
    os.makedirs(f"{LAB}/res")
    sh("mkdir -p /sys/fs/cgroup/spillst; echo +io > /sys/fs/cgroup/cgroup.subtree_control", check=False)
    devs = loop_devs()
    throttle(devs, False)

    rnd = random.Random(7)
    cams = ["%08x-%04x-4%03x-8%03x-%012x" % (rnd.getrandbits(32), rnd.getrandbits(16), rnd.getrandbits(12), rnd.getrandbits(12), rnd.getrandbits(48)) for _ in range(a.writers)]
    n_old = prepopulate(cams, a.prepop, 300_000)
    sh("sync")
    print(f"[{a.label}] prepopulated {n_old} old files", flush=True)

    start_master(a.bin, a.thief)
    sh("sync; echo 3 > /proc/sys/vm/drop_caches")

    total = a.base + a.slow + a.recover
    t_start = time.time() + 2
    t_end = t_start + total
    bitr = [rnd.uniform(a.min_mbps, a.max_mbps) for _ in cams]
    q = mp.Queue()
    procs = []
    k = a.procs
    for i in range(k):
        procs.append(mp.Process(target=writer_proc, args=(i, cams[i::k], t_end, bitr[i::k], f"{LAB}/res/w{i}.json", q)))
    for i in range(a.readers):
        procs.append(mp.Process(target=reader_proc, args=(i, cams, t_end, f"{LAB}/res/r{i}.json", q)))
    for p in procs:
        p.start()
    samples = []
    stop = threading.Event()
    th = threading.Thread(target=sampler, args=(stop, samples, lambda: master.pid if master else 0))
    th.start()

    time.sleep(max(0, t_start - time.time()))
    time.sleep(a.base)
    t_slow0 = time.time()
    throttle(devs, True, riops=a.riops, wiops=a.wiops)
    cold_stop = threading.Event()

    def cold():  # keep dentries/inodes/page cache cold so lookups, listings and reads hit the disk
        while not cold_stop.is_set():
            sh("echo 3 > /proc/sys/vm/drop_caches", check=False)
            time.sleep(0.5)

    ct = threading.Thread(target=cold)
    ct.start()
    time.sleep(a.slow)
    t_slow1 = time.time()
    cold_stop.set()
    ct.join()
    if not a.crash:
        throttle(devs, False)
    for p in procs:
        p.join()
    t_run_end = time.time()
    crash_info = ""
    if a.crash:
        pend = api("/api/overview")["ram"]["files"]  # still throttled: the backlog is in RAM
        stop_master(signal.SIGKILL)
        throttle(devs, False)
        crash_info = f"kill -9 with {pend} files in RAM; "
        start_master(a.bin, a.thief)
        crash_info += f"after restart {api('/api/overview')['ram']['files']} recovered; "

    drain0 = time.time()
    ok_drain = False
    while time.time() - drain0 < 240:
        try:
            if api("/api/overview")["ram"]["files"] == 0:
                ok_drain = True
                break
        except Exception:  # noqa: BLE001
            pass
        time.sleep(1)
    drain_s = time.time() - drain0
    stop.set()
    th.join()
    ov = api("/api/overview")
    sh("sync")

    lat_w, files, werrs, rerrs = {}, [], [], []
    for fn in sorted(os.listdir(f"{LAB}/res")):
        d = json.load(open(f"{LAB}/res/{fn}"))
        for op, v in d["lat"].items():
            lat_w.setdefault(op, []).extend(v)
        files.extend(d.get("files", []))
        (werrs if fn.startswith("w") else rerrs).extend(d["errs"])
    phases = [("base", t_start, t_slow0), ("slow", t_slow0, t_slow1), ("recover", t_slow1, t_run_end + 1)]
    rows = summarize(lat_w, phases)
    print(f"\n=== {a.label}: latency (ms) ===")
    print(f"{'op':<11}{'phase':<9}{'n':>8}{'p50':>9}{'p99':>10}{'max':>10}")
    for op in ("open", "write", "close", "ls", "lookup", "ropen", "rread_old", "rread_live"):
        for r in rows:
            if r[0] == op:
                print(f"{r[0]:<11}{r[1]:<9}{r[2]:>8}{r[3]:>9.1f}{r[4]:>10.1f}{r[5]:>10.1f}")

    def ph(s):
        for name, x, y in phases:
            if x <= s["t"] < y:
                return name
        return "drain"

    print(f"\n=== {a.label}: FUSE / RAM samples ===")
    for name in ("base", "slow", "recover", "drain"):
        ss = [s for s in samples if ph(s) == name]
        if not ss:
            continue
        print(f"{name:<8} waiting(max)={max(s['waiting'] for s in ss):>4} Dthreads(max)={max(s['D'] for s in ss):>3} "
              f"threads(max)={max(s['threads'] for s in ss):>4} spool_mb(max)={max(s['spool_mb'] for s in ss):>5} "
              f"rss_mb(max)={max(s.get('rss', 0) for s in ss):>5} ram_files(max)={max(s.get('ram_files', 0) for s in ss)}")
    dn = {}
    for s in samples:
        for n in s["Dnames"]:
            dn[n] = dn.get(n, 0) + 1
    print("D thread names (samples):", dict(sorted(dn.items(), key=lambda kv: -kv[1])[:6]))
    print(f"write errors: {len(werrs)} {werrs[:3]}")
    print(f"read errors: {len(rerrs)} {rerrs[:3]}")
    print(f"drained={ok_drain} in {drain_s:.1f}s {crash_info}")

    lost = corrupt = ok = 0
    bad = []
    if not a.no_verify:
        for name, hx, size in files:
            raw = next((f"{LAB}/{d}/{name}" for d in ("d1", "d2") if os.path.exists(f"{LAB}/{d}/{name}")), None)
            if raw is None:
                lost += 1
                bad.append(("lost", name))
                continue
            h = hashlib.sha256()
            with open(raw, "rb") as f:
                for blk in iter(lambda: f.read(1 << 20), b""):
                    h.update(blk)
            if h.hexdigest() != hx:
                corrupt += 1
                bad.append(("corrupt", name))
            else:
                ok += 1
    print(f"\n=== {a.label}: integrity ===")
    print(f"closed files: {len(files)} ok={ok} lost={lost} corrupt={corrupt}   (failed open/write: {len(werrs)})")
    print(f"bytes written: {sum(s for _, _, s in files) / 1e9:.2f} GB; moved_files={ov['totals']['moved_files']}")
    print("overview totals:", json.dumps({k: v for k, v in ov["totals"].items() if isinstance(v, (int, float)) and v}))
    for b in bad[:5]:
        print("  ", b)
    json.dump({"label": a.label, "rows": rows, "samples": samples, "werrs": werrs[:50], "bad": bad[:50]}, open(f"{LAB}/result-{a.label}.json", "w"))
    stop_master()
    throttle(devs, False)


if __name__ == "__main__":
    main()
