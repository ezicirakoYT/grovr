"""Export 72 albums from the mockup's library index (data.json) into compact assets for the native test.
covers.bin  u32 count, then per album u32 length + JPEG bytes (the album's own artwork at COVER_PX, default 512)
albums.txt  per album: title<TAB>artist<TAB>year
tracks.txt  per track: album_index<TAB>disc<TAB>number<TAB>title<TAB>track_artist<TAB>seconds
now.txt     album_index<TAB>track_index of the track that is playing ("Out For Love", Hazbin Hotel OST)
The playing album is always one of the 72, so the grid can show it and its panel."""
import json, base64, struct, os, sys, re, subprocess, tempfile
here = os.path.dirname(os.path.abspath(__file__))
d = json.load(open(sys.argv[1], encoding="utf-8"))
A, T = d["albums"], d["tracks"]
LIB = r"D:\Flac AUDIO"
SIZE = int(os.environ.get("COVER_PX", "512"))
junk = lambda s: s.strip() in ("", "<?>") or s.strip().lower() == "unknown"
key = lambda a: ("~" if junk(a["artist"]) else a["artist"].lower(), a.get("year") or "9999", a["title"].lower())

al = sorted((a for a in A if a["tracks"] and a.get("cover")), key=key)
now = next(a for a in A if "Hazbin Hotel (Original" in a["title"] and a.get("cover"))
pick = al[:72]
if now not in pick:
    pick = sorted(pick[:71] + [now], key=key)

def full_cover(folder):
    """The album's own artwork (cover/folder/front image, else any image, else embedded art), as a SIZE px JPEG."""
    folder = os.path.join(LIB, folder)
    files = sorted(os.listdir(folder))
    pic = next((f for f in files if re.match(r"(cover|folder|front)\.(jpe?g|png)$", f, re.I)), None)
    pic = pic or next((f for f in files if f.lower().endswith((".jpg", ".jpeg", ".png")) and "spectrogram" not in f.lower()), None)
    src = os.path.join(folder, pic) if pic else next((os.path.join(folder, f) for f in files if f.lower().endswith((".flac", ".mp3", ".m4a"))), None)
    if not src:
        return None
    out = tempfile.mktemp(suffix=".jpg")
    r = subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", src, "-an", "-frames:v", "1", "-vf",
                        f"scale={SIZE}:{SIZE}:force_original_aspect_ratio=increase:flags=lanczos,crop={SIZE}:{SIZE}", "-q:v", "2", out], capture_output=True)
    if r.returncode or not os.path.exists(out):
        return None
    b = open(out, "rb").read(); os.remove(out); return b

os.makedirs(os.path.join(here, "assets"), exist_ok=True)
clean = lambda s: str(s).replace("\t", " ").replace("\n", " ").strip()
with open(os.path.join(here, "assets", "covers.bin"), "wb") as f:
    f.write(struct.pack("<I", len(pick)))
    for a in pick:
        b = full_cover(a["folder"]) or base64.b64decode(a["cover"].split(",", 1)[1])
        f.write(struct.pack("<I", len(b))); f.write(b)
with open(os.path.join(here, "assets", "albums.txt"), "w", encoding="utf-8", newline="\n") as f:
    for a in pick:
        f.write(f'{clean(a["title"])}\t{"Unknown artist" if junk(a["artist"]) else clean(a["artist"])}\t{a.get("year") or ""}\n')
now_pos = None
with open(os.path.join(here, "assets", "tracks.txt"), "w", encoding="utf-8", newline="\n") as f:
    for ai, a in enumerate(pick):
        for k, tid in enumerate(a["tracks"]):
            t = T[tid]
            art = clean(t.get("ar") or "")
            f.write(f'{ai}\t{t.get("d") or 1}\t{t.get("n") or k + 1}\t{clean(t["t"])}\t{"" if junk(art) else art}\t{int(t.get("l") or 0)}\n')
            if a is now and t["t"] == "Out For Love" and now_pos is None:
                now_pos = (ai, k)
open(os.path.join(here, "assets", "now.txt"), "w", encoding="utf-8").write(f"{now_pos[0]}\t{now_pos[1]}\n")
print(len(pick), "albums,", sum(len(a["tracks"]) for a in pick), "tracks, now playing", now_pos, ",",
      os.path.getsize(os.path.join(here, "assets", "covers.bin")) // 1024, "KB of covers")
