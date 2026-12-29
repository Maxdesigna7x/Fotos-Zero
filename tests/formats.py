"""Smoke-test real decoder output and Wayland presentation with synthetic red samples."""
import struct
import gzip
import os
from pathlib import Path
from subprocess import run
from concurrent.futures import ThreadPoolExecutor

root = Path(__file__).resolve().parents[1]
home = Path.home()
assert os.environ["WAYLAND_DISPLAY"].startswith("zero-pair-")
assert str(home) == os.environ["XDG_RUNTIME_DIR"]
source = home / "solid.ppm"
source.write_bytes(b"P6\n160 100\n255\n" + bytes((230, 35, 10)) * 16000)
(home / "solid.svg").write_text(
    '<svg xmlns="http://www.w3.org/2000/svg" width="160" height="100">'
    '<rect width="160" height="100" fill="#e6230a"/></svg>'
)
for ext in ("jpg", "png", "bmp", "tiff", "gif", "webp", "jxl", "avif", "qoi", "tga", "exr", "jp2", "ico", "apng"):
    run(["ffmpeg", "-loglevel", "error", "-i", source, "-frames:v", "1",
         home / ("solid." + ext)], check=True, timeout=15)

(home / "solid.svgz").write_bytes(gzip.compress((home / "solid.svg").read_bytes()))
run(["heif-enc", "-q", "90", "-o", home / "solid.heic", home / "solid.png"],
    check=True, timeout=15)
run(["opj_compress", "-i", source, "-o", home / "solid.j2k"],check=True,timeout=15)
(home / "solid.xpm").write_text('/* XPM */\nstatic char * red[] = {\n"160 100 1 1",\n"r c #e6230a",\n' +
                               ',\n'.join(['"' + "r"*160 + '"']*100) + '};\n')
(home / "solid.pgm").write_bytes(b"P5\n160 100\n255\n" + bytes([221])*16000)
(home / "solid.pbm").write_bytes(b"P4\n160 100\n" + bytes(2000))

# BC1/DXT1 DDS, flat RGBE Radiance and monochrome XBM.
dds = [124,0x81007,100,160,8000,0,0]+[0]*11+[32,4,int.from_bytes(b"DXT1","little"),0,0,0,0,0,0x1000,0,0,0,0]
(home / "solid.dds").write_bytes(b"DDS " + struct.pack("<31I", *dds) + struct.pack("<HHI",0xf800,0,0)*1000)
(home / "solid.hdr").write_bytes(b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 100 +X 160\n" +
                                bytes([230,5,1,128])*16000)
(home / "solid.xbm").write_text("#define solid_width 160\n#define solid_height 100\n" +
                                "static unsigned char solid_bits[] = {\n" + ",".join(["0x00"]*2000) + "};\n")

def verify(p):
    out = home / (p.name + ".preview")
    run([root / "target/release/fotos-zero", p],
        env=dict(os.environ, ZERO_PREVIEW=str(out)), check=True, timeout=8)
    magic, size, maximum, data = out.read_bytes().split(b"\n", 3)
    assert magic == b"P6" and maximum == b"255"
    w, h = map(int, size.split())
    offset = ((h // 2) * w + w // 2) * 3
    r, g, b = data[offset:offset+3]
    if p.suffix in {".pgm", ".pbm", ".xbm"}:
        ok = min(r,g,b) > 200
    else:
        ok = r > 155 and g < 100 and b < 100
    if not ok:
        print("Error",p.name,r,g,b,flush=True)
        return None
    return p.suffix

with ThreadPoolExecutor(2) as pool:
    results = list(pool.map(verify, sorted(home.glob("solid.*"))))
    print("Decodificación y presentación verificadas", *results)
    assert all(results)
