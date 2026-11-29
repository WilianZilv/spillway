#!/usr/bin/env python3
"""Mutating operations (copy-up, truncate, unlink, rename, mkdir, rmdir, create) on
files that live on a slow destination: they must finish with the right result,
and a recorder writing to RAM in the meantime must not notice.

    python3 tests/slowops.py --bin target/release/spillway

Reuses the lab and the cgroup throttle from stress.py (runs as root).
"""
import argparse
import hashlib
import os
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import stress as st  # noqa: E402


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--riops", type=int, default=2)
    a = ap.parse_args()

    st.kill_all()
    os.makedirs(st.LAB, exist_ok=True)
    st.mount_dests(2000)
    st.wipe()
    st.sh("mkdir -p /sys/fs/cgroup/spillst; echo +io > /sys/fs/cgroup/cgroup.subtree_control", check=False)
    devs = st.loop_devs()
    st.throttle(devs, False)

    old = f"{st.LAB}/d1/camA/{st.OLD_DAY}"
    os.makedirs(old)
    os.makedirs(f"{st.LAB}/d1/camA/empty-on-disk")
    blob = os.urandom(300_000)
    names = [f"f{i}.mp4" for i in range(6)]
    for n in names:
        open(f"{old}/{n}", "wb").write(blob)
    st.sh("sync")
    cfg = st.CONFIG.replace("threads = 16", "threads = 16\nallow_delete_on_dest = true")
    st.CONFIG = cfg
    st.start_master(a.bin, 6.0)
    M = st.MNT
    rec = f"{M}/camB/{st.NEW_DAY}/live.mp4"
    os.makedirs(os.path.dirname(rec))
    fd = os.open(rec, os.O_WRONLY | os.O_CREAT, 0o644)
    stop = threading.Event()
    lat = []

    def recorder():
        while not stop.is_set():
            t0 = time.perf_counter()
            os.write(fd, os.urandom(64 * 1024))
            os.fsync(fd)
            lat.append(time.perf_counter() - t0)
            time.sleep(0.02)

    rt = threading.Thread(target=recorder)
    rt.start()
    st.sh("sync; echo 3 > /proc/sys/vm/drop_caches")
    st.throttle(devs, True, riops=a.riops, wiops=a.riops)
    cold_stop = threading.Event()

    def cold():
        while not cold_stop.is_set():
            st.sh("echo 3 > /proc/sys/vm/drop_caches", check=False)
            time.sleep(0.3)

    ct = threading.Thread(target=cold)
    ct.start()

    res = {}

    def run(name, fn):
        def w():
            t0 = time.time()
            try:
                fn()
                res[name] = ("ok", time.time() - t0)
            except Exception as e:  # noqa: BLE001
                res[name] = (f"FAIL {e!r}", time.time() - t0)
        t = threading.Thread(target=w)
        t.start()
        return t

    suffix = b"APPENDED" * 1000

    def op_append():
        with open(f"{M}/camA/{st.OLD_DAY}/f0.mp4", "ab") as f:
            f.write(suffix)

    def op_truncate_half():
        os.truncate(f"{M}/camA/{st.OLD_DAY}/f1.mp4", 1000)

    def op_unlink():
        os.unlink(f"{M}/camA/{st.OLD_DAY}/f2.mp4")

    def op_create_in_old_dir():
        with open(f"{M}/camA/{st.OLD_DAY}/new.mp4", "wb") as f:
            f.write(b"new" * 1000)

    def op_rmdir_nonempty():
        try:
            os.rmdir(f"{M}/camA/{st.OLD_DAY}")
        except OSError as e:
            assert e.errno == 39, e  # ENOTEMPTY

    def op_mkdir():
        os.makedirs(f"{M}/camC/{st.OLD_DAY}/sub", exist_ok=True)

    def op_rename_live():
        os.rename(f"{M}/camB/{st.NEW_DAY}/live.mp4", f"{M}/camB/{st.NEW_DAY}/live-renamed.mp4")

    def op_open_read_old():
        with open(f"{M}/camA/{st.OLD_DAY}/f3.mp4", "rb") as f:
            assert f.read() == blob

    def op_stat_missing():
        try:
            os.stat(f"{M}/camA/{st.OLD_DAY}/nonexistent")
        except FileNotFoundError:
            pass

    ops = [("append(copy-up)", op_append), ("truncate", op_truncate_half), ("unlink-on-dest", op_unlink),
           ("create-in-old-dir", op_create_in_old_dir), ("rmdir-nonempty", op_rmdir_nonempty), ("mkdir", op_mkdir),
           ("rename-live", op_rename_live), ("read-old", op_open_read_old), ("stat-missing", op_stat_missing)]
    ts = [run(n, f) for n, f in ops]
    t0 = time.time()
    for t in ts:
        t.join(120)
    hung = [t for t in ts if t.is_alive()]
    time.sleep(1)
    stop.set()
    rt.join()
    cold_stop.set()
    ct.join()
    st.throttle(devs, False)
    os.close(fd)

    print("op results (s):")
    for n, _ in ops:
        print(f"  {n:<20} {res.get(n, ('HUNG', 0))[0]:<8} {res.get(n, ('', 0))[1]:.2f}")
    print(f"recorder: {len(lat)} write+fsync, p50 {sorted(lat)[len(lat) // 2] * 1000:.2f} ms, max {max(lat) * 1000:.1f} ms")

    # wait for everything to land and check the final state on the raw disks
    for _ in range(120):
        if st.api("/api/overview")["ram"]["files"] == 0:
            break
        time.sleep(1)
    time.sleep(1)
    st.sh("sync")
    ok = True

    def check(c, msg):
        nonlocal ok
        print(("PASS " if c else "FAIL ") + msg)
        ok = ok and c

    def find(rel):
        return next((f"{st.LAB}/{d}/{rel}" for d in ("d1", "d2") if os.path.exists(f"{st.LAB}/{d}/{rel}")), None)

    p = find(f"camA/{st.OLD_DAY}/f0.mp4")
    check(p is not None and open(p, "rb").read() == blob + suffix, "append: original + suffix on disk")
    p = find(f"camA/{st.OLD_DAY}/f1.mp4")
    check(p is not None and open(p, "rb").read() == blob[:1000], "truncate: 1000 bytes on disk")
    check(find(f"camA/{st.OLD_DAY}/f2.mp4") is None, "unlink: gone from disks")
    p = find(f"camA/{st.OLD_DAY}/new.mp4")
    check(p is not None and open(p, "rb").read() == b"new" * 1000, "create in old dir: on disk")
    p = find(f"camA/{st.OLD_DAY}/f4.mp4")
    check(p is not None and hashlib.md5(open(p, "rb").read()).digest() == hashlib.md5(blob).digest(), "untouched file intact")
    check(find(f"camB/{st.NEW_DAY}/live-renamed.mp4") is not None and find(f"camB/{st.NEW_DAY}/live.mp4") is None, "rename of the live file landed under the new name")
    check(not hung, f"no operation hung ({len(hung)} hung)")
    check(all(v[0] == "ok" for v in res.values()), "all operations returned the expected result")
    check(max(lat) < 0.5, f"recorder never stalled >500 ms (max {max(lat) * 1000:.1f} ms)")
    st.stop_master()
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
