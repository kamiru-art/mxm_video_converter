//! Tipos de imagen internos y remuestreo de alta calidad.
//!
//! Filosofía heredada de la app original: los fotogramas se reescalan con
//! Lanczos (alta calidad), los proxies de detección con promedio de área, y
//! los escaneos de 16 bits se conservan de punta a punta.

#[derive(Clone)]
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

#[derive(Clone)]
pub struct Rgb {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>, // 3 bytes por píxel
}

#[derive(Clone)]
pub struct Rgb16 {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u16>, // 3 valores por píxel
}

/// Escaneo en su profundidad nativa (8 o 16 bits por canal).
#[derive(Clone)]
pub enum DynImg {
    U8(Rgb),
    U16(Rgb16),
}

impl DynImg {
    /// Recorte convertido a RGB de 8 bits (solo la zona pedida: los escaneos
    /// de 16 bits nunca se convierten enteros, por memoria).
    pub fn crop_rgb8(&self, x1: usize, y1: usize, x2: usize, y2: usize) -> Rgb {
        let (w, h) = self.size();
        let (x2, y2) = (x2.min(w), y2.min(h));
        let (x1, y1) = (x1.min(x2), y1.min(y2));
        let (cw, ch) = (x2 - x1, y2 - y1);
        let mut data = Vec::with_capacity(cw * ch * 3);
        match self {
            DynImg::U8(i) => {
                for y in y1..y2 {
                    let o = (y * w + x1) * 3;
                    data.extend_from_slice(&i.data[o..o + cw * 3]);
                }
            }
            DynImg::U16(i) => {
                for y in y1..y2 {
                    let o = (y * w + x1) * 3;
                    data.extend(i.data[o..o + cw * 3].iter().map(|&v| (v >> 8) as u8));
                }
            }
        }
        Rgb { w: cw, h: ch, data }
    }

    /// Recorte en profundidad nativa.
    pub fn crop(&self, x1: usize, y1: usize, x2: usize, y2: usize) -> DynImg {
        let (w, _h) = self.size();
        match self {
            DynImg::U8(i) => {
                let (x2, y2) = (x2.min(i.w), y2.min(i.h));
                let (cw, ch) = (x2.saturating_sub(x1), y2.saturating_sub(y1));
                let mut data = Vec::with_capacity(cw * ch * 3);
                for y in y1..y2 {
                    let o = (y * w + x1) * 3;
                    data.extend_from_slice(&i.data[o..o + cw * 3]);
                }
                DynImg::U8(Rgb { w: cw, h: ch, data })
            }
            DynImg::U16(i) => {
                let (x2, y2) = (x2.min(i.w), y2.min(i.h));
                let (cw, ch) = (x2.saturating_sub(x1), y2.saturating_sub(y1));
                let mut data = Vec::with_capacity(cw * ch * 3);
                for y in y1..y2 {
                    let o = (y * w + x1) * 3;
                    data.extend_from_slice(&i.data[o..o + cw * 3]);
                }
                DynImg::U16(Rgb16 { w: cw, h: ch, data })
            }
        }
    }

    /// Recorte de tamaño FIJO `w`×`h` con esquina en (`x1`, `y1`), que puede
    /// caer fuera de la imagen: lo que sobresale queda blanco (el papel). Los
    /// píxeles se copian tal cual, sin remuestrear, en la profundidad nativa.
    pub fn crop_fixed(&self, x1: i64, y1: i64, w: usize, h: usize) -> DynImg {
        let (iw, ih) = self.size();
        // intersección con la imagen, en coordenadas de la imagen
        let sx1 = x1.clamp(0, iw as i64) as usize;
        let sy1 = y1.clamp(0, ih as i64) as usize;
        let sx2 = (x1 + w as i64).clamp(0, iw as i64) as usize;
        let sy2 = (y1 + h as i64).clamp(0, ih as i64) as usize;
        let (dx, dy) = ((sx1 as i64 - x1) as usize, (sy1 as i64 - y1) as usize);
        fn copy<T: Copy>(
            src: &[T],
            iw: usize,
            fill: T,
            w: usize,
            h: usize,
            r: [usize; 6],
        ) -> Vec<T> {
            let [sx1, sy1, sx2, sy2, dx, dy] = r;
            let mut out = vec![fill; w * h * 3];
            if sx2 > sx1 {
                for y in sy1..sy2 {
                    let so = (y * iw + sx1) * 3;
                    let d = ((y - sy1 + dy) * w + dx) * 3;
                    out[d..d + (sx2 - sx1) * 3].copy_from_slice(&src[so..so + (sx2 - sx1) * 3]);
                }
            }
            out
        }
        let r = [sx1, sy1, sx2, sy2, dx, dy];
        match self {
            DynImg::U8(i) => DynImg::U8(Rgb {
                w,
                h,
                data: copy(&i.data, iw, 255u8, w, h, r),
            }),
            DynImg::U16(i) => DynImg::U16(Rgb16 {
                w,
                h,
                data: copy(&i.data, iw, 65535u16, w, h, r),
            }),
        }
    }

    /// Proxy RGB8 con lado máximo `max_side` por PROMEDIO DE ÁREA (binning:
    /// ahoga el grano químico). Devuelve (proxy, factor proxy→full).
    pub fn proxy_rgb8(&self, max_side: usize) -> (Rgb, f64) {
        let (w, h) = self.size();
        let f = ((w.max(h)) as f64 / max_side as f64).max(1.0);
        if f <= 1.0 {
            return (self.to_rgb8(), 1.0);
        }
        let dw = ((w as f64 / f) as usize).max(1);
        let dh = ((h as f64 / f) as usize).max(1);
        let data = match self {
            DynImg::U8(i) => area_mean(&i.data, w, h, dw, dh, f, |v| v as u32),
            DynImg::U16(i) => area_mean(&i.data, w, h, dw, dh, f, |v| (v >> 8) as u32),
        };
        (Rgb { w: dw, h: dh, data }, f)
    }

    pub fn size(&self) -> (usize, usize) {
        match self {
            DynImg::U8(i) => (i.w, i.h),
            DynImg::U16(i) => (i.w, i.h),
        }
    }
    /// Vista de 8 bits (para detección). En u16 se toma el byte alto.
    pub fn to_rgb8(&self) -> Rgb {
        match self {
            DynImg::U8(i) => i.clone(),
            DynImg::U16(i) => {
                let data = i.data.iter().map(|&v| (v >> 8) as u8).collect();
                Rgb {
                    w: i.w,
                    h: i.h,
                    data,
                }
            }
        }
    }
    /// `to_rgb8` de una imagen que ya no hace falta: la de 8 bits se mueve.
    pub fn into_rgb8(self) -> Rgb {
        match self {
            DynImg::U8(i) => i,
            deep => deep.to_rgb8(),
        }
    }
    pub fn flip_horizontal(&mut self) {
        match self {
            DynImg::U8(i) => flip_h(&mut i.data, i.w, i.h, 3),
            DynImg::U16(i) => flip_h(&mut i.data, i.w, i.h, 3),
        }
    }
}

/// Media de cada bloque de `f`×`f` píxeles, en 8 bits (`to8` da el valor de
/// cada muestra). Las sumas son enteras: el bloque mayor (65536 px en 240,
/// unos 75.000 píxeles de 255) queda muy lejos de llenar un u32.
fn area_mean<T: Copy>(
    data: &[T],
    w: usize,
    h: usize,
    dw: usize,
    dh: usize,
    f: f64,
    to8: impl Fn(T) -> u32,
) -> Vec<u8> {
    let span = |d: usize, n: usize| {
        let lo = (d as f64 * f) as usize;
        let hi = (((d + 1) as f64 * f).ceil() as usize).max(lo + 1);
        (lo.min(n), hi.min(n))
    };
    let cols: Vec<(usize, usize)> = (0..dw).map(|d| span(d, w)).collect();
    let mut out = Vec::with_capacity(dw * dh * 3);
    for dy in 0..dh {
        let (y1, y2) = span(dy, h);
        area_mean_row(&data[y1 * w * 3..y2 * w * 3], w, &cols, &to8, &mut out);
    }
    out
}

/// Una fila de `area_mean`: `rows` son las filas de la imagen que promedia, y
/// `cols` las columnas de cada píxel (aparte y sin incrustar: ver
/// `blend_cols`).
#[inline(never)]
fn area_mean_row<T: Copy>(
    rows: &[T],
    w: usize,
    cols: &[(usize, usize)],
    to8: &impl Fn(T) -> u32,
    out: &mut Vec<u8>,
) {
    let rows = rows.as_chunks::<3>().0;
    for &(x1, x2) in cols {
        let mut acc = [0u32; 3];
        for row in rows.chunks(w) {
            for p in &row[x1..x2] {
                for c in 0..3 {
                    acc[c] += to8(p[c]);
                }
            }
        }
        let n = (((x2 - x1) * (rows.len() / w)) as f64).max(1.0);
        out.extend(acc.map(|a| (a as f64 / n).round() as u8));
    }
}

fn flip_h<T: Copy>(data: &mut [T], w: usize, h: usize, ch: usize) {
    for y in 0..h {
        let row = &mut data[y * w * ch..(y + 1) * w * ch];
        for x in 0..w / 2 {
            for c in 0..ch {
                row.swap(x * ch + c, (w - 1 - x) * ch + c);
            }
        }
    }
}

impl Rgb16 {
    /// Ampliación exacta de 8 a 16 bits (v · 257: 255 → 65535).
    pub fn from_rgb8(src: &Rgb) -> Rgb16 {
        Rgb16 {
            w: src.w,
            h: src.h,
            data: src.data.iter().map(|&v| v as u16 * 257).collect(),
        }
    }
    /// Pega `src` con su esquina en (x, y), recortando lo que sobresale.
    pub fn paste(&mut self, src: &Rgb16, x: i64, y: i64) {
        for sy in 0..src.h {
            let dy = y + sy as i64;
            if dy < 0 || dy >= self.h as i64 {
                continue;
            }
            let x0 = x.max(0);
            let x1 = (x + src.w as i64).min(self.w as i64);
            if x1 <= x0 {
                continue;
            }
            let sx0 = (x0 - x) as usize;
            let n = (x1 - x0) as usize;
            let d = (dy as usize * self.w + x0 as usize) * 3;
            let o = (sy * src.w + sx0) * 3;
            self.data[d..d + n * 3].copy_from_slice(&src.data[o..o + n * 3]);
        }
    }
    /// La imagen espejada, en el mismo búfer.
    pub fn into_mirrored(mut self) -> Rgb16 {
        flip_h(&mut self.data, self.w, self.h, 3);
        self
    }
}

impl Gray {
    pub fn new(w: usize, h: usize, fill: u8) -> Self {
        Gray {
            w,
            h,
            data: vec![fill; w * h],
        }
    }
    #[inline]
    pub fn at(&self, x: usize, y: usize) -> u8 {
        self.data[y * self.w + x]
    }
    pub fn invert(&self) -> Gray {
        Gray {
            w: self.w,
            h: self.h,
            data: self.data.iter().map(|&v| 255 - v).collect(),
        }
    }
    pub fn flip_horizontal(&self) -> Gray {
        let mut d = self.data.clone();
        flip_h(&mut d, self.w, self.h, 1);
        Gray {
            w: self.w,
            h: self.h,
            data: d,
        }
    }
}

impl Rgb {
    pub fn new(w: usize, h: usize, color: [u8; 3]) -> Self {
        let mut data = Vec::with_capacity(w * h * 3);
        for _ in 0..w * h {
            data.extend_from_slice(&color);
        }
        Rgb { w, h, data }
    }
    #[inline]
    pub fn px(&self, x: usize, y: usize) -> [u8; 3] {
        let i = (y * self.w + x) * 3;
        [self.data[i], self.data[i + 1], self.data[i + 2]]
    }
    #[inline]
    pub fn set_px(&mut self, x: usize, y: usize, c: [u8; 3]) {
        let i = (y * self.w + x) * 3;
        self.data[i..i + 3].copy_from_slice(&c);
    }
    pub fn to_gray(&self) -> Gray {
        // Luminancia entera estándar (igual que OpenCV/PIL "L").
        let mut data = Vec::with_capacity(self.w * self.h);
        for p in self.data.as_chunks::<3>().0 {
            let v = (299 * p[0] as u32 + 587 * p[1] as u32 + 114 * p[2] as u32 + 500) / 1000;
            data.push(v as u8);
        }
        Gray {
            w: self.w,
            h: self.h,
            data,
        }
    }
    /// Canal rojo (clave en cianotipia: el azul de Prusia es casi negro ahí).
    pub fn red_channel(&self) -> Gray {
        let data = self.data.as_chunks::<3>().0.iter().map(|p| p[0]).collect();
        Gray {
            w: self.w,
            h: self.h,
            data,
        }
    }
    pub fn flip_horizontal(&self) -> Rgb {
        let mut d = self.data.clone();
        flip_h(&mut d, self.w, self.h, 3);
        Rgb {
            w: self.w,
            h: self.h,
            data: d,
        }
    }
    /// La imagen espejada, en el mismo búfer.
    pub fn into_mirrored(mut self) -> Rgb {
        flip_h(&mut self.data, self.w, self.h, 3);
        self
    }
    /// Pega `src` con su esquina superior-izquierda en (x, y), recortando al lienzo.
    pub fn paste(&mut self, src: &Rgb, x: i64, y: i64) {
        for sy in 0..src.h {
            let dy = y + sy as i64;
            if dy < 0 || dy >= self.h as i64 {
                continue;
            }
            for sx in 0..src.w {
                let dx = x + sx as i64;
                if dx < 0 || dx >= self.w as i64 {
                    continue;
                }
                self.set_px(dx as usize, dy as usize, src.px(sx, sy));
            }
        }
    }
    /// Rellena un rectángulo [x1, y1, x2, y2) recortado al lienzo.
    pub fn fill_rect(&mut self, x1: i64, y1: i64, x2: i64, y2: i64, c: [u8; 3]) {
        let (x1, y1) = (x1.max(0) as usize, y1.max(0) as usize);
        let (x2, y2) = (
            (x2.max(0) as usize).min(self.w),
            (y2.max(0) as usize).min(self.h),
        );
        for y in y1..y2 {
            for x in x1..x2 {
                self.set_px(x, y, c);
            }
        }
    }
    /// Marco (outline) de grosor `t` POR DENTRO del rectángulo [x1,y1,x2,y2).
    pub fn stroke_rect(&mut self, x1: i64, y1: i64, x2: i64, y2: i64, t: i64, c: [u8; 3]) {
        self.fill_rect(x1, y1, x2, y1 + t, c);
        self.fill_rect(x1, y2 - t, x2, y2, c);
        self.fill_rect(x1, y1, x1 + t, y2, c);
        self.fill_rect(x2 - t, y1, x2, y2, c);
    }
    pub fn crop(&self, x1: usize, y1: usize, x2: usize, y2: usize) -> Rgb {
        let (x2, y2) = (x2.min(self.w), y2.min(self.h));
        let (w, h) = (x2.saturating_sub(x1), y2.saturating_sub(y1));
        let mut data = Vec::with_capacity(w * h * 3);
        for y in y1..y2 {
            let i = (y * self.w + x1) * 3;
            data.extend_from_slice(&self.data[i..i + w * 3]);
        }
        Rgb { w, h, data }
    }
}

// ────────────────────────────────────────────────────────────────
// Remuestreo separable (área / bilineal / Lanczos3)
// ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
pub enum Filter {
    /// Promedio de área: proxies de detección (equivale a INTER_AREA).
    Area,
    Triangle,
    /// Lanczos con a=3: fotogramas de las hojas (alta calidad).
    Lanczos3,
}

fn sinc(x: f32) -> f32 {
    if x.abs() < 1e-8 {
        1.0
    } else {
        let px = std::f32::consts::PI * x;
        px.sin() / px
    }
}

fn kernel(f: Filter, x: f32) -> f32 {
    match f {
        Filter::Area | Filter::Triangle => {
            let x = x.abs();
            if x < 1.0 {
                1.0 - x
            } else {
                0.0
            }
        }
        Filter::Lanczos3 => {
            let x = x.abs();
            if x < 3.0 {
                sinc(x) * sinc(x / 3.0)
            } else {
                0.0
            }
        }
    }
}

fn support(f: Filter) -> f32 {
    match f {
        Filter::Area | Filter::Triangle => 1.0,
        Filter::Lanczos3 => 3.0,
    }
}

struct Weights {
    // por píxel destino: (inicio_src, pesos)
    entries: Vec<(usize, Vec<f32>)>,
}

fn build_weights(src_n: usize, dst_n: usize, f: Filter) -> Weights {
    let scale = src_n as f32 / dst_n as f32;
    // Al reducir, el kernel se ensancha (antialias); Area siempre lo hace.
    let fscale = if scale > 1.0 || f == Filter::Area {
        scale.max(1.0)
    } else {
        1.0
    };
    let sup = support(f) * fscale;
    let mut entries = Vec::with_capacity(dst_n);
    for d in 0..dst_n {
        let center = (d as f32 + 0.5) * scale;
        let lo = ((center - sup).floor().max(0.0)) as usize;
        let hi = ((center + sup).ceil() as usize).min(src_n);
        let mut ws = Vec::with_capacity(hi - lo);
        let mut sum = 0.0f32;
        for s in lo..hi {
            let w = kernel(f, (s as f32 + 0.5 - center) / fscale);
            ws.push(w);
            sum += w;
        }
        if sum.abs() < 1e-8 {
            ws = vec![1.0];
            entries.push((lo.min(src_n - 1), ws));
            continue;
        }
        for w in ws.iter_mut() {
            *w /= sum;
        }
        entries.push((lo, ws));
    }
    Weights { entries }
}

// Las pasadas van fila a fila, cada una en su función y sin incrustar. El
// motor de Chrome arranca el WebAssembly con código sin optimizar y sólo usa
// el optimizado cuando una función VUELVE a llamarse: con la imagen entera en
// una sola llamada, la primera hoja o el primer escaneo de cada worker (y los
// workers se reciclan) corría de principio a fin en el código lento.

/// Una fila de la pasada horizontal, de `CH` canales entrelazados: cada píxel
/// de `out` es la suma con sus pesos de los de `row`.
#[inline(never)]
pub(crate) fn blend_cols<T: Copy + Into<f32>, const CH: usize>(
    row: &[T],
    weights: &[(usize, Vec<f32>)],
    out: &mut [f32],
) {
    let row = row.as_chunks::<CH>().0;
    for (o, (lo, ws)) in out.as_chunks_mut::<CH>().0.iter_mut().zip(weights) {
        let mut acc = [0.0f32; CH];
        for (&w, p) in ws.iter().zip(&row[*lo..]) {
            for c in 0..CH {
                acc[c] += w * p[c].into();
            }
        }
        *o = acc;
    }
}

/// Una fila de la pasada vertical: la suma de las filas `lo`.. de `tmp` con
/// sus pesos. Avanza fila a fila y no columna a columna, que saltaba una fila
/// entera de memoria en cada muestra.
#[inline(never)]
pub(crate) fn blend_rows(tmp: &[f32], lo: usize, ws: &[f32], out: &mut [f32]) {
    let n = out.len();
    out.fill(0.0);
    for (k, &w) in ws.iter().enumerate() {
        for (o, v) in out.iter_mut().zip(&tmp[(lo + k) * n..(lo + k + 1) * n]) {
            *o += w * v;
        }
    }
}

fn resize_channels<T: Copy + Into<f32>, const CH: usize>(
    src: &[T],
    (sw, sh): (usize, usize),
    (dw, dh): (usize, usize),
    f: Filter,
    to_t: impl Fn(f32) -> T,
) -> Vec<T> {
    // Horizontal y luego vertical, acumulando en f32.
    let wx = build_weights(sw, dw, f);
    let wy = build_weights(sh, dh, f);
    let mut tmp = vec![0.0f32; dw * sh * CH];
    for (row, out) in src.chunks(sw * CH).zip(tmp.chunks_mut(dw * CH)) {
        blend_cols::<T, CH>(row, &wx.entries, out);
    }
    let mut out = Vec::with_capacity(dw * dh * CH);
    let mut row = vec![0.0f32; dw * CH];
    for (lo, ws) in &wy.entries {
        blend_rows(&tmp, *lo, ws, &mut row);
        out.extend(row.iter().map(|&v| to_t(v)));
    }
    out
}

fn to_u8(v: f32) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

fn to_u16(v: f32) -> u16 {
    v.round().clamp(0.0, 65535.0) as u16
}

/// RGBA plano (canvas del navegador) con Lanczos3. Solo para imágenes
/// opacas: el alfa se remuestrea sin premultiplicar.
pub fn resize_rgba_bytes(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    resize_channels::<u8, 4>(
        src,
        (sw, sh),
        (dw.max(1), dh.max(1)),
        Filter::Lanczos3,
        to_u8,
    )
}

pub fn resize_rgb(src: &Rgb, dw: usize, dh: usize, f: Filter) -> Rgb {
    let (dw, dh) = (dw.max(1), dh.max(1));
    Rgb {
        w: dw,
        h: dh,
        data: resize_channels::<u8, 3>(&src.data, (src.w, src.h), (dw, dh), f, to_u8),
    }
}

pub fn resize_gray(src: &Gray, dw: usize, dh: usize, f: Filter) -> Gray {
    let (dw, dh) = (dw.max(1), dh.max(1));
    Gray {
        w: dw,
        h: dh,
        data: resize_channels::<u8, 1>(&src.data, (src.w, src.h), (dw, dh), f, to_u8),
    }
}

/// Reescala conservando la profundidad (para "reescalar al tamaño original").
pub fn resize_dyn(src: &DynImg, dw: usize, dh: usize, f: Filter) -> DynImg {
    let (dw, dh) = (dw.max(1), dh.max(1));
    match src {
        DynImg::U8(i) => DynImg::U8(resize_rgb(i, dw, dh, f)),
        DynImg::U16(i) => DynImg::U16(Rgb16 {
            w: dw,
            h: dh,
            data: resize_channels::<u16, 3>(&i.data, (i.w, i.h), (dw, dh), f, to_u16),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_preserves_flat() {
        let img = Rgb::new(100, 60, [123, 45, 200]);
        let out = resize_rgb(&img, 33, 21, Filter::Lanczos3);
        assert_eq!(out.px(16, 10), [123, 45, 200]);
        let out = resize_rgb(&img, 13, 7, Filter::Area);
        assert_eq!(out.px(6, 3), [123, 45, 200]);
    }

    #[test]
    fn resize_rgba_flat_and_opaque() {
        let src: Vec<u8> = std::iter::repeat_n([9u8, 120, 240, 255], 40 * 30)
            .flatten()
            .collect();
        for (dw, dh) in [(80usize, 60usize), (13, 9)] {
            let out = resize_rgba_bytes(&src, 40, 30, dw, dh);
            assert_eq!(out.len(), dw * dh * 4);
            assert_eq!(&out[..4], &[9, 120, 240, 255]);
            assert!(out
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [9, 120, 240, 255]));
        }
    }

    #[test]
    fn gray_flip() {
        let mut g = Gray::new(3, 1, 0);
        g.data = vec![1, 2, 3];
        assert_eq!(g.flip_horizontal().data, vec![3, 2, 1]);
    }
}
