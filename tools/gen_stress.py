"""A synthetic ~10M-track library for load-testing the player: the real library repeated K times (each copy's artists
and album titles numbered), written with the same schema as libdb.py, streamed so it never holds 10M rows in memory.
usage: py gen_stress.py <out.db> [tracks=10000000]"""
import sqlite3, os, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import libdb
out, want = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 10_000_000
src = sqlite3.connect(os.path.join(HERE, "..", "..", "library", "library.db"))
B_al = src.execute("SELECT id,title,artist,year,section,added,cover,nt,na FROM albums ORDER BY id").fetchall()
B_tr = src.execute("SELECT id,album,pos,disc,no,title,artist,secs,format,lp,nt,na,path FROM tracks").fetchall()
B_ar = src.execute("SELECT id,name,nn,cover,pic,backdrop,years,bio FROM artists ORDER BY id").fetchall()
B_aa = src.execute("SELECT artist,pos,album FROM artist_albums ORDER BY artist,pos").fetchall()
sections = [r[0] for r in src.execute("SELECT name FROM sections ORDER BY id")]
by_album = {}
for t in B_tr: by_album.setdefault(t[1], []).append(t)
for v in by_album.values(): v.sort(key=lambda t: t[2])
K = -(-want // len(B_tr))
print(f"{K} copies of {len(B_al)} albums / {len(B_tr)} tracks")
t0 = time.time()
sfx = lambda k: "" if k == 0 else f" {k}"
# albums: (copy, base) in the Artist order
keys = []
for k in range(K):
    for b in B_al:
        keys.append((b[2] == "Unknown artist", b[8] + (str(k) if k else ""), b[3] or "9999", b[7] + (str(k) if k else ""), k, b[0]))
keys.sort()
n_al = len(keys)
idx = {(c[4], c[5]): i for i, c in enumerate(keys)}
year = lambda c: B_al[c[5]][3] or "9999"
o_title = libdb.ranks(n_al, lambda i: keys[i][3])
o_year = libdb.ranks(n_al, lambda i: (keys[i][2], keys[i][3]))
o_added = libdb.ranks(n_al, lambda i: -(B_al[keys[i][5]][5] + keys[i][4]))
secr = {}
for name, o in (("artist", list(range(n_al))), ("title", o_title), ("year", o_year), ("added", o_added)):
    r = [0] * n_al; cnt = {}
    for i in sorted(range(n_al), key=lambda i: o[i]):
        s = B_al[keys[i][5]][4]; r[i] = cnt.get(s, 0); cnt[s] = r[i] + 1
    secr[name] = r
print(f"  album ranks {time.time() - t0:.0f}s")
if os.path.exists(out): os.remove(out)
db = sqlite3.connect(out)
db.executescript("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-524288;" + libdb.SCHEMA)
start = [0] * n_al
n = 0
for i, c in enumerate(keys):
    start[i] = n; n += len(by_album[c[5]])
def album_rows():
    for i, c in enumerate(keys):
        k, b = c[4], B_al[c[5]]
        tr = by_album[c[5]]
        yield (i, b[1] + (f" [{k}]" if k else ""), b[2] + sfx(k), b[3], b[4], b[5] + k, b[6], c[3], c[1], len(tr), 1 if len({t[3] for t in tr}) > 1 else 0,
               o_title[i], o_year[i], o_added[i], secr["artist"][i], secr["title"][i], secr["year"][i], secr["added"][i])
db.executemany("INSERT INTO albums VALUES(" + ",".join("?" * 18) + ")", album_rows())
db.executemany("INSERT INTO sections VALUES(?,?,?)", [(s, name, sum(1 for c in keys if B_al[c[5]][4] == s)) for s, name in enumerate(sections)])
def track_rows():
    for i, c in enumerate(keys):
        k = c[4]
        for t in by_album[c[5]]:
            yield (start[i] + t[2], i, t[2], t[3], t[4], t[5], t[6] + sfx(k), t[7], t[8], t[9], t[10], t[11] + (str(k) if k else ""), t[12])
db.executemany("INSERT INTO tracks VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)", track_rows())
db.commit()
print(f"  {n} tracks {time.time() - t0:.0f}s")
# artists: each copy's artists, A-Z
aa = {}
for a, p, al in B_aa: aa.setdefault(a, []).append(al)
arts = sorted(((b[2] + (str(k) if k else ""), k, b[0]) for k in range(K) for b in B_ar))
def artist_rows():
    for i, (nn, k, b) in enumerate(arts):
        x = B_ar[b]
        als = [idx[(k, a)] for a in aa.get(b, [])]
        nt = sum(len(by_album[a]) for a in aa.get(b, []))
        secs = int(sum(t[7] for a in aa.get(b, []) for t in by_album[a]))
        yield (i, x[1] + sfx(k), nn, len(als), nt, secs, x[3], x[4] if k == 0 else 0, x[5] if k == 0 else 0, x[6], x[7])
db.executemany("INSERT INTO artists VALUES(?,?,?,?,?,?,?,?,?,?,?)", artist_rows())
def aa_rows():
    for i, (nn, k, b) in enumerate(arts):
        for p, a in enumerate(aa.get(b, [])): yield (i, p, idx[(k, a)])
db.executemany("INSERT INTO artist_albums VALUES(?,?,?)", aa_rows())
def at_rows():
    for i, (nn, k, b) in enumerate(arts):
        ts = sorted(((t[10], start[idx[(k, a)]] + t[2]) for a in aa.get(b, []) for t in by_album[a]))
        for p, (_, tid) in enumerate(ts): yield (i, p, tid)
db.executemany("INSERT INTO artist_tracks VALUES(?,?,?)", at_rows())
db.executemany("INSERT INTO meta VALUES(?,?)", [("size", str(141416283454 * K)), ("version", "1")])
db.commit()
print(f"  {len(arts)} artists {time.time() - t0:.0f}s")
db.executescript(libdb.INDEXES)
db.commit()
print(f"  indexes {time.time() - t0:.0f}s")
db.execute("INSERT INTO album_fts(rowid, nt, na) SELECT id, nt, na FROM albums")
db.execute("INSERT INTO artist_fts(rowid, nn) SELECT id, nn FROM artists")
db.commit()
db.execute("INSERT INTO track_fts(rowid, nt, na) SELECT id, nt, na FROM tracks")
db.commit()
print(f"  search index {time.time() - t0:.0f}s")
db.execute("INSERT INTO track_fts(track_fts) VALUES('optimize')")
db.commit()
db.execute("ANALYZE")
db.commit()
db.close()
print(f"done: {os.path.getsize(out) / 1e9:.2f} GB in {time.time() - t0:.0f}s")
