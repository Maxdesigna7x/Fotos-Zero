use super::*;
use image::{ImageFormat, RgbImage};
use std::{collections::HashSet, ffi::CString, fs, os::unix::ffi::OsStrExt, sync::Arc};

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SaveMode {
    NoClobber,
    Overwrite,
    ReplaceToTrash,
}

/// Exact D4 dihedral group element in canonical form `R^rot * F^flip`
/// (apply horizontal flip `F` first if `flip`, then `rot * 90°` clockwise).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dihedral {
    pub rot: u8,
    pub flip: bool,
}

impl Dihedral {
    pub fn is_identity(self) -> bool {
        self.rot == 0 && !self.flip
    }
    pub fn compose_right(&mut self) {
        self.rot = (self.rot + 1) % 4;
    }
    pub fn compose_left(&mut self) {
        self.rot = (self.rot + 3) % 4;
    }
    pub fn compose_fliph(&mut self) {
        self.rot = (4 - self.rot) % 4;
        self.flip = !self.flip;
    }
    pub fn compose_flipv(&mut self) {
        self.rot = (6 - self.rot) % 4;
        self.flip = !self.flip;
    }
    pub fn apply(self, img: DynamicImage) -> DynamicImage {
        let base = if self.flip { img.fliph() } else { img };
        match self.rot % 4 {
            1 => base.rotate90(),
            2 => base.rotate180(),
            3 => base.rotate270(),
            _ => base,
        }
    }
}

#[derive(Default)]
pub struct Editor {
    pub strip_metadata: bool,
    pub reference: Option<(Rect, Rect)>,
    pub moving: Option<Rect>,
    pub undo: Vec<(Vec<Arc<DynamicImage>>, Dihedral)>,
    pub anim_dihedral: Dihedral,
    pub ratio: Option<f64>,
    pub vertical: bool,
    pub selected: Option<usize>,
    pub percent: String,
    pub pending: Option<&'static str>,
}

impl Editor {
    pub fn apply_anim_transform(&self, img: DynamicImage) -> DynamicImage {
        self.anim_dihedral.apply(img)
    }
}

/// Composite RGBA images onto opaque white (255, 255, 255) so JPEG exports and
/// printed pages never turn transparent regions into solid black ink.
pub fn flatten_on_white(img: &DynamicImage) -> RgbImage {
    if let Some(rgb) = img.as_rgb8() {
        return rgb.clone();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::with_capacity((w * h * 3) as usize);
    for px in rgba.pixels() {
        let [r, g, b, a] = px.0;
        if a == 255 {
            out.extend_from_slice(&[r, g, b]);
        } else if a == 0 {
            out.extend_from_slice(&[255, 255, 255]);
        } else {
            let af = a as u16;
            let inv = 255 - af;
            out.push(((r as u16 * af + 255 * inv + 127) / 255) as u8);
            out.push(((g as u16 * af + 255 * inv + 127) / 255) as u8);
            out.push(((b as u16 * af + 255 * inv + 127) / 255) as u8);
        }
    }
    RgbImage::from_raw(w, h, out).expect("flattened RGB dimensions")
}

pub fn constrained(bounds: Rect, start: (i32, i32), end: (i32, i32), ratio: Option<f64>) -> Rect {
    let (x, y) = start;
    let dx = end.0.clamp(bounds.0, bounds.0 + bounds.2) - x;
    let dy = end.1.clamp(bounds.1, bounds.1 + bounds.3) - y;
    if let Some(k) = ratio {
        let width = (dx.abs() as f64).min(dy.abs() as f64 * k);
        Rect(
            x,
            y,
            dx.signum() * width.round() as i32,
            dy.signum() * (width / k).round() as i32,
        )
    } else {
        Rect(x, y, dx, dy)
    }
}

fn trash_file(p: &Path) -> Fallible<trash::TrashItem> {
    let existing: HashSet<_> = trash::os_limited::list()?
        .into_iter()
        .filter(|f| f.original_path() == p)
        .map(|f| f.id)
        .collect();
    trash::delete(p)?;
    trash::os_limited::list()?
        .into_iter()
        .find(|f| f.original_path() == p && !existing.contains(&f.id))
        .ok_or(
            "El archivo se movió a la papelera, pero no se pudo identificar para deshacer".into(),
        )
}

fn named_backup_path(p: &Path) -> PathBuf {
    let parent = p.parent().unwrap_or_else(|| Path::new("."));
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("foto");
    let ext = p.extension().and_then(|s| s.to_str());
    for n in 0..1000u32 {
        let name = match (n, ext) {
            (0, Some(e)) => format!("{stem} (original).{e}"),
            (0, None) => format!("{stem} (original)"),
            (_, Some(e)) => format!("{stem} (original {n}).{e}"),
            (_, None) => format!("{stem} (original {n})"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem} (original-{}).bak", std::process::id()))
}

/// Atomically swap two files on the same filesystem via Linux `renameat2(RENAME_EXCHANGE)`.
fn atomic_exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    let ca = CString::new(a.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let cb = CString::new(b.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: AT_FDCWD with valid NUL-terminated paths and RENAME_EXCHANGE flag.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            ca.as_ptr(),
            libc::AT_FDCWD,
            cb.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
pub fn write_new(p: &Path, img: &DynamicImage, replace: bool, source: Option<&Path>) -> Fallible {
    write_with_mode(
        p,
        img,
        if replace {
            SaveMode::ReplaceToTrash
        } else {
            SaveMode::NoClobber
        },
        source,
    )
}

pub fn write_with_mode(
    p: &Path,
    img: &DynamicImage,
    mode: SaveMode,
    source: Option<&Path>,
) -> Fallible {
    let kind = ImageFormat::from_path(p)?;
    if !matches!(
        kind,
        ImageFormat::Jpeg
            | ImageFormat::Png
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Tiff
    ) {
        return Err("Usa una extensión PNG, JPEG, WebP, BMP o TIFF".into());
    }
    let meta = metadata::Metadata::prepare(source, img, kind)?;
    let img = meta.pixels(img);
    let parent = p.parent().ok_or("Sin carpeta")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    if kind == ImageFormat::Png && !meta.png_profile().is_empty() {
        use image::ImageEncoder;
        let mut encoder = image::codecs::png::PngEncoder::new(&mut tmp);
        encoder.set_icc_profile(meta.png_profile().to_vec())?;
        encoder.write_image(
            img.as_bytes(),
            img.width(),
            img.height(),
            img.color().into(),
        )?;
    } else if kind == ImageFormat::Jpeg {
        let flattened = flatten_on_white(img);
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut tmp, 95)
            .encode_image(&flattened)?;
    } else {
        img.write_to(tmp.as_file_mut(), kind)?
    }
    meta.embed(tmp.path(), kind)?;
    fs::File::open(tmp.path())?.sync_all()?;
    if image::ImageReader::open(tmp.path())?
        .with_guessed_format()?
        .into_dimensions()?
        != img.dimensions()
    {
        return Err("Error al verificar la imagen editada".into());
    }
    match mode {
        SaveMode::NoClobber => {
            tmp.persist_noclobber(p).map_err(|e| e.error)?;
        }
        SaveMode::Overwrite => {
            tmp.persist(p).map_err(|e| e.error)?;
        }
        SaveMode::ReplaceToTrash => {
            let metadata = p.symlink_metadata()?;
            if !metadata.is_file() {
                return Err("Solo se pueden reemplazar archivos regulares".into());
            }
            fs::set_permissions(tmp.path(), metadata.permissions())?;
            // Zero-window atomic swap: `p` receives the new file and `tmp` receives the old file.
            match atomic_exchange(tmp.path(), p) {
                Ok(()) => {
                    let old_path = tmp.into_temp_path();
                    // Give the swapped-out original a readable name before moving to Trash.
                    let kept = old_path.keep()?;
                    let backup = named_backup_path(p);
                    let trash_target = if fs::rename(&kept, &backup).is_ok() {
                        backup
                    } else {
                        kept
                    };
                    if trash::delete(&trash_target).is_err() {
                        let _ = fs::remove_file(&trash_target);
                    }
                }
                Err(_) => {
                    // Fallback for filesystems without RENAME_EXCHANGE (FUSE/vfat/etc.)
                    let old = trash_file(p)?;
                    if let Err(e) = tmp.persist_noclobber(p) {
                        trash::os_limited::restore_all([old])?;
                        return Err(e.error.into());
                    }
                }
            }
        }
    }
    Ok(())
}

impl Viewer {
    pub fn remove(&mut self, p: &Path, permanent: bool) -> Fallible {
        if permanent {
            fs::remove_file(p)?
        } else {
            self.trashed = Some(trash_file(p)?)
        }
        // Clear current pic_path and evict deleted file from LRU cache BEFORE mutating self.paths!
        let _ = self.cache_take(p);
        self.pic_path = None;
        self.paths.remove(self.index);
        self.go(self.index.min(self.paths.len().saturating_sub(1)), false);
        Ok(())
    }
    pub fn restore(&mut self) -> Fallible {
        let item = self.trashed.as_ref().ok_or("Nada que restaurar")?;
        let original = item.original_path();
        trash::os_limited::restore_all([item.clone()])?;
        self.trashed = None;
        self.open(vec![original]);
        Ok(())
    }
    pub fn transform(&mut self, id: &str) -> Fallible {
        let pic = self.pic.as_mut().ok_or("Sin imagen")?;
        let animated = pic.stream.is_some() || pic.frames.len() > 1;
        if id == "undo" {
            if let Some((old_frames, old_dihedral)) = self.edit.undo.pop() {
                for (slot, old) in pic.frames.iter_mut().zip(old_frames) {
                    slot.0 = old;
                }
                self.edit.anim_dihedral = old_dihedral;
            }
        } else {
            let prev_frames: Vec<Arc<DynamicImage>> =
                pic.frames.iter().map(|(img, _)| img.clone()).collect();
            let prev_dihedral = self.edit.anim_dihedral;
            let apply_step = |img: &DynamicImage| -> Fallible<DynamicImage> {
                Ok(match id {
                    "left" => img.rotate270(),
                    "right" => img.rotate90(),
                    "flip" => img.fliph(),
                    "vertical" => img.flipv(),
                    "apply" => {
                        let Rect(x, y, w, h) = selection(self.crop.unwrap_or_default(), self.view);
                        if w < 2 || h < 2 {
                            return Err("Selecciona un área arrastrando sobre la imagen".into());
                        }
                        let map = |point: i32, dim: u32, view: i32| {
                            (point as f64 * dim as f64 / view as f64).round() as u32
                        };
                        let left =
                            map(x - self.view.0, img.width(), self.view.2).min(img.width() - 1);
                        let top =
                            map(y - self.view.1, img.height(), self.view.3).min(img.height() - 1);
                        let right =
                            map(x + w - self.view.0, img.width(), self.view.2).min(img.width());
                        let bottom =
                            map(y + h - self.view.1, img.height(), self.view.3).min(img.height());
                        img.crop_imm(
                            left,
                            top,
                            right.saturating_sub(left).max(1),
                            bottom.saturating_sub(top).max(1),
                        )
                    }
                    _ => return Err("Operación desconocida".into()),
                })
            };
            if !matches!(id, "left" | "right" | "flip" | "vertical" | "apply") {
                return Ok(());
            }
            if animated {
                match id {
                    "left" => self.edit.anim_dihedral.compose_left(),
                    "right" => self.edit.anim_dihedral.compose_right(),
                    "flip" => self.edit.anim_dihedral.compose_fliph(),
                    "vertical" => self.edit.anim_dihedral.compose_flipv(),
                    _ => {}
                }
            }
            let mut next_frames = Vec::with_capacity(pic.frames.len());
            for (img, _) in &pic.frames {
                next_frames.push(Arc::new(apply_step(img)?));
            }
            for ((slot, _), next) in pic.frames.iter_mut().zip(next_frames) {
                *slot = next;
            }
            self.edit.undo.push((prev_frames, prev_dihedral));
            while self.edit.undo.len() > 1
                && self
                    .edit
                    .undo
                    .iter()
                    .map(|(frames, _)| frames.iter().map(|p| p.as_bytes().len()).sum::<usize>())
                    .sum::<usize>()
                    > 192 * 1024 * 1024
            {
                self.edit.undo.remove(0);
            }
        }
        let (w, h) = pic.frames[self.frame].0.dimensions();
        if pic.meta.len() > 1 {
            pic.meta[1].1 = format!("{w} × {h}");
        }
        self.scaler.clear();
        let editing = self.crop.is_some();
        self.fit();
        if editing {
            self.crop = Some(Rect::default())
        }
        Ok(())
    }
    pub fn ratio(&mut self, id: &str) {
        self.edit.reference = None;
        self.edit.ratio = match id {
            "square" => Some(1.),
            "43" => Some(4. / 3.),
            "32" => Some(1.5),
            "54" => Some(1.25),
            "169" => Some(16. / 9.),
            "original" => self.img().map(|p| p.width() as f64 / p.height() as f64),
            "orientation" => {
                self.edit.vertical = !self.edit.vertical;
                self.edit.ratio.map(|k| 1. / k)
            }
            _ => None,
        };
        if self.edit.vertical && id != "orientation" {
            self.edit.ratio = self.edit.ratio.map(|k| 1. / k)
        }
        let Rect(x, y, w, h) = self.view;
        let r = constrained(self.view, (x, y), (x + w, y + h), self.edit.ratio);
        self.crop = Some(Rect(x + (w - r.2) / 2, y + (h - r.3) / 2, r.2, r.3))
    }
    pub fn save(&mut self, p: &Path, replace: bool) -> Fallible {
        // Validate replacement format BEFORE mutating pixels with crop.
        if replace
            && !matches!(
                ImageFormat::from_path(p),
                Ok(ImageFormat::Png | ImageFormat::Jpeg)
            )
        {
            return Err("Reemplazar requiere un archivo PNG o JPEG".into());
        }
        if self.crop.is_some_and(|r| r.2 != 0 || r.3 != 0) {
            self.transform("apply")?
        }
        let img = self
            .pic
            .as_ref()
            .and_then(|pic| pic.frames.get(self.frame))
            .map(|(f, _)| f.clone())
            .ok_or("Sin imagen")?;
        let src_path = p.to_path_buf();
        let strip_metadata = self.edit.strip_metadata;
        let tx = self.bg_tx.clone();
        let notify = self.notify.try_clone()?;
        // Run save dialog + encoding + exiv2 off the Wayland main thread!
        std::thread::spawn(move || {
            let (target, mode) = if replace {
                (src_path.clone(), SaveMode::ReplaceToTrash)
            } else {
                let stem = src_path.file_stem().unwrap_or_default().to_string_lossy();
                let ext = if matches!(ImageFormat::from_path(&src_path), Ok(ImageFormat::Jpeg)) {
                    "jpg"
                } else {
                    "png"
                };
                let Some(mut out) = rfd::FileDialog::new()
                    .set_directory(src_path.parent().unwrap_or(Path::new(".")))
                    .set_file_name(format!("{stem} (Editada).{ext}"))
                    .add_filter("Imágenes", &["png", "jpg", "jpeg", "webp", "bmp", "tiff"])
                    .save_file()
                else {
                    return;
                };
                if out.extension().is_none() {
                    out.set_extension(ext);
                }
                (out, SaveMode::Overwrite)
            };
            match write_with_mode(
                &target,
                &img,
                mode,
                (!strip_metadata).then_some(src_path.as_path()),
            ) {
                Ok(()) => {
                    let _ = tx.send(LoadResp::Saved(target));
                    let _ = notify.send(&[1]);
                }
                Err(e) => {
                    let _ = tx.send(LoadResp::BgError(e.to_string()));
                    let _ = notify.send(&[1]);
                }
            }
        });
        Ok(())
    }
}

#[test]
fn edit_roundtrip() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("out.jpg");
    let img = DynamicImage::new_rgba8(50, 30);
    write_new(&file, &img, false, None).unwrap();
    assert!(write_new(&file, &img, false, None).is_err());
    // Save As overwrite mode succeeds on existing target
    write_with_mode(&file, &img, SaveMode::Overwrite, None).unwrap();
    assert_eq!(image::image_dimensions(&file).unwrap(), (50, 30));
    // Transparent RGBA flattened on white for JPEG is white, not black!
    let saved = image::open(&file).unwrap().to_rgb8();
    assert!(saved.get_pixel(0, 0)[0] > 240);
    assert_eq!(
        constrained(Rect(0, 0, 100, 100), (80, 80), (-2, 20), Some(1.5)),
        Rect(80, 80, -80, -53)
    );
}

#[test]
#[ignore = "solo con papelera aislada"]
fn trash_roundtrip() {
    assert!(
        std::env::var("WAYLAND_DISPLAY")
            .unwrap()
            .starts_with("zero-pair-")
    );
    let d = tempfile::tempdir_in(std::env::var("HOME").unwrap()).unwrap();
    let p = d.path().join("prueba.png");
    write_new(&p, &DynamicImage::new_rgb8(7, 5), false, None).unwrap();
    let trash = trash_file(&p).unwrap();
    assert!(!p.exists());
    trash::os_limited::restore_all([trash]).unwrap();
    assert!(p.exists());
    write_new(&p, &DynamicImage::new_rgb8(10, 20), true, Some(&p)).unwrap();
    assert_eq!(image::image_dimensions(p).unwrap(), (10, 20));
}

// Always project from the last user selection so rounding cannot accumulate during resize.
pub fn project(selection: Rect, from: Rect, to: Rect) -> Rect {
    let Rect(x, y, w, h) = selection;
    let dx = |v: i32| to.0 + ((v - from.0) as f64 * to.2 as f64 / from.2 as f64).round() as i32;
    let dy = |v: i32| to.1 + ((v - from.1) as f64 * to.3 as f64 / from.3 as f64).round() as i32;
    Rect(dx(x), dy(y), dx(x + w) - dx(x), dy(y + h) - dy(y))
}

#[test]
fn crop_tracks_image() {
    let r = project(
        Rect(150, 120, -80, -60),
        Rect(50, 20, 200, 200),
        Rect(0, 10, 400, 400),
    );
    assert_eq!((r.0, r.1, r.2, r.3), (200, 210, -160, -120));
}
