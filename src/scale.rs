//! Interactive resize always draws the current viewport. Only the most recent
//! stable viewport is convolved. No full-resolution image crosses a channel by value.
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use image::{DynamicImage, GenericImageView};
use media_zero::*;
use std::{
    os::{fd::AsRawFd, unix::net::UnixDatagram},
    sync::{Arc, mpsc},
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
fn refine(job: &Work) -> Option<Vec<u32>> {
    let v = job.view;
    let (w, h) = job.source.dimensions();
    let (buf, n, fmt) = rgb(&job.source);
    let src = ImageRef::new(w, h, buf, fmt).ok()?;
    let mut out = Image::new(v.output.0 as u32, v.output.1 as u32, fmt);
    let fx = w as f64 / v.size.0 as f64;
    let fy = h as f64 / v.size.1 as f64;
    let Rect(x, y, rw, rh) = v.crop;
    let sx = x as f64 * fx;
    let sy = y as f64 * fy;
    let options = ResizeOptions::new()
        .crop(
            sx,
            sy,
            (rw as f64 * fx).min(w as f64 - sx),
            (rh as f64 * fy).min(h as f64 - sy),
        )
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    Resizer::new().resize(&src, &mut out, &options).ok()?;
    Some(out.buffer().chunks_exact(n).map(|p| pixel(p, n)).collect())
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
            while let Ok(mut job) = work.recv() {
                while job.wait {
                    match work.recv_timeout(Duration::from_millis(66)) {
                        Ok(new) => job = new,
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(_) => return,
                    }
                }
                if let Some(pixels) = refine(&job) {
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
        while self.wake.recv(&mut [0]).is_ok() {}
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
        let (w, h) = src.dimensions();
        if self.view != Some(v) {
            let wait = self.view.is_some();
            self.clear();
            self.view = Some(v);
            if !animated && (v.size.0 * c.k, v.size.1 * c.k) != (w as i32, h as i32) {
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
        let start = y as usize * stride + x as usize;
        if let Some(p) = &self.pixels {
            for (row, s) in p.chunks_exact(ow).enumerate() {
                let at = start + row * stride;
                c.p[at..at + ow].copy_from_slice(s)
            }
            return;
        }
        // The preview samples only visible pixels, independent of source resolution.
        let (buf, n, _) = rgb(src);
        let sample = |i: usize, off: i32, len: i32, dim: u32| {
            (((2 * (off as u64 * c.k as u64 + i as u64) + 1) * dim as u64)
                / (2 * len as u64 * c.k as u64))
                .min(dim as u64 - 1) as usize
        };
        let cols: Vec<_> = (0..ow)
            .map(|i| sample(i, v.crop.0, v.size.0, w) * n)
            .collect();
        for row in 0..oh {
            let s = sample(row, v.crop.1, v.size.1, h) * w as usize * n;
            let line = &buf[s..s + w as usize * n];
            let at = start + row * stride;
            for (d, &col) in c.p[at..at + ow].iter_mut().zip(&cols) {
                *d = pixel(&line[col..], n)
            }
        }
    }
}
