"""Does rqlited come back by itself when a power cut leaves a checkpoint half written?  rqrepro.py RQLITED MEGABYTES [SEED]"""
import json, os, random, shutil, signal, sqlite3, subprocess, sys, time, urllib.request
binary, size, seed = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]) if len(sys.argv) > 3 else 1
port = random.Random(f"{binary}{size}{seed}").randrange(20000, 30000, 2)
how = os.environ.get('HOW', 'half')  # or none, all: of the changed pages; or nomarker: half, and the marker removed by hand
port += {'half': 0, 'none': 10000, 'all': 12000, 'nomarker': 14000, 'quiet': 16000}[how]
home = f"/tmp/rqrepro-{port}"; shutil.rmtree(home, ignore_errors=True); os.makedirs(home)
data, db = home + "/data", home + "/data/db.sqlite"

def start(log):
    return subprocess.Popen([binary, "-node-id", "1", "-http-addr", f"127.0.0.1:{port}", "-raft-addr", f"127.0.0.1:{port+1}",
        "-raft-snap", "8", "-raft-snap-int", "500ms", data], stdout=open(log, "w"), stderr=subprocess.STDOUT)
def execute(*statements):
    request = urllib.request.Request(f"http://127.0.0.1:{port}/db/execute", json.dumps(statements).encode(), {"Content-Type": "application/json"})
    answer = json.load(urllib.request.urlopen(request, timeout=300))
    assert "error" not in json.dumps(answer), answer
def ready():
    for _ in range(600):
        try: urllib.request.urlopen(f"http://127.0.0.1:{port}/readyz", timeout=2); return
        except Exception: time.sleep(0.1)
    raise SystemExit("never ready")

one = start(home + "/first.log"); ready()
execute("CREATE TABLE t (id INTEGER PRIMARY KEY, words TEXT)", "CREATE INDEX i ON t (words)")
fill = lambda rows: f"INSERT INTO t(words) WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<{rows}) SELECT hex(zeroblob(200))||x FROM n"
for _ in range(max(1, size // 10)): execute(fill(10_000 if size >= 10 else 2_000))
for n in range(12): execute(f"INSERT INTO t(words) VALUES('few {n}')")
marker = data + "/clean_snapshot"
for _ in range(600):  # until a snapshot is done and nothing is left to take into one
    if os.path.exists(marker) and not (os.path.exists(db + "-wal") and os.path.getsize(db + "-wal")): break
    time.sleep(0.1)
else: raise SystemExit("no snapshot")
time.sleep(1)
execute("CREATE TABLE more (id INTEGER PRIMARY KEY, words TEXT)", fill(300), "INSERT INTO more(words) VALUES('x')")  # in the WAL only
one.send_signal(signal.SIGKILL); one.wait()
assert os.path.getsize(db + "-wal") > 0, "the WAL was taken already"
was = os.stat(db); mark = json.load(open(marker)); assert was.st_size == mark["size"], (was.st_size, mark)
# The checkpoint that the next snapshot does writes these pages into the file. The power goes with some of them on the disk,
# those inside the file's old length, and the inode with the new time not.
for end in ("", "-wal"): shutil.copy(db + end, home + "/copy.sqlite" + end)
done = sqlite3.connect(home + "/copy.sqlite"); done.execute("PRAGMA wal_checkpoint(TRUNCATE)"); done.close()
pick, written, changed = random.Random(seed), [], 0
with open(home + "/copy.sqlite", "rb") as new, open(db, "r+b") as old:
    for page in range(was.st_size // 4096):
        new.seek(page * 4096); old.seek(page * 4096); fresh = new.read(4096)
        if fresh != old.read(4096):
            changed += 1
            if how == 'all' or how == 'quiet' and page and pick.random() < 0.5 or how not in ('none', 'quiet') and (page == 0 or pick.random() < 0.5): old.seek(page * 4096); old.write(fresh); written.append(page + 1)
os.utime(db, ns=(was.st_atime_ns, was.st_mtime_ns))
if how == 'nomarker': os.remove(marker)
print(f"{how}: {os.path.basename(binary)}, {was.st_size/1e6:.0f} MB, seed {seed}: {len(written)} of the {changed} changed pages reached the disk", flush=True)
def query(statement, level):
    request = urllib.request.Request(f"http://127.0.0.1:{port}/db/query?level={level}", json.dumps([statement]).encode(), {"Content-Type": "application/json"})
    result = json.load(urllib.request.urlopen(request, timeout=30))
    result = result["results"][0]
    return result.get("error") or result["values"][0][0]
if how == 'quiet':
    truth = max(1, size // 10) * (10_000 if size >= 10 else 2_000) + 12 + 300
    fd = os.open(db, os.O_RDWR); os.fsync(fd); os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED); os.close(fd)
    for n in 1, 2:
        one = start(f"{home}/quiet-{n}.log"); since, before = time.time(), None
        while one.poll() is None and time.time() - since < 40:
            said = {}
            for level in "none", "strong":
                for what in "INDEXED BY i", "NOT INDEXED":
                    try: said[f"{level}, {what}"] = query(f"SELECT count(*) FROM t {what} WHERE words > ''", level)
                    except Exception as e: said[f"{level}, {what}"] = "no answer"
            if said != before: print(f"  start {n}, {time.time()-since:.1f} s, truth {truth}: {said}", flush=True); before = said
            time.sleep(0.1)
        if one.poll() is not None: print(f"  start {n} ended with {one.returncode} after {time.time()-since:.1f} s: " + open(f"{home}/quiet-{n}.log").read().strip().splitlines()[-1][:200], flush=True)
        else: one.kill(); one.wait()
    shutil.rmtree(home); sys.exit()
for n in range(1, 21):
    log = f"{home}/start-{n}.log"; one = start(log); since = time.time()
    while one.poll() is None and time.time() - since < 60:
        try: urllib.request.urlopen(f"http://127.0.0.1:{port}/readyz", timeout=2); break
        except Exception: time.sleep(0.05)
    if one.poll() is None:
        time.sleep(3)
        if one.poll() is None: print(f"  start {n}: up" if time.time() - since < 60 else f"  start {n}: hangs"); one.kill(); one.wait(); break
    last = open(log).read().strip().splitlines()[-1]
    print(f"  start {n}: ended with {one.returncode} after {time.time()-since:.1f} s: {last[last.find(']')+1:][:170]}; marker {'still there' if os.path.exists(marker) else 'removed'}", flush=True)
shutil.rmtree(home)
