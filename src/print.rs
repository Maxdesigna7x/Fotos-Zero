use ashpd::desktop::print::{Orientation, PageSetup};
use media_zero::*;

#[derive(Default)]
pub struct Layout {
    pub landscape: bool,
    pub inches: bool,
    pub fill: bool,
    pub horizontal: usize,
    pub vertical: usize,
    pub margin: [f64; 4],
    pub scale: f64,
    pub edit: &'static str,
    pub value: String,
}

impl Layout {
    pub fn new() -> Self {
        Self {
            margin: [7.; 4],
            scale: 100.,
            horizontal: 1,
            vertical: 1,
            ..Default::default()
        }
    }
    pub fn setup(&self) -> PageSetup {
        PageSetup::default()
            .set_orientation(if self.landscape {
                Orientation::Landscape
            } else {
                Orientation::Portrait
            })
            .set_margin_left(self.margin[0])
            .set_margin_right(self.margin[1])
            .set_margin_top(self.margin[2])
            .set_margin_bottom(self.margin[3])
    }
    /// Returns `[page_w, page_h, img_w, img_h, img_x, img_y, clip_x, clip_y, clip_w, clip_h]` in PDF points.
    pub fn geometry_with_clip(
        &self,
        setup: &PageSetup,
        (iw, ih): (u32, u32),
    ) -> Fallible<[f32; 10]> {
        let (mut w, mut h) = (setup.width.unwrap_or(210.), setup.height.unwrap_or(297.));
        if matches!(
            setup.orientation.unwrap_or(if self.landscape {
                Orientation::Landscape
            } else {
                Orientation::Portrait
            }),
            Orientation::Landscape | Orientation::ReverseLandscape
        ) && w < h
        {
            std::mem::swap(&mut w, &mut h)
        }
        let l = setup.margin_left.unwrap_or(self.margin[0]);
        let r = setup.margin_right.unwrap_or(self.margin[1]);
        let t = setup.margin_top.unwrap_or(self.margin[2]);
        let b = setup.margin_bottom.unwrap_or(self.margin[3]);
        let (x, y) = (w - l - r, h - t - b);
        if x <= 0. || y <= 0. {
            return Err("Los márgenes exceden el papel".into());
        }
        let (sx, sy) = (x / iw as f64, y / ih as f64);
        let k = if self.fill { sx.max(sy) } else { sx.min(sy) } * self.scale / 100.;
        let (a, d) = (iw as f64 * k, ih as f64 * k);
        Ok([
            w,
            h,
            a,
            d,
            l + (x - a) * self.horizontal as f64 / 2.,
            b + (y - d) * (2 - self.vertical) as f64 / 2.,
            l,
            b,
            x,
            y,
        ]
        .map(|v| (v * 72. / 25.4) as f32))
    }
    pub fn geometry(&self, setup: &PageSetup, dim: (u32, u32)) -> Fallible<[f32; 6]> {
        let g = self.geometry_with_clip(setup, dim)?;
        Ok([g[0], g[1], g[2], g[3], g[4], g[5]])
    }
    fn factor(&self) -> f64 {
        if self.inches { 25.4 } else { 10. }
    }
    pub fn change(&mut self, id: &'static str, dim: (u32, u32)) -> Fallible {
        match id {
            "paper" => self.landscape = !self.landscape,
            "units" => self.inches = !self.inches,
            "fill" => self.fill = !self.fill,
            "align-x" => self.horizontal = (self.horizontal + 1) % 3,
            "align-y" => self.vertical = (self.vertical + 1) % 3,
            "print-reset" => *self = Self::new(),
            "number-ok" => {
                let val = self.value.parse::<f64>()?;
                match self.edit {
                    "scale" => self.scale = val.clamp(1., 500.),
                    "print-width" | "print-height" => {
                        let geom = self.geometry(&self.setup(), dim)?;
                        let current = geom[if self.edit == "print-width" { 2 } else { 3 }] as f64
                            * 25.4
                            / 72.;
                        self.scale = (self.scale * val * self.factor() / current).clamp(1., 500.)
                    }
                    key => {
                        if let Some(i) = ["ml", "mr", "mt", "mb"].iter().position(|&k| k == key) {
                            self.margin[i] = (val * self.factor()).clamp(0., 90.)
                        }
                    }
                }
                self.edit = ""
            }
            _ => {
                self.edit = id;
                self.value.clear()
            }
        }
        Ok(())
    }
    pub fn menu(&self, b: &mut Controls, u: &Ui, c: &mut Canvas, dim: (u32, u32)) {
        let unit = if self.inches { "in" } else { "cm" };
        let size = |mm: f64| format!("{:.2} {unit}", mm / self.factor());
        let [_, _, w, h, ..] = self.geometry(&self.setup(), dim).unwrap_or_default();
        let mut rows = vec![
            (
                "paper",
                format!(
                    "Orientación|{}",
                    if self.landscape {
                        "Horizontal"
                    } else {
                        "Vertical"
                    }
                ),
            ),
            ("units", format!("Unidades|{unit}")),
            (
                "fill",
                format!("Tamaño|{}", if self.fill { "Rellenar" } else { "Ajustar" }),
            ),
            ("scale", format!("Escala|{:.1} %", self.scale)),
            (
                "print-width",
                format!("Ancho A4|{}", size(w as f64 * 25.4 / 72.)),
            ),
            (
                "print-height",
                format!("Alto A4|{}", size(h as f64 * 25.4 / 72.)),
            ),
            (
                "align-x",
                format!(
                    "Horizontal|{}",
                    ["Izquierda", "Centro", "Derecha"][self.horizontal]
                ),
            ),
            (
                "align-y",
                format!("Vertical|{}", ["Arriba", "Centro", "Abajo"][self.vertical]),
            ),
        ];
        for (i, (id, t)) in [
            ("ml", "Izquierdo"),
            ("mr", "Derecho"),
            ("mt", "Superior"),
            ("mb", "Inferior"),
        ]
        .iter()
        .enumerate()
        {
            rows.push((*id, format!("Margen {t}|{}", size(self.margin[i]))))
        }
        rows.extend([
            ("print-reset", "Restablecer".into()),
            ("print-go", "Continuar a impresión…".into()),
        ]);
        let label = format!("Nuevo valor · {} |Intro", self.value);
        let choices: Vec<_> = if self.edit.is_empty() {
            rows.iter().map(|(id, s)| (*id, s.as_str())).collect()
        } else {
            vec![("number-ok", label.as_str()), ("", "Se permiten decimales")]
        };
        b.menu(u, c, c.w - 312, 60 + 34 * choices.len() as i32, &choices)
    }
}

#[test]
fn margins() {
    let mut layout = Layout::new();
    let [w, h, iw, ih, x, y] = layout.geometry(&layout.setup(), (300, 150)).unwrap();
    assert!(w < h && x > 0. && y > 0. && (iw / ih - 2.).abs() < 0.001);
    layout.landscape = true;
    let [w, h, ..] = layout.geometry(&layout.setup(), (300, 150)).unwrap();
    assert!(w > h)
}
