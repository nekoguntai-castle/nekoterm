#!/usr/bin/env python3
"""Reference timing: two real tools talk to each other through a byte copier on two ptys.

Usage (inside the fixture container, as the test user):  python3 ref_bench.py PROTO SIZE_MIB
PROTO: zmodem | xmodem | ymodem | trzsz.  Prints one line: PROTO MIB seconds MB/s (hash ok).
The copier is a plain Python loop (a few hundred MB/s), so numbers above that are bounded by it.
"""
import os, pty, select, subprocess, sys, time, hashlib, tempfile, shutil, tty

proto, mib = sys.argv[1], int(sys.argv[2])
work = tempfile.mkdtemp(dir="/home/tester/work")
src = os.path.join(work, "src"); dst = os.path.join(work, "dst")
os.makedirs(src); os.makedirs(dst)
subprocess.run(["head", "-c", str(mib << 20), "/dev/urandom"], stdout=open(os.path.join(src, "f.bin"), "wb"), check=True)

cmds = {
    "zmodem": (["sz", "-q", "--", "f.bin"], ["rz", "-q", "-y"]),
    "xmodem": (["sx", "-q", "-k", "--", "f.bin"], ["rx", "-q", "-c", "f.bin"]),
    "ymodem": (["sb", "-q", "--", "f.bin"], ["rb", "-q", "-y"]),
    "trzsz": (["tsz", "-b", "--", "f.bin"], ["trz", "-b", "-y"]),
}
send, recv = cmds[proto]

def spawn(argv, cwd):
    m, s = pty.openpty()
    tty.setraw(s)
    p = subprocess.Popen(argv, stdin=s, stdout=s, stderr=subprocess.DEVNULL, cwd=cwd, close_fds=True, start_new_session=True)
    os.close(s)
    return p, m

ps, ms = spawn(send, src)
pr, mr = spawn(recv, dst)
t0 = time.time()
moved = 0
alive = {ms: ps, mr: pr}
done_since = None
while True:
    r, _, _ = select.select([ms, mr], [], [], 0.5)
    for fd in r:
        try:
            d = os.read(fd, 1 << 16)
        except OSError:
            d = b""
        if not d:
            continue
        moved += len(d)
        os.write(mr if fd == ms else ms, d)
    if ps.poll() is not None and pr.poll() is not None:
        break
    if time.time() - t0 > 600:
        print("timeout"); break
el = time.time() - t0
out = None
for root, _, files in os.walk(dst):
    for f in files:
        out = os.path.join(root, f)
def sha(p):
    h = hashlib.sha256()
    with open(p, "rb") as fh:
        for b in iter(lambda: fh.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()
ok = out is not None and (proto == "xmodem" or sha(out) == sha(os.path.join(src, "f.bin")))
if proto == "xmodem" and out is not None:
    ok = os.path.getsize(out) >= mib << 20
print("REF %s %d MiB %.2f s %.1f MB/s wire %d bytes ok=%s" % (proto, mib, el, (mib << 20) / el / 1e6, moved, ok))
shutil.rmtree(work, ignore_errors=True)
