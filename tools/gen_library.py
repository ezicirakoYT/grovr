"""Export the library index (tools/data.json, built by index_library.py + artist_info.py from D:\\Flac AUDIO and MusicBee's
cache) into the player's runtime library folder:
  _player_ui/library/library.db          SQLite (see libdb.py)
  _player_ui/library/covers/<n>.jpg       512px album covers (albums.cover holds n, or -1)
  _player_ui/library/artists/<n>.jpg      artist pictures, <n>_bg.jpg backdrops (n = artist id)
Read-only on the music library.  --no-covers skips re-extracting covers that already exist."""
import os, re, json, base64, subprocess, tempfile, unicodedata, sys
from concurrent.futures import ThreadPoolExecutor
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import libdb
LIB = r"D:\Flac AUDIO"
OUT = os.path.normpath(os.path.join(HERE, "..", "..", "library"))
SIZE = 512
d = json.load(open(os.path.join(HERE, "data.json"), encoding="utf-8"))
A, T, LY = d["albums"], d["tracks"], d["lyrics"]
JUNK = re.compile(r"^(<\?>|unknown|)$", re.I)
nz = lambda s: re.sub(r"[^a-z0-9\u3040-\u30ff\u3400-\u9fff]", "", unicodedata.normalize("NFKC", str(s).lower()))
clean = lambda s: str(s).replace("\r", " ").replace("\n", " ").strip()
for a in A:
    if JUNK.match(a["artist"].strip()): a["artist"] = "Unknown artist"
for t in T:
    if JUNK.match((t.get("ar") or "").strip()): t["ar"] = A[t["a"]]["artist"]
AL = [a for a in A if a["tracks"]]          # cover files are numbered by position in this list
os.makedirs(os.path.join(OUT, "covers"), exist_ok=True)
os.makedirs(os.path.join(OUT, "artists"), exist_ok=True)

def full_cover(a):
    """The album's own artwork (cover/folder/front image, else any image, else embedded art) as a SIZE px JPEG;
    falls back to the index's small thumbnail."""
    folder = os.path.join(LIB, a["folder"])
    files = sorted(os.path.relpath(os.path.join(dp, f), folder) for dp, dn, fn in os.walk(folder) for f in fn)
    pic = next((f for f in files if re.match(r"(cover|folder|front)\.(jpe?g|png)$", os.path.basename(f), re.I)), None)
    pic = pic or next((f for f in files if f.lower().endswith((".jpg", ".jpeg", ".png")) and "spectrogram" not in f.lower()), None)
    audio = [os.path.join(folder, f) for f in files if f.lower().endswith((".flac", ".mp3", ".m4a"))]
    src = os.path.join(folder, pic) if pic else next(iter(audio), None)
    if not pic:
        # embedded art read straight from the tags (some pictures ffmpeg won't decode as a video frame)
        import mutagen, io
        for p in audio[:40]:
            try:
                m = mutagen.File(p)
                data = (m.pictures[0].data if getattr(m, "pictures", None) else
                        next((m.tags[k].data for k in (m.tags or {}).keys() if str(k).startswith("APIC")), None) if m is not None and m.tags else None)
            except Exception: data = None
            if data:
                tmp = tempfile.mktemp(suffix=".img"); open(tmp, "wb").write(data); src = tmp; break
    if src:
        out = tempfile.mktemp(suffix=".jpg")
        r = subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", src, "-an", "-frames:v", "1", "-vf",
                            f"scale={SIZE}:{SIZE}:force_original_aspect_ratio=increase:flags=lanczos,crop={SIZE}:{SIZE}", "-q:v", "3", out], capture_output=True)
        if not r.returncode and os.path.exists(out):
            b = open(out, "rb").read(); os.remove(out); return b
    if a.get("cover"): return base64.b64decode(a["cover"].split(",", 1)[1])
    return None

# --no-covers keeps the covers already extracted and only tries the albums still without one
todo = [i for i in range(len(AL)) if "--no-covers" not in sys.argv or not os.path.exists(os.path.join(OUT, "covers", f"{i}.jpg"))]
with ThreadPoolExecutor(10) as ex:
    for i, b in zip(todo, ex.map(lambda i: full_cover(AL[i]), todo)):
        if b: open(os.path.join(OUT, "covers", f"{i}.jpg"), "wb").write(b)
cover_of = {a["id"]: (i if os.path.exists(os.path.join(OUT, "covers", f"{i}.jpg")) else -1) for i, a in enumerate(AL)}

# albums in the Artist order (= their ids): unknown artist last, then artist, year, title
sections = d["sections"]
year = lambda a: a.get("year") or "9999"
albums = sorted(AL, key=lambda a: (a["artist"] == "Unknown artist", nz(a["artist"]), year(a), nz(a["title"])))
aid = {a["id"]: i for i, a in enumerate(albums)}
# tracks in the Tracks tab's order (= their ids): track artist, album title, number
ts = sorted((t for t in T if t["a"] in aid), key=lambda t: (nz(t["ar"]), nz(A[t["a"]]["title"]), t.get("n") or 0))
tid = {t["id"]: i for i, t in enumerate(ts)}
tracks = [dict(album=aid[t["a"]], disc=t.get("d") or 1, no=t.get("n") or 0, title=clean(t["t"]), artist=clean(t["ar"]), secs=float(t.get("l") or 0),
               format=t.get("f") or "", lp=t.get("lp") or "", nt=nz(t["t"]), na=nz(t["ar"]), path=t["p"]) for t in ts]
album_rows = [dict(title=clean(a["title"]), artist=clean(a["artist"]), year=clean(a.get("year") or ""), section=sections.index(a["section"]),
                   added=int(a.get("added") or 0), cover=cover_of[a["id"]], nt=nz(a["title"]), na=nz(a["artist"]),
                   tracks=[tid[k] for k in a["tracks"] if k in tid]) for a in albums]

# artists, exactly as the accepted mockup builds them: shared credits split, one entry per person, only real artists
# (lead credit on some album, or on 2+ albums), A-Z with Various Artists and Unknown artist last
def split_artists(n):
    if n == "MYTH & ROID": return [n]
    return [x for x in (re.sub(r"^Chorus:\s*", "", p, flags=re.I).strip() for p in re.split(r"\s*(?:,|&|/)\s*", n)) if x]
def artist_key(n):
    k = nz(re.sub(r"\s*[(\[][^)\]]*[)\]]", "", n)) or nz(n)
    return "variousartists" if k.startswith("variousartist") else k
m = {}
for i, a in enumerate(album_rows):
    parts = split_artists(a["artist"])
    for n in dict.fromkeys(artist_key(x) for x in parts):
        name = next(x for x in parts if artist_key(x) == n)
        x = m.setdefault(n, dict(name="Various Artists" if n == "variousartists" else name, albums=[], lead=False))
        x["albums"].append(i)
        if artist_key(parts[0]) == n: x["lead"] = True
last = lambda x: 2 if x["name"] == "Unknown artist" else 1 if x["name"] == "Various Artists" else 0
arts = sorted((x for x in m.values() if x["lead"] or len(x["albums"]) > 1), key=lambda x: (last(x), -len(x["albums"]), x["name"].casefold()))
AI = d.get("artistInfo", {})
info_keys = lambda n: [k for k in [nz(n), nz(re.sub(r"\s*[(\[][^)\]]*[)\]]", "", n)), *[nz(mm) for mm in re.findall(r"[(\[]([^)\]]*)[)\]]", n)]] if k]
look = lambda kind, n: next((AI.get(kind, {})[k] for k in info_keys(n) if k in AI.get(kind, {})), None)
for f in os.listdir(os.path.join(OUT, "artists")): os.remove(os.path.join(OUT, "artists", f))  # artists are renumbered
for n, x in enumerate(arts):
    x["albums"].sort(key=lambda i: year(album_rows[i]))
    withc = [i for i in x["albums"] if album_rows[i]["cover"] >= 0]
    x["cover"] = max(withc, key=lambda i: len(album_rows[i]["tracks"])) if withc else -1
    tl = [t for i in x["albums"] for t in album_rows[i]["tracks"]]
    x["secs"] = int(sum(tracks[t]["secs"] for t in tl))
    x["tracks"] = sorted(tl, key=lambda t: (tuple(-ord(c) for c in tracks[t]["lp"]), tracks[t]["nt"]))  # recently played first, then A-Z
    yrs = sorted({int(album_rows[i]["year"]) for i in x["albums"] if album_rows[i]["year"].isdigit()})
    x["years"] = "" if not yrs else str(yrs[0]) if yrs[0] == yrs[-1] else f"{yrs[0]}–{yrs[-1]}"
    x["nn"] = nz(x["name"])
    pic, bdp = look("pics", x["name"]), look("backdrops", x["name"])
    x["bio"] = clean(look("bios", x["name"]) or "")
    x["pic"], x["backdrop"] = (1 if pic else 0), (1 if bdp else 0)
    if pic: open(os.path.join(OUT, "artists", f"{n}.jpg"), "wb").write(base64.b64decode(pic.split(",", 1)[1]))
    if bdp: open(os.path.join(OUT, "artists", f"{n}_bg.jpg"), "wb").write(base64.b64decode(bdp.split(",", 1)[1]))
lyrics = {tid[int(k)]: v for k, v in LY.items() if int(k) in tid}
# the real folder tree: every track's file path, and which folder holds which album
paths = [T[t["id"]]["p"] for t in ts]
album_folders = {a["folder"]: i for i, a in enumerate(albums)}
folders = libdb.folder_tree("Flac AUDIO", paths, album_folders, lambda i: album_rows[i]["cover"] >= 0)
libdb.write(os.path.join(OUT, "library.db"), sections, album_rows, tracks, arts, lyrics, d["size"], folders=folders, root=LIB)
for f in ("albums.tsv", "tracks.tsv", "lyrics.tsv", "artists.tsv", "meta.tsv"):
    p = os.path.join(OUT, f)
    if os.path.exists(p): os.remove(p)
print(len(album_rows), "albums,", len(tracks), "tracks,", len(arts), "artists,", len(lyrics), "lyrics")
