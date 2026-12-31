//! Interactive resize always draws the current viewport. A lazy mipmap pyramid
//! and reused SIMD Resizer accelerate downscaling by 4-16x with premultiplied alpha
//! (zero dark halos around transparent edges) and instant pan blitting.
use fast_image_resize::{
    FilterType, MulDiv, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use image::{DynamicImage, GenericImageView};
use media_zero::*;
use std::{
    os::{fd::AsRawFd, unix::net::UnixDatagram},
    sync::{Arc, Weak, mpsc},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct View {
    pub crop: Rect,
    pub size: (i32, i32),
    pub output: (i32, i32),
}

struct Work {
    serial: u64,
    source: Arc<DynamicImage>,
    view: View,
    wait: bool,
}

struct MipLevel {
    w: u32,
    h: u32,
    data: Vec<u8>,
}

struct MipCache {
    source_weak: Option<Weak<DynamicImage>>,
    source_dims: (u32, u32),
    levels: Vec<MipLevel>,
    resizer: Resizer,
    mul_div: MulDiv,
}

impl MipCache {
    fn new() -> Self {
        Self {
            source_weak: None,
            source_dims: (0, 0),
            levels: Vec::new(),
            resizer: Resizer::new(),
            mul_div: MulDiv::default(),
        }
    }

    fn ensure_mips(&mut self, source: &Arc<DynamicImage>) {
        let (w, h) = source.dimensions();
        if self.source_dims == (w, h)
            && self
                .source_weak
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|prev| Arc::ptr_eq(&prev, source))
        {
            return;
        }
        self.source_weak = Some(Arc::downgrade(source));
        self.source_dims = (w, h);
        self.levels.clear();
        if w < 512 && h < 512 {
            return;
        }
        let (buf, n, fmt) = rgb(source);
        // Level 0 source (premultiplied if RGBA8 so mipmaps never bleed dark halos)
        let mut cur_w = w;
        let mut cur_h = h;
        let mut cur_data: Vec<u8>;
        if n == 4 {
            cur_data = buf.to_vec();
            if let Ok(mut img) = Image::from_slice_u8(cur_w, cur_h, &mut cur_data, fmt) {
                let _ = self.mul_div.multiply_alpha_inplace(&mut img);
            }
        } else {
            cur_data = Vec::new();
        }
        // Build 2x mipmap chain down to ~256px on the longest edge (~33% extra RAM, ~8ms SIMD).
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Box));
        for level_idx in 0..5 {
            let nw = (cur_w / 2).max(1);
            let nh = (cur_h / 2).max(1);
            if nw < 128 && nh < 128 {
                break;
            }
            let src_slice = if level_idx == 0 && n == 3 {
                buf
            } else {
                cur_data.as_slice()
            };
            let Ok(src_ref) = ImageRef::new(cur_w, cur_h, src_slice, fmt) else {
                break;
            };
            let mut dst = Image::new(nw, nh, fmt);
            if self.resizer.resize(&src_ref, &mut dst, &opts).is_err() {
                break;
            }
            let next_data = dst.into_vec();
            cur_w = nw;
            cur_h = nh;
            cur_data = next_data.clone();
            self.levels.push(MipLevel {
                w: nw,
                h: nh,
                data: next_data,
            });
            if nw <= 320 && nh <= 320 {
                break;
            }
        }
    }

    fn refine(&mut self, job: &Work) -> Option<Vec<u32>> {
        let v = job.view;
        if v.output.0 <= 0 || v.output.1 <= 0 || v.size.0 <= 0 || v.size.1 <= 0 {
            return None;
        }
        let (w, h) = job.source.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        let (buf, n, fmt) = rgb(&job.source);
        let Rect(x, y, rw, rh) = v.crop;
        if rw <= 0 || rh <= 0 {
            return None;
        }

        // Compute physical full display dimensions (accounting for HiDPI buffer scale k = output / crop).
        let phys_w = ((v.size.0 as f64) * (v.output.0 as f64 / rw as f64))
            .round()
            .max(1.0) as i32;
        let phys_h = ((v.size.1 as f64) * (v.output.1 as f64 / rh as f64))
            .round()
            .max(1.0) as i32;

        // Only build mipmap pyramid when physically downscaling substantially.
        let scale_ratio = (phys_w as f64 / w as f64).min(phys_h as f64 / h as f64);
        if scale_ratio < 0.65 && (w >= 512 || h >= 512) {
            self.ensure_mips(&job.source);
        }

        // Pick the smallest mip level whose full dimensions are still >= physical target display size.
        let chosen_mip = if scale_ratio < 0.65 {
            self.levels
                .iter()
                .rev()
                .find(|m| m.w as i32 >= phys_w && m.h as i32 >= phys_h)
        } else {
            None
        };

        let mut premul_owned: Vec<u8>;
        let (src_w, src_h, src_slice, already_premul) = if let Some(mip) = chosen_mip {
            (mip.w, mip.h, mip.data.as_slice(), n == 4)
        } else if n == 4 {
            // Premultiply only when RGBA to avoid dark border halos on convolution.
            premul_owned = buf.to_vec();
            if let Ok(mut img) = Image::from_slice_u8(w, h, &mut premul_owned, fmt) {
                let _ = self.mul_div.multiply_alpha_inplace(&mut img);
            }
            (w, h, premul_owned.as_slice(), true)
        } else {
            (w, h, buf, false)
        };

        let src = ImageRef::new(src_w, src_h, src_slice, fmt).ok()?;
        let mut out = Image::new(v.output.0 as u32, v.output.1 as u32, fmt);
        let fx = src_w as f64 / v.size.0 as f64;
        let fy = src_h as f64 / v.size.1 as f64;
        let sx = (x.max(0) as f64 * fx).clamp(0.0, (src_w as f64 - 1.0).max(0.0));
        let sy = (y.max(0) as f64 * fy).clamp(0.0, (src_h as f64 - 1.0).max(0.0));
        let sw = (rw as f64 * fx).clamp(1.0, (src_w as f64 - sx).max(1.0));
        let sh = (rh as f64 * fy).clamp(1.0, (src_h as f64 - sy).max(1.0));

        let filter = if chosen_mip.is_some() || scale_ratio < 1.0 {
            FilterType::CatmullRom
        } else {
            FilterType::Bilinear
        };
        let options = ResizeOptions::new()
            .crop(sx, sy, sw, sh)
            .resize_alg(ResizeAlg::Convolution(filter));
        self.resizer.resize(&src, &mut out, &options).ok()?;

        // Because BG_PHOTO is pure opaque black (0xff000000), premultiplied RGBA
        // composited onto BG_PHOTO is simply (0xff << 24) | (pr << 16) | (pg << 8) | pb!
        if n == 3 {
            Some(
                out.buffer()
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|p| u32::from_be_bytes([255, p[0], p[1], p[2]]))
                    .collect(),
            )
        } else if already_premul {
            Some(
                out.buffer()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| u32::from_be_bytes([255, p[0], p[1], p[2]]))
                    .collect(),
            )
        } else {
            Some(
                out.buffer()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| pixel(p, 4))
                    .collect(),
            )
        }
    }
}

pub struct Scaler {
    serial: u64,
    view: Option<View>,
    pixels: Option<Vec<u32>>,
    tx: mpsc::Sender<Work>,
    rx: mpsc::Receiver<(u64, Vec<u32>)>,
    wake: UnixDatagram,
}

fn rgb(source: &DynamicImage) -> (&[u8], usize, PixelType) {
    if let Some(buf) = source.as_rgb8() {
        (buf.as_raw(), 3, PixelType::U8x3)
    } else {
        (
            source.as_rgba8().expect("normalized RGBA8").as_raw(),
            4,
            PixelType::U8x4,
        )
    }
}

#[inline]
fn pixel(p: &[u8], n: usize) -> u32 {
    let val = u32::from_be_bytes([255, p[0], p[1], p[2]]);
    if n == 3 || p[3] == 255 {
        val
    } else {
        mix(crate::BG_PHOTO, val, p[3] as u32)
    }
}

impl Scaler {
    #[cfg(test)]
    pub fn ready(&self) -> bool {
        self.pixels.is_some()
    }
    pub fn new() -> Self {
        let (tx, work) = mpsc::channel::<Work>();
        let (done, rx) = mpsc::sync_channel(1);
        let (wake, notify) = UnixDatagram::pair().unwrap();
        wake.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let mut cache = MipCache::new();
            while let Ok(mut job) = work.recv() {
                while job.wait {
                    match work.recv_timeout(Duration::from_millis(16)) {
                        Ok(new) => job = new,
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(_) => return,
                    }
                }
                if let Some(pixels) = cache.refine(&job) {
                    if done.send((job.serial, pixels)).is_err() {
                        return;
                    }
                    let _ = notify.send(&[1]);
                }
            }
        });
        Self {
            serial: 0,
            view: None,
            pixels: None,
            tx,
            rx,
            wake,
        }
    }
    pub fn clear(&mut self) {
        self.serial += 1;
        self.view = None;
        self.pixels = None
    }
    pub fn poll(&mut self, u: &mut Ui, fds: &mut Vec<libc::pollfd>) {
        fds.push(libc::pollfd {
            fd: self.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let mut drained = [0u8; 64];
        while self.wake.recv(&mut drained).is_ok() {}
        while let Ok((serial, pixels)) = self.rx.try_recv() {
            if serial == self.serial {
                self.pixels = Some(pixels);
                u.dirty()
            }
        }
    }
    pub fn draw(
        &mut self,
        c: &mut Canvas,
        src: &Arc<DynamicImage>,
        v: View,
        x: i32,
        y: i32,
        animated: bool,
    ) {
        if v.output.0 <= 0 || v.output.1 <= 0 || v.size.0 <= 0 || v.size.1 <= 0 {
            return;
        }
        let (w, h) = src.dimensions();
        if w == 0 || h == 0 {
            return;
        }
        if self.view != Some(v) {
            let wait = self.view.is_some();
            self.clear();
            self.view = Some(v);
            if !animated {
                let _ = self.tx.send(Work {
                    serial: self.serial,
                    source: src.clone(),
                    view: v,
                    wait,
                });
            }
        }
        let stride = c.stride() as usize;
        let (ow, oh) = (v.output.0 as usize, v.output.1 as usize);
        let max_y = (c.h * c.k) as usize;
        if x < 0 || y < 0 || x as usize + ow > stride || y as usize + oh > max_y {
            return;
        }
        let start = y as usize * stride + x as usize;
        if let Some(p) = &self.pixels
            && p.len() == ow * oh
        {
            for (row, s) in p.chunks_exact(ow).enumerate() {
                let at = start + row * stride;
                c.p[at..at + ow].copy_from_slice(s)
            }
            return;
        }
        // Fast instant preview sampling only visible pixels.
        let (buf, n, _) = rgb(src);
        let crop_x = v.crop.0.max(0) as u64;
        let crop_y = v.crop.1.max(0) as u64;
        let size_x = v.size.0.max(1) as u64;
        let size_y = v.size.1.max(1) as u64;
        let k = c.k.max(1) as u64;
        let sample = |i: usize, off: u64, len: u64, dim: u32| {
            (((2 * (off * k + i as u64) + 1) * dim as u64) / (2 * len * k))
                .min(dim as u64 - 1) as usize
        };
        let cols: Vec<_> = (0..ow)
            .map(|i| sample(i, crop_x, size_x, w) * n)
            .collect();
        for row in 0..oh {
            let s = sample(row, crop_y, size_y, h) * w as usize * n;
            let line = &buf[s..s + w as usize * n];
            let at = start + row * stride;
            for (d, &col) in c.p[at..at + ow].iter_mut().zip(&cols) {
                *d = pixel(&line[col..], n)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidpi_1to1_does_not_downsample_to_half_mip() {
        // 1024x1024 alternating vertical white/black 1px stripes.
        // At logical 512x512 with HiDPI k=2 (physical output 1024x1024),
        // pixels must stay sharp black/white (NOT averaged to ~128 grey by a 512x512 mipmap!).
        let mut raw = vec![0u8; 1024 * 1024 * 3];
        for y in 0..1024 {
            for x in 0..1024 {
                let v = if x % 2 == 0 { 255u8 } else { 0u8 };
                let idx = (y * 1024 + x) * 3;
                raw[idx] = v;
                raw[idx + 1] = v;
                raw[idx + 2] = v;
            }
        }
        let img = Arc::new(DynamicImage::ImageRgb8(
            image::RgbImage::from_raw(1024, 1024, raw).unwrap(),
        ));
        let mut cache = MipCache::new();
        let job = Work {
            serial: 1,
            source: img,
            view: View {
                crop: Rect(0, 0, 512, 512),
                size: (512, 512),
                output: (1024, 1024),
            },
            wait: false,
        };
        let out = cache.refine(&job).unwrap();
        assert!(cache.levels.is_empty(), "1:1 HiDPI must not build/use lower mipmaps");
        let r0 = (out[0] >> 16) & 0xff;
        let r1 = (out[1] >> 16) & 0xff;
        assert!(r0 > 240 && r1 < 15, "expected sharp 1px stripes at k=2, got r0={r0}, r1={r1}");
    }
}
