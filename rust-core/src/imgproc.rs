//! Procesado de imagen: umbrales, CLAHE, aplanado de fondo, contornos.
//! Réplica funcional de las operaciones de OpenCV que usaba la app original.

use crate::img::{resize_gray, Filter, Gray};

// ────────────────────────────────────────────────────────────────
// Desenfoques (box blur iterado ≈ gaussiano; suficiente y rápido)
// ────────────────────────────────────────────────────────────────

/// La pasada horizontal de una fila: ventana deslizante, bordes extendidos.
fn box_row(row: &[f32], r: usize, norm: f32, out: &mut [f32]) {
    let ri = r as i64;
    let at = |i: i64| row[i.clamp(0, row.len() as i64 - 1) as usize];
    let mut acc: f32 = 0.0;
    for i in -ri..=ri {
        acc += at(i);
    }
    for (x, o) in out.iter_mut().enumerate() {
        *o = acc * norm;
        let x = x as i64;
        acc += at(x + ri + 1) - at(x - ri);
    }
}

/// Box blur separable con radio `r` (bordes extendidos), sobre f32. `read`
/// escribe la fila `y` de la imagen y `emit` recibe la ya desenfocada. La
/// pasada vertical lleva la ventana de todas las columnas a la vez y avanza
/// por filas, así que sólo hacen falta a mano las filas de la ventana: ni
/// saltos de una fila entera por muestra ni copias en f32 de la imagen.
fn box_blur_rows(
    w: usize,
    h: usize,
    r: usize,
    read: impl Fn(usize, &mut [f32]),
    mut emit: impl FnMut(usize, &[f32]),
) {
    let norm = 1.0 / (2 * r + 1) as f32;
    let keep = (2 * r + 2).min(h);
    let mut ring = vec![0.0f32; w * keep]; // la fila y, en el hueco y % keep
    let mut row = vec![0.0f32; w];
    let mut acc = vec![0.0f32; w];
    let mut fill = |ring: &mut [f32], y: usize| {
        read(y, &mut row);
        box_row(&row, r, norm, &mut ring[y % keep * w..][..w]);
    };
    let slot = |y: i64| y.clamp(0, h as i64 - 1) as usize % keep * w;
    let ri = r as i64;
    let mut ready = 0;
    while ready < h.min(r + 1) {
        fill(&mut ring, ready);
        ready += 1;
    }
    for i in -ri..=ri {
        for (a, v) in acc.iter_mut().zip(&ring[slot(i)..]) {
            *a += v;
        }
    }
    let mut line = vec![0.0f32; w];
    for y in 0..h {
        for (o, a) in line.iter_mut().zip(&acc) {
            *o = a * norm;
        }
        emit(y, &line);
        if ready < h {
            fill(&mut ring, ready);
            ready += 1;
        }
        let (enter, leave) = (slot(y as i64 + ri + 1), slot(y as i64 - ri));
        for ((a, e), l) in acc.iter_mut().zip(&ring[enter..]).zip(&ring[leave..]) {
            *a += e - l;
        }
    }
}

fn box_blur_f32(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(w * h);
    let read = |y: usize, row: &mut [f32]| row.copy_from_slice(&src[y * w..(y + 1) * w]);
    box_blur_rows(w, h, r, read, |_, line| out.extend_from_slice(line));
    out
}

/// Desenfoque "gaussiano" aproximado con 3 pasadas de box blur.
pub fn gaussian_blur_f32(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    if sigma <= 0.0 {
        return src.to_vec();
    }
    // radio de box equivalente para 3 pasadas
    let r = (((3.0 * sigma * sigma) / 3.0).sqrt() * 1.5)
        .round()
        .max(1.0) as usize;
    let mut out = src.to_vec();
    for _ in 0..3 {
        out = box_blur_f32(&out, w, h, r);
    }
    out
}

pub fn gaussian_blur_gray(src: &Gray, sigma: f32) -> Gray {
    let f: Vec<f32> = src.data.iter().map(|&v| v as f32).collect();
    let out = gaussian_blur_f32(&f, src.w, src.h, sigma);
    Gray {
        w: src.w,
        h: src.h,
        data: out
            .iter()
            .map(|&v| v.round().clamp(0.0, 255.0) as u8)
            .collect(),
    }
}

// ────────────────────────────────────────────────────────────────
// Normalización y CLAHE
// ────────────────────────────────────────────────────────────────

pub fn normalize_minmax(src: &Gray) -> Gray {
    let (mut lo, mut hi) = (255u8, 0u8);
    for &v in &src.data {
        lo = lo.min(v);
        hi = hi.max(v);
    }
    if hi <= lo {
        return src.clone();
    }
    let scale = 255.0 / (hi - lo) as f32;
    Gray {
        w: src.w,
        h: src.h,
        data: src
            .data
            .iter()
            .map(|&v| (((v - lo) as f32) * scale).round() as u8)
            .collect(),
    }
}

/// CLAHE: ecualización adaptativa limitada (tiles 8×8, clip 3.0), con
/// interpolación bilineal entre las LUT de cada tile — como cv2.createCLAHE.
pub fn clahe(src: &Gray, clip_limit: f32, tiles: usize) -> Gray {
    let (w, h) = (src.w, src.h);
    if w < tiles || h < tiles {
        return src.clone();
    }
    let tw = w.div_ceil(tiles);
    let th = h.div_ceil(tiles);
    // LUT por tile
    let mut luts = vec![[0u8; 256]; tiles * tiles];
    for ty in 0..tiles {
        for tx in 0..tiles {
            let x1 = tx * tw;
            let y1 = ty * th;
            // en una imagen de pocos píxeles los tiles, redondeados hacia
            // arriba, la cubren antes de llegar al último: los que caen
            // fuera repiten la LUT de su vecino
            if x1 >= w || y1 >= h {
                let near = if x1 >= w { 1 } else { tiles };
                luts[ty * tiles + tx] = luts[ty * tiles + tx - near];
                continue;
            }
            let x2 = ((tx + 1) * tw).min(w);
            let y2 = ((ty + 1) * th).min(h);
            let n = (x2 - x1) * (y2 - y1);
            let mut hist = [0u32; 256];
            for y in y1..y2 {
                for x in x1..x2 {
                    hist[src.at(x, y) as usize] += 1;
                }
            }
            // recorte del histograma y redistribución
            let clip = ((clip_limit * n as f32) / 256.0).max(1.0) as u32;
            let mut excess = 0u32;
            for hv in hist.iter_mut() {
                if *hv > clip {
                    excess += *hv - clip;
                    *hv = clip;
                }
            }
            let bonus = excess / 256;
            for hv in hist.iter_mut() {
                *hv += bonus;
            }
            let mut cdf = 0u32;
            let lut = &mut luts[ty * tiles + tx];
            for i in 0..256 {
                cdf += hist[i];
                lut[i] = ((cdf as f32 / n as f32) * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    // interpolación bilineal entre tiles vecinos
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let fy = (y as f32 - th as f32 / 2.0) / th as f32;
        let ty0 = fy.floor().max(0.0) as usize;
        let ty1 = (ty0 + 1).min(tiles - 1);
        let ay = (fy - fy.floor()).clamp(0.0, 1.0);
        let ay = if fy < 0.0 { 0.0 } else { ay };
        for x in 0..w {
            let fx = (x as f32 - tw as f32 / 2.0) / tw as f32;
            let tx0 = fx.floor().max(0.0) as usize;
            let tx1 = (tx0 + 1).min(tiles - 1);
            let ax = (fx - fx.floor()).clamp(0.0, 1.0);
            let ax = if fx < 0.0 { 0.0 } else { ax };
            let v = src.at(x, y) as usize;
            let v00 = luts[ty0 * tiles + tx0][v] as f32;
            let v01 = luts[ty0 * tiles + tx1][v] as f32;
            let v10 = luts[ty1 * tiles + tx0][v] as f32;
            let v11 = luts[ty1 * tiles + tx1][v] as f32;
            let top = v00 * (1.0 - ax) + v01 * ax;
            let bot = v10 * (1.0 - ax) + v11 * ax;
            out[y * w + x] = (top * (1.0 - ay) + bot * ay).round() as u8;
        }
    }
    Gray { w, h, data: out }
}

/// Aplanado de fondo: divide el canal por una versión muy desenfocada de sí
/// mismo (estimada a escala reducida) y renormaliza. Neutraliza lavados y
/// exposiciones desiguales de la cianotipia.
pub fn flat_field(src: &Gray) -> Gray {
    let (w, h) = (src.w, src.h);
    let k = (w.min(h) / 256).max(1);
    let small = if k > 1 {
        resize_gray(src, (w / k).max(1), (h / k).max(1), Filter::Area)
    } else {
        src.clone()
    };
    let sigma = (small.w.min(small.h) as f32 / 16.0).max(3.0);
    let f: Vec<f32> = small.data.iter().map(|&v| v as f32).collect();
    let bg_small = gaussian_blur_f32(&f, small.w, small.h, sigma);
    let bg_gray = Gray {
        w: small.w,
        h: small.h,
        data: bg_small
            .iter()
            .map(|&v| v.round().clamp(0.0, 255.0) as u8)
            .collect(),
    };
    let bg = if k > 1 {
        resize_gray(&bg_gray, w, h, Filter::Triangle)
    } else {
        bg_gray
    };
    let mut out = vec![0u8; w * h];
    for i in 0..w * h {
        let b = (bg.data[i] as f32).max(1.0);
        out[i] = ((src.data[i] as f32 / b) * 128.0).round().clamp(0.0, 255.0) as u8;
    }
    normalize_minmax(&Gray { w, h, data: out })
}

// ────────────────────────────────────────────────────────────────
// Umbrales
// ────────────────────────────────────────────────────────────────

pub fn otsu_threshold(src: &Gray) -> u8 {
    let mut hist = [0u64; 256];
    for &v in &src.data {
        hist[v as usize] += 1;
    }
    let total: u64 = src.data.len() as u64;
    let sum_all: f64 = hist
        .iter()
        .enumerate()
        .map(|(i, &c)| i as f64 * c as f64)
        .sum();
    let (mut sum_b, mut w_b) = (0.0f64, 0u64);
    let (mut best, mut best_t) = (0.0f64, 0u8);
    for t in 0..256 {
        w_b += hist[t];
        if w_b == 0 {
            continue;
        }
        let w_f = total - w_b;
        if w_f == 0 {
            break;
        }
        sum_b += t as f64 * hist[t] as f64;
        let m_b = sum_b / w_b as f64;
        let m_f = (sum_all - sum_b) / w_f as f64;
        let between = w_b as f64 * w_f as f64 * (m_b - m_f) * (m_b - m_f);
        if between > best {
            best = between;
            best_t = t as u8;
        }
    }
    best_t
}

pub fn threshold_binary(src: &Gray, t: u8) -> Gray {
    Gray {
        w: src.w,
        h: src.h,
        data: src
            .data
            .iter()
            .map(|&v| if v > t { 255 } else { 0 })
            .collect(),
    }
}

/// Umbral adaptativo (media local - C), INVERTIDO como el de ArUco:
/// oscuro → 255 (los marcadores son oscuros sobre claro).
pub fn adaptive_threshold_inv(src: &Gray, win: usize, c: f32) -> Gray {
    let (w, h) = (src.w, src.h);
    let r = (win / 2).max(1);
    let line = |y: usize| &src.data[y * w..(y + 1) * w];
    let read = |y: usize, row: &mut [f32]| {
        for (o, &v) in row.iter_mut().zip(line(y)) {
            *o = v as f32;
        }
    };
    let mut out = Vec::with_capacity(w * h);
    box_blur_rows(w, h, r, read, |y, mean| {
        let dark = |(&v, m): (&u8, &f32)| if (v as f32) < m - c { 255 } else { 0 };
        out.extend(line(y).iter().zip(mean).map(dark));
    });
    Gray { w, h, data: out }
}

// ────────────────────────────────────────────────────────────────
// Contornos (seguimiento de bordes sobre binaria) y aproximación poligonal
// ────────────────────────────────────────────────────────────────

/// Contornos EXTERNOS de las regiones blancas de una imagen binaria, en orden
/// de barrido. Seguimiento de borde estilo Moore, con mapa de visitados: cada
/// uno se entrega a `emit` en cuanto se cierra, y su búfer se reutiliza.
///
/// Los de más de 4·(w+h) puntos se descartan: el borde de un marcador que cabe
/// en la imagen no pasa de la mitad. El del grano de una cianotipia manchada,
/// que une media hoja en una región, sí, y se volvía a recorrer desde cada
/// píxel que le quedaba sin visitar. Pero el paso siguiente depende sólo del
/// estado (píxel y vecino del que se viene), y el píxel de inicio no lo había
/// pisado nadie: quien entra en un estado de un recorrido ya descartado
/// seguirá su mismo camino sin cerrarse por el medio, y salta a su final.
pub fn each_contour(bin: &Gray, mut emit: impl FnMut(&[(f32, f32)])) {
    let (w, h) = (bin.w, bin.h);
    let limit = 4 * (w + h);
    let at = |x: i32, y: i32| -> bool {
        x >= 0
            && y >= 0
            && x < w as i32
            && y < h as i32
            && bin.data[y as usize * w + x as usize] > 0
    };
    // vecinos en orden horario empezando por la izquierda
    const NB: [(i32, i32); 8] = [
        (-1, 0),
        (-1, -1),
        (0, -1),
        (1, -1),
        (1, 0),
        (1, 1),
        (0, 1),
        (-1, 1),
    ];
    // de un estado (x, y, vecino desde el que llegamos) al siguiente; None en
    // un píxel aislado
    let step = |(x, y, back): (i32, i32, u32)| {
        (1..=8).map(|k| (back + k) % 8).find_map(|dir| {
            let (dx, dy) = NB[dir as usize];
            // se viene de la dirección opuesta al movimiento
            at(x + dx, y + dy).then_some((x + dx, y + dy, (dir + 4) % 8))
        })
    };
    let mut visited = vec![false; w * h];
    let mut contour: Vec<(f32, f32)> = Vec::new();
    // El recorrido en curso, sin lo saltado: (píxel, paso << 3 | vecino).
    let mut path: Vec<(u32, u32)> = Vec::new();
    // Los descartados: el estado en que se cortó cada uno y sus pasos. Y por
    // píxel, el último que pasó (su número desde 1) con el paso y el vecino.
    let mut cut: Vec<((i32, i32, u32), usize)> = Vec::new();
    let mut passed: Vec<(u32, u32)> = Vec::new();
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            // un contorno empieza en un borde (a la izquierda hay fondo) que
            // ninguno ha pisado
            if !at(x, y) || visited[y as usize * w + x as usize] || at(x - 1, y) {
                continue;
            }
            contour.clear();
            path.clear();
            let mut cur = (x, y, 0);
            let mut len = 0usize;
            let closed = loop {
                let i = cur.1 as usize * w + cur.0 as usize;
                let (id, mark) = passed.get(i).copied().unwrap_or((0, 0));
                if id > 0 && mark & 7 == cur.2 {
                    let (end, total) = cut[id as usize - 1];
                    len += total - (mark >> 3) as usize;
                    cur = end;
                } else {
                    visited[i] = true;
                    contour.push((cur.0 as f32, cur.1 as f32));
                    path.push((i as u32, (len as u32) << 3 | cur.2));
                    len += 1;
                    match step(cur) {
                        Some(next) => cur = next,
                        None => break true,
                    }
                }
                if (cur.0, cur.1) == (x, y) && len > 2 && len <= limit + 1 {
                    break true;
                }
                if len > limit {
                    break false;
                }
            };
            if !closed {
                cut.push((cur, len));
                passed.resize(w * h, (0, 0));
                for &(i, mark) in &path {
                    passed[i as usize] = (cut.len() as u32, mark);
                }
                continue;
            }
            if contour.len() < len {
                // saltó un tramo y aun así se cerró: ahora sí, todos sus puntos
                contour.clear();
                let mut cur = Some((x, y, 0));
                while let Some(c) = cur.filter(|_| contour.len() < len) {
                    contour.push((c.0 as f32, c.1 as f32));
                    cur = step(c);
                }
            }
            if len >= 4 {
                emit(&contour);
            }
        }
    }
}

/// Aproximación de Douglas-Peucker sobre un contorno CERRADO.
pub fn approx_poly(contour: &[(f32, f32)], epsilon: f32) -> Vec<(f32, f32)> {
    if contour.len() < 3 {
        return contour.to_vec();
    }
    // Para curva cerrada: partir por los dos puntos más alejados entre sí
    // (aproximación: el más lejano del primero, y el más lejano de ese).
    let d2 = |a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (a.0 - b.0, a.1 - b.1);
        dx * dx + dy * dy
    };
    let mut i0 = 0usize;
    let mut best = 0.0;
    for (i, &p) in contour.iter().enumerate() {
        let d = d2(contour[0], p);
        if d > best {
            best = d;
            i0 = i;
        }
    }
    let mut i1 = 0usize;
    best = 0.0;
    for (i, &p) in contour.iter().enumerate() {
        let d = d2(contour[i0], p);
        if d > best {
            best = d;
            i1 = i;
        }
    }
    let (a, b) = (i0.min(i1), i0.max(i1));
    let seg1: Vec<(f32, f32)> = contour[a..=b].to_vec();
    let mut seg2: Vec<(f32, f32)> = contour[b..].to_vec();
    seg2.extend_from_slice(&contour[..=a]);
    let mut out = dp(&seg1, epsilon);
    let part2 = dp(&seg2, epsilon);
    out.pop();
    out.extend(part2);
    out.pop();
    out
}

fn dp(points: &[(f32, f32)], epsilon: f32) -> Vec<(f32, f32)> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let (a, b) = (points[0], points[points.len() - 1]);
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let ab_len = (abx * abx + aby * aby).sqrt().max(1e-9);
    let mut max_d = 0.0;
    let mut idx = 0;
    for (i, &p) in points.iter().enumerate().skip(1).take(points.len() - 2) {
        let d = ((p.0 - a.0) * aby - (p.1 - a.1) * abx).abs() / ab_len;
        if d > max_d {
            max_d = d;
            idx = i;
        }
    }
    if max_d > epsilon {
        let mut left = dp(&points[..=idx], epsilon);
        let right = dp(&points[idx..], epsilon);
        left.pop();
        left.extend(right);
        left
    } else {
        vec![a, b]
    }
}

pub fn polygon_area(p: &[(f32, f32)]) -> f32 {
    let n = p.len();
    let mut s = 0.0;
    for i in 0..n {
        let j = (i + 1) % n;
        s += p[i].0 * p[j].1 - p[j].0 * p[i].1;
    }
    s / 2.0
}

pub fn is_convex(p: &[(f32, f32)]) -> bool {
    let n = p.len();
    if n < 4 {
        return true;
    }
    let mut sign = 0.0f32;
    for i in 0..n {
        let a = p[i];
        let b = p[(i + 1) % n];
        let c = p[(i + 2) % n];
        let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
        if cross.abs() > 1e-6 {
            if sign == 0.0 {
                sign = cross;
            } else if sign * cross < 0.0 {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otsu_separates_ink_from_paper_away_from_mid_grey() {
        // Cómo falla un umbral en un escaneo real: la tinta y el papel no
        // quedan a los lados de 128. Una copia desvaída pone los dos por
        // encima, un escaneo subexpuesto los dos por debajo, y la tinta
        // ocupa mucha más superficie que el papel. Y siempre hay una mota de
        // polvo negra y un brillo blanco. Un umbral fijo, o uno que parta el
        // rango [mín, máx] por la mitad, deja toda la hoja de un color.
        for (ink, paper) in [((150u8, 165u8), (200u8, 230u8)), ((20, 40), (70, 90))] {
            let mut g = Gray::new(20, 10, 0);
            for (i, v) in g.data.iter_mut().enumerate() {
                *v = if i % 10 < 7 {
                    ink.0 + (i % 7) as u8 * (ink.1 - ink.0) / 6
                } else {
                    paper.0 + (i % 3) as u8 * (paper.1 - paper.0) / 2
                };
            }
            g.data[0] = 0;
            g.data[1] = 255;
            let t = otsu_threshold(&g);
            let bin = threshold_binary(&g, t);
            for (v, b) in g.data.iter().zip(&bin.data) {
                let want = if *v >= paper.0 { 255 } else { 0 };
                assert_eq!(
                    *b, want,
                    "tinta {ink:?} papel {paper:?}: umbral {t} deja {v} en {b}"
                );
            }
        }
    }

    #[test]
    fn contours_find_square() {
        let mut g = Gray::new(40, 40, 0);
        for y in 10..30 {
            for x in 10..30 {
                g.data[y * 40 + x] = 255;
            }
        }
        let mut cs: Vec<Vec<(f32, f32)>> = Vec::new();
        each_contour(&g, |c| cs.push(c.to_vec()));
        assert_eq!(cs.len(), 1);
        let poly = approx_poly(&cs[0], 2.0);
        assert!(poly.len() >= 4 && poly.len() <= 6, "poly={:?}", poly);
    }
}
