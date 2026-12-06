"""Add MusicBee's locally cached artist pictures and bios to data.json (keys use the same normalisation as the UI's nz())."""
import os, re, json, base64, io, unicodedata
from PIL import Image
os.chdir(os.path.dirname(os.path.abspath(__file__)))

def nz(s):
    return re.sub(r"[^a-z0-9\u3040-\u30ff\u3400-\u9fff]", "", unicodedata.normalize("NFKC", s.lower()))

def keys(stem):
    ks = {nz(stem), nz(re.sub(r"\s*[(\[][^)\]]*[)\]]", "", stem))}
    ks |= {nz(m) for m in re.findall(r"[(\[]([^)\]]*)[)\]]", stem)}
    return {k for k in ks if k}

pics, bios = {}, {}
loc = os.path.expandvars(r"%LOCALAPPDATA%\MusicBee\InternalCache")
srcs = [os.path.join(loc, "ArtistThumbs"), os.path.join(os.path.expanduser("~"), "Music", "MusicBee", "Artist Pictures", "Thumb")]
for d in srcs:
    for f in os.listdir(d) if os.path.isdir(d) else []:
        p = os.path.join(d, f)
        if os.path.getsize(p) == 0: continue
        try: im = Image.open(p).convert("RGB")
        except Exception: continue
        w, h = im.size; s = min(w, h); im = im.crop(((w - s) // 2, (h - s) // 2, (w - s) // 2 + s, (h - s) // 2 + s)).resize((240, 240), Image.LANCZOS)
        b = io.BytesIO(); im.save(b, "JPEG", quality=86)
        uri = "data:image/jpeg;base64," + base64.b64encode(b.getvalue()).decode()
        for k in keys(os.path.splitext(f)[0]): pics.setdefault(k, uri)
bd = os.path.join(loc, "ArtistData")
for f in os.listdir(bd) if os.path.isdir(bd) else []:
    if f.endswith(".bio.dat"):
        t = open(os.path.join(bd, f), encoding="utf-8", errors="replace").read().strip()
        t = re.split(r"\r?\n\s*\r?\n", t)[0].strip()          # first paragraph only
        t = re.sub(r"\s*<a href.*$", "", t, flags=re.S)       # drop the trailing 'read more' link
        if t:
            for k in keys(f[:-8]): bios.setdefault(k, t)
data = json.load(open("data.json", encoding="utf-8"))
data["artistInfo"] = {"pics": pics, "bios": bios}
json.dump(data, open("data.json", "w", encoding="utf-8"), ensure_ascii=False, separators=(",", ":"))
print(len(pics), "picture keys;", "bios for", sorted(bios))
