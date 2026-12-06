"""Writes the player's library database (SQLite). Built for libraries up to ~10M tracks: every list the UI shows is
pre-ranked (ids or rank columns follow the display order, all indexed), so the app fetches exactly the rows on screen
by rank with an index lookup; search uses FTS5 trigram indexes (substring match, like the mockup's filter).

Ids are dense and follow the default orders: album id = rank in the Artist order, track id = rank in the Tracks tab's
order (artist, album, number), artist id = rank A-Z.  Inputs must already be in those orders."""
import sqlite3, os, time

SCHEMA = """
PRAGMA page_size=8192;
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE sections(id INTEGER PRIMARY KEY, name TEXT, n_albums INTEGER);
CREATE TABLE albums(id INTEGER PRIMARY KEY, title TEXT, artist TEXT, year TEXT, section INTEGER, added INTEGER, cover INTEGER,
  nt TEXT, na TEXT, n_tracks INTEGER, multi_disc INTEGER,
  o_title INTEGER, o_year INTEGER, o_added INTEGER,          -- rank in the other orders (the Artist order is the id)
  s_artist INTEGER, s_title INTEGER, s_year INTEGER, s_added INTEGER);  -- rank within the album's section (Folders)
CREATE TABLE tracks(id INTEGER PRIMARY KEY, album INTEGER, pos INTEGER, disc INTEGER, no INTEGER, title TEXT, artist TEXT,
  secs REAL, format TEXT, lp TEXT, nt TEXT, na TEXT, path TEXT); -- path: relative to meta 'root'
CREATE TABLE artists(id INTEGER PRIMARY KEY, name TEXT, nn TEXT, n_albums INTEGER, n_tracks INTEGER, secs INTEGER,
  cover INTEGER, pic INTEGER, backdrop INTEGER, years TEXT, bio TEXT);
CREATE TABLE artist_albums(artist INTEGER, pos INTEGER, album INTEGER, PRIMARY KEY(artist, pos)) WITHOUT ROWID;
CREATE TABLE artist_tracks(artist INTEGER, pos INTEGER, track INTEGER, PRIMARY KEY(artist, pos)) WITHOUT ROWID;
CREATE TABLE lyrics(track INTEGER, t REAL, text TEXT);
CREATE TABLE user_tracks(track INTEGER PRIMARY KEY, loved INTEGER DEFAULT 0, rating INTEGER DEFAULT 0);
-- the library's real folder tree (folder 0 is the library's root); children and files ranked by name
CREATE TABLE folders(id INTEGER PRIMARY KEY, parent INTEGER, name TEXT, n_folders INTEGER, n_tracks INTEGER, n_all INTEGER,
  album INTEGER, cover_album INTEGER);
CREATE TABLE folder_children(parent INTEGER, pos INTEGER, child INTEGER, PRIMARY KEY(parent, pos)) WITHOUT ROWID;
CREATE TABLE folder_tracks(folder INTEGER, pos INTEGER, track INTEGER, name TEXT, PRIMARY KEY(folder, pos)) WITHOUT ROWID;
CREATE VIRTUAL TABLE album_fts USING fts5(nt, na, content='', tokenize='trigram');
CREATE VIRTUAL TABLE track_fts USING fts5(nt, na, content='', tokenize='trigram');
CREATE VIRTUAL TABLE artist_fts USING fts5(nn, content='', tokenize='trigram');
"""
INDEXES = """
CREATE INDEX albums_title ON albums(o_title);
CREATE INDEX albums_year ON albums(o_year);
CREATE INDEX albums_added ON albums(o_added);
CREATE INDEX albums_s_artist ON albums(section, s_artist);
CREATE INDEX albums_s_title ON albums(section, s_title);
CREATE INDEX albums_s_year ON albums(section, s_year);
CREATE INDEX albums_s_added ON albums(section, s_added);
CREATE INDEX tracks_album ON tracks(album, pos);
CREATE INDEX artist_albums_album ON artist_albums(album);
CREATE INDEX lyrics_track ON lyrics(track);
CREATE INDEX folder_children_child ON folder_children(child);
"""

def ranks(n, key):
    """rank[i] of item i when sorted by key."""
    order = sorted(range(n), key=key)
    r = [0] * n
    for k, i in enumerate(order): r[i] = k
    return r

def folder_tree(root_name, track_paths, album_folders, album_has_cover):
    """The folder tree from tracks' relative paths: [(id, parent, name, n_folders, n_tracks, n_all, album, cover_album)],
    children [(parent, pos, child)] and files [(folder, pos, track, file name)], names sorted case-insensitively.
    album_folders: {relative folder: album id}; a folder that holds an album (or a Disc folder inside one) shows its cover,
    any other folder the cover of the first album below it."""
    import os
    ids = {"": 0}
    names, parent = [root_name], [-1]
    kids, files = [[]], [[]]
    def folder(rel):
        if rel in ids: return ids[rel]
        p = folder(os.path.dirname(rel))
        i = len(names); ids[rel] = i
        names.append(os.path.basename(rel)); parent.append(p); kids.append([]); files.append([])
        kids[p].append(i)
        return i
    for t, rel in enumerate(track_paths):
        files[folder(os.path.dirname(rel))].append((os.path.basename(rel), t))
    own = [-1] * len(names)
    for rel, a in album_folders.items():
        if rel in ids: own[ids[rel]] = a
    key = lambda i: names[i].casefold()
    for k in kids: k.sort(key=key)
    for f in files: f.sort(key=lambda x: x[0].casefold())
    n_all, cover, album = [0] * len(names), [-1] * len(names), [-1] * len(names)
    def walk(i, inherited):
        a = own[i] if own[i] >= 0 else inherited
        album[i] = a
        total, cov = len(files[i]), (a if a >= 0 and album_has_cover(a) else -1)
        for c in kids[i]:
            walk(c, a)
            total += n_all[c]
            if cov < 0 and cover[c] >= 0: cov = cover[c]
        n_all[i], cover[i] = total, cov
    import sys
    sys.setrecursionlimit(100000)
    walk(0, -1)
    rows = [(i, parent[i], names[i], len(kids[i]), len(files[i]), n_all[i], own[i], cover[i]) for i in range(len(names))]
    children = [(p, k, c) for p in range(len(names)) for k, c in enumerate(kids[p])]
    trk = [(f, k, t, n) for f in range(len(names)) for k, (n, t) in enumerate(files[f])]
    return rows, children, trk

def write(path, sections, albums, tracks, artists, lyrics, size, log=print, folders=None, root=""):
    """sections: [name]; albums: dicts title artist year section(index) added cover nt na tracks(list of track ids,
    album order); tracks: dicts album disc no title artist secs format lp nt na; artists: dicts name nn albums(list,
    by year) tracks(list, recently played then A-Z) secs cover pic backdrop years bio; lyrics: {track: [(t, text)]}."""
    t0 = time.time()
    if os.path.exists(path): os.remove(path)
    db = sqlite3.connect(path)
    db.executescript("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-262144;" + SCHEMA)
    na = len(albums)
    year = lambda a: a["year"] or "9999"
    o_title = ranks(na, lambda i: albums[i]["nt"])
    o_year = ranks(na, lambda i: (year(albums[i]), albums[i]["nt"]))
    o_added = ranks(na, lambda i: -albums[i]["added"])
    secr = {}
    for name, o in (("artist", list(range(na))), ("title", o_title), ("year", o_year), ("added", o_added)):
        by = sorted(range(na), key=lambda i: o[i])
        cnt = {}
        r = [0] * na
        for i in by:
            s = albums[i]["section"]; r[i] = cnt.get(s, 0); cnt[s] = r[i] + 1
        secr[name] = r
    log(f"  ranks {time.time() - t0:.0f}s")
    db.executemany("INSERT INTO sections VALUES(?,?,?)", [(k, n, sum(1 for a in albums if a["section"] == k)) for k, n in enumerate(sections)])
    def album_rows():
        for i, a in enumerate(albums):
            discs = {tracks[t]["disc"] for t in a["tracks"]}
            yield (i, a["title"], a["artist"], a["year"], a["section"], a["added"], a["cover"], a["nt"], a["na"], len(a["tracks"]), 1 if len(discs) > 1 else 0,
                   o_title[i], o_year[i], o_added[i], secr["artist"][i], secr["title"][i], secr["year"][i], secr["added"][i])
    db.executemany("INSERT INTO albums VALUES(" + ",".join("?" * 18) + ")", album_rows())
    pos = {}
    for a in albums:
        for k, t in enumerate(a["tracks"]): pos[t] = k
    db.executemany("INSERT INTO tracks VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
                   ((i, t["album"], pos.get(i, 0), t["disc"], t["no"], t["title"], t["artist"], t["secs"], t["format"], t["lp"], t["nt"], t["na"], t.get("path", "")) for i, t in enumerate(tracks)))
    log(f"  albums + tracks {time.time() - t0:.0f}s")
    db.executemany("INSERT INTO artists VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                   ((i, x["name"], x["nn"], len(x["albums"]), len(x["tracks"]), x["secs"], x["cover"], x["pic"], x["backdrop"], x["years"], x["bio"]) for i, x in enumerate(artists)))
    db.executemany("INSERT INTO artist_albums VALUES(?,?,?)", ((i, k, a) for i, x in enumerate(artists) for k, a in enumerate(x["albums"])))
    db.executemany("INSERT INTO artist_tracks VALUES(?,?,?)", ((i, k, t) for i, x in enumerate(artists) for k, t in enumerate(x["tracks"])))
    db.executemany("INSERT INTO lyrics VALUES(?,?,?)", ((t, s, x) for t, lines in lyrics.items() for s, x in lines))
    db.executemany("INSERT INTO meta VALUES(?,?)", [("size", str(size)), ("version", "1"), ("root", root)])
    if folders:
        rows, children, trk = folders
        db.executemany("INSERT INTO folders VALUES(?,?,?,?,?,?,?,?)", rows)
        db.executemany("INSERT INTO folder_children VALUES(?,?,?)", children)
        db.executemany("INSERT INTO folder_tracks VALUES(?,?,?,?)", trk)
        log(f"  folders: {len(rows)} folders {time.time() - t0:.0f}s")
    log(f"  artists {time.time() - t0:.0f}s")
    db.executescript(INDEXES)
    log(f"  indexes {time.time() - t0:.0f}s")
    db.execute("INSERT INTO album_fts(rowid, nt, na) SELECT id, nt, na FROM albums")
    db.execute("INSERT INTO track_fts(rowid, nt, na) SELECT id, nt, na FROM tracks")
    db.execute("INSERT INTO artist_fts(rowid, nn) SELECT id, nn FROM artists")
    db.execute("INSERT INTO album_fts(album_fts) VALUES('optimize')")
    db.execute("INSERT INTO track_fts(track_fts) VALUES('optimize')")
    log(f"  search index {time.time() - t0:.0f}s")
    db.commit()
    db.execute("ANALYZE")
    db.commit()
    db.close()
    log(f"  {path}: {os.path.getsize(path) / 1e6:.1f} MB in {time.time() - t0:.0f}s")
