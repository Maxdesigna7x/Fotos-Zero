use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use media_zero::*;
use std::{
    cmp::Ordering,
    fs::File,
    io::{BufReader, Seek, Write},
    os::unix::net::UnixDatagram,
};

pub const TYPES: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "apng", "webp", "gif", "bmp", "tif", "tiff", "ico", "qoi", "dds",
    "exr", "tga", "ppm", "pgm", "pnm", "pbm", "svg", "svgz", "avif", "heic", "heif", "jp2", "jxl",
    "xbm", "xpm", "j2k", "j2c", "hdr",
];

fn ext(p: &Path) -> String {
    p.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

/// Natural filename comparison (`IMG_2.jpg` before `IMG_10.jpg`), case-insensitive.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let sa = na.trim_start_matches('0');
                let sb = nb.trim_start_matches('0');
                match sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb)) {
                    Ordering::Equal => {
                        if na.len() != nb.len() {
                            return na.len().cmp(&nb.len());
                        }
                    }
                    ord => return ord,
                }
            }
            (Some(ca), Some(cb)) => {
                ia.next();
                ib.next();
                let ord = ca.to_lowercase().cmp(cb.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

pub fn scan_dir(dir: &Path) -> Vec<PathBuf> {
    let mut list: Vec<PathBuf> = dir
        .read_dir()
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let lossy = name.to_string_lossy();
            if lossy.starts_with('.') {
                return None;
            }
            let path = e.path();
            if !TYPES.contains(&ext(&path).as_str()) {
                return None;
            }
            // Use d_type from getdents64 (zero stat() syscalls for regular files).
            let is_file = match e.file_type() {
                Ok(ft) if ft.is_file() => true,
                Ok(ft) if ft.is_symlink() => path.is_file(),
                _ => false,
            };
            is_file.then_some(path)
        })
        .collect();
    list.sort_by(|a, b| natural_cmp(&title(a), &title(b)));
    list
}

pub fn siblings(p: &Path) -> Vec<PathBuf> {
    let mut list = p.parent().map(scan_dir).unwrap_or_default();
    if !list.iter().any(|f| f == p) {
        list.push(p.into());
        list.sort_by(|a, b| natural_cmp(&title(a), &title(b)));
    }
    list
}

pub struct Picture {
    pub stream: Option<crate::decode::Stream>,
    pub frames: Vec<(std::sync::Arc<DynamicImage>, Duration)>,
    pub meta: Vec<(String, String)>,
}

pub fn load(p: &Path) -> Fallible<Picture> {
    load_notifying(p, None)
}

pub fn load_notifying(p: &Path, notify: Option<UnixDatagram>) -> Fallible<Picture> {
    let read = || File::open(p).map(BufReader::new);
    let format = ImageReader::open(p)?.with_guessed_format()?.format();
    let tiff = format == Some(ImageFormat::Tiff);
    let (mut first, stream) = crate::decode::open_notifying(p, !tiff, notify)?;
    let exif = exif::Reader::new().read_from_container(&mut read()?);
    if tiff && let Ok(ex) = &exif {
        crate::metadata::decode_tiff(std::sync::Arc::make_mut(&mut first.0), ex)?;
    }
    let frames = vec![first];
    let img = &frames[0].0;
    let stat = p.metadata()?;
    let date = |t: std::io::Result<std::time::SystemTime>| {
        t.map(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("%d/%m/%y %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| "—".into())
    };
    let mut meta = vec![
        ("Carpeta".into(), p.parent().map(title).unwrap_or_default()),
        (
            "Tamaño de la imagen".into(),
            format!("{} × {}", img.width(), img.height()),
        ),
        (
            "Formato de la imagen".into(),
            format
                .map(|f| format!("{f:?}").to_uppercase())
                .unwrap_or_else(|| ext(p).to_uppercase()),
        ),
        (
            "Tamaño del archivo".into(),
            format!("{:.1} kB", stat.len() as f64 / 1000.),
        ),
        ("Fecha de creación".into(), date(stat.created())),
        ("Fecha de modificación".into(), date(stat.modified())),
    ];
    if let Ok(ex) = exif {
        use exif::Tag;
        for (tag, name) in [
            (Tag::DateTimeOriginal, "Fecha de captura"),
            (Tag::Artist, "Creador"),
            (Tag::Copyright, "Copyright"),
            (Tag::Software, "Software"),
            (Tag::ImageDescription, "Comentario"),
            (Tag::Orientation, "Orientación"),
            (Tag::Make, "Fabricante"),
            (Tag::Model, "Cámara"),
            (Tag::LensModel, "Objetivo"),
            (Tag::ExposureTime, "Exposición"),
            (Tag::FNumber, "Apertura"),
            (Tag::PhotographicSensitivity, "ISO"),
            (Tag::FocalLength, "Distancia focal"),
            (Tag::GPSLatitude, "Latitud"),
            (Tag::GPSLongitude, "Longitud"),
        ] {
            if let Some(f) = ex.get_field(tag, exif::In::PRIMARY) {
                meta.push((name.into(), f.display_value().with_unit(&ex).to_string()))
            }
        }
        if let (Some(lat), Some(lon)) = (
            gps(&ex, Tag::GPSLatitude, Tag::GPSLatitudeRef),
            gps(&ex, Tag::GPSLongitude, Tag::GPSLongitudeRef),
        ) {
            meta.push(("Coordenadas".into(), format!("{lat:.6},{lon:.6}")))
        }
        let resolution = |tag| -> Option<f64> {
            match &ex.get_field(tag, exif::In::PRIMARY)?.value {
                exif::Value::Rational(v) => Some(v.first()?.to_f64()),
                _ => None,
            }
        };
        let res_unit = ex
            .get_field(Tag::ResolutionUnit, exif::In::PRIMARY)
            .and_then(|f| f.value.get_uint(0));
        // ResolutionUnit == 1 means "no absolute unit" (aspect ratio only), not DPI.
        if res_unit != Some(1)
            && let (Some(mut x), Some(mut y)) =
                (resolution(Tag::XResolution), resolution(Tag::YResolution))
            && x > 0.
            && y > 0.
        {
            let orient = ex
                .get_field(Tag::Orientation, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
                .unwrap_or(1);
            if matches!(orient, 5..=8) {
                std::mem::swap(&mut x, &mut y);
            }
            let unit = if res_unit == Some(3) { 2.54 } else { 1. };
            meta.push((
                "Resolución".into(),
                format!("{:.1} × {:.1} DPI", x * unit, y * unit),
            ));
            meta.push((
                "Tamaño físico".into(),
                format!(
                    "{:.1} × {:.1} cm",
                    img.width() as f64 * 2.54 / (x * unit),
                    img.height() as f64 * 2.54 / (y * unit)
                ),
            ));
        }
    }
    if let Ok(mut decoder) = ImageReader::open(p)?.with_guessed_format()?.into_decoder() {
        let c = decoder.color_type();
        meta.push((
            "Canales".into(),
            format!(
                "{} · {} bits",
                if c.has_color() { "Color" } else { "Gris" },
                c.bits_per_pixel() / c.channel_count() as u16
            ),
        ));
        if c.has_alpha() {
            meta.push(("Transparencia".into(), "Canal alfa".into()))
        }
        if let Ok(Some(data)) = decoder.icc_profile() {
            meta.push((
                "Perfil ICC".into(),
                format!("{} bytes · salida sRGB", data.len()),
            ))
        }
        if let Ok(Some(data)) = decoder.xmp_metadata() {
            xmp(&data, &mut meta)
        }
    }
    meta.push((
        "URI".into(),
        Url::from_file_path(p)
            .map(|u| u.to_string())
            .unwrap_or_default(),
    ));
    Ok(Picture {
        frames,
        meta,
        stream,
    })
}

pub fn portal(id: &str, p: &Path, img: &DynamicImage, layout: &crate::print::Layout) -> Fallible {
    use ashpd::desktop::{
        open_uri::OpenFileRequest,
        print::*,
        wallpaper::{SetOn, WallpaperRequest},
    };
    use pdf_writer::{Content, Filter, Finish, Name, Pdf, Ref};
    pollster::block_on(async {
        match id {
            "other" => OpenFileRequest::default()
                .ask(true)
                .send_file(&File::open(p)?)
                .await?
                .response()?,
            "wall" => WallpaperRequest::default()
                .set_on(SetOn::Background)
                .show_preview(true)
                .build_file(&File::open(p)?)
                .await?
                .response()?,
            _ => {
                let proxy = PrintProxy::new().await?;
                let settings = proxy
                    .prepare_print(
                        None,
                        "Imprimir imagen",
                        Default::default(),
                        layout.setup(),
                        Default::default(),
                    )
                    .await?
                    .response()?;
                let [pw, ph, iw, ih, x, y, cx, cy, cw, ch] =
                    layout.geometry_with_clip(&settings.page_setup, (img.width(), img.height()))?;
                let mut pdf = Pdf::new();
                let [root, tree, page, pic, stream] = [1, 2, 3, 4, 5].map(Ref::new);
                let name = Name(b"Photo");
                pdf.catalog(root).pages(tree);
                pdf.pages(tree).kids([page]).count(1);
                let mut pg = pdf.page(page);
                pg.parent(tree)
                    .contents(stream)
                    .media_box(pdf_writer::Rect::new(0., 0., pw, ph));
                pg.resources().x_objects().pair(name, pic);
                pg.finish();
                let (w, h) = (img.width() as i32, img.height() as i32);

                // Flatten transparent pixels over white paper & compress as Q95 JPEG (20-30x smaller PDF!).
                let flattened = crate::edit::flatten_on_white(img);
                let mut jpeg_bytes = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 95)
                    .encode_image(&flattened)?;
                let mut obj = pdf.image_xobject(pic, &jpeg_bytes);
                obj.filter(Filter::DctDecode);
                obj.width(w).height(h).bits_per_component(8);
                obj.color_space().device_rgb();
                obj.finish();
                let mut content = Content::new();
                if layout.fill {
                    content.save_state();
                    content.rect(cx, cy, cw, ch).clip_nonzero().end_path();
                }
                content.transform([iw, 0., 0., ih, x, y]).x_object(name);
                if layout.fill {
                    content.restore_state();
                }
                pdf.stream(stream, &content.finish());
                let mut file = tempfile::tempfile()?;
                file.write_all(&pdf.finish())?;
                file.rewind()?;
                proxy
                    .print(
                        None,
                        "Fotos Zero",
                        &file,
                        PrintOptions::default().set_token(settings.token),
                    )
                    .await?
                    .response()?;
            }
        }
        Ok(())
    })
}

pub fn copy(img: &DynamicImage) -> Fallible {
    let mut data = std::io::Cursor::new(Vec::new());
    img.write_to(&mut data, ImageFormat::Png)?;
    let mut child = Command::new("wl-copy")
        .args(["--type", "image/png"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("Sin portapapeles")?
        .write_all(&data.into_inner())?;
    if !child.wait()?.success() {
        return Err("No se pudo copiar".into());
    }
    Ok(())
}

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    quick_xml::escape::unescape(s)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| s.to_owned())
}

fn xmp(data: &[u8], meta: &mut Vec<(String, String)>) {
    use quick_xml::{Reader, events::Event};
    if data.len() > 4_194_304 {
        return;
    }
    let mut reader = Reader::from_reader(data);
    let mut label = None;
    let mut text_buf = String::new();
    let name = |key: &[u8]| match key {
        b"creator" => Some("Creador"),
        b"rights" => Some("Copyright"),
        b"title" => Some("Título"),
        b"description" => Some("Comentario"),
        b"CreatorTool" => Some("Software"),
        b"CreateDate" => Some("Fecha original"),
        b"Rating" => Some("Valoración"),
        _ => None,
    };
    let mut add = |key: &str, s: &str| {
        let decoded = unescape_xml(s);
        let value = decoded.trim().chars().take(1000).collect::<String>();
        if !value.is_empty() && !meta.iter().any(|(k, _)| k == key) {
            meta.push((key.into(), value))
        }
    };
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if let Some(k) = name(e.local_name().as_ref()) {
                    label = Some(k);
                    text_buf.clear();
                }
                for attr in e.attributes().flatten() {
                    if let Some(k) = name(attr.key.local_name().as_ref())
                        && let Ok(text) = std::str::from_utf8(&attr.value)
                    {
                        add(k, text)
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                // Empty element has no closing End event; do NOT poison `label`!
                for attr in e.attributes().flatten() {
                    if let Some(k) = name(attr.key.local_name().as_ref())
                        && let Ok(text) = std::str::from_utf8(&attr.value)
                    {
                        add(k, text)
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if label.is_some()
                    && let Ok(text) = t.decode()
                {
                    text_buf.push_str(&text);
                }
            }
            Ok(Event::GeneralRef(g)) => {
                if label.is_some()
                    && let Ok(raw) = g.decode()
                {
                    if let Ok(Some(ch)) = g.resolve_char_ref() {
                        text_buf.push(ch);
                    } else if let Some(s) = quick_xml::escape::resolve_xml_entity(&raw) {
                        text_buf.push_str(s);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if let Some(key) = label {
                    if !text_buf.trim().is_empty() {
                        add(key, &text_buf);
                        text_buf.clear();
                    }
                    if name(e.local_name().as_ref()).is_some() {
                        label = None;
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

fn gps(ex: &exif::Exif, tag: exif::Tag, direction: exif::Tag) -> Option<f64> {
    let field = |t| ex.get_field(t, exif::In::PRIMARY);
    let exif::Value::Rational(v) = &field(tag)?.value else {
        return None;
    };
    let exif::Value::Ascii(d) = &field(direction)?.value else {
        return None;
    };
    let sign = if matches!(d.first()?.first()?, b'S' | b's' | b'W' | b'w') {
        -1.
    } else {
        1.
    };
    let deg = v.first()?.to_f64();
    let min = v.get(1).map_or(0.0, |r| r.to_f64());
    let sec = v.get(2).map_or(0.0, |r| r.to_f64());
    let value = sign * (deg + min / 60. + sec / 3600.);
    value.is_finite().then_some(value)
}

#[test]
fn nested_xmp() {
    let mut items = vec![];
    xmp(br#"<rdf:Description xmp:Rating="3"><dc:title/><dc:creator><rdf:Seq><rdf:li>Ana &amp; Bob</rdf:li></rdf:Seq></dc:creator></rdf:Description>"#, &mut items);
    assert_eq!(items[0].1, "3");
    assert_eq!(items[1], ("Creador".into(), "Ana & Bob".into()));
    assert_eq!(natural_cmp("IMG_2.jpg", "IMG_10.jpg"), Ordering::Less);
}
