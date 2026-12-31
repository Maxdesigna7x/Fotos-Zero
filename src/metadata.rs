//! Only used at save time. Never edit source metadata in place. Glycin has
//! already applied orientation and converted the working pixels to sRGB.
use super::*;
use image::ImageFormat;
use lcms2::{ColorSpaceSignature, Intent, PixelFormat, Profile, Transform};
use std::{fs::File, process::Stdio};

fn exiv(command: &mut Command) -> Fallible<Vec<u8>> {
    let result = command
        .output()
        .map_err(|e| format!("Se necesita exiv2 para conservar los metadatos: {e}"))?;
    if !result.status.success() {
        return Err(format!(
            "No se guardó la imagen: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )
        .into());
    }
    Ok(result.stdout)
}

#[derive(Default)]
pub struct Metadata {
    // EXV may contain GPS and private comments. Keep it in a private directory.
    tags: Option<tempfile::TempDir>,
    icc: Vec<u8>,
    pixels: Option<DynamicImage>,
}

fn convert(img: &mut DynamicImage, from: &Profile, to: &Profile) -> Fallible {
    let fmt = if img.as_rgb8().is_some() {
        PixelFormat::RGB_8
    } else {
        PixelFormat::RGBA_8
    };
    let converter: Transform<u8, u8> = Transform::new_flags(
        from,
        fmt,
        to,
        fmt,
        Intent::RelativeColorimetric,
        lcms2::Flags::BLACKPOINT_COMPENSATION,
    )?;
    match img {
        DynamicImage::ImageRgb8(buf) => converter.transform_in_place(buf.as_mut()),
        DynamicImage::ImageRgba8(buf) => converter.transform_in_place(buf.as_mut()),
        _ => return Err("Píxeles incompatibles con el perfil ICC".into()),
    }
    Ok(())
}

// Glycin's TIFF loader doesn't expose all ICC tags. Read the first IFD
// directly, with Glycin's own conversion disabled for this format only.
pub fn decode_tiff(img: &mut DynamicImage, ex: &exif::Exif) -> Fallible {
    let Some(field) = ex.get_field(exif::Tag(exif::Context::Tiff, 0x8773), exif::In::PRIMARY)
    else {
        return Ok(());
    };
    let bytes = match &field.value {
        exif::Value::Undefined(b, _) | exif::Value::Byte(b) => b,
        _ => return Ok(()),
    };
    if let Ok(profile) = Profile::new_icc(bytes)
        && profile.color_space() == ColorSpaceSignature::RgbData
    {
        convert(img, &profile, &Profile::new_srgb())?;
    }
    Ok(())
}

impl Metadata {
    pub fn prepare(source: Option<&Path>, img: &DynamicImage, kind: ImageFormat) -> Fallible<Self> {
        let mut data = Self::default();
        let Some(source) = source else {
            return Ok(data);
        };
        if kind == ImageFormat::Bmp {
            return Ok(data);
        }
        let source = std::path::absolute(source)?;
        let format = image::ImageReader::open(&source)?
            .with_guessed_format()?
            .format();
        let ext = source
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if !matches!(
            format,
            Some(
                ImageFormat::Png
                    | ImageFormat::Jpeg
                    | ImageFormat::WebP
                    | ImageFormat::Tiff
                    | ImageFormat::Avif
            )
        ) && !matches!(ext.as_str(), "heic" | "heif" | "jp2" | "jxl" | "avif")
        {
            return Ok(data);
        }

        let dir = tempfile::tempdir()?;
        let tags = dir.path().join("metadata.exv");
        exiv(
            Command::new("exiv2")
                .arg("-eeixc-")
                .arg(&source)
                .stdout(File::create(&tags)?),
        )?;
        // Empty EXV consists of a seven-byte header and the EOI marker.
        if tags.metadata()?.len() > 9 {
            exiv(Command::new("exiv2").arg("-dt").arg(&tags))?;
            let (w, h) = img.dimensions();
            let mut update = Command::new("exiv2");
            // Exclude offsets, compression and thumbnail data tied to old pixels.
            for key in [
                "NewSubfileType",
                "StripOffsets",
                "StripByteCounts",
                "RowsPerStrip",
                "Compression",
                "BitsPerSample",
                "SamplesPerPixel",
                "PhotometricInterpretation",
                "YCbCrSubSampling",
                "ReferenceBlackWhite",
                "InterColorProfile",
                "TileOffsets",
                "TileByteCounts",
                "JPEGInterchangeFormat",
                "JPEGInterchangeFormatLength",
                "PlanarConfiguration",
                "ExtraSamples",
                "ImageWidth",
                "ImageLength",
            ] {
                update.arg(format!("-Mdel Exif.Image.{key}"));
            }
            update
                .args([
                    "-Mdel Xmp.xmp.Thumbnails",
                    "-Mset Exif.Image.Orientation Short 1",
                ])
                .arg(format!("-Mset Exif.Photo.PixelXDimension Long {w}"))
                .arg(format!("-Mset Exif.Photo.PixelYDimension Long {h}"));
            let xmp = exiv(Command::new("exiv2").arg("-px").arg(&tags))?;
            if !xmp.is_empty() {
                update.args(["-M", "set Xmp.tiff.Orientation 1"]);
                for (key, n) in [
                    ("tiff.ImageWidth", w),
                    ("tiff.ImageLength", h),
                    ("exif.PixelXDimension", w),
                    ("exif.PixelYDimension", h),
                ] {
                    update.arg(format!("-Mset Xmp.{key} {n}"));
                }
            }
            exiv(update.arg(&tags))?;
            data.tags = Some(dir);
        }
        // -pC may fail on JP2 with an enumerated color space. Extraction
        // distinguishes that case from a corrupt embedded profile.
        let profile = Command::new("exiv2").arg("-eC-").arg(&source).output()?;
        data.icc = match profile.status.code() {
            Some(0) => profile.stdout,
            Some(254) => Vec::new(), // Exiv2 returns -2 for absent profiles
            _ => {
                return Err(format!(
                    "No se pudo extraer el perfil de color: {}",
                    String::from_utf8_lossy(&profile.stderr)
                )
                .into());
            }
        };
        if !data.icc.is_empty() {
            let profile = Profile::new_icc(&data.icc)?;
            let srgb = Profile::new_srgb();
            if profile.color_space() == ColorSpaceSignature::RgbData {
                let mut output = img.clone();
                convert(&mut output, &srgb, &profile)?;
                data.pixels = Some(output);
            } else {
                // Gray and CMYK profiles cannot describe the RGB export.
                data.icc = srgb.icc()?;
            }
        }
        Ok(data)
    }
    pub fn pixels<'a>(&'a self, original: &'a DynamicImage) -> &'a DynamicImage {
        self.pixels.as_ref().unwrap_or(original)
    }
    // Exiv2 0.28.9 emits an empty iCCP keyword when adding a new
    // profile to PNG. Use the PNG encoder so readers accept the chunk.
    pub fn png_profile(&self) -> &[u8] {
        &self.icc
    }
    pub fn embed(&self, target: &Path, kind: ImageFormat) -> Fallible {
        if let Some(dir) = &self.tags {
            let insert = match kind {
                ImageFormat::WebP => "-iex-",
                ImageFormat::Tiff => "-ieix-",
                _ => "-ieixc-",
            };
            exiv(
                Command::new("exiv2")
                    .arg(insert)
                    .arg(target)
                    .stdin(File::open(dir.path().join("metadata.exv"))?),
            )?;
        }
        if !self.icc.is_empty() && kind != ImageFormat::Png {
            use std::io::{Seek, Write};
            let mut bytes = tempfile::tempfile()?;
            bytes.write_all(&self.icc)?;
            bytes.rewind()?;
            exiv(
                Command::new("exiv2")
                    .arg("-iC-")
                    .arg(target)
                    .stdin(Stdio::from(bytes)),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::write_new;

    #[test]
    fn rotated_photo_preserves_tags_and_color() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("cámara original.jpg");
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            80,
            60,
            image::Rgb([175, 73, 42]),
        ));
        write_new(&original, &img, false, None).unwrap();
        exiv(
            Command::new("exiv2")
                .args([
                    "-Mset Exif.Image.Artist Fotógrafo",
                    "-Mset Exif.Image.Orientation Short 6",
                    "-Mset Exif.Photo.DateTimeOriginal 2022:03:04 15:16:17",
                    "-Mset Exif.GPSInfo.GPSLatitudeRef N",
                    "-Mset Exif.GPSInfo.GPSLatitude Rational 23/1 7/1 12/1",
                    "-Mset Exif.GPSInfo.GPSLongitudeRef W",
                    "-Mset Exif.GPSInfo.GPSLongitude Rational 82/1 22/1 10/1",
                    "-Mset Exif.Photo.PixelXDimension 80",
                    "-Mset Exif.Photo.PixelYDimension 60",
                    "-Mset Iptc.Application2.Caption Retrato",
                    "-Mset Xmp.dc.title Prueba",
                    "-Mset Xmp.tiff.Orientation 6",
                ])
                .arg(&original),
        )
        .unwrap();
        let icc = std::fs::read("/usr/share/color/icc/colord/AdobeRGB1998.icc")
            .unwrap_or_else(|_| Profile::new_srgb().icc().unwrap());
        let profile = dir.path().join("prueba.icc");
        std::fs::write(&profile, &icc).unwrap();
        exiv(
            Command::new("exiv2")
                .arg("-iC-")
                .arg(&original)
                .stdin(File::open(profile).unwrap()),
        )
        .unwrap();
        let before = std::fs::read(&original).unwrap();
        let source = load(&original).unwrap();
        assert_eq!(source.frames[0].0.dimensions(), (60, 80));
        let edited = source.frames[0].0.crop_imm(0, 0, 40, 70);
        for ext in ["jpg", "png", "webp", "tiff"] {
            let out = dir.path().join(format!("editada.{ext}"));
            write_new(&out, &edited, false, Some(&original)).unwrap();
            let tags = String::from_utf8_lossy(
                &exiv(Command::new("exiv2").arg("-Pkv").arg(&out)).unwrap(),
            )
            .into_owned();
            for item in [
                "Fotógrafo",
                "2022:03:04 15:16:17",
                "Prueba",
                "Exif.GPSInfo.GPSLatitude",
                "Exif.GPSInfo.GPSLongitude",
            ] {
                assert!(tags.contains(item), "{ext} {item} {tags}");
            }
            if ext != "webp" {
                assert!(tags.contains("Retrato"), "{ext} {tags}")
            }
            for (key, value) in [
                ("Exif.Image.Orientation", "1"),
                ("Xmp.tiff.Orientation", "1"),
                ("Exif.Photo.PixelXDimension", "40"),
                ("Exif.Photo.PixelYDimension", "70"),
            ] {
                assert!(
                    tags.lines()
                        .any(|s| s.starts_with(key) && s.split_whitespace().last() == Some(value)),
                    "{ext}: {key} {tags}"
                )
            }
            assert_eq!(
                exiv(Command::new("exiv2").arg("-pC").arg(&out)).unwrap(),
                icc,
                "{ext}"
            );
            let check = load(&out).unwrap();
            let decoded = &check.frames[0].0;
            assert_eq!(decoded.dimensions(), (40, 70), "{ext}");
            assert!(
                decoded.to_rgb8().get_pixel(10, 10)[0]
                    .abs_diff(edited.to_rgb8().get_pixel(10, 10)[0])
                    < 10,
                "{ext}"
            );
        }
        let private = dir.path().join("sin datos.png");
        write_new(&private, &edited, false, None).unwrap();
        assert!(
            exiv(Command::new("exiv2").arg("-pa").arg(&private))
                .unwrap()
                .is_empty()
        );
        assert_eq!(before, std::fs::read(&original).unwrap());
    }
}
