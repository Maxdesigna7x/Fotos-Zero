//! The non-GTK Glycin ABI. Loader, image and frame are owned GObjects,
//! confined to one thread. Pixels are copied before releasing the frame.
use image::{DynamicImage, RgbImage, RgbaImage};
use media_zero::*;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::unix::{ffi::OsStrExt, net::UnixDatagram},
    ptr::null_mut,
    sync::{Arc, mpsc},
};

type Ptr = *mut c_void;

#[repr(C)]
struct Error {
    domain: u32,
    code: i32,
    message: *const c_char,
}

#[repr(C)]
struct GlyCicp {
    color_primaries: u8,
    transfer_characteristics: u8,
    matrix_coefficients: u8,
    video_full_range_flag: u8,
}

#[link(name = "gio-2.0")]
#[link(name = "glib-2.0")]
#[link(name = "gobject-2.0")]
#[link(name = "glycin-2")]
unsafe extern "C" {
    fn g_file_new_for_path(path: *const c_char) -> Ptr;
    fn g_object_unref(p: Ptr);
    fn g_bytes_get_data(p: Ptr, len: *mut usize) -> *const u8;
    fn g_error_free(err: *mut Error);
    fn gly_loader_new(file: Ptr) -> Ptr;
    fn gly_loader_set_accepted_memory_formats(loader: Ptr, formats: u32);
    fn gly_loader_set_color_convert_icc_srgb(loader: Ptr, on: i32);
    fn gly_loader_load(loader: Ptr, error: *mut *mut Error) -> Ptr;
    fn gly_frame_request_new() -> Ptr;
    fn gly_frame_request_set_loop_animation(req: Ptr, loop_animation: i32);
    fn gly_image_get_specific_frame(image: Ptr, req: Ptr, error: *mut *mut Error) -> Ptr;
    fn gly_loader_error_quark() -> u32;
    fn gly_frame_get_width(frame: Ptr) -> u32;
    fn gly_frame_get_height(frame: Ptr) -> u32;
    fn gly_frame_get_stride(frame: Ptr) -> u32;
    fn gly_frame_get_memory_format(frame: Ptr) -> i32;
    fn gly_frame_get_delay(frame: Ptr) -> i64;
    fn gly_frame_get_buf_bytes(frame: Ptr) -> Ptr;
    fn gly_frame_get_color_cicp(frame: Ptr) -> *mut GlyCicp;
    fn gly_cicp_free(cicp: *mut GlyCicp);
}

struct Object(Ptr);
impl Drop for Object {
    fn drop(&mut self) {
        unsafe { g_object_unref(self.0) }
    }
}
impl Object {
    fn checked(p: Ptr, e: *mut Error) -> Fallible<Self> {
        if !e.is_null() {
            let message = unsafe { CStr::from_ptr((*e).message).to_string_lossy().into_owned() };
            unsafe { g_error_free(e) };
            return Err(message.into());
        }
        if p.is_null() {
            return Err("No se pudo leer la imagen".into());
        }
        Ok(Self(p))
    }
}

pub type Frame = (Arc<DynamicImage>, Duration);
pub type Stream = mpsc::Receiver<Result<Frame, String>>;

#[inline]
fn srgb_eotf(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn srgb_oetf(l: f32) -> f32 {
    let l = l.clamp(0.0, 1.0);
    if l <= 0.0031308 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
fn pq_eotf(v: f32) -> f32 {
    const M1: f32 = 0.15930176;
    const M2: f32 = 78.84375;
    const C1: f32 = 0.8359375;
    const C2: f32 = 18.851563;
    const C3: f32 = 18.6875;
    let vp = v.clamp(0.0, 1.0).powf(1.0 / M2);
    let num = (vp - C1).max(0.0);
    let den = (C2 - C3 * vp).max(1e-6);
    // 10000 nits peak -> normalize relative to 203 nits SDR reference white with gentle Reinhard roll-off.
    let nits = (num / den).powf(1.0 / M1) * 10000.0;
    let y = nits / 203.0;
    y / (1.0 + y * 0.25)
}

#[inline]
fn hlg_eotf(v: f32) -> f32 {
    const A: f32 = 0.17883277;
    const B: f32 = 0.28466892;
    const C: f32 = 0.559_910_7;
    let v = v.clamp(0.0, 1.0);
    let lin = if v <= 0.5 {
        (v * v) / 3.0
    } else {
        (((v - C) / A).exp() + B) / 12.0
    };
    lin / (1.0 + lin * 0.2)
}

/// Convert Display P3 (primaries=12) or BT.2020 (primaries=9) or PQ/HLG transfer CICP frames to sRGB.
fn convert_cicp_to_srgb(pixels: &mut [u8], stride_px: usize, cicp: &GlyCicp) {
    let primaries = cicp.color_primaries;
    let transfer = cicp.transfer_characteristics;
    // Standard sRGB (primaries 1 or 2/unspecified, transfer 13 or 1 or 2) needs no conversion.
    let wide_gamut = matches!(primaries, 9 | 12);
    let hdr_transfer = matches!(transfer, 16 | 18);
    if !wide_gamut && !hdr_transfer {
        return;
    }

    // Build 256-entry EOTF LUT to avoid per-pixel powf in the hot loop.
    let mut eotf = [0.0f32; 256];
    for (i, slot) in eotf.iter_mut().enumerate() {
        let v = i as f32 / 255.0;
        *slot = match transfer {
            16 => pq_eotf(v),
            18 => hlg_eotf(v),
            8 => v, // Linear
            _ => srgb_eotf(v),
        };
    }

    // Linear RGB -> Linear sRGB 3x3 chromatic adaptation matrices (D65).
    let mat: [f32; 9] = match primaries {
        // Display P3 -> sRGB
        12 => [
            1.2249401, -0.2249402, 0.0,
            -0.0420569, 1.042_057, 0.0,
            -0.0196376, -0.0786361, 1.0982736,
        ],
        // BT.2020 -> sRGB
        9 => [
            1.660_491, -0.5876411, -0.0728499,
            -0.1245505, 1.1328999, -0.0083494,
            -0.0181508, -0.1005789, 1.1187297,
        ],
        _ => [
            1.0, 0.0, 0.0,
            0.0, 1.0, 0.0,
            0.0, 0.0, 1.0,
        ],
    };

    for px in pixels.chunks_exact_mut(stride_px) {
        let r = eotf[px[0] as usize];
        let g = eotf[px[1] as usize];
        let b = eotf[px[2] as usize];
        let sr = mat[0] * r + mat[1] * g + mat[2] * b;
        let sg = mat[3] * r + mat[4] * g + mat[5] * b;
        let sb = mat[6] * r + mat[7] * g + mat[8] * b;
        px[0] = (srgb_oetf(sr) * 255.0).round() as u8;
        px[1] = (srgb_oetf(sg) * 255.0).round() as u8;
        px[2] = (srgb_oetf(sb) * 255.0).round() as u8;
    }
}

enum NextFrame {
    Frame(Frame),
    EndOfAnimation,
}

fn next(img: &Object, convert_color: bool, loop_animation: bool) -> Fallible<NextFrame> {
    // SAFETY: img owns a GlyImage. Frame and its borrowed GBytes live
    // through the copy. Dimensions and stride are checked before slicing.
    unsafe {
        let req = Object::checked(gly_frame_request_new(), null_mut())?;
        gly_frame_request_set_loop_animation(req.0, loop_animation as i32);
        let mut err = null_mut();
        let ptr = gly_image_get_specific_frame(img.0, req.0, &mut err);
        if !err.is_null() {
            let domain = (*err).domain;
            let code = (*err).code;
            if domain == gly_loader_error_quark() && code == 2 {
                // GLY_LOADER_ERROR_NO_MORE_FRAMES: reached end of one full animation cycle.
                g_error_free(err);
                return Ok(NextFrame::EndOfAnimation);
            }
        }
        let f = Object::checked(ptr, err)?;
        let w = gly_frame_get_width(f.0);
        let h = gly_frame_get_height(f.0);
        let n = match gly_frame_get_memory_format(f.0) {
            5 => 4,
            7 => 3,
            _ => return Err("Formato de píxel no admitido".into()),
        };
        let stride = gly_frame_get_stride(f.0) as usize;
        let row = w as usize * n;
        let bytes = gly_frame_get_buf_bytes(f.0);
        let mut len = 0;
        if bytes.is_null() {
            return Err("Fotograma vacío".into());
        }
        let data = g_bytes_get_data(bytes, &mut len);
        if data.is_null()
            || w == 0
            || h == 0
            || stride < row
            || stride.checked_mul(h as usize).is_none_or(|s| s > len)
            || len > 1024 * 1024 * 1024
        {
            return Err("Dimensiones inválidas o demasiado grandes".into());
        }
        let src = std::slice::from_raw_parts(data, len);
        let mut pixels = Vec::with_capacity(row * h as usize);
        for line in src.chunks_exact(stride).take(h as usize) {
            pixels.extend_from_slice(&line[..row])
        }
        if convert_color {
            let cicp_ptr = gly_frame_get_color_cicp(f.0);
            if !cicp_ptr.is_null() {
                convert_cicp_to_srgb(&mut pixels, n, &*cicp_ptr);
                gly_cicp_free(cicp_ptr);
            }
        }
        let img = if n == 3 {
            DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, pixels).ok_or("RGB incompleto")?)
        } else {
            DynamicImage::ImageRgba8(RgbaImage::from_raw(w, h, pixels).ok_or("RGBA incompleto")?)
        };
        let delay = Duration::from_micros(gly_frame_get_delay(f.0).max(0) as u64);
        Ok(NextFrame::Frame((Arc::new(img), delay)))
    }
}

fn start(path: &Path, convert: bool) -> Fallible<Object> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: each object is checked before being supplied to the next call.
    unsafe {
        let file = Object::checked(g_file_new_for_path(path.as_ptr()), null_mut())?;
        let loader = Object::checked(gly_loader_new(file.0), null_mut())?;
        gly_loader_set_accepted_memory_formats(loader.0, (1 << 5) | (1 << 7));
        gly_loader_set_color_convert_icc_srgb(loader.0, convert as i32);
        let mut err = null_mut();
        Object::checked(gly_loader_load(loader.0, &mut err), err)
    }
}

pub fn open_notifying(
    path: &Path,
    convert: bool,
    notify: Option<UnixDatagram>,
) -> Fallible<(Frame, Option<Stream>)> {
    let path = path.to_owned();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let img = match start(&path, convert) {
            Ok(i) => i,
            Err(e) => {
                let _ = tx.send(Err(e.to_string()));
                return;
            }
        };
        let mut first_sent = false;
        let mut cached_bytes: usize = 0;
        loop {
            let loop_anim = cached_bytes > crate::ANIM_CACHE_BUDGET_BYTES;
            let frame = match next(&img, convert, loop_anim) {
                Ok(NextFrame::Frame(f)) => {
                    cached_bytes = cached_bytes.saturating_add(f.0.as_bytes().len());
                    Ok(f)
                }
                Ok(NextFrame::EndOfAnimation) => {
                    if let Some(ref sock) = notify {
                        let _ = sock.send(&[1]);
                    }
                    break;
                }
                Err(e) => Err(e.to_string()),
            };
            let still = frame.as_ref().map_or(true, |(_, d)| d.is_zero());
            if tx.send(frame).is_err() {
                break;
            }
            if first_sent
                && let Some(ref sock) = notify
            {
                let _ = sock.send(&[1]);
            }
            first_sent = true;
            if still {
                break;
            }
        }
    });
    let first = rx.recv()??;
    let animated = !first.1.is_zero();
    Ok((first, animated.then_some(rx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animated_gif_terminates_after_single_cycle_for_ram_cache() {
        let dir = tempfile::tempdir().unwrap();
        let gif_path = dir.path().join("anim.gif");
        // Build a real 3-frame looping GIF using `image`'s GifEncoder.
        {
            use image::{Delay, Frame as ImgFrame, Rgba, RgbaImage, codecs::gif::{GifEncoder, Repeat}};
            let file = std::fs::File::create(&gif_path).unwrap();
            let mut enc = GifEncoder::new(file);
            enc.set_repeat(Repeat::Infinite).unwrap();
            for color in [
                Rgba([255, 0, 0, 255]),
                Rgba([0, 255, 0, 255]),
                Rgba([0, 0, 255, 255]),
            ] {
                let img = RgbaImage::from_pixel(16, 16, color);
                enc.encode_frame(ImgFrame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(50, 1)))
                    .unwrap();
            }
        }
        let (first, stream) = open_notifying(&gif_path, true, None).unwrap();
        assert!(!first.1.is_zero(), "animated GIF must have non-zero delay");
        let rx = stream.expect("animated GIF must return stream");
        let mut count = 1usize;
        while let Ok(res) = rx.recv_timeout(Duration::from_secs(3)) {
            res.expect("valid GIF frame");
            count += 1;
            assert!(count <= 10, "animation must stop after 1 cycle (got {count} frames — infinite loop leak!)");
        }
        assert_eq!(count, 3, "expected exactly 3 frames before stream closes");
    }
}
