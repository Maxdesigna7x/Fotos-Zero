mod decode;
mod edit;
mod files;
mod metadata;
mod print;
mod scale;
use files::*;
use image::{DynamicImage, GenericImageView};
use media_zero::*;
use std::{
    collections::{HashMap, VecDeque},
    os::{fd::AsRawFd, unix::net::UnixDatagram},
    sync::{Arc, mpsc},
};

const BG_PHOTO: u32 = 0xff000000;
const LRU_BUDGET_BYTES: usize = 384 * 1024 * 1024;
const ANIM_CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;

struct CachedPic {
    frame: (Arc<DynamicImage>, Duration),
    meta: Vec<(String, String)>,
    bytes: usize,
}

enum LoadReq {
    Primary { path: PathBuf, scan: bool },
    Prefetch { path: PathBuf },
}

enum LoadResp {
    Primary(PathBuf, Result<Picture, String>, Option<Vec<PathBuf>>),
    Prefetched(PathBuf, Picture),
    PickedFiles(Vec<PathBuf>),
    Saved(PathBuf),
    BgError(String),
}

struct Viewer {
    layout: print::Layout,
    edit: edit::Editor,
    trashed: Option<trash::TrashItem>,
    last_click: Option<(Instant, i32, i32)>,
    controls: Controls,
    overlay_timer: OverlayTimer,
    hover: Option<&'static str>,
    paths: Vec<PathBuf>,
    index: usize,
    pic: Option<Picture>,
    pic_path: Option<PathBuf>,
    frame: usize,
    anim_paused: bool,
    anim_bytes: usize,
    anim_complete: bool,
    next: Instant,
    sender: mpsc::Sender<LoadReq>,
    receiver: mpsc::Receiver<LoadResp>,
    bg_tx: mpsc::Sender<LoadResp>,
    wake: UnixDatagram,
    notify: UnixDatagram,
    cache: HashMap<PathBuf, CachedPic>,
    cache_order: VecDeque<PathBuf>,
    cache_bytes: usize,
    pending_drop: Option<Vec<PathBuf>>,
    busy: bool,
    menu: &'static str,
    full: bool,
    last_wm_full: bool,
    info: bool,
    offset: usize,
    error: String,
    zoom: f64,
    pan: (i32, i32),
    drag: Option<(i32, i32)>,
    view: Rect,
    crop: Option<Rect>,
    scaler: scale::Scaler,
}

fn selection(r: Rect, b: Rect) -> Rect {
    let edge = |x: i32, w: i32, lo: i32, len: i32| {
        let a = x.min(x + w).clamp(lo, lo + len);
        let end = x.max(x + w).clamp(lo, lo + len);
        (a, end - a)
    };
    let (x, w) = edge(r.0, r.2, b.0, b.2);
    let (y, h) = edge(r.1, r.3, b.1, b.3);
    Rect(x, y, w, h)
}

fn expand_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            out.extend(scan_dir(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn image_bytes(img: &DynamicImage) -> usize {
    img.as_bytes().len()
}

impl Viewer {
    fn new(paths: Vec<PathBuf>) -> Self {
        let (sender, rx) = mpsc::channel::<LoadReq>();
        let (tx, receiver) = mpsc::channel::<LoadResp>();
        let (wake, notify) = UnixDatagram::pair().unwrap();
        let _ = wake.set_nonblocking(true);
        let _ = notify.set_nonblocking(true);
        let bg_tx = tx.clone();
        let loader_tx = tx;
        let loader_notify = notify.try_clone().unwrap();
        std::thread::spawn(move || {
            while let Ok(first_req) = rx.recv() {
                // Coalesce queued requests: prioritize the latest Primary request over Prefetch.
                let mut primary: Option<(PathBuf, bool)> = None;
                let mut prefetches: Vec<PathBuf> = Vec::new();
                let mut handle_req = |req: LoadReq| match req {
                    LoadReq::Primary { path, scan } => primary = Some((path, scan)),
                    LoadReq::Prefetch { path } => {
                        if !prefetches.contains(&path) {
                            prefetches.push(path);
                        }
                    }
                };
                handle_req(first_req);
                for r in rx.try_iter() {
                    handle_req(r);
                }
                if let Some((p, scan)) = primary {
                    let data = load_notifying(&p, loader_notify.try_clone().ok())
                        .map_err(|e| e.to_string());
                    let list = scan.then(|| siblings(&p));
                    if loader_tx.send(LoadResp::Primary(p, data, list)).is_err() {
                        break;
                    }
                    let _ = loader_notify.send(&[1]);
                } else {
                    for p in prefetches {
                        // Stop prefetching immediately if a new Primary request arrives.
                        if let Ok(next_req) = rx.try_recv() {
                            if let LoadReq::Primary { path, scan } = next_req {
                                let data = load_notifying(&path, loader_notify.try_clone().ok())
                                    .map_err(|e| e.to_string());
                                let list = scan.then(|| siblings(&path));
                                let _ = loader_tx.send(LoadResp::Primary(path, data, list));
                                let _ = loader_notify.send(&[1]);
                            }
                            break;
                        }
                        if let Ok(pic) = load(&p)
                            && pic.stream.is_none()
                        {
                            if loader_tx.send(LoadResp::Prefetched(p, pic)).is_err() {
                                return;
                            }
                            let _ = loader_notify.send(&[1]);
                        }
                    }
                }
            }
        });
        let mut v = Self {
            layout: print::Layout::new(),
            edit: Default::default(),
            trashed: None,
            last_click: None,
            controls: Controls::default(),
            overlay_timer: OverlayTimer::default(),
            hover: None,
            paths: vec![],
            index: 0,
            pic: None,
            pic_path: None,
            frame: 0,
            anim_paused: false,
            anim_bytes: 0,
            anim_complete: false,
            next: Instant::now(),
            sender,
            receiver,
            bg_tx,
            wake,
            notify,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            cache_bytes: 0,
            pending_drop: None,
            busy: false,
            menu: "",
            full: false,
            last_wm_full: false,
            info: false,
            offset: 0,
            error: String::new(),
            zoom: 0.,
            pan: (0, 0),
            drag: None,
            view: Rect::default(),
            crop: None,
            scaler: scale::Scaler::new(),
        };
        v.open(paths);
        v
    }

    fn has_unsaved_edits(&self) -> bool {
        !self.edit.undo.is_empty() || self.crop.is_some_and(|r| r.2 != 0 && r.3 != 0)
    }

    fn cache_put(&mut self, path: PathBuf, pic: Picture) {
        if pic.stream.is_some() || pic.frames.is_empty() {
            return;
        }
        let bytes = image_bytes(&pic.frames[0].0);
        if bytes > LRU_BUDGET_BYTES / 2 {
            return;
        }
        if let Some(old) = self.cache.remove(&path) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes);
            self.cache_order.retain(|p| p != &path);
        }
        while self.cache_bytes + bytes > LRU_BUDGET_BYTES {
            let Some(evict) = self.cache_order.pop_front() else {
                break;
            };
            if let Some(old) = self.cache.remove(&evict) {
                self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes);
            }
        }
        self.cache_bytes += bytes;
        self.cache_order.push_back(path.clone());
        self.cache.insert(
            path,
            CachedPic {
                frame: pic.frames[0].clone(),
                meta: pic.meta,
                bytes,
            },
        );
    }

    fn cache_take(&mut self, path: &Path) -> Option<Picture> {
        let entry = self.cache.remove(path)?;
        self.cache_bytes = self.cache_bytes.saturating_sub(entry.bytes);
        self.cache_order.retain(|p| p != path);
        Some(Picture {
            stream: None,
            frames: vec![entry.frame],
            meta: entry.meta,
        })
    }

    fn schedule_prefetch(&self) {
        let n = self.paths.len();
        if n <= 1 {
            return;
        }
        let next_i = (self.index + 1) % n;
        let prev_i = (self.index + n - 1) % n;
        for idx in [next_i, prev_i] {
            if idx != self.index
                && let Some(p) = self.paths.get(idx)
                && !self.cache.contains_key(p)
            {
                let _ = self.sender.send(LoadReq::Prefetch { path: p.clone() });
            }
        }
    }

    fn open(&mut self, paths: Vec<PathBuf>) {
        let expanded = expand_paths(paths);
        if expanded.is_empty() {
            return;
        }
        let single_file = expanded.len() == 1;
        self.paths = expanded;
        self.go(0, single_file)
    }

    fn go(&mut self, i: usize, scan: bool) {
        // Stash current still unedited picture into LRU cache under its ACTUAL loaded path
        // (never under `self.paths[self.index]`, which may already point to a different file after remove()/open()!).
        if !self.has_unsaved_edits()
            && let Some(cur_path) = self.pic_path.clone()
            && let Some(cur_pic) = self.pic.as_ref()
            && cur_pic.stream.is_none()
            && !cur_pic.frames.is_empty()
        {
            let clone_pic = Picture {
                stream: None,
                frames: vec![cur_pic.frames[0].clone()],
                meta: cur_pic.meta.clone(),
            };
            self.cache_put(cur_path, clone_pic);
        }
        self.edit = Default::default();
        self.index = i;
        self.drag = None;
        self.view = Rect::default();
        self.scaler.clear();
        self.menu = "";
        self.error.clear();
        self.frame = 0;
        self.anim_paused = false;
        self.anim_bytes = 0;
        self.anim_complete = false;
        self.offset = 0;
        self.fit();

        if let Some(target) = self.paths.get(i).cloned() {
            if !scan
                && let Some(cached) = self.cache_take(&target)
            {
                self.pic = Some(cached);
                self.pic_path = Some(target);
                self.busy = false;
                self.schedule_prefetch();
                return;
            }
            if scan {
                // Force reload from disk on explicit reload/scan; invalidate stale cache entry.
                let _ = self.cache_take(&target);
            }
            // Keep existing pic visible (no black flash!) while next image decodes.
            self.busy = self
                .sender
                .send(LoadReq::Primary { path: target, scan })
                .is_ok();
        } else {
            self.pic = None;
            self.pic_path = None;
            self.busy = false;
        }
    }

    fn fit(&mut self) {
        self.zoom = 0.;
        self.pan = (0, 0);
        self.edit.reference = None;
        self.edit.moving = None;
        self.crop = None
    }
    fn img(&self) -> Option<&DynamicImage> {
        self.pic
            .as_ref()
            .and_then(|p| p.frames.get(self.frame))
            .map(|f| f.0.as_ref())
    }
    fn is_animated(&self) -> bool {
        self.pic
            .as_ref()
            .is_some_and(|p| p.stream.is_some() || p.frames.len() > 1)
    }
    fn anchor_zoom(&mut self, u: &Ui, previous: f64) {
        let (cx, cy) = self.view.mid();
        let (px, py) = if self.view.has(u.cursor.0, u.cursor.1) {
            u.cursor
        } else {
            (cx, cy)
        };
        self.pan.0 += ((cx - px) as f64 * (self.zoom / previous - 1.)).round() as i32;
        self.pan.1 += ((cy - py) as f64 * (self.zoom / previous - 1.)).round() as i32;
    }
    fn scale(&self) -> f64 {
        self.img()
            .map(|img| self.view.2 as f64 / img.width() as f64)
            .unwrap_or(1.)
    }
    fn action(&mut self, u: &mut Ui, id: &'static str) -> Fallible {
        if id == "noop" {
            return Ok(());
        }
        let last = self.menu;
        self.menu = "";
        if self.has_unsaved_edits()
            && matches!(
                id,
                "close" | "open" | "next" | "prev" | "last" | "first" | "cancel" | "reload"
            )
        {
            self.edit.pending = Some(id);
            self.menu = "discard";
            return Ok(());
        }
        if window_action(u, id, &mut self.full) {
            return Ok(());
        }
        let p = self.paths.get(self.index).cloned().unwrap_or_default();
        let n = self.paths.len();
        match id {
            "menu" | "zoom" | "help" | "about" | "trash" | "delete" | "edit" | "ratios"
            | "replace" | "meta" | "layout"
                if last != id =>
            {
                self.overlay_timer.show(u);
                self.menu = id
            }
            "discard-now" => {
                let next = self.edit.pending.take().unwrap_or("cancel");
                self.edit.undo.clear();
                self.crop = None;
                if let Some(dropped) = self.pending_drop.take() {
                    self.open(dropped);
                } else if next == "cancel" {
                    self.go(self.index, true)
                } else {
                    self.action(u, next)?
                }
            }
            "restore" => self.restore()?,
            "permanent" if n > 0 && last == "delete" => self.remove(&p, true)?,
            "yes" if n > 0 && last == "trash" => self.remove(&p, false)?,
            "technical" => u.action = Action::Copy(self.error.clone()),
            "custom" => {
                self.edit.percent.clear();
                self.menu = "custom"
            }
            "zoom-in" => self.action(u, "+")?,
            "zoom-go" => {
                let percent = self.edit.percent.parse::<u16>()?;
                self.zoom = (percent as f64 / 100.).clamp(0.01, 32.);
                self.pan = (0, 0)
            }
            "open" => {
                let tx = self.bg_tx.clone();
                if let Ok(notify) = self.notify.try_clone() {
                    std::thread::spawn(move || {
                        if let Some(paths) = rfd::FileDialog::new()
                            .add_filter("Imágenes", TYPES)
                            .pick_files()
                        {
                            let _ = tx.send(LoadResp::PickedFiles(paths));
                            let _ = notify.send(&[1]);
                        }
                    });
                }
            }
            "new" => new_window()?,
            "prev" if n > 0 => self.go((self.index + n - 1) % n, false),
            "next" if n > 0 => self.go((self.index + 1) % n, false),
            "first" if n > 0 => self.go(0, false),
            "last" if n > 0 => self.go(n - 1, false),
            "reload" if n > 0 => self.go(self.index, true),
            "info" => {
                self.info = !self.info;
            }
            "folder" if n > 0 => {
                let target = p.clone();
                std::thread::spawn(move || {
                    let _ = reveal(&target);
                });
            }
            _ if self.pic.is_none() => {}
            "anim-toggle" if self.is_animated() => {
                self.anim_paused = !self.anim_paused;
                if !self.anim_paused {
                    self.next = Instant::now();
                }
            }
            "anim-next" if self.is_animated() => {
                self.anim_paused = true;
                if let Some(pic) = &self.pic
                    && pic.frames.len() > 1
                {
                    self.frame = (self.frame + 1) % pic.frames.len();
                    self.scaler.clear();
                }
            }
            "anim-prev" if self.is_animated() => {
                self.anim_paused = true;
                if let Some(pic) = &self.pic
                    && pic.frames.len() > 1
                {
                    self.frame = (self.frame + pic.frames.len() - 1) % pic.frames.len();
                    self.scaler.clear();
                }
            }
            "copy" | "copy-meta" => {
                if let Some(i) = self.edit.selected
                    && let Some((_, value)) = self.pic.as_ref().unwrap().meta.get(i)
                {
                    u.action = Action::Copy(value.clone())
                } else {
                    let img = self.pic.as_ref().unwrap().frames[self.frame].0.clone();
                    let tx = self.bg_tx.clone();
                    if let Ok(notify) = self.notify.try_clone() {
                        std::thread::spawn(move || {
                            if let Err(e) = copy(&img) {
                                let _ = tx.send(LoadResp::BgError(e.to_string()));
                                let _ = notify.send(&[1]);
                            }
                        });
                    }
                }
            }
            "location" => {
                if let Some((_, v)) = self
                    .pic
                    .as_ref()
                    .unwrap()
                    .meta
                    .iter()
                    .find(|(k, _)| k == "Coordenadas")
                {
                    let uri = format!("geo:{v}");
                    if !Command::new("gio").args(["open", &uri]).status()?.success() {
                        return Err("No hay aplicación de mapas".into());
                    }
                }
            }
            "print" => {
                self.layout.edit = "";
                self.menu = "layout"
            }
            "paper" | "units" | "fill" | "scale" | "print-width" | "print-height" | "align-x"
            | "align-y" | "ml" | "mr" | "mt" | "mb" | "print-reset" | "number-ok" => {
                self.menu = "layout";
                let dim = self.img().unwrap().dimensions();
                self.layout.change(id, dim)?
            }
            "wall" | "print-go" | "other" => {
                let img = self.pic.as_ref().unwrap().frames[self.frame].0.clone();
                let layout = print::Layout {
                    landscape: self.layout.landscape,
                    inches: self.layout.inches,
                    fill: self.layout.fill,
                    horizontal: self.layout.horizontal,
                    vertical: self.layout.vertical,
                    margin: self.layout.margin,
                    scale: self.layout.scale,
                    edit: "",
                    value: String::new(),
                };
                let tx = self.bg_tx.clone();
                if let Ok(notify) = self.notify.try_clone() {
                    std::thread::spawn(move || {
                        if let Err(e) = portal(id, &p, &img, &layout) {
                            let _ = tx.send(LoadResp::BgError(e.to_string()));
                            let _ = notify.send(&[1]);
                        }
                    });
                }
            }
            "left" | "right" | "flip" | "vertical" | "apply" | "undo" => self.transform(id)?,
            "free" | "square" | "43" | "32" | "54" | "169" | "orientation" | "original" => {
                self.ratio(id)
            }
            "privacy" => {
                self.edit.strip_metadata = !self.edit.strip_metadata;
                self.menu = "edit"
            }
            "reset" => self.go(self.index, true),
            "save" => self.save(&p, false)?,
            "replace-now" if last == "replace" => self.save(&p, true)?,
            "crop" => {
                self.fit();
                self.crop = Some(Rect::default())
            }
            "cancel" => self.fit(),
            "fit" => {
                self.zoom = 0.;
                self.pan = (0, 0)
            }
            "toggle" => {
                if self.zoom == 0. {
                    self.action(u, "100")?
                } else {
                    self.action(u, "fit")?
                }
            }
            "+" | "-" | "100" | "200" | "300" | "50" => {
                let scale = self.scale().max(0.001);
                self.zoom = match id {
                    "100" => 1.,
                    "200" => 2.,
                    "300" => 3.,
                    "50" => 0.5,
                    "+" => scale * 1.25,
                    _ => scale / 1.25,
                }
                .clamp(0.005, 32.);
                self.anchor_zoom(u, scale);
            }
            _ => {}
        }
        Ok(())
    }

    fn image(&mut self, c: &mut Canvas, area: Rect) {
        let Some(pic) = &self.pic else { return };
        let Some((img, _)) = pic.frames.get(self.frame) else {
            return;
        };
        let (w, h) = img.dimensions();
        if w == 0 || h == 0 || area.2 <= 0 || area.3 <= 0 {
            return;
        }
        // A zero zoom follows the viewport, including after a resize or sidebar change.
        let minimum = (area.2 as f64 / w as f64).min(area.3 as f64 / h as f64);
        let scale = if self.zoom <= minimum {
            self.zoom = 0.;
            self.pan = (0, 0);
            minimum
        } else {
            self.zoom
        };
        let (dw, dh) = (
            ((w as f64 * scale).round() as i32).max(1),
            ((h as f64 * scale).round() as i32).max(1),
        );
        let bounds = |x: i32, d: i32| x.clamp(-d.max(0) / 2, d.max(0) / 2);
        self.pan = (
            bounds(self.pan.0, dw - area.2),
            bounds(self.pan.1, dh - area.3),
        );
        let previous = self.view;
        self.view = Rect(
            area.0 + (area.2 - dw) / 2 + self.pan.0,
            area.1 + (area.3 - dh) / 2 + self.pan.1,
            dw,
            dh,
        );
        if let Some(r) = self.crop
            && r.2 != 0
            && r.3 != 0
            && previous.2 > 0
            && previous.3 > 0
        {
            let (original, view) = *self.edit.reference.get_or_insert((r, previous));
            self.crop = Some(edit::project(original, view, self.view));
        }
        let r = selection(self.view, area);
        let src = Rect(r.0 - self.view.0, r.1 - self.view.1, r.2, r.3);
        let k = c.k;
        let Rect(x, y, rw, rh) = r.scale(k);
        let animated_playing = (pic.stream.is_some() || pic.frames.len() > 1) && !self.anim_paused;
        self.scaler.draw(
            c,
            img,
            scale::View {
                crop: src,
                size: (dw, dh),
                output: (rw, rh),
            },
            x,
            y,
            animated_playing,
        );
    }

    fn popup_contains(&self, x: i32, y: i32) -> bool {
        for (r, id) in self.controls.0.iter().rev() {
            if r.has(x, y) {
                return true;
            }
            if *id == "noop" {
                break;
            }
        }
        false
    }
}

impl Media for Viewer {
    fn fullscreen(&self) -> bool {
        self.full
    }
    fn natural(&self) -> Option<(u32, u32)> {
        self.img().map(|img| img.dimensions())
    }
    fn controls(&self) -> &Controls {
        &self.controls
    }
    fn description(&self) -> String {
        format!(
            "Fotos Zero · {} · {}",
            self.paths
                .get(self.index)
                .map(|p| title(p))
                .unwrap_or_default(),
            self.error
        )
    }
}

impl App for Viewer {
    fn request_close(&mut self, u: &mut Ui) {
        let _ = self.action(u, "close");
        u.dirty()
    }
    fn swipe(&mut self, u: &mut Ui, dx: i32) {
        let _ = self.action(u, if dx < 0 { "next" } else { "prev" });
        u.dirty()
    }
    fn touch_pan(&self) -> bool {
        self.zoom > 0. || self.crop.is_some()
    }
    fn media_window(&self) -> bool {
        true
    }
    fn pinch(&mut self, u: &mut Ui, factor: f64, turn: i32) {
        if self.pic.is_none() || self.crop.is_some() {
            return;
        }
        if turn != 0 {
            for _ in 0..turn.unsigned_abs().min(3) {
                let _ = self.action(u, if turn < 0 { "left" } else { "right" });
            }
        } else if factor != 1. {
            let before = self.scale().max(0.001);
            self.zoom = (if self.zoom == 0. {
                self.scale()
            } else {
                self.zoom
            } * factor)
                .clamp(0.005, 32.);
            self.anchor_zoom(u, before);
        }
        u.dirty();
    }
    fn drop_files(&mut self, u: &mut Ui, uris: String) {
        let paths: Vec<PathBuf> = uris.lines().filter_map(local).collect();
        if paths.is_empty() {
            return;
        }
        if self.has_unsaved_edits() {
            self.pending_drop = Some(paths);
            self.edit.pending = Some("open");
            self.menu = "discard";
            u.dirty();
            return;
        }
        self.open(paths);
        u.dirty()
    }
    fn input(&mut self, u: &mut Ui, e: Input) {
        match &e {
            Input::PointerLeave => {
                self.overlay_timer.hide(u);
                if matches!(self.menu, "menu" | "zoom" | "meta") {
                    self.menu = "";
                    u.dirty();
                }
                self.hover = None;
                self.edit.moving = None;
                self.drag = None;
                return;
            }
            Input::Motion | Input::Button(..) | Input::Wheel(_) => self.overlay_timer.show(u),
            _ => {}
        }
        // Fix 1000 Hz redraw in fullscreen: early-return when hover target hasn't changed!
        // (overlay_timer.show(u) already marked u.dirty() if controls transitioned hidden -> visible.)
        if matches!(e, Input::Motion) && self.drag.is_none() {
            let hover = self.controls.hit(u.cursor);
            if hover == self.hover {
                return;
            }
            self.hover = hover;
        }
        u.dirty();
        let (x, y) = u.cursor;
        let id = match e {
            Input::Motion => {
                if let Some((a, b)) = self.drag {
                    if let Some(r) = &mut self.crop {
                        self.edit.reference = None;
                        *r = if let Some(Rect(s, t, w, h)) = self.edit.moving {
                            Rect(
                                (s + x - a)
                                    .clamp(self.view.0, self.view.0 + (self.view.2 - w).max(0)),
                                (t + y - b)
                                    .clamp(self.view.1, self.view.1 + (self.view.3 - h).max(0)),
                                w,
                                h,
                            )
                        } else {
                            edit::constrained(self.view, (a, b), (x, y), self.edit.ratio)
                        }
                    } else if self.zoom == 0. {
                        if (x - a).abs() + (y - b).abs() > 8 {
                            self.drag = None;
                            self.last_click = None;
                            if !self.full {
                                u.action = Action::DragWindow;
                            }
                        }
                    } else {
                        self.pan.0 += x - a;
                        self.pan.1 += y - b;
                        self.drag = Some((x, y))
                    }
                }
                return;
            }
            Input::Button(_, false) => {
                self.edit.moving = None;
                self.drag = None;
                return;
            }
            Input::Button(273, true) => "menu",
            Input::Button(272, true) => {
                let hit = self.controls.hit(u.cursor);
                if !self.menu.is_empty() && !self.popup_contains(x, y) {
                    self.menu = "";
                    return;
                }
                if let Some(id) = hit {
                    if id == "meta" && self.menu.is_empty() {
                        self.edit.selected = Some(self.offset + ((y - 64) / 60).max(0) as usize);
                    } else if self.menu != "meta" {
                        self.edit.selected = None
                    }
                    id
                } else {
                    self.edit.selected = None;
                    if self.view.has(x, y) && self.crop.is_none() {
                        if self.last_click.take().is_some_and(|(t, a, b)| {
                            t.elapsed() < Duration::from_millis(330)
                                && (x - a).abs() + (y - b).abs() < 16
                        }) {
                            let _ = self.action(u, "toggle");
                            return;
                        }
                        self.last_click = Some((Instant::now(), x, y))
                    }
                    if self.view.has(x, y) {
                        self.drag = Some((x, y));
                        if let Some(r) = self.crop {
                            let region = selection(r, self.view);
                            let Rect(l, t, w, h) = region;
                            self.edit.reference = None;
                            if w > 0
                                && h > 0
                                && (x - l).abs().min((x - l - w).abs()) <= 10
                                && (y - t).abs().min((y - t - h).abs()) <= 10
                            {
                                self.drag = Some((
                                    if x < l + w / 2 { l + w } else { l },
                                    if y < t + h / 2 { t + h } else { t },
                                ));
                            } else if region.has(x, y) {
                                self.edit.moving = Some(region);
                            } else {
                                self.crop = Some(Rect(x, y, 0, 0))
                            }
                        }
                    }
                    return;
                }
            }
            Input::Wheel(d) if self.info && x >= u.width - 240 => {
                self.offset = self.offset.saturating_add_signed(d as isize);
                return;
            }
            Input::Wheel(d) => {
                if d > 0 {
                    "-"
                } else {
                    "+"
                }
            }
            Input::Key(k @ (103 | 105 | 106 | 108), _)
                if self.zoom > 0. && !u.ctrl() && !u.alt() && !u.super_key() =>
            {
                match k {
                    103 => self.pan.1 += 48,
                    108 => self.pan.1 -= 48,
                    105 => self.pan.0 += 48,
                    _ => self.pan.0 -= 48,
                }
                return;
            }
            Input::Key(k, text)
                if self.menu == "layout" && !self.layout.edit.is_empty() && k != 1 =>
            {
                if let Some(ch) = text.chars().next() {
                    if ch.is_ascii_digit() {
                        if self.layout.value.len() < 7 {
                            self.layout.value.push(ch);
                        }
                        return;
                    } else if matches!(ch, '.' | ',') {
                        if !self.layout.value.contains('.') {
                            self.layout.value.push('.');
                        }
                        return;
                    }
                }
                match k {
                    2..=11 if text.is_empty() => {
                        if self.layout.value.len() < 7 {
                            self.layout
                                .value
                                .push(char::from_digit((k - 1) % 10, 10).unwrap())
                        }
                        return;
                    }
                    51 | 52 if text.is_empty() => {
                        if !self.layout.value.contains('.') {
                            self.layout.value.push('.')
                        }
                        return;
                    }
                    14 => {
                        self.layout.value.pop();
                        return;
                    }
                    28 | 96 => "number-ok",
                    _ => return,
                }
            }
            Input::Key(k, text) if self.menu == "custom" && k != 1 => {
                if let Some(ch) = text.chars().next().filter(|c| c.is_ascii_digit()) {
                    if self.edit.percent.len() < 4 {
                        self.edit.percent.push(ch);
                    }
                    return;
                }
                match k {
                    2..=11 if text.is_empty() => {
                        if self.edit.percent.len() < 4 {
                            self.edit
                                .percent
                                .push(char::from_digit((k - 1) % 10, 10).unwrap())
                        }
                        return;
                    }
                    14 => {
                        self.edit.percent.pop();
                        return;
                    }
                    28 | 96 => "zoom-go",
                    _ => return,
                }
            }
            Input::Key(k, text) if u.ctrl() && !u.alt() && !u.super_key() => {
                let ch = text.chars().next().map(|c| c.to_ascii_lowercase());
                let mapped = match k {
                    105 => "prev",
                    106 => "next",
                    78 => "+",
                    74 => "-",
                    66 => "wall",
                    _ => match ch {
                        Some('z') if self.crop.is_some() || !self.edit.undo.is_empty() => "undo",
                        Some('z') => "restore",
                        Some('s') if u.shift() => "save",
                        Some('s') => "replace",
                        Some('1') => "100",
                        Some('2') => "200",
                        Some('3') => "300",
                        Some('0') => "fit",
                        Some('+') | Some('=') => "+",
                        Some('-') | Some('_') => "-",
                        Some('o') if u.shift() => "other",
                        Some('o') => "open",
                        Some('p') => "print",
                        Some('n') => "new",
                        Some('c') => "copy",
                        Some('w') | Some('q') => "close",
                        Some('?') | Some('/') => "help",
                        Some('r') => "right",
                        None => match k {
                            44 if self.crop.is_some() || !self.edit.undo.is_empty() => "undo",
                            44 => "restore",
                            31 if u.shift() => "save",
                            31 => "replace",
                            2 => "100",
                            3 => "200",
                            4 => "300",
                            13 => "+",
                            12 => "-",
                            11 => "fit",
                            24 if u.shift() => "other",
                            24 => "open",
                            25 => "print",
                            49 => "new",
                            46 => "copy",
                            17 | 16 => "close",
                            53 => "help",
                            19 => "right",
                            _ => return,
                        },
                        _ => return,
                    },
                };
                if u.repeat
                    && matches!(
                        mapped,
                        "new" | "open" | "other" | "print" | "wall" | "save" | "replace" | "close" | "copy"
                    )
                {
                    return;
                }
                mapped
            }
            Input::Key(k, text) if !u.alt() && !u.super_key() => {
                let ch = text.chars().next().map(|c| c.to_ascii_lowercase());
                let mapped = match k {
                    1 if !self.menu.is_empty() => "",
                    1 if self.crop.is_some() => "cancel",
                    1 if self.full => "full",
                    1 => "close",
                    87 => "full",
                    105 | 104 => "prev",
                    106 | 109 => "next",
                    57 => {
                        if self.is_animated() {
                            "anim-toggle"
                        } else {
                            "next"
                        }
                    }
                    102 => "first",
                    107 => "last",
                    111 if u.shift() => "delete",
                    111 => "trash",
                    68 => "menu",
                    28 | 96 if self.crop.is_some() => "apply",
                    59 => "help",
                    63 => "reload",
                    78 => "+",
                    74 => "-",
                    _ => match ch {
                        Some('q') => "close",
                        Some('f') => "full",
                        Some('i') => "info",
                        Some('h') if self.crop.is_some() => "flip",
                        Some('v') if self.crop.is_some() => "vertical",
                        Some('2') => "200",
                        Some('3') => "300",
                        Some('1') => "100",
                        Some('0') => "fit",
                        Some('+') | Some('=') => "+",
                        Some('-') | Some('_') => "-",
                        Some('r') if u.shift() => "left",
                        Some('r') => "right",
                        Some('e') => "crop",
                        Some('.') => "anim-next",
                        Some(',') => "anim-prev",
                        None => match k {
                            16 => "close",
                            33 => "full",
                            23 => "info",
                            35 if self.crop.is_some() => "flip",
                            47 if self.crop.is_some() => "vertical",
                            3 => "200",
                            4 => "300",
                            2 => "100",
                            11 => "fit",
                            13 => "+",
                            12 => "-",
                            19 if u.shift() => "left",
                            19 => "right",
                            18 => "crop",
                            52 => "anim-next",
                            51 => "anim-prev",
                            _ => return,
                        },
                        _ => return,
                    },
                };
                if u.repeat
                    && matches!(
                        mapped,
                        "close" | "full" | "info" | "trash" | "delete" | "menu" | "help" | "reload" | "crop" | "anim-toggle"
                    )
                {
                    return;
                }
                mapped
            }
            _ => return,
        };
        if id != "technical" && id != "menu" {
            self.error.clear()
        }
        if let Err(e) = self.action(u, id) {
            self.error = e.to_string()
        }
    }

    fn tick(&mut self, u: &mut Ui, now: Instant, fds: &mut Vec<libc::pollfd>) -> Instant {
        if u.fullscreen != self.last_wm_full {
            self.last_wm_full = u.fullscreen;
            self.full = u.fullscreen;
            u.dirty();
        }
        let mut deadline = now + Duration::from_secs(3600);
        if self.drag.is_none() {
            deadline = self.overlay_timer.tick(u, now, deadline);
            if !self.overlay_timer.visible() && matches!(self.menu, "menu" | "zoom" | "meta") {
                self.menu = "";
                u.dirty();
            }
        }
        self.scaler.poll(u, fds);
        fds.push(libc::pollfd {
            fd: self.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let mut drained = [0u8; 64];
        while self.wake.recv(&mut drained).is_ok() {}

        while let Ok(resp) = self.receiver.try_recv() {
            match resp {
                LoadResp::Primary(path, data, list) => {
                    if self.paths.get(self.index) != Some(&path) {
                        continue;
                    }
                    self.busy = false;
                    if let Some(v) = list {
                        self.index = v.iter().position(|p| p == &path).unwrap_or(0);
                        self.paths = v
                    }
                    match data {
                        Ok(p) => {
                            self.next = now + p.frames[0].1;
                            self.frame = 0;
                            self.anim_bytes = image_bytes(&p.frames[0].0);
                            self.anim_complete = p.stream.is_none();
                            self.pic = Some(p);
                            self.pic_path = Some(path);
                            self.schedule_prefetch();
                        }
                        Err(e) => {
                            self.pic = None;
                            self.pic_path = None;
                            self.error = e;
                        }
                    }
                    u.dirty()
                }
                LoadResp::Prefetched(path, pic) => {
                    if self.paths.get(self.index) != Some(&path) {
                        self.cache_put(path, pic);
                    }
                }
                LoadResp::PickedFiles(paths) => {
                    self.open(paths);
                    u.dirty();
                }
                LoadResp::Saved(target) => {
                    let _ = self.cache_take(&target);
                    self.pic_path = None;
                    self.open(vec![target]);
                    u.dirty();
                }
                LoadResp::BgError(e) => {
                    self.error = e;
                    u.dirty();
                }
            }
        }

        if let Some(p) = &mut self.pic
            && self.crop.is_none()
            && !self.anim_paused
            && (p.stream.is_some() || p.frames.len() > 1)
        {
            if now < self.next {
                return deadline.min(self.next);
            }
            if let Some(stream) = &p.stream {
                match stream.try_recv() {
                    Ok(Ok((raw_img, delay))) => {
                        let transformed = if !self.edit.anim_dihedral.is_identity() {
                            Arc::new(self.edit.apply_anim_transform((*raw_img).clone()))
                        } else {
                            raw_img
                        };
                        let frame_bytes = image_bytes(&transformed);
                        let step = delay.max(Duration::from_millis(10));
                        self.next = now + step;
                        if self.anim_bytes + frame_bytes <= ANIM_CACHE_BUDGET_BYTES {
                            p.frames.push((transformed, step));
                            self.anim_bytes += frame_bytes;
                            self.frame = p.frames.len() - 1;
                        } else {
                            p.frames.truncate(1);
                            p.frames[0] = (transformed, step);
                            self.frame = 0;
                        }
                        self.scaler.clear();
                        u.dirty();
                        return deadline.min(self.next);
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        // Event-driven wakeup via self.wake; no busy spin needed.
                        return deadline;
                    }
                    Ok(Err(e)) => {
                        self.error = e;
                        p.stream = None;
                        u.dirty()
                    }
                    Err(_) => {
                        p.stream = None;
                        self.anim_complete = true;
                    }
                }
            } else if p.frames.len() > 1 {
                // Zero-CPU playback from cached animation frames!
                self.frame = (self.frame + 1) % p.frames.len();
                let step = p.frames[self.frame].1.max(Duration::from_millis(10));
                self.next = now + step;
                self.scaler.clear();
                u.dirty();
                return deadline.min(self.next);
            }
        }
        deadline
    }

    fn draw(&mut self, u: &Ui, c: &mut Canvas, _: usize, _: bool) {
        let (w, h) = (c.w, c.h);
        let width = w - if self.info && self.pic.is_some() {
            240
        } else {
            0
        };
        c.rect(Rect(0, 0, w, h), BG_PHOTO);
        self.image(c, Rect(0, 0, width, h));
        let current = if self.menu == "zoom" {
            format!("Zoom actual   {:.0} %", self.scale() * 100.)
        } else {
            String::new()
        };
        let show = self.overlay_timer.visible()
            || !self.menu.is_empty()
            || self.crop.is_some()
            || self.pic.is_none()
            || !self.error.is_empty();
        let b = &mut self.controls;
        b.clear();
        if let Some(pic) = &self.pic {
            if self.info {
                c.rect(Rect(width, 0, 240, h), 0x262626);
                self.offset = self
                    .offset
                    .min(pic.meta.len().saturating_sub(((h - 66) / 60) as usize));
                for (i, (key, value)) in pic.meta.iter().enumerate().skip(self.offset) {
                    let y = 64 + ((i - self.offset) * 60) as i32;
                    if y + 54 > h {
                        break;
                    }
                    let r = Rect(width + 10, y, 220, 54);
                    c.rounded(r, 11, SURFACE);
                    c.left(Rect(width + 22, y + 5, 196, 20), key, 15, 0xb5b5ba);
                    c.left(Rect(width + 22, y + 23, 178, 24), value, 17, WHITE);
                    b.name(&format!("{key} · {value}"));
                    if i != 0 {
                        b.0.push((r, "meta"))
                    }
                    if i == 0 {
                        b.0.push((r, "folder"));
                        c.right(Rect(width, y, 215, 54), "→", 219, WHITE)
                    }
                }
            }
            if let Some(r) = self.crop {
                let Rect(x, y, rw, rh) = selection(r, self.view);
                if rw > 0 && rh > 0 {
                    for edge in [
                        Rect(x, y, rw, 2),
                        Rect(x, y + rh - 2, rw, 2),
                        Rect(x, y, 2, rh),
                        Rect(x + rw - 2, y, 2, rh),
                    ] {
                        c.rect(edge, WHITE)
                    }
                    for a in [x, x + rw] {
                        for b in [y, y + rh] {
                            c.rect(Rect(a - 4, b - 4, 8, 8), WHITE)
                        }
                    }
                }
                let cell = 120.min((w - 12) / 3);
                let r = Rect((w - 3 * cell) / 2, h - 62, 3 * cell, 46);
                overlay(c, r, 12, 0, 170);
                for (i, (id, t)) in [
                    ("cancel", "Cancelar"),
                    ("edit", "Herramientas"),
                    ("save", "Guardar copia"),
                ]
                .iter()
                .enumerate()
                {
                    let text = match *id {
                        "edit" if cell < 120 => "Editar",
                        "save" if cell < 120 => "Guardar",
                        _ => t,
                    };
                    b.button(u, c, Rect(r.0 + cell * i as i32, r.1, cell, 46), id, text)
                }
            } else if show && width < 202 {
                let left = (width - 72) / 2;
                overlay(c, Rect(left, h - 80, 72, 72), 12, 0, 165);
                for (i, id) in ["prev", "next", "zoom-in", "zoom"].into_iter().enumerate() {
                    let i = i as i32;
                    b.button(
                        u,
                        c,
                        Rect(left + i % 2 * 36, h - 80 + i / 2 * 36, 36, 36),
                        id,
                        "",
                    );
                }
            } else if show {
                overlay(c, Rect(18, h - 63, 86, 46), 12, 0, 165);
                b.button(u, c, Rect(19, h - 63, 42, 46), "prev", "");
                b.button(u, c, Rect(61, h - 63, 42, 46), "next", "");
                overlay(c, Rect(width - 94, h - 63, 76, 46), 12, 0, 165);
                b.button(u, c, Rect(width - 94, h - 63, 42, 46), "zoom-in", "");
                b.button(u, c, Rect(width - 52, h - 63, 34, 46), "zoom", "");
            }
        } else if !self.busy {
            empty(b, u, c, "Fotos Zero", "Abre una imagen o arrástrala aquí")
        }
        if show {
            if self.crop.is_none() && self.zoom == 0. && !self.full {
                b.0.push((Rect(0, 0, w, 49), "move"));
            }
            b.header(u, c, self.full);
        }
        if !self.error.is_empty() {
            c.rounded(Rect(12, 54, w - 24, 38), 10, 0x753b34);
            c.center(Rect(20, 54, w - 40, 38), &self.error, 16, WHITE)
        }
        if self.trashed.is_some() && self.menu.is_empty() && self.crop.is_none() {
            let r = Rect(w / 2 - 134, 55, 268, 36);
            c.rounded(r, 10, SURFACE);
            b.button(u, c, r, "restore", "Deshacer envío a la papelera")
        }
        if self.menu == "layout"
            && let Some(pic) = &self.pic
        {
            self.layout.menu(b, u, c, pic.frames[self.frame].0.dimensions());
            return;
        }
        let custom = format!("Zoom · {} % |Intro", self.edit.percent);
        let selected = self
            .edit
            .selected
            .and_then(|i| self.pic.as_ref()?.meta.get(i))
            .map_or("", |(_, v)| v.as_str());
        let rows: &[(&str, &str)] = match self.menu {
            "custom" => &[
                ("zoom-go", &custom),
                ("", "Escribe de 1 a 3200 y pulsa Intro"),
            ],
            "meta" => &[
                ("copy-meta", selected),
                ("copy-meta", "Copiar valor|Ctrl+C"),
                ("location", "Abrir coordenadas en Mapas"),
            ],
            "edit" => &[
                ("apply", "Aplicar recorte|Intro"),
                ("ratios", "Proporción y orientación…"),
                ("left", "Girar a la izquierda"),
                ("right", "Girar a la derecha"),
                ("flip", "Reflejar horizontalmente|H"),
                ("vertical", "Reflejar verticalmente|V"),
                ("undo", "Deshacer|Ctrl+Z"),
                ("reset", "Restablecer"),
                (
                    "privacy",
                    if self.edit.strip_metadata {
                        "Conservar metadatos: No"
                    } else {
                        "Conservar metadatos: Sí"
                    },
                ),
                ("save", "Guardar como…|Ctrl+Mayús+S"),
                ("replace", "Reemplazar original…|Ctrl+S"),
            ],
            "ratios" => &[
                ("free", "Libre"),
                ("original", "Original"),
                ("square", "Cuadrado"),
                ("43", "4:3"),
                ("32", "3:2"),
                ("54", "5:4"),
                ("169", "16:9"),
                ("orientation", "Cambiar orientación"),
            ],
            "replace" => &[
                ("replace-now", "Mover original a papelera y guardar"),
                ("", "Cancelar"),
            ],
            "discard" => &[
                ("save", "Guardar como…"),
                ("discard-now", "Descartar cambios"),
                ("", "Seguir editando"),
            ],
            "delete" => &[("permanent", "Eliminar definitivamente"), ("", "Cancelar")],
            "menu" => &[
                ("new", "Ventana nueva|Ctrl+N"),
                ("open", "Abrir…|Ctrl+O"),
                ("other", "Abrir con…|Ctrl+Mayús+O"),
                ("print", "Imprimir…|Ctrl+P"),
                ("copy", "Copiar imagen|Ctrl+C"),
                ("left", "Rotar a la izquierda|Mayús+R"),
                ("right", "Rotar a la derecha|R"),
                ("save", "Guardar copia…"),
                ("technical", "Copiar detalles del error"),
                ("wall", "Establecer como fondo…|Ctrl+F8"),
                ("trash", "Mover a la papelera|Supr"),
                ("help", "Ayuda y atajos|F1"),
                ("about", "Acerca de Fotos Zero"),
            ],
            "trash" => &[("yes", "Confirmar traslado a papelera"), ("", "Cancelar")],
            "help" => &[
                ("", "Anterior / siguiente|←  →"),
                ("", "Primera / última|Inicio  Fin"),
                ("", "Información|I"),
                ("", "Recortar con el ratón|E"),
                ("", "Ampliar / reducir|+  −"),
                ("", "Ajustar / tamaño real|0  1"),
                ("", "Animación: pausa / paso|Esp  , ."),
                ("", "Pantalla completa|F11"),
                ("", "Recargar|F5"),
                ("", "Cerrar ayuda|Esc"),
            ],
            "about" => &[
                ("", "Fotos Zero  0.1  ·  GPLv3+"),
                ("", "Rust y Wayland  ·  Motor Zero"),
            ],
            "zoom" => &[
                ("", &current),
                ("+", "Ampliar|+"),
                ("-", "Reducir|−"),
                ("fit", "Ajustar|0"),
                ("50", "50 %"),
                ("100", "100 %"),
                ("200", "200 %"),
                ("300", "300 %"),
                ("custom", "Porcentaje personalizado…"),
            ],
            _ => return,
        };
        if self.menu == "zoom" {
            b.menu(u, c, (width - 316).max(4), h - 70, rows)
        } else {
            b.menu(u, c, w - 312, 48 + rows.len() as i32 * 34 + 12, rows)
        }
    }
}

fn main() -> Fallible {
    launch(
        Viewer::new(args()),
        "org.zero.Fotos",
        "Fotos Zero",
        (868, 720),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crop_backwards() {
        assert_eq!(
            selection(Rect(50, 60, -70, -15), Rect(10, 20, 60, 60)),
            Rect(10, 45, 40, 15)
        )
    }
    #[test]
    fn load_and_scan() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("á.png");
        DynamicImage::new_rgba8(30, 20).save(&p).unwrap();
        std::fs::write(d.path().join("ignore.txt"), b"x").unwrap();
        std::fs::write(d.path().join(".hidden.png"), b"x").unwrap();
        assert_eq!(siblings(&p), std::slice::from_ref(&p));
        assert_eq!(load(&p).unwrap().frames[0].0.dimensions(), (30, 20));
        std::fs::write(&p, b"!").unwrap();
        assert!(load(&p).is_err())
    }
}

#[cfg(test)]
#[path = "../tests/ui.rs"]
mod ui;

#[test]
fn controls_and_navigation() {
    let dir = tempfile::tempdir().unwrap();
    for file in ["a.png", "b.png"] {
        image::RgbImage::from_pixel(900, 600, image::Rgb([255u8; 3]))
            .save(dir.path().join(file))
            .unwrap()
    }
    let mut v = Viewer::new(vec![dir.path().join("a.png")]);
    let mut u = ui::window();
    let wait = |v: &mut Viewer, u: &mut Ui| {
        let start = Instant::now();
        while v.busy {
            v.tick(u, Instant::now(), &mut vec![]);
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    wait(&mut v, &mut u);
    u.cursor = (30, 340);
    v.input(&mut u, Input::Motion);
    ui::draw(&mut v, &u);
    let view = v.view;
    assert_eq!(view.1, (u.height - view.3) / 2);
    let width = u.width;
    u.width = 585;
    ui::draw(&mut v, &u);
    assert_eq!(v.view, Rect(0, 0, u.width, u.height));
    u.width = width;
    ui::draw(&mut v, &u);
    let now = Instant::now();
    let until = v.tick(&mut u, now, &mut vec![]);
    assert!(until > now);
    v.tick(&mut u, until, &mut vec![]);
    ui::draw(&mut v, &u);
    assert!(v.controls.0.is_empty());
    assert_eq!(view, v.view);
    v.input(&mut u, Input::Motion);
    ui::draw(&mut v, &u);
    assert_eq!(v.controls.hit(u.cursor), Some("prev"));
    v.input(&mut u, Input::PointerLeave);
    ui::draw(&mut v, &u);
    assert!(v.controls.0.is_empty());
    v.input(&mut u, Input::Motion);
    ui::draw(&mut v, &u);
    v.input(&mut u, Input::Key(106, String::new()));
    wait(&mut v, &mut u);
    assert_eq!(v.index, 1);
    assert!(!v.info);
    ui::draw(&mut v, &u);
    for id in ["zoom-in", "-", "-", "50"] {
        v.action(&mut u, id).unwrap();
        ui::draw(&mut v, &u);
    }
    assert_eq!(v.zoom, 0.);
    assert_eq!(v.view.2, u.width);
    u.cursor = v.view.mid();
    v.input(&mut u, Input::Button(272, true));
    u.cursor.0 += 2;
    v.input(&mut u, Input::Motion);
    assert!(matches!(u.action, Action::None));
    u.cursor.0 += 20;
    v.input(&mut u, Input::Motion);
    assert!(matches!(u.action, Action::DragWindow));
    assert!(v.last_click.is_none());
    assert_eq!(v.pan, (0, 0));
    v.input(&mut u, Input::Button(272, false));

    u.action = Action::None;
    u.cursor = v.view.mid();
    v.action(&mut u, "100").unwrap();
    ui::draw(&mut v, &u);
    u.cursor = (100, 30);
    let pan = v.pan;
    v.input(&mut u, Input::Button(272, true));
    u.cursor = (125, 45);
    v.input(&mut u, Input::Motion);
    assert_eq!(v.pan, (pan.0 + 25, pan.1 + 15));
    assert!(matches!(u.action, Action::None));
    v.input(&mut u, Input::Button(272, false));

    v.zoom = 0.01;
    v.pan = (45, -29);
    ui::draw(&mut v, &u);
    assert_eq!(v.pan, (0, 0));
    assert_eq!(v.zoom, 0.);
    v.action(&mut u, "info").unwrap();
    u.width = 320;
    u.height = 260;
    ui::draw(&mut v, &u);
    for key in [
        "prev", "next", "zoom-in", "zoom", "full", "crop", "info", "menu", "min", "max", "close",
    ] {
        let r = v.controls.0.iter().find(|(_, id)| *id == key).unwrap().0;
        assert_eq!(v.controls.hit(r.mid()), Some(key));
    }
    u = ui::window();
    v.action(&mut u, "right").unwrap();
    assert_eq!(v.img().unwrap().dimensions(), (600, 900));
    v.action(&mut u, "100").unwrap();
    ui::draw(&mut v, &u);
    v.pinch(&mut u, 2., 0);
    assert_eq!(v.zoom, 2.);
    v.action(&mut u, "crop").unwrap();
    ui::draw(&mut v, &u);
    assert_eq!(v.controls.hit((340, 351)), Some("save"));
    v.action(&mut u, "menu").unwrap();
    ui::draw(&mut v, &u);
    for (r, _) in v
        .controls
        .0
        .iter()
        .rev()
        .take_while(|(_, id)| *id != "noop")
    {
        assert!(r.1 + r.3 <= u.height)
    }
    u.width = 320;
    u.height = 260;
    for menu in ["", "menu", "edit", "zoom", "help", "layout"] {
        v.menu = menu;
        ui::draw(&mut v, &u);
        for (r, id) in &v.controls.0 {
            assert!(
                r.0 >= 0 && r.1 >= 0 && r.0 + r.2 <= u.width && r.1 + r.3 <= u.height,
                "{id}"
            );
        }
    }
    v.menu = "";
    v.action(&mut u, "full").unwrap();
    assert!(matches!(u.action, Action::Fullscreen(true)));
    assert_eq!(image::image_dimensions(&v.paths[1]).unwrap(), (900, 600));
}

#[test]
fn fotos_regressions_and_lru_cache() {
    let dir = tempfile::tempdir().unwrap();
    for file in ["img_2.png", "img_10.png"] {
        image::RgbaImage::from_pixel(400, 300, image::Rgba([200, 100, 50, 128]))
            .save(dir.path().join(file))
            .unwrap();
    }
    // Natural ordering: img_2.png before img_10.png
    let list = siblings(&dir.path().join("img_10.png"));
    assert_eq!(title(&list[0]), "img_2.png");
    assert_eq!(title(&list[1]), "img_10.png");

    let mut v = Viewer::new(vec![dir.path().to_path_buf()]);
    let mut u = ui::window();
    let start = Instant::now();
    while v.busy {
        v.tick(&mut u, Instant::now(), &mut vec![]);
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(v.paths.len(), 2);
    // Rotating outside crop mode marks unsaved edits and triggers discard prompt on close!
    v.action(&mut u, "right").unwrap();
    assert!(v.has_unsaved_edits());
    v.action(&mut u, "close").unwrap();
    assert!(!u.quit);
    assert_eq!(v.menu, "discard");
    // Fullscreen hover early-return does NOT trigger redundant redraws!
    v.menu = "";
    v.full = true;
    v.overlay_timer.show(&mut u);
    u.cursor = (200, 200);
    v.input(&mut u, Input::Motion);
    u.redraw = false;
    u.cursor = (201, 200);
    v.input(&mut u, Input::Motion);
    assert!(!u.redraw);

    // Regression: deleting photo A when [A, B] are open must display B (NEVER poison cache with A!).
    let dir2 = tempfile::tempdir().unwrap();
    let a = dir2.path().join("a.png");
    let b = dir2.path().join("b.png");
    image::RgbImage::from_pixel(32, 32, image::Rgb([255, 0, 0]))
        .save(&a)
        .unwrap();
    image::RgbImage::from_pixel(32, 32, image::Rgb([0, 0, 255]))
        .save(&b)
        .unwrap();
    let mut v2 = Viewer::new(vec![a.clone(), b.clone()]);
    let wait_load = |viewer: &mut Viewer, u: &mut Ui| {
        let s = Instant::now();
        while viewer.busy {
            viewer.tick(u, Instant::now(), &mut vec![]);
            assert!(s.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    wait_load(&mut v2, &mut u);
    assert_eq!(v2.img().unwrap().to_rgb8().get_pixel(0, 0).0, [255, 0, 0]);
    v2.remove(&a, true).unwrap();
    wait_load(&mut v2, &mut u);
    assert_eq!(v2.paths, vec![b.clone()]);
    assert_eq!(
        v2.img().unwrap().to_rgb8().get_pixel(0, 0).0,
        [0, 0, 255],
        "after deleting red A, blue B must be displayed (not poisoned red A from LRU cache!)"
    );

    // Regression: exact D4 dihedral composition for non-commutative sequences (flipH then rotate90)
    let mut asym = image::RgbImage::new(3, 2);
    for y in 0..2 {
        for x in 0..3 {
            asym.put_pixel(x, y, image::Rgb([(x * 50) as u8, (y * 100) as u8, 42]));
        }
    }
    let base = DynamicImage::ImageRgb8(asym);
    let mut d = edit::Dihedral::default();
    d.compose_fliph();
    d.compose_right();
    assert_eq!(
        d.apply(base.clone()).to_rgb8(),
        base.fliph().rotate90().to_rgb8()
    );
    d.compose_flipv();
    d.compose_left();
    assert_eq!(
        d.apply(base.clone()).to_rgb8(),
        base.fliph().rotate90().flipv().rotate270().to_rgb8()
    );
}

#[test]
#[ignore = "benchmark de redimensionado en modo release"]
fn resize_24mp() {
    let mut img = image::RgbImage::new(6000, 4000);
    for (i, v) in img.as_flat_samples_mut().samples.iter_mut().enumerate() {
        *v = (i ^ (i >> 12)) as u8;
    }
    let mut v = Viewer::new(vec![]);
    v.pic = Some(Picture {
        stream: None,
        frames: vec![(DynamicImage::ImageRgb8(img).into(), Duration::ZERO)],
        meta: vec![],
    });
    let mut u = ui::window();
    let mut data = vec![0; 1600 * 1000];
    let mut font = Type::new(false);
    let mut samples = Vec::new();
    for step in 0..=20 {
        u.width = 760 + step * 40;
        u.height = 530 + step * 22;
        let mut c = Canvas {
            p: &mut data,
            w: u.width,
            h: u.height,
            k: 1,
            font: &mut font,
        };
        let start = Instant::now();
        v.draw(&u, &mut c, 0, true);
        std::hint::black_box(c.p[400 * 800]);
        samples.push(start.elapsed().as_secs_f64() * 1000.);
        std::thread::sleep(Duration::from_millis(12).saturating_sub(start.elapsed()));
        v.tick(&mut u, Instant::now(), &mut vec![]);
    }
    let settle = Instant::now();
    while !v.scaler.ready() {
        v.tick(&mut u, Instant::now(), &mut vec![]);
        assert!(settle.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(1));
    }
    println!(
        "Refinado tras la serie {:.2} ms",
        settle.elapsed().as_secs_f64() * 1000.
    );
    samples.sort_by(f64::total_cmp);
    println!(
        "24 MP, 21 tamaños, mediana {:.3} ms, p95 {:.3} ms, máximo {:.3} ms",
        samples[10], samples[19], samples[20]
    );
}
