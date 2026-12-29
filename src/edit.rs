use super::*;
use image::ImageFormat;
use std::{collections::HashSet, fs, sync::Arc};
#[derive(Default)]
pub struct Editor {
    pub strip_metadata: bool,
    pub reference: Option<(Rect, Rect)>,
    pub moving: Option<Rect>,
    pub undo: Vec<Arc<DynamicImage>>,
    pub ratio: Option<f64>,
    pub vertical: bool,
    pub selected: Option<usize>,
    pub percent: String,
    pub pending: Option<&'static str>,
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
pub fn write_new(p: &Path, img: &DynamicImage, replace: bool, source: Option<&Path>) -> Fallible {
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
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut tmp, 95)
            .encode_image(&img.to_rgb8())?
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
    let old = if replace {
        let metadata = p.symlink_metadata()?;
        if !metadata.is_file() {
            return Err("Solo se pueden reemplazar archivos regulares".into());
        }
        fs::set_permissions(tmp.path(), metadata.permissions())?;
        Some(trash_file(p)?)
    } else {
        None
    };
    if let Err(e) = tmp.persist_noclobber(p) {
        if let Some(item) = old {
            trash::os_limited::restore_all([item])?
        }
        return Err(e.error.into());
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
        let img = &mut pic.frames[0].0;
        if id == "undo" {
            if let Some(old) = self.edit.undo.pop() {
                *img = old
            }
        } else {
            let next = match id {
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
                    let left = map(x - self.view.0, img.width(), self.view.2).min(img.width() - 1);
                    let top = map(y - self.view.1, img.height(), self.view.3).min(img.height() - 1);
                    let right = map(x + w - self.view.0, img.width(), self.view.2).min(img.width());
                    let bottom =
                        map(y + h - self.view.1, img.height(), self.view.3).min(img.height());
                    img.crop_imm(
                        left,
                        top,
                        right.saturating_sub(left).max(1),
                        bottom.saturating_sub(top).max(1),
                    )
                }
                _ => return Ok(()),
            };
            self.edit.undo.push(std::mem::replace(img, next.into()));
            while self.edit.undo.len() > 1
                && self
                    .edit
                    .undo
                    .iter()
                    .map(|p| p.as_bytes().len())
                    .sum::<usize>()
                    > 192 * 1024 * 1024
            {
                self.edit.undo.remove(0);
            }
        }
        let (w, h) = img.dimensions();
        pic.meta[1].1 = format!("{w} × {h}");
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
        if self.crop.is_some_and(|r| r.2 != 0 || r.3 != 0) {
            self.transform("apply")?
        }
        let img = self.img().ok_or("Sin imagen")?;
        let target = if replace {
            if !matches!(
                ImageFormat::from_path(p),
                Ok(ImageFormat::Png | ImageFormat::Jpeg)
            ) {
                return Err("Reemplazar requiere un archivo PNG o JPEG".into());
            }
            p.to_path_buf()
        } else {
            let stem = p.file_stem().unwrap_or_default().to_string_lossy();
            let ext = if matches!(ImageFormat::from_path(p), Ok(ImageFormat::Jpeg)) {
                "jpg"
            } else {
                "png"
            };
            let Some(mut out) = rfd::FileDialog::new()
                .set_directory(p.parent().unwrap_or(Path::new(".")))
                .set_file_name(format!("{stem} (Editada).{ext}"))
                .add_filter("Imágenes", &["png", "jpg", "jpeg", "webp", "bmp", "tiff"])
                .save_file()
            else {
                return Ok(());
            };
            if out.extension().is_none() {
                out.set_extension(ext);
            }
            out
        };
        write_new(
            &target,
            img,
            replace,
            (!self.edit.strip_metadata).then_some(p),
        )?;
        self.open(vec![target]);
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
    assert_eq!(image::image_dimensions(file).unwrap(), (50, 30));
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
