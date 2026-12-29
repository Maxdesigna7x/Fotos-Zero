mod decode;
mod edit;
mod files;
mod metadata;
mod print;
mod scale;
use files::*;
use image::{DynamicImage, GenericImageView};
use media_zero::*;
use std::sync::mpsc;
const BG_PHOTO: u32 = 0xff000000;
type Loaded = (PathBuf, Result<Picture, String>, Option<Vec<PathBuf>>);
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
    frame: usize,
    next: Instant,
    sender: mpsc::Sender<(PathBuf, bool)>,
    receiver: mpsc::Receiver<Loaded>,
    busy: bool,
    menu: &'static str,
    full: bool,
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
impl Viewer {
    fn new(paths: Vec<PathBuf>) -> Self {
        let (sender, rx) = mpsc::channel::<(PathBuf, bool)>();
        let (tx, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(request) = rx.recv() {
                let (p, scan) = rx.try_iter().last().unwrap_or(request);
                let data = load(&p).map_err(|e| e.to_string());
                let list = scan.then(|| siblings(&p));
                if tx.send((p, data, list)).is_err() {
                    break;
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
            frame: 0,
            next: Instant::now(),
            sender,
            receiver,
            busy: false,
            menu: "",
            full: false,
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
    fn open(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.paths = paths;
        self.go(0, self.paths.len() == 1)
    }
    fn go(&mut self, i: usize, scan: bool) {
        self.edit = Default::default();
        self.index = i;
        self.pic = None;
        self.drag = None;
        self.view = Rect::default();
        self.scaler.clear();
        self.menu = "";
        self.error.clear();
        self.frame = 0;
        self.offset = 0;
        self.fit();
        self.busy = self
            .paths
            .get(i)
            .is_some_and(|p| self.sender.send((p.clone(), scan)).is_ok());
    }
    fn fit(&mut self) {
        self.zoom = 0.;
        self.pan = (0, 0);
        self.edit.reference = None;
        self.edit.moving = None;
        self.crop = None
    }
    fn img(&self) -> Option<&DynamicImage> {
        self.pic.as_ref().map(|p| p.frames[self.frame].0.as_ref())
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
        if self.crop.is_some()
            && (!self.edit.undo.is_empty() || self.crop.is_some_and(|r| r.2 != 0 && r.3 != 0))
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
                if next == "cancel" {
                    self.go(self.index, false)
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
                if let Some(paths) = rfd::FileDialog::new()
                    .add_filter("Imágenes", TYPES)
                    .pick_files()
                {
                    self.open(paths)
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
            "folder" if n > 0 => reveal(&p)?,
            _ if self.pic.is_none() => {}
            "copy" | "copy-meta" => {
                if let Some(i) = self.edit.selected
                    && let Some((_, value)) = self.pic.as_ref().unwrap().meta.get(i)
                {
                    u.action = Action::Copy(value.clone())
                } else {
                    copy(self.img().unwrap())?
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
            "wall" | "print-go" | "other" => portal(id, &p, self.img().unwrap(), &self.layout)?,
            "left" | "right" | "flip" | "vertical" | "apply" | "undo" => self.transform(id)?,
            "free" | "square" | "43" | "32" | "54" | "169" | "orientation" | "original" => {
                self.ratio(id)
            }
            "privacy" => {
                self.edit.strip_metadata = !self.edit.strip_metadata;
                self.menu = "edit"
            }
            "reset" => self.go(self.index, false),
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
        let img = &pic.frames[self.frame].0;
        let (w, h) = img.dimensions();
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
            pic.stream.is_some(),
        );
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
        self.open(uris.lines().filter_map(local).collect());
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
        if matches!(e, Input::Motion) && self.drag.is_none() && !self.full {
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
                if !self.menu.is_empty()
                    && !self
                        .controls
                        .0
                        .iter()
                        .rev()
                        .take_while(|(_, id)| *id != "noop")
                        .any(|(r, _)| r.has(x, y))
                {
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
            Input::Key(k @ (103 | 105 | 106 | 108), _) if self.zoom > 0. && !u.ctrl() => {
                match k {
                    103 => self.pan.1 += 48,
                    108 => self.pan.1 -= 48,
                    105 => self.pan.0 += 48,
                    _ => self.pan.0 -= 48,
                }
                return;
            }
            Input::Key(k, _) if self.menu == "layout" && !self.layout.edit.is_empty() && k != 1 => {
                match k {
                    2..=11 => {
                        if self.layout.value.len() < 7 {
                            self.layout
                                .value
                                .push(char::from_digit((k - 1) % 10, 10).unwrap())
                        }
                        return;
                    }
                    51 | 52 => {
                        if !self.layout.value.contains('.') {
                            self.layout.value.push('.')
                        }
                        return;
                    }
                    14 => {
                        self.layout.value.pop();
                        return;
                    }
                    28 => "number-ok",
                    _ => return,
                }
            }
            Input::Key(k, _) if self.menu == "custom" && k != 1 => match k {
                2..=11 => {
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
                28 => "zoom-go",
                _ => return,
            },
            Input::Key(k, _) if u.ctrl() => match k {
                44 if self.crop.is_some() || !self.edit.undo.is_empty() => "undo",
                44 => "restore",
                31 if u.shift() => "save",
                31 => "replace",
                2 => "100",
                3 => "200",
                4 => "300",

                105 => "prev",
                106 => "next",
                13 | 78 => "+",
                12 | 74 => "-",
                11 => "fit",
                24 if u.shift() => "other",
                24 => "open",
                25 => "print",
                49 => "new",
                46 => "copy",
                66 => "wall",
                17 | 16 => "close",
                53 => "help",
                19 => "right",
                _ => return,
            },
            Input::Key(k, _) => match k {
                1 if !self.menu.is_empty() => "",
                1 if self.crop.is_some() => "cancel",
                1 if self.full => "full",
                1 | 16 => "close",
                87 | 33 => "full",
                105 | 104 => "prev",
                106 | 109 | 57 => "next",
                102 => "first",
                107 => "last",
                23 => "info",
                111 if u.shift() => "delete",
                111 => "trash",
                68 => "menu",
                28 if self.crop.is_some() => "apply",
                35 if self.crop.is_some() => "flip",
                47 if self.crop.is_some() => "vertical",
                3 => "200",
                4 => "300",
                59 => "help",
                63 => "reload",
                13 | 78 => "+",
                12 | 74 => "-",
                11 => "fit",
                2 => "100",
                19 if u.shift() => "left",
                19 => "right",
                18 => "crop",
                _ => return,
            },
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
        let mut deadline = now + Duration::from_secs(3600);
        if self.drag.is_none() {
            deadline = self.overlay_timer.tick(u, now, deadline);
            if !self.overlay_timer.visible() && matches!(self.menu, "menu" | "zoom" | "meta") {
                self.menu = "";
                u.dirty();
            }
        }
        self.scaler.poll(u, fds);
        while let Ok((path, data, list)) = self.receiver.try_recv() {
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
                    self.pic = Some(p)
                }
                Err(e) => self.error = e,
            }
            u.dirty()
        }
        if self.busy {
            return now + Duration::from_millis(4);
        }
        if let Some(p) = &mut self.pic
            && let Some(stream) = &p.stream
            && self.crop.is_none()
        {
            if now < self.next {
                return deadline.min(self.next);
            }
            match stream.try_recv() {
                Ok(Ok(frame)) => {
                    self.next = now + frame.1.max(Duration::from_millis(10));
                    p.frames[0] = frame;
                    self.scaler.clear();
                    u.dirty();
                    return deadline.min(self.next);
                }
                Err(mpsc::TryRecvError::Empty) => return now + Duration::from_millis(4),
                Ok(Err(e)) => {
                    self.error = e;
                    p.stream = None;
                    u.dirty()
                }
                Err(_) => p.stream = None,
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
            self.layout.menu(b, u, c, pic.frames[0].0.dimensions());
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
        assert_eq!(siblings(&p), [p.clone()]);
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
#[ignore = "benchmark de redimensionado en modo release"]
fn resize_24mp() {
    let mut img = image::RgbImage::new(6000, 4000);
    for (i, v) in img.as_mut().iter_mut().enumerate() {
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
