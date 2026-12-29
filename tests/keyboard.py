"""Only against the private test compositor and bus created by tests/desktop.sh."""
import os,time,subprocess as sp,sys
from pathlib import Path
from gi.repository import Gio,GLib
assert os.environ['WAYLAND_DISPLAY'].startswith('zero-pair-') and os.environ['HOME']==os.environ['XDG_RUNTIME_DIR']
bus=Gio.bus_get_sync(Gio.BusType.SESSION,None)
name='org.gnome.Mutter.RemoteDesktop'
path='/org/gnome/Mutter/RemoteDesktop'
def call(path,iface,method,args=None):
    return bus.call_sync(name,path,iface,method,args,None,Gio.DBusCallFlags.NONE,3000,None).unpack()
session,=call(path,name,'CreateSession')
if 'info' in sys.argv:
    print(call(session,'org.freedesktop.DBus.Introspectable','Introspect')[0])
    sys.exit()
def send(keys):
    for d,codes in [(True,keys),(False,keys[::-1])]:
        for code in codes:call(session,name+'.Session','NotifyKeyboardKeycode',GLib.Variant('(ub)',(code,d)))
    time.sleep(.09)
call(session,name+'.Session','Start')
send([42]) # Attach the first virtual keyboard before the client opens.
import struct
photo = Path.home() / "pattern.jpg"
sp.run(["ffmpeg","-loglevel","error","-f","lavfi","-i","testsrc2=size=1600x900","-frames:v","1",str(photo)],check=True)
sp.run(["exiv2","-Mset Exif.Image.Artist Zero","-Mset Xmp.dc.title Muestra",
        "-Mset Exif.Photo.DateTimeOriginal 2020:01:02 03:04:05",photo],check=True)
original = photo.read_bytes()
with sp.Popen(["target/release/fotos-zero",photo]) as p:
    try:
        time.sleep(.7)
        assert "libgtk" not in Path(f"/proc/{p.pid}/maps").read_text()
        send([19])
        send([29,46])
        time.sleep(.4)
        png = sp.check_output(["wl-paste","-n","-t","image/png"],timeout=3)
        assert struct.unpack(">II",png[16:24]) == (900,1600)
        send([29,44])
        send([87])
        send([87])
        send([42,111])
        send([1])
        assert photo.read_bytes() == original
        send([111])
        send([15])
        send([28])
        time.sleep(.3)
        assert not photo.exists()
        send([29,44])
        time.sleep(.3)
        assert photo.read_bytes() == original
        send([18])  # Editar
        send([35])  # Reflejo horizontal
        send([29,16])
        time.sleep(.2)
        assert p.poll() is None and photo.read_bytes() == original
        send([1])
        send([29,44])
        send([19])
        send([29,31])
        send([15])
        send([28])
        for _ in range(50):
            if photo.exists() and photo.read_bytes()!=original:
                break
            time.sleep(.05)
        tags=sp.check_output(["exiv2","-Pkv",photo],text=True)
        assert all(t in tags for t in ("Zero","Muestra","2020:01:02 03:04:05"))
        assert any(line.startswith("Exif.Photo.PixelXDimension") and line.endswith("900")
                   for line in tags.splitlines()), tags
        print("Metadatos tras reemplazar el JPEG OK")
        send([29,16])
        assert p.wait(timeout=3) == 0
        print("Giro, copia PNG, cancelar borrado, papelera, restauración y cierre OK")
    finally:
        if p.poll() is None: p.terminate()
for app in ("Fotos",):
    exe = f"target/release/{app.lower()}-zero"
    with sp.Popen([exe]) as a:
        time.sleep(.35)
        b=sp.Popen([exe])
        try:
            for _ in range(100):
                if len(list(Path.home().glob(f"org.zero.{app}-*/*")))==2:
                    break
                time.sleep(.05)
            time.sleep(.35)
            assert a.poll() is None and b.poll() is None
            send([29,16])
            time.sleep(.35)
            assert a.wait(timeout=3)==0 and b.wait(timeout=3)==0
            print("Ctrl+Q",app,"OK")
        finally:
            for child in (a,b):
                if child.poll() is None: child.terminate()
call(session,name+'.Session','Stop')
