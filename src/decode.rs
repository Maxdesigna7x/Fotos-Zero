//! The non-GTK Glycin ABI. Loader, image and frame are owned GObjects,
//! confined to one thread. Pixels are copied before releasing the frame.
use image::{DynamicImage, RgbImage, RgbaImage};
use media_zero::*;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::unix::ffi::OsStrExt,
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
    fn gly_image_next_frame(image: Ptr, error: *mut *mut Error) -> Ptr;
    fn gly_frame_get_width(frame: Ptr) -> u32;
    fn gly_frame_get_height(frame: Ptr) -> u32;
    fn gly_frame_get_stride(frame: Ptr) -> u32;
    fn gly_frame_get_memory_format(frame: Ptr) -> i32;
    fn gly_frame_get_delay(frame: Ptr) -> i64;
    fn gly_frame_get_buf_bytes(frame: Ptr) -> Ptr;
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
fn next(img: &Object) -> Fallible<Frame> {
    // SAFETY: img owns a GlyImage. Frame and its borrowed GBytes live
    // through the copy. Dimensions and stride are checked before slicing.
    unsafe {
        let mut err = null_mut();
        let f = Object::checked(gly_image_next_frame(img.0, &mut err), err)?;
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
        let img = if n == 3 {
            DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, pixels).ok_or("RGB incompleto")?)
        } else {
            DynamicImage::ImageRgba8(RgbaImage::from_raw(w, h, pixels).ok_or("RGBA incompleto")?)
        };
        let delay = Duration::from_micros(gly_frame_get_delay(f.0).max(0) as u64);
        Ok((Arc::new(img), delay))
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
pub fn open(path: &Path, convert: bool) -> Fallible<(Frame, Option<Stream>)> {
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
        loop {
            let frame = next(&img).map_err(|e| e.to_string());
            let still = frame.as_ref().map_or(true, |(_, d)| d.is_zero());
            if tx.send(frame).is_err() || still {
                break;
            }
        }
    });
    let first = rx.recv()??;
    let animated = !first.1.is_zero();
    Ok((first, animated.then_some(rx)))
}
