"""Index D:\\Flac AUDIO into data.json for the player prototype (read-only on the library)."""
import os, re, json, base64, subprocess, tempfile, collections
from concurrent.futures import ThreadPoolExecutor
import mutagen

HERE = os.path.dirname(os.path.abspath(__file__))
LIB = r"D:\Flac AUDIO"
SECTIONS = ["Dragon Ball", "Sonic", "Undertale & Deltarune", "Other"]
AUDIO = (".flac", ".mp3", ".m4a", ".wav", ".dsf", ".ac3")

def first(tags, *keys):
    if not tags: return ""
    for k in keys:
        v = tags.get(k)
        if v:
            v = v[0] if isinstance(v, list) else v
            return str(getattr(v, "text", [v])[0] if hasattr(v, "text") else v).strip()
    return ""

def read(path):
    ext = os.path.splitext(path)[1].lower()
    d = dict(path=path, fmt=ext[1:].upper(), title="", artist="", album="", aa="", year="", disc=0, no=0, len=0, sr=0, bits=0)
    try:
        if os.path.getsize(path) == 0:
            d["broken"] = True; return d
        m = mutagen.File(path, easy=True)
        if m is not None:
            t = m.tags or {}
            d.update(title=first(t, "title"), artist=first(t, "artist"), album=first(t, "album"), aa=first(t, "albumartist"),
                     year=first(t, "date", "originaldate")[:4])
            for key, field in (("discnumber", "disc"), ("tracknumber", "no")):
                mm = re.match(r"\d+", first(t, key) or "")
                d[field] = int(mm.group()) if mm else 0
            i = m.info
            d.update(len=round(getattr(i, "length", 0) or 0), sr=getattr(i, "sample_rate", 0) or 0, bits=getattr(i, "bits_per_sample", 0) or 0)
    except Exception:
        d["broken"] = True
    return d

def cover(folder, size=168):
    files = sorted(os.listdir(folder))
    pic = next((f for f in files if re.match(r"(cover|folder|front)\.(jpe?g|png)$", f, re.I)), None)
    pic = pic or next((f for f in files if f.lower().endswith((".jpg", ".jpeg", ".png")) and "spectrogram" not in f.lower()), None)
    src = os.path.join(folder, pic) if pic else next((os.path.join(folder, f) for f in files if f.lower().endswith((".flac", ".mp3", ".m4a"))), None)
    if not src: return None
    out = tempfile.mktemp(suffix=".jpg", dir=HERE)
    r = subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", src, "-an", "-frames:v", "1", "-vf", f"scale={size}:{size}:force_original_aspect_ratio=increase,crop={size}:{size}", "-q:v", "6", out], capture_output=True)
    if r.returncode or not os.path.exists(out): return None
    u = "data:image/jpeg;base64," + base64.b64encode(open(out, "rb").read()).decode()
    os.remove(out); return u

# 1. find album folders (folders that directly contain audio, disc subfolders folded into parent)
DISC = re.compile(r"^(disc|disk|cd)\s*\d+", re.I)
album_dirs = collections.OrderedDict()
for sec in SECTIONS:
    for dp, dn, fn in os.walk(os.path.join(LIB, sec)):
        dn[:] = sorted(d for d in dn if not d.startswith("_"))
        aud = sorted(f for f in fn if f.lower().endswith(AUDIO))
        if not aud: continue
        key = os.path.dirname(dp) if DISC.match(os.path.basename(dp)) else dp
        album_dirs.setdefault(key, []).extend(os.path.join(dp, f) for f in aud)

files = [p for v in album_dirs.values() for p in v]
print("album folders:", len(album_dirs), "audio files:", len(files))
with ThreadPoolExecutor(16) as ex:
    meta = dict(zip(files, ex.map(read, files)))

albums, tracks = [], []
lyr_files = {}
for ai, (folder, paths) in enumerate(album_dirs.items()):
    rel = os.path.relpath(folder, LIB).split(os.sep)
    sec = rel[0]
    rows = sorted((meta[p] for p in paths), key=lambda d: (d["disc"], d["no"], os.path.basename(d["path"]).lower()))
    good = [r for r in rows if not r.get("broken")]
    name = collections.Counter(r["album"] for r in good if r["album"]).most_common(1)
    name = name[0][0] if name else re.sub(r" \(\d{4}\)( \[\d+\])?$", "", rel[-1])
    aa = collections.Counter((r["aa"] or r["artist"]) for r in good if (r["aa"] or r["artist"])).most_common(1)
    aa = aa[0][0] if aa else "Unknown artist"
    years = collections.Counter(r["year"] for r in good if r["year"]).most_common(1)
    alb = dict(id=ai, title=name, artist=aa, year=years[0][0] if years else "", section=sec, folder=os.path.relpath(folder, LIB),
               group=rel[1] if sec == "Other" and len(rel) > 2 else "", added=int(os.path.getmtime(folder)), tracks=[])
    for r in good:
        tid = len(tracks)
        stem = os.path.splitext(r["path"])[0]
        lrc = stem + ".lrc"
        if os.path.exists(lrc): lyr_files[tid] = lrc
        tracks.append(dict(id=tid, a=ai, t=r["title"] or os.path.splitext(os.path.basename(r["path"]))[0], ar=r["artist"] or aa,
                           d=r["disc"], n=r["no"], l=r["len"], f=r["fmt"], sr=r["sr"], b=r["bits"], y=r["year"],
                           p=os.path.relpath(r["path"], LIB), ly=1 if tid in lyr_files else 0))
        alb["tracks"].append(tid)
    albums.append(alb)

with ThreadPoolExecutor(12) as ex:
    covers = list(ex.map(lambda a: cover(os.path.join(LIB, a["folder"])), albums))
for a, c in zip(albums, covers): a["cover"] = c

lyrics = {}
for tid, p in lyr_files.items():
    lines = []
    for ln in open(p, encoding="utf-8", errors="replace"):
        mm = re.match(r"\[(\d+):(\d+(?:\.\d+)?)\]\s*(.*)", ln.strip())
        if mm and mm.group(3): lines.append([round(int(mm.group(1)) * 60 + float(mm.group(2)), 2), mm.group(3)])
    if lines: lyrics[tid] = lines

data = dict(albums=albums, tracks=tracks, lyrics=lyrics, size=sum(os.path.getsize(p) for p in files), sections=SECTIONS)
json.dump(data, open(os.path.join(HERE, "data.json"), "w", encoding="utf-8"), ensure_ascii=False, separators=(",", ":"))
print("albums", len(albums), "tracks", len(tracks), "with covers", sum(1 for c in covers if c), "lyrics", len(lyrics),
      "broken skipped", sum(1 for m in meta.values() if m.get("broken")), "json MB", round(os.path.getsize(os.path.join(HERE, "data.json")) / 1e6, 1))
