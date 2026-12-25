//! Procesador de escaneos de la fase ②.
//! Alinea cada escaneo con los marcadores ArUco (multi-estrategia, espejo y
//! polaridad automáticos), lo identifica por QR y recorta cada fotograma.

use crate::aruco::{detect_markers, params_for_mode, Detection, DetectorParams, Dict};
use crate::bleedfill::{self, FillCtx, FillMode, SourceBounds};
use crate::geometry::{apply_h, find_homography_ransac, Pt, H3};
use crate::img::{DynImg, Gray, Rgb};
use crate::imgproc::{clahe, flat_field, normalize_minmax};
use crate::layoutfile;
use crate::qr::{decode_qr_rgb, parse_qr_payload, qr_field};
use crate::sheet::{marker_id_scheme, sheet_marker_ids};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

pub const PROXY_SIDES: [usize; 2] = [2400, 1200];
pub const RESIDUAL_OUTLIER_MM: f64 = 2.5;
pub const RESIDUAL_WARN_MM: f64 = 1.0;
pub const FINE_ALIGN_MIN_MM: f64 = 0.15;
/// Tope de píxeles de un lienzo, derivado del techo de memoria real de
/// wasm32 (ver codecs::MAX_CORE_BYTES). Un número de píxeles a secas no
/// dice nada por sí solo: el mismo escaneo en 16 bits pesa el doble.
pub const MAX_IMAGE_PIXELS: usize = crate::codecs::MAX_CORE_PIXELS as usize;
/// Escala medida admisible (px de escaneo por px de layout). Fuera de este
/// rango la medida es basura, y por arriba el enderezado deja de caber en
/// memoria por mucho que el lienzo sea razonable.
pub const SCALE_MIN: f64 = 0.2;
pub const SCALE_MAX: f64 = 12.0;

/// ¿Cabe un lienzo de `w`×`h` px en el tope de la aplicación? El producto se
/// evalúa en i128 porque `usize` es de 32 bits en wasm32 y `[profile.release]`
/// no comprueba desbordamiento: en usize, 65544×65544 da la vuelta a 1_048_640
/// y colaría por debajo del tope. Mismo patrón que en `sheet.rs`.
pub fn fits_image_budget(w: u64, h: u64) -> bool {
    w > 0 && h > 0 && (w as i128) * (h as i128) <= MAX_IMAGE_PIXELS as i128
}

/// Bytes que necesita el enderezado de un lienzo de `w`×`h`. Son DOS copias
/// vivas a la vez, el escaneo de origen y el resultado, y por eso un tope en
/// píxeles no dice nada: el mismo escaneo en 16 bits pesa el doble que en 8, y
/// 16 bits es justo lo que pide el trabajo profesional.
pub fn rectify_bytes(w: u64, h: u64, sixteen: bool) -> u64 {
    let bpp: u64 = if sixteen { 6 } else { 3 };
    w.saturating_mul(h).saturating_mul(bpp).saturating_mul(2)
}

#[derive(Clone)]
pub struct ScanOptions {
    pub bleed: f64,
    pub min_markers: usize,
    pub mode: String, // auto | normal | cyanotype
    pub resize_to_original: bool,
    pub fine_align: bool,
    /// Hoja asignada a mano: cuando el QR no se lee y los IDs de marcador no
    /// bastan, el usuario dice a qué hoja pertenece este escaneo.
    pub forced_sheet: Option<i64>,
    /// Relleno de lo que un recorte con bleed negativo saca de la hoja.
    pub fill: FillMode,
    /// Pintar los marcadores de registro con el papel que los rodea antes
    /// de recortar (para recortes que salen del panel y los alcanzan).
    pub erase_markers: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            bleed: 0.015,
            min_markers: 3,
            mode: "auto".into(),
            resize_to_original: false,
            fine_align: true,
            forced_sheet: None,
            fill: FillMode::Legacy,
            erase_markers: false,
        }
    }
}

// ────────────────────────────────────────────────────────────────
// Variantes de grises (estrategias de preprocesado)
// ────────────────────────────────────────────────────────────────

/// El modo de cianotipia llega como "cyanotype" desde la web actual y como
/// "cianotipia" desde los layouts y presets ya guardados: ambos valen.
pub fn is_cyan_mode(mode: &str) -> bool {
    let m = mode.trim().to_ascii_lowercase();
    m.starts_with("cyan") || m.starts_with("cian")
}

/// Una forma de llevar el escaneo a grises antes de buscar marcadores.
#[derive(Clone, Copy)]
enum Variant {
    Gris,
    Rojo,
    GrisClahe,
    RojoClahe,
    RojoAplanado,
    GrisNorm,
}

impl Variant {
    fn name(self) -> &'static str {
        match self {
            Variant::Gris => "gris",
            Variant::Rojo => "canal_rojo",
            Variant::GrisClahe => "gris_clahe",
            Variant::RojoClahe => "canal_rojo_clahe",
            Variant::RojoAplanado => "rojo_aplanado",
            Variant::GrisNorm => "gris_norm",
        }
    }

    /// El orden en que se prueban: primero la que suele bastar en cada modo.
    fn order(mode: &str) -> [Variant; 6] {
        use Variant::*;
        if is_cyan_mode(mode) {
            [Rojo, RojoAplanado, RojoClahe, Gris, GrisClahe, GrisNorm]
        } else {
            [Gris, Rojo, GrisClahe, RojoClahe, RojoAplanado, GrisNorm]
        }
    }
}

/// Las variantes de grises de una imagen, calculadas la primera vez que se
/// piden. Casi siempre basta con la primera de la lista: calcular las seis
/// por adelantado (dos CLAHE y un aplanado de fondo) era la mayor parte del
/// tiempo de la detección, y se repetía por cada marcador en el afinado.
struct GrayVariants<'a> {
    rgb: &'a Rgb,
    done: [OnceCell<Gray>; 6],
}

impl<'a> GrayVariants<'a> {
    fn new(rgb: &'a Rgb) -> Self {
        GrayVariants {
            rgb,
            done: Default::default(),
        }
    }

    fn get(&self, v: Variant) -> &Gray {
        self.done[v as usize].get_or_init(|| match v {
            Variant::Gris => self.rgb.to_gray(),
            Variant::Rojo => self.rgb.red_channel(),
            Variant::GrisClahe => clahe(self.get(Variant::Gris), 3.0, 8),
            Variant::RojoClahe => clahe(self.get(Variant::Rojo), 3.0, 8),
            Variant::RojoAplanado => flat_field(self.get(Variant::Rojo)),
            Variant::GrisNorm => normalize_minmax(self.get(Variant::Gris)),
        })
    }

    /// La variante, o su negativo.
    fn polarized(&self, v: Variant, inverted: bool) -> Cow<'_, Gray> {
        if inverted {
            Cow::Owned(self.get(v).invert())
        } else {
            Cow::Borrowed(self.get(v))
        }
    }
}

/// Resultado de la detección multi-estrategia.
pub struct MultiDetect {
    pub strategy: String,
    pub found: HashMap<u32, [Pt; 4]>,
    pub inverted: bool,
    pub escalated: bool,
}

/// Prueba variantes de preprocesado (ambas polaridades) y perfiles del
/// detector; devuelve la mejor detección.
/// `target`: cuántos marcadores hay REALMENTE en una hoja. En layouts sin QR
/// `expected` es la unión de los IDs de todas las hojas, así que sin este tope
/// el detector agotaría todas las variantes buscando marcadores inexistentes.
pub fn detect_markers_multi(
    rgb: &Rgb,
    dict: Dict,
    expected: &[u32],
    mode: &str,
    polaridad: &str,
    escalar: bool,
    target: usize,
) -> MultiDetect {
    let expected_set: std::collections::HashSet<u32> = expected.iter().cloned().collect();
    let target = target.min(expected_set.len()).max(1);
    let solido = 3usize.max(target / 2);
    let mut profiles: Vec<(&str, bool)> = vec![(mode, false)];
    if escalar && !is_cyan_mode(mode) {
        profiles.push(("cianotipia", true));
    }
    let mut best = MultiDetect {
        strategy: String::new(),
        found: HashMap::new(),
        inverted: false,
        escalated: false,
    };
    let grays = GrayVariants::new(rgb);
    for (prof_mode, escalated) in profiles {
        let params = params_for_mode(prof_mode);
        let detect_on = |name: &str, g: &Gray, inverted: bool, best: &mut MultiDetect| -> bool {
            let dets = detect_markers(g, dict, &params);
            let mut found: HashMap<u32, [Pt; 4]> = HashMap::new();
            for d in dets {
                let id = d.id as u32;
                if expected_set.contains(&id) && !found.contains_key(&id) {
                    found.insert(id, d.corners);
                }
            }
            if found.len() > best.found.len() {
                best.strategy = format!(
                    "{}{}{}",
                    name,
                    if inverted { "_invertido" } else { "" },
                    if escalated { "_ciano" } else { "" }
                );
                best.found = found;
                best.inverted = inverted;
                best.escalated = escalated;
            }
            best.found.len() >= target
        };

        let inv_first = polaridad == "invertida_primero";
        let order = Variant::order(prof_mode);
        let mut completo = false;
        for v in order {
            let img = grays.polarized(v, inv_first);
            if detect_on(v.name(), &img, inv_first, &mut best) {
                completo = true;
                break;
            }
        }
        if !completo && polaridad != "normal" && best.found.len() < solido {
            for v in order {
                let img = grays.polarized(v, !inv_first);
                if detect_on(v.name(), &img, !inv_first, &mut best) {
                    break;
                }
            }
        }
        if best.found.len() >= solido {
            break;
        }
    }
    best
}

/// Detección en proxy con prueba de espejo y mapeo exacto a resolución
/// completa. Devuelve además si hubo que voltear la imagen.
pub struct OrientedDetect {
    pub strategy: String,
    pub found: HashMap<u32, [Pt; 4]>,
    pub flipped: bool,
    pub inverted: bool,
    pub escalated: bool,
}

pub fn detect_oriented(
    img: &mut DynImg,
    dict: Dict,
    expected: &[u32],
    mode: &str,
    target: usize,
) -> OrientedDetect {
    let (w, _h) = img.size();
    let target = target.min(expected.len()).max(1);
    let objetivo = 3usize.max(target / 2);

    let mut out = OrientedDetect {
        strategy: String::new(),
        found: HashMap::new(),
        flipped: false,
        inverted: false,
        escalated: false,
    };
    let mut factor = 1.0f64;
    let mut wp = w;
    let mut factor_prev: Option<f64> = None;
    'outer: for (idx, &max_side) in PROXY_SIDES.iter().enumerate() {
        let (proxy, f) = img.proxy_rgb8(max_side);
        if let Some(fp) = factor_prev {
            if (f - fp).abs() < 1e-9 {
                continue;
            }
        }
        factor_prev = Some(f);
        let sufijo = if idx > 0 { "_bin" } else { "" };
        for flip in [false, true] {
            let cara = if flip {
                Cow::Owned(proxy.flip_horizontal())
            } else {
                Cow::Borrowed(&proxy)
            };
            let det = detect_markers_multi(&cara, dict, expected, mode, "ambas", true, target);
            if det.found.len() > out.found.len() {
                out.strategy = format!(
                    "{}{}{}",
                    det.strategy,
                    if flip { "_espejado" } else { "" },
                    sufijo
                );
                out.found = det.found;
                out.flipped = flip;
                out.inverted = det.inverted;
                out.escalated = det.escalated;
                factor = f;
                wp = cara.w;
            }
            if out.found.len() >= objetivo {
                break 'outer;
            }
        }
    }

    if out.flipped {
        img.flip_horizontal();
    }
    // mapear esquinas proxy → resolución completa (con el volteo exacto)
    let mut full: HashMap<u32, [Pt; 4]> = HashMap::new();
    for (id, corners) in &out.found {
        let mut cf = *corners;
        for c in cf.iter_mut() {
            if out.flipped {
                c.0 = (w as f64 - 1.0) - ((wp as f64 - 1.0) - c.0) * factor;
                c.1 *= factor;
            } else {
                c.0 *= factor;
                c.1 *= factor;
            }
        }
        full.insert(*id, cf);
    }
    out.found = full;
    out
}

/// Re-detecta cada marcador en un recorte a resolución completa (subpíxel).
pub fn refine_corners_fullres(
    img: &DynImg,
    full: &HashMap<u32, [Pt; 4]>,
    dict: Dict,
    mode: &str,
    polaridad: &str,
) -> HashMap<u32, [Pt; 4]> {
    let (w, h) = img.size();
    let params = params_for_mode(mode);
    let mut refined = HashMap::new();
    for (&mid, corners) in full {
        let xs: Vec<f64> = corners.iter().map(|c| c.0).collect();
        let ys: Vec<f64> = corners.iter().map(|c| c.1).collect();
        let x1 = xs.iter().cloned().fold(f64::MAX, f64::min);
        let x2 = xs.iter().cloned().fold(f64::MIN, f64::max);
        let y1 = ys.iter().cloned().fold(f64::MAX, f64::min);
        let y2 = ys.iter().cloned().fold(f64::MIN, f64::max);
        let side = (x2 - x1).max(y2 - y1);
        let pad = side * 0.6;
        let rx1 = ((x1 - pad).max(0.0)) as usize;
        let ry1 = ((y1 - pad).max(0.0)) as usize;
        let rx2 = ((x2 + pad) as usize).min(w);
        let ry2 = ((y2 + pad) as usize).min(h);
        if rx2.saturating_sub(rx1) < 8 || ry2.saturating_sub(ry1) < 8 {
            refined.insert(mid, *corners);
            continue;
        }
        let crop = img.crop_rgb8(rx1, ry1, rx2, ry2);
        match find_marker(&crop, mid, dict, &params, mode, polaridad) {
            Ok(mut c) => {
                for p in c.iter_mut() {
                    p.0 += rx1 as f64;
                    p.1 += ry1 as f64;
                }
                refined.insert(mid, c);
            }
            Err(_) => {
                refined.insert(mid, *corners);
            }
        }
    }
    refined
}

/// Las esquinas del marcador `mid` en un recorte, probando las variantes de
/// una en una (en la polaridad que toque primero) hasta que aparece. Si no
/// aparece, los demás marcadores que se leyeron.
fn find_marker(
    crop: &Rgb,
    mid: u32,
    dict: Dict,
    params: &DetectorParams,
    mode: &str,
    polaridad: &str,
) -> Result<[Pt; 4], Vec<Detection>> {
    let polarities: &[bool] = match polaridad {
        "invertida_primero" => &[true, false],
        "normal" => &[false],
        _ => &[false, true],
    };
    let grays = GrayVariants::new(crop);
    let mut others = Vec::new();
    for &inverted in polarities {
        for v in Variant::order(mode) {
            let g = grays.polarized(v, inverted);
            let dets = detect_markers(&g, dict, params);
            if let Some(d) = dets.iter().find(|d| d.id as u32 == mid) {
                return Ok(d.corners);
            }
            others.extend(dets);
        }
    }
    Err(others)
}

// ────────────────────────────────────────────────────────────────
// Escala, correspondencias y residuos
// ────────────────────────────────────────────────────────────────

pub fn bbox_corners(b: [f64; 4]) -> [Pt; 4] {
    [(b[0], b[1]), (b[2], b[1]), (b[2], b[3]), (b[0], b[3])]
}

fn layout_bbox(layout_bboxes: &Value, id: u32) -> Option<[f64; 4]> {
    layout_bboxes
        .get(id.to_string())
        .and_then(layoutfile::bbox_of)
}

pub fn estimate_scale(detected: &HashMap<u32, [Pt; 4]>, layout_bboxes: &Value) -> Option<f64> {
    let mut ids: Vec<u32> = detected
        .keys()
        .cloned()
        .filter(|id| layout_bbox(layout_bboxes, *id).is_some())
        .collect();
    ids.sort();
    if ids.len() < 2 {
        return None;
    }
    let center_scan: HashMap<u32, Pt> = ids
        .iter()
        .map(|&id| {
            let c = detected[&id];
            (
                id,
                (
                    (c[0].0 + c[1].0 + c[2].0 + c[3].0) / 4.0,
                    (c[0].1 + c[1].1 + c[2].1 + c[3].1) / 4.0,
                ),
            )
        })
        .collect();
    let center_lay: HashMap<u32, Pt> = ids
        .iter()
        .map(|&id| {
            let b = layout_bbox(layout_bboxes, id).unwrap();
            (id, ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0))
        })
        .collect();
    let mut ratios = Vec::new();
    for i in 0..ids.len() {
        for j in i + 1..ids.len() {
            let (a, b) = (ids[i], ids[j]);
            let ds = ((center_scan[&a].0 - center_scan[&b].0).powi(2)
                + (center_scan[&a].1 - center_scan[&b].1).powi(2))
            .sqrt();
            let dl = ((center_lay[&a].0 - center_lay[&b].0).powi(2)
                + (center_lay[&a].1 - center_lay[&b].1).powi(2))
            .sqrt();
            if dl > 1.0 {
                ratios.push(ds / dl);
            }
        }
    }
    if ratios.is_empty() {
        return None;
    }
    ratios.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Some(ratios[ratios.len() / 2])
}

fn correspondences(
    refined: &HashMap<u32, [Pt; 4]>,
    layout_bboxes: &Value,
    s: f64,
) -> (Vec<Pt>, Vec<Pt>) {
    let mut src = Vec::new();
    let mut dst = Vec::new();
    let mut ids: Vec<u32> = refined.keys().cloned().collect();
    ids.sort();
    for id in ids {
        if let Some(b) = layout_bbox(layout_bboxes, id) {
            let corners = refined[&id];
            for k in 0..4 {
                src.push(corners[k]);
                let bc = bbox_corners(b);
                dst.push((bc[k].0 * s, bc[k].1 * s));
            }
        }
    }
    (src, dst)
}

/// Campo de residuos: (puntos_layout, errores, residuo_medio_por_marcador).
fn residual_field(
    m: &H3,
    refined: &HashMap<u32, [Pt; 4]>,
    layout_bboxes: &Value,
    s: f64,
) -> (Vec<Pt>, Vec<Pt>, HashMap<u32, f64>) {
    let mut pts = Vec::new();
    let mut errs = Vec::new();
    let mut per_marker = HashMap::new();
    for (&mid, corners) in refined {
        if let Some(b) = layout_bbox(layout_bboxes, mid) {
            let bc = bbox_corners(b);
            let mut acc = 0.0;
            for k in 0..4 {
                let proj = apply_h(m, corners[k]);
                let dst = (bc[k].0 * s, bc[k].1 * s);
                pts.push(dst);
                errs.push((proj.0 - dst.0, proj.1 - dst.1));
                acc += ((proj.0 - dst.0).powi(2) + (proj.1 - dst.1).powi(2)).sqrt();
            }
            per_marker.insert(mid, acc / 4.0);
        }
    }
    (pts, errs, per_marker)
}

fn px_per_mm(layout: &Value, s: f64) -> f64 {
    let dpi = layout["lienzo"]["dpi"].as_f64().unwrap_or(300.0);
    (s * dpi / 25.4).max(1e-6)
}

/// Corrector local de recortes (papel deformado): interpola el campo de
/// residuos con ponderación por distancia inversa. Serializable para poder
/// cruzar el puente WASM↔JS en el camino con warp por WebGPU.
#[derive(Serialize, Deserialize, Clone)]
pub struct LocalShift {
    pub pts: Vec<Pt>,
    pub errs: Vec<Pt>,
    pub eps2: f64,
}

impl LocalShift {
    pub fn shift(&self, bbox: [f64; 4]) -> (f64, f64) {
        let cx = (bbox[0] + bbox[2]) / 2.0;
        let cy = (bbox[1] + bbox[3]) / 2.0;
        let mut wsum = 0.0;
        let mut dx = 0.0;
        let mut dy = 0.0;
        for i in 0..self.pts.len() {
            let d2 = (self.pts[i].0 - cx).powi(2) + (self.pts[i].1 - cy).powi(2);
            let w = 1.0 / (d2 + self.eps2);
            wsum += w;
            dx += w * self.errs[i].0;
            dy += w * self.errs[i].1;
        }
        if wsum <= 0.0 {
            return (0.0, 0.0);
        }
        (dx / wsum, dy / wsum)
    }
}

fn make_local_shift(
    m: &H3,
    refined: &HashMap<u32, [Pt; 4]>,
    layout_bboxes: &Value,
    s: f64,
    px_mm: f64,
) -> Option<LocalShift> {
    let (pts, errs, _) = residual_field(m, refined, layout_bboxes, s);
    if pts.len() < 16 {
        return None;
    }
    let umbral = (FINE_ALIGN_MIN_MM * px_mm).max(0.75);
    let mut norms: Vec<f64> = errs
        .iter()
        .map(|e| (e.0 * e.0 + e.1 * e.1).sqrt())
        .collect();
    norms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if norms[norms.len() / 2] < umbral {
        return None;
    }
    let mut sides: Vec<f64> = refined
        .keys()
        .filter_map(|id| layout_bbox(layout_bboxes, *id))
        .map(|b| (b[2] - b[0]) * s)
        .collect();
    sides.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let eps2 = if sides.is_empty() {
        100.0
    } else {
        sides[sides.len() / 2].powi(2)
    };
    Some(LocalShift { pts, errs, eps2 })
}

/// Recuperación guiada de marcadores perdidos. Devuelve los que aparecen y,
/// en las hojas sin QR, los IDs AJENOS que se leen donde debía estar uno de
/// los que faltan: dicen que el escaneo es de otra hoja (`is_foreign_sheet`).
/// `pool` es cuántos IDs hay por posición (`marker_id_scheme`), None con QR.
pub fn recover_missing_markers(
    img: &DynImg,
    refined: &HashMap<u32, [Pt; 4]>,
    layout_bboxes: &Value,
    s: f64,
    dict: Dict,
    mode: &str,
    thresh: f64,
    polaridad: &str,
    pool: Option<u32>,
) -> (HashMap<u32, [Pt; 4]>, HashSet<u32>) {
    let mut out = (HashMap::new(), HashSet::new());
    let all_ids: Vec<u32> = layout_bboxes
        .as_object()
        .map(|o| o.keys().filter_map(|k| k.parse().ok()).collect())
        .unwrap_or_default();
    let missing: Vec<u32> = all_ids
        .iter()
        .cloned()
        .filter(|id| !refined.contains_key(id))
        .collect();
    if missing.is_empty() || refined.len() < 3 {
        return out;
    }
    let (src, dst) = correspondences(refined, layout_bboxes, s);
    if src.is_empty() {
        return out;
    }
    // homografía preliminar layout → escaneo
    let m0 = match find_homography_ransac(&dst, &src, thresh) {
        Some((m, _)) => m,
        None => return out,
    };
    let (w, h) = img.size();
    let params = params_for_mode(mode);
    for mid in missing {
        let b = match layout_bbox(layout_bboxes, mid) {
            Some(b) => b,
            None => continue,
        };
        let bc = bbox_corners(b);
        let proj: Vec<Pt> = bc
            .iter()
            .map(|&(x, y)| apply_h(&m0, (x * s, y * s)))
            .collect();
        let x1 = proj.iter().map(|p| p.0).fold(f64::MAX, f64::min);
        let x2 = proj.iter().map(|p| p.0).fold(f64::MIN, f64::max);
        let y1 = proj.iter().map(|p| p.1).fold(f64::MAX, f64::min);
        let y2 = proj.iter().map(|p| p.1).fold(f64::MIN, f64::max);
        let side = (x2 - x1).max(y2 - y1);
        if side < 6.0 {
            continue;
        }
        let pad = side;
        let rx1 = ((x1 - pad).max(0.0)) as usize;
        let ry1 = ((y1 - pad).max(0.0)) as usize;
        let rx2 = ((x2 + pad) as usize).min(w);
        let ry2 = ((y2 + pad) as usize).min(h);
        if rx2.saturating_sub(rx1) < 12 || ry2.saturating_sub(ry1) < 12 {
            continue;
        }
        let mut crop = img.crop_rgb8(rx1, ry1, rx2, ry2);
        let mut k = 1.0f64;
        if side < 60.0 {
            k = 3.0;
            crop = crate::img::resize_rgb(
                &crop,
                (crop.w as f64 * k) as usize,
                (crop.h as f64 * k) as usize,
                crate::img::Filter::Triangle,
            );
        }
        let to_scan = |p: Pt| (p.0 / k + rx1 as f64, p.1 / k + ry1 as f64);
        match (
            find_marker(&crop, mid, dict, &params, mode, polaridad),
            pool,
        ) {
            (Ok(c), _) => {
                out.0.insert(mid, c.map(to_scan));
            }
            // sólo cuenta uno de los que otra hoja lleva en esta posición, y
            // leído en su sitio y al derecho: un marcador propio a medio tapar
            // puede parecerse a cualquiera
            (Err(others), Some(pool)) => out.1.extend(
                others
                    .iter()
                    .filter(|d| {
                        d.id as u32 / pool == mid / pool
                            && d.corners.iter().zip(&proj).all(|(&c, p)| {
                                let c = to_scan(c);
                                (c.0 - p.0).hypot(c.1 - p.1) < side / 4.0
                            })
                    })
                    .map(|d| d.id as u32),
            ),
            (Err(_), None) => {}
        }
    }
    out
}

// ────────────────────────────────────────────────────────────────
// Recorte y proceso completo de un escaneo
// ────────────────────────────────────────────────────────────────

pub fn aplicar_bleed(x1: f64, y1: f64, x2: f64, y2: f64, factor: f64) -> (f64, f64, f64, f64) {
    let (w, h) = (x2 - x1, y2 - y1);
    let (rx, ry) = ((w * factor).trunc(), (h * factor).trunc());
    (x1 + rx, y1 + ry, x2 - rx, y2 - ry)
}

/// Esquina y tamaño del recorte de `bbox` en la hoja enderezada, o None si
/// queda vacío, no cabe en el tope de memoria o cae del todo fuera de la hoja.
fn crop_rect(
    warp: &DynImg,
    bbox: [f64; 4],
    s: f64,
    bleed: f64,
    local: Option<&LocalShift>,
) -> Option<(i64, i64, usize, usize)> {
    let mut fx1 = bbox[0] * s;
    let mut fy1 = bbox[1] * s;
    if let Some(ls) = local {
        let (dx, dy) = ls.shift([fx1, fy1, bbox[2] * s, bbox[3] * s]);
        fx1 += dx;
        fy1 += dy;
    }
    // El TAMAÑO sale sólo del tamaño del bbox, y la esquina se redondea
    // aparte: redondear los dos bordes por separado daba recortes que
    // variaban 1–2 px de un fotograma a otro según dónde cayeran en la hoja,
    // y el video final tenía que remuestrearlos todos a un tamaño común
    // (un desplazamiento subpíxel: más blando, y en 8 bits). Así, fotogramas
    // del mismo tamaño en el layout salen del mismo tamaño aquí, píxel a
    // píxel, y la fase del video los copia sin tocarlos.
    let (w, h) = ((bbox[2] - bbox[0]) * s, (bbox[3] - bbox[1]) * s);
    let (x1, y1, x2, y2) = aplicar_bleed(0.0, 0.0, w.round(), h.round(), bleed);
    let (cw, ch) = (x2 - x1, y2 - y1);
    if !(cw >= 1.0 && ch >= 1.0) || !fits_image_budget(cw as u64, ch as u64) {
        return None;
    }
    let (ox, oy) = ((fx1 + x1).round() as i64, (fy1 + y1).round() as i64);
    let (iw, ih) = warp.size();
    // del todo fuera de la hoja enderezada: no hay nada que recortar
    if ox >= iw as i64 || oy >= ih as i64 || ox + cw as i64 <= 0 || oy + ch as i64 <= 0 {
        return None;
    }
    Some((ox, oy, cw as usize, ch as usize))
}

fn crop_frame(
    warp: &DynImg,
    bbox: [f64; 4],
    s: f64,
    bleed: f64,
    local: Option<&LocalShift>,
) -> Option<DynImg> {
    let (ox, oy, cw, ch) = crop_rect(warp, bbox, s, bleed, local)?;
    Some(warp.crop_fixed(ox, oy, cw, ch))
}

/// `crop_frame` para los fotogramas: lo que sale de la hoja, o no se
/// escaneó, se rellena según `fill` (sin él, como `crop_frame`).
fn crop_frame_filled(
    warp: &DynImg,
    bbox: [f64; 4],
    s: f64,
    bleed: f64,
    local: Option<&LocalShift>,
    fill: Option<&FillCtx>,
) -> Option<DynImg> {
    let (ox, oy, cw, ch) = crop_rect(warp, bbox, s, bleed, local)?;
    Some(match fill {
        Some(ctx) => bleedfill::crop_filled(warp, ox, oy, cw, ch, ctx),
        None => warp.crop_fixed(ox, oy, cw, ch),
    })
}

fn crop_frame_rgb8(
    warp: &DynImg,
    bbox: [f64; 4],
    s: f64,
    bleed: f64,
    local: Option<&LocalShift>,
) -> Option<Rgb> {
    crop_frame(warp, bbox, s, bleed, local).map(|d| d.to_rgb8())
}

fn identify_sheet<'a>(
    warp: &DynImg,
    layout: &'a Value,
    s: f64,
    local: Option<&LocalShift>,
) -> Option<(&'a Value, String)> {
    let hojas = layout.get("hojas")?.as_array()?;
    let mut probadas: std::collections::HashSet<String> = std::collections::HashSet::new();
    for hoja_geom in hojas {
        if let Some(qrs) = hoja_geom.get("qrs").and_then(|v| v.as_object()) {
            for (_etq, qinfo) in qrs {
                let bbox = match layoutfile::bbox_of(&qinfo["bbox"]) {
                    Some(b) => b,
                    None => continue,
                };
                let key = format!("{:?}", bbox);
                if !probadas.insert(key) {
                    continue;
                }
                // bleed negativo = ampliar 35 % por lado
                let crop = match crop_frame_rgb8(warp, bbox, s, -0.35, local) {
                    Some(c) => c,
                    None => continue,
                };
                let texto = match decode_qr_rgb(&crop) {
                    Some(t) => t,
                    None => continue,
                };
                let payload = match parse_qr_payload(&texto) {
                    Some(p) => p,
                    None => continue,
                };
                let proy_qr = payload.proyecto.clone().unwrap_or_default();
                // el QR lleva el nombre sin su separador de campos: se compara
                // con el del layout escrito igual (ver qr::qr_payload)
                let proy_layout = qr_field(
                    layout
                        .get("proyecto")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                );
                if !proy_qr.trim().is_empty()
                    && !proy_layout.trim().is_empty()
                    && proy_qr.trim() != proy_layout.trim()
                {
                    continue; // QR de otro proyecto
                }
                if let Some(hn) = payload.hoja {
                    if let Some(hoja) = layoutfile::sheet_by_number(layout, hn) {
                        return Some((hoja, format!("QR from '{}'", payload.etiqueta)));
                    }
                }
                // v1: buscar la hoja que contiene la etiqueta
                let lab = payload.etiqueta;
                if !lab.is_empty() {
                    for h in hojas {
                        if h.get("frames").and_then(|f| f.get(&lab)).is_some() {
                            return Some((h, format!("QR v1 de '{lab}'")));
                        }
                    }
                }
            }
        }
    }
    None
}

/// Resultado del procesamiento de un escaneo.
pub struct ScanOutput {
    /// Informe JSON (compatible con ScanResult de la app original).
    pub result: Value,
    /// Recortes identificados: (etiqueta, imagen en profundidad nativa).
    pub frames: Vec<(String, DynImg)>,
    /// Recortes sin identificar (modo emergencia): (nombre_sugerido, imagen).
    pub unidentified: Vec<(String, DynImg)>,
    /// Miniatura de diagnóstico (alineación con rectángulos de colores).
    pub overlay: Option<Rgb>,
}

/// Marcadores del layout resueltos: mapa id→bbox (uniendo `ids_por_hoja` +
/// `bboxes_pos` cuando existen — hojas sin QR) y el mapa hoja→IDs.
pub struct LayoutMarkers {
    pub bboxes: Value,
    pub ids_por_hoja: Option<HashMap<i64, Vec<u32>>>,
    pub dict: Dict,
}

pub fn resolve_markers(layout: &Value) -> LayoutMarkers {
    let minfo = &layout["marcadores"];
    let dict = Dict::from_name(minfo["dict"].as_str().unwrap_or("DICT_4X4_50"));
    let iph: Option<HashMap<i64, Vec<u32>>> = minfo
        .get("ids_por_hoja")
        .and_then(|v| v.as_object())
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| {
                    let num = k.parse::<i64>().ok()?;
                    let ids: Vec<u32> = v
                        .as_array()?
                        .iter()
                        .filter_map(|x| x.as_u64().map(|u| u as u32))
                        .collect();
                    Some((num, ids))
                })
                .collect()
        })
        .filter(|m: &HashMap<i64, Vec<u32>>| !m.is_empty());
    let bboxes = match (&iph, minfo.get("bboxes_pos").and_then(|v| v.as_array())) {
        (Some(iph), Some(pos)) => {
            let mut map = serde_json::Map::new();
            for ids in iph.values() {
                for (j, id) in ids.iter().enumerate() {
                    if let Some(b) = pos.get(j) {
                        map.insert(id.to_string(), b.clone());
                    }
                }
            }
            Value::Object(map)
        }
        _ => minfo["bboxes"].clone(),
    };
    LayoutMarkers {
        bboxes,
        ids_por_hoja: iph,
        dict,
    }
}

/// Vota la hoja por los IDs de marcador detectados. Gana la hoja con más IDs
/// propios; un empate estricto = None (no identificable solo por marcadores).
pub fn vote_sheet(
    ids_por_hoja: &HashMap<i64, Vec<u32>>,
    detected: &HashSet<u32>,
) -> Option<(i64, usize)> {
    let mut best: Option<(i64, usize)> = None;
    let mut tied = false;
    for (&num, ids) in ids_por_hoja {
        let score = ids.iter().filter(|id| detected.contains(id)).count();
        match best {
            Some((_, b)) if score > b => {
                best = Some((num, score));
                tied = false;
            }
            Some((_, b)) if score == b => tied = true,
            None => best = Some((num, score)),
            _ => {}
        }
    }
    let (num, score) = best?;
    if tied || score == 0 {
        return None;
    }
    Some((num, score))
}

/// ¿Es de una hoja que no está en el layout? Cada hoja comparte la mitad de
/// sus IDs con otras (llevan un dígito del número, ver `marker_id_scheme`), así
/// que una de otra tanda gana la votación con esa mitad. Lo es si alguna hoja
/// posible explica más marcadores de los leídos que todas las del layout.
fn is_foreign_sheet(
    ids_por_hoja: &HashMap<i64, Vec<u32>>,
    dict: Dict,
    detected: &HashSet<u32>,
) -> bool {
    let score = |ids: &[u32]| ids.iter().filter(|id| detected.contains(id)).count();
    let best = ids_por_hoja.values().map(|v| score(v)).max().unwrap_or(0);
    let count = ids_por_hoja.values().map(Vec::len).max().unwrap_or(0) as u32;
    (1..=marker_id_scheme(dict, count).1)
        .any(|n| score(&sheet_marker_ids(dict, count, n as i64)) > best)
}

/// Identifica la hoja por los IDs de marcador detectados (hojas sin QR).
fn identify_by_markers<'a>(
    layout: &'a Value,
    ids_por_hoja: &HashMap<i64, Vec<u32>>,
    detected: &HashSet<u32>,
) -> Option<(&'a Value, String)> {
    let (num, score) = vote_sheet(ids_por_hoja, detected)?;
    layoutfile::sheet_by_number(layout, num).map(|h| (h, format!("marker IDs ({score} matching)")))
}

pub fn base_report(scan_name: &str) -> Value {
    json!({
        "scan": scan_name,
        "ok": false,
        "hoja_numero": Value::Null,
        "archivo_hoja": Value::Null,
        "marcadores": 0,
        "marcadores_total": 0,
        "estrategia": "",
        "escala": 0.0,
        "advertencias": [],
        "error": "",
        "espejado": false,
        "residual_mm": 0.0,
    })
}

/// Resultado de la fase de detección/alineación (pasos 1–4c).
pub struct DetectData {
    /// Homografía escaneo (ya des-espejado) → lienzo del layout × s.
    pub m: H3,
    pub s: f64,
    pub flipped: bool,
    pub out_w: usize,
    pub out_h: usize,
    pub refined: HashMap<u32, [Pt; 4]>,
    /// Los IDs de `refined` y los ajenos leídos en su sitio: con todos ellos
    /// se identifica la hoja (`FinishInput::refined_ids`).
    pub read_ids: HashSet<u32>,
    pub local: Option<LocalShift>,
}

macro_rules! warn_res {
    ($res:expr, $($arg:tt)*) => {
        $res["advertencias"].as_array_mut().unwrap().push(json!(format!($($arg)*)));
    };
}

/// Fase de detección: marcadores, escala, homografía y corrector local.
/// Muta `res` (informe) y voltea `img` en el sitio si llegó espejado.
/// `None` = fallo; el error ya quedó escrito en `res`.
pub fn detect_scan(
    img: &mut DynImg,
    layout: &Value,
    opts: &ScanOptions,
    markers: &LayoutMarkers,
    res: &mut Value,
) -> Option<DetectData> {
    macro_rules! warn {
        ($($arg:tt)*) => { warn_res!(res, $($arg)*) };
    }
    macro_rules! fail {
        ($($arg:tt)*) => {{
            res["error"] = json!(format!($($arg)*));
            return None;
        }};
    }

    let mode = if opts.mode == "auto" {
        layout
            .get("modo")
            .and_then(|v| v.as_str())
            .unwrap_or("normal")
            .to_string()
    } else {
        opts.mode.clone()
    };

    let lienzo = &layout["lienzo"];
    let page_w = lienzo["ancho_px"].as_f64().unwrap_or(0.0);
    let page_h = lienzo["alto_px"].as_f64().unwrap_or(0.0);
    if page_w <= 0.0 || page_h <= 0.0 || (page_w * page_h) as usize > MAX_IMAGE_PIXELS {
        fail!("The layout declares an impossible canvas ({page_w}×{page_h} px).");
    }
    let dict = markers.dict;
    let expected: Vec<u32> = markers
        .bboxes
        .as_object()
        .map(|o| o.keys().filter_map(|k| k.parse().ok()).collect())
        .unwrap_or_default();
    if expected.is_empty() {
        fail!("The layout is invalid or incomplete (no markers).");
    }
    // Cuántos marcadores hay físicamente en UNA hoja (en layouts sin QR,
    // `expected` es la unión de los IDs de todas las hojas).
    let per_sheet = markers
        .ids_por_hoja
        .as_ref()
        .and_then(|iph| iph.values().map(|v| v.len()).max())
        .unwrap_or(expected.len());
    res["marcadores_total"] = json!(per_sheet);

    // 1. Detección en proxy con espejo automático.
    let mut det = detect_oriented(img, dict, &expected, &mode, per_sheet);

    // 1b. Con identidad por marcadores: votar la hoja candidata YA y
    // restringir el resto del proceso a sus IDs. Sin esto, el afinado y la
    // recuperación guiada buscan los IDs de las demás hojas, releen los
    // marcadores reales como IDs ajenos (con la rotación equivocada) y el
    // control de residuos los tiene que descartar uno a uno.
    let restricted: Option<Vec<u32>> = markers.ids_por_hoja.as_ref().and_then(|iph| {
        let detected: HashSet<u32> = det.found.keys().cloned().collect();
        vote_sheet(iph, &detected).and_then(|(num, _)| iph.get(&num).cloned())
    });
    let layout_bboxes_owned: Value = match &restricted {
        Some(ids) => {
            let idset: HashSet<u32> = ids.iter().cloned().collect();
            det.found.retain(|id, _| idset.contains(id));
            let mut map = serde_json::Map::new();
            for id in ids {
                if let Some(b) = markers.bboxes.get(id.to_string()) {
                    map.insert(id.to_string(), b.clone());
                }
            }
            res["marcadores_total"] = json!(ids.len());
            Value::Object(map)
        }
        None => markers.bboxes.clone(),
    };
    let layout_bboxes = &layout_bboxes_owned;

    res["estrategia"] = json!(det.strategy);
    res["marcadores"] = json!(det.found.len());
    res["espejado"] = json!(det.flipped);
    if det.flipped {
        if layout
            .get("espejado")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
        {
            warn!("The scan arrived MIRRORED (film exposed flipped?); it was flipped back automatically before processing.");
        } else {
            warn!("Mirrored scan (unexpected: the negative was generated without mirroring); flipped back automatically.");
        }
    }
    if det.found.len() < 2.max(opts.min_markers) {
        fail!(
            "Only {} of {} markers were detected (minimum: {}). Check that the markers are not covered and that the whole sheet is inside the scan.",
            det.found.len(),
            // los de UNA hoja: sin QR, `expected` son los de todas
            res["marcadores_total"],
            opts.min_markers
        );
    }
    let polaridad = if det.inverted {
        "invertida_primero"
    } else {
        "ambas"
    };
    let det_mode = if det.escalated {
        "cianotipia".to_string()
    } else {
        mode.clone()
    };
    if det.inverted {
        warn!("Markers with INVERTED POLARITY (normal-mode sheet exposed as cyanotype?); they were detected in negative.");
    }

    // 2. Afinado a resolución completa.
    let mut refined = refine_corners_fullres(img, &det.found, dict, &det_mode, polaridad);

    // 3. Escala medida.
    let mut s = match estimate_scale(&refined, layout_bboxes) {
        Some(s) if (SCALE_MIN..=SCALE_MAX).contains(&s) => s,
        other => fail!("Could not estimate the scan scale (s={:?}).", other),
    };
    let diag = ((page_w * s).powi(2) + (page_h * s).powi(2)).sqrt();
    let thresh = (0.001 * diag).max(8.0);

    // 3b. Recuperación guiada.
    let pool = markers
        .ids_por_hoja
        .as_ref()
        .map(|_| marker_id_scheme(dict, per_sheet as u32).0);
    let (extra, foreign) = recover_missing_markers(
        img,
        &refined,
        layout_bboxes,
        s,
        dict,
        &det_mode,
        thresh,
        polaridad,
        pool,
    );
    if !extra.is_empty() {
        let mut ids: Vec<u32> = extra.keys().cloned().collect();
        ids.sort();
        warn!(
            "Recovered {} marker(s) in the guided second pass ({:?}).",
            extra.len(),
            ids
        );
        refined.extend(extra);
        res["marcadores"] = json!(refined.len());
        if let Some(s2) = estimate_scale(&refined, layout_bboxes) {
            if (SCALE_MIN..=SCALE_MAX).contains(&s2) {
                s = s2;
            }
        }
    }
    res["escala"] = json!((s * 10000.0).round() / 10000.0);

    // 4. Homografía RANSAC con todas las esquinas.
    let (src, dst) = correspondences(&refined, layout_bboxes, s);
    if src.is_empty() {
        fail!("No detected marker exists in the layout.");
    }
    // advertencia de dispersión
    {
        let x1 = dst.iter().map(|p| p.0).fold(f64::MAX, f64::min);
        let x2 = dst.iter().map(|p| p.0).fold(f64::MIN, f64::max);
        let y1 = dst.iter().map(|p| p.1).fold(f64::MAX, f64::min);
        let y2 = dst.iter().map(|p| p.1).fold(f64::MIN, f64::max);
        let cover = ((x2 - x1) * (y2 - y1)) / (page_w * s * page_h * s).max(1.0);
        if cover < 0.25 {
            warn!("The detected markers cover little of the sheet; alignment may lose precision near the far edges.");
        }
    }
    let (mut m, mask) = match find_homography_ransac(&src, &dst, thresh) {
        Some(r) => r,
        None => fail!("Could not compute the homography (degenerate markers)."),
    };
    let inliers = mask.iter().filter(|&&b| b).count();
    if inliers < 8 {
        warn!("Few consistent points in the alignment ({inliers}).");
    }

    // 4b. Control de precisión por residuos.
    let px_mm = px_per_mm(layout, s);
    let (_, _, resid) = residual_field(&m, &refined, layout_bboxes, s);
    if !resid.is_empty() {
        let mut vals: Vec<f64> = resid.values().cloned().collect();
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med = vals[vals.len() / 2];
        let lim = (RESIDUAL_OUTLIER_MM * px_mm).max(3.0 * med);
        let mut malos: Vec<u32> = resid
            .iter()
            .filter(|(_, &r)| r > lim)
            .map(|(&i, _)| i)
            .collect();
        malos.sort();
        if !malos.is_empty() && refined.len() - malos.len() >= 3.max(opts.min_markers) {
            for mid in &malos {
                refined.remove(mid);
            }
            res["marcadores"] = json!(refined.len());
            warn!(
                "Marker(s) {:?} discarded due to inconsistent residual (> {:.1} mm).",
                malos,
                lim / px_mm
            );
            let (src2, dst2) = correspondences(&refined, layout_bboxes, s);
            if let Some((m2, _)) = find_homography_ransac(&src2, &dst2, thresh) {
                m = m2;
            }
        }
        let (_, _, resid2) = residual_field(&m, &refined, layout_bboxes, s);
        if !resid2.is_empty() {
            let mut v2: Vec<f64> = resid2.values().cloned().collect();
            v2.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let residual_mm = (v2[v2.len() / 2] / px_mm * 1000.0).round() / 1000.0;
            res["residual_mm"] = json!(residual_mm);
            if residual_mm > RESIDUAL_WARN_MM {
                warn!("Imprecise alignment (residual ±{residual_mm:.1} mm): the paper probably warped when wet. Crops are corrected locally using nearby markers.");
            }
        }
    }

    // 4c. Corrector local.
    let local = if opts.fine_align {
        make_local_shift(&m, &refined, layout_bboxes, s, px_mm)
    } else {
        None
    };

    // 5. Dimensiones del enderezado. El área NO se comprueba en usize: en
    // wasm32 son 32 bits y el producto daría la vuelta por debajo del tope.
    let out_w = (page_w * s).round() as usize;
    let out_h = (page_h * s).round() as usize;
    if !fits_image_budget(out_w as u64, out_h as u64) {
        fail!("The requested rectification is disproportionate ({out_w}×{out_h} px); check the layout.");
    }
    // El enderezado tiene DOS copias vivas a la vez, el escaneo de origen y el
    // resultado, así que el tope en píxeles no basta: 16 bits pesan el doble
    // que 8, y 16 bits es justo lo que usa el trabajo profesional. Medirlo en
    // bytes es lo que deja entrar un A4 a 1200 dpi en 16 bits, y lo que hace
    // que un A3 a 1200 dpi lo diga claro en vez de abortar la instancia sin
    // ningún mensaje, que es como fallaba antes.
    let sixteen = matches!(img, DynImg::U16(_));
    let needed = rectify_bytes(out_w as u64, out_h as u64, sixteen);
    if needed > crate::codecs::MAX_CORE_BYTES {
        let mb = |b: u64| b / (1024 * 1024);
        fail!(
            "Straightening this scan needs about {} MB at {} bits per channel, and the browser can \
             address at most {} MB. Scan at 8 bits per channel, or at a lower dpi.",
            mb(needed),
            if sixteen { 16 } else { 8 },
            mb(crate::codecs::MAX_CORE_BYTES)
        );
    }
    Some(DetectData {
        m,
        s,
        flipped: det.flipped,
        out_w,
        out_h,
        read_ids: refined.keys().copied().chain(foreign).collect(),
        refined,
        local,
    })
}

/// Entrada mínima de la fase final (serializable a través del puente JS).
#[derive(Serialize, Deserialize)]
pub struct FinishInput {
    pub s: f64,
    pub refined_ids: HashSet<u32>,
    pub local: Option<LocalShift>,
    /// Qué parte de la hoja enderezada salió del escaneo (para rellenar lo
    /// que no). None: toda la hoja cuenta como escaneada.
    #[serde(default)]
    pub source: Option<SourceBounds>,
}

/// Fase final sobre la hoja YA enderezada: normalización opcional,
/// identificación (IDs de marcador → QR → eliminación) y recortes.
pub fn finish_scan(
    warp: DynImg,
    scan_name: &str,
    layout: &Value,
    opts: &ScanOptions,
    claimed_sheets: &HashMap<i64, String>,
    markers: &LayoutMarkers,
    fin: FinishInput,
    res: Value,
) -> ScanOutput {
    let mut frames: Vec<(String, DynImg)> = Vec::new();
    let mut unidentified: Vec<(String, DynImg)> = Vec::new();
    let mut out = finish_scan_with(
        warp,
        scan_name,
        layout,
        opts,
        claimed_sheets,
        markers,
        fin,
        res,
        &mut |kind, label, crop| match kind {
            CropKind::Frame => frames.push((label, crop)),
            CropKind::Unidentified => unidentified.push((label, crop)),
        },
    );
    out.frames = frames;
    out.unidentified = unidentified;
    out
}

/// Tipo de recorte que `finish_scan_with` entrega a su receptor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CropKind {
    /// Fotograma de una hoja identificada.
    Frame,
    /// Celda de una hoja sin identificar (modo emergencia).
    Unidentified,
}

/// Igual que `finish_scan`, pero entrega cada recorte a `sink` en cuanto lo
/// corta, en vez de guardarlos todos. Con un bleed negativo grande (recortes
/// que salen del panel, una técnica artística) cada recorte puede ocupar
/// varias veces el área de su celda, y con todos vivos a la vez el pico de
/// memoria superaba al de la hoja enderezada misma. Quien codifica cada
/// recorte a PNG y lo suelta (la API wasm) mantiene así el pico en la hoja
/// enderezada más UN recorte. Los campos `frames` y `unidentified` de la
/// salida quedan vacíos.
#[allow(clippy::too_many_arguments)]
pub fn finish_scan_with(
    mut warp: DynImg,
    scan_name: &str,
    layout: &Value,
    opts: &ScanOptions,
    claimed_sheets: &HashMap<i64, String>,
    markers: &LayoutMarkers,
    fin: FinishInput,
    mut res: Value,
    sink: &mut dyn FnMut(CropKind, String, DynImg),
) -> ScanOutput {
    let frames_out: Vec<(String, DynImg)> = Vec::new();
    let unidentified: Vec<(String, DynImg)> = Vec::new();
    let mut n_frames = 0usize;
    let s = fin.s;
    let local = fin.local;
    let source = fin.source;

    macro_rules! warn {
        ($($arg:tt)*) => { warn_res!(res, $($arg)*) };
    }

    // 5b. La tira de grises se MIDE siempre que la hoja la lleve, y los
    // recortes salen tal como se escanearon. La normalización es un paso
    // aparte sobre los recortes (`patch_curves` + `apply_level_curves`): así
    // activarla, desactivarla o cambiar la copia de referencia no obliga a
    // volver a detectar y enderezar cada escaneo.
    if let Some(patch_info) = layout.get("parche_grises").filter(|v| !v.is_null()) {
        match measure_patches(&warp, patch_info, s, local.as_ref()) {
            Some((m, niveles)) => {
                res["parche_medido"] = json!(m
                    .iter()
                    .map(|p| p.map(|x| (x * 10.0).round() / 10.0))
                    .collect::<Vec<_>>());
                res["parche_niveles"] = json!(niveles);
            }
            None => res["parche_medido"] = Value::Null,
        }
    }

    // 6. Identificación: la asignación manual manda (el usuario ya vio el
    // escaneo); si no la hay, IDs de marcador (hojas sin QR), luego QR
    // (proyectos con QR / legados), luego eliminación.
    let mut hoja: Option<(&Value, String)> = None;
    if let Some(num) = opts.forced_sheet {
        match layoutfile::sheet_by_number(layout, num) {
            Some(h) => {
                if let Some(otro) = claimed_sheets.get(&num) {
                    if otro != scan_name {
                        warn!("Sheet {num} was also claimed by '{otro}': the frames of whichever is processed last are the ones that stay.");
                    }
                }
                hoja = Some((h, format!("assigned by hand (sheet {num})")));
            }
            None => {
                warn!("Sheet {num} was assigned by hand but does not exist in this layout: falling back to automatic identification.");
            }
        }
    }
    let mut foreign = false;
    if hoja.is_none() {
        if let Some(iph) = &markers.ids_por_hoja {
            foreign = is_foreign_sheet(iph, markers.dict, &fin.refined_ids);
            if !foreign {
                hoja = identify_by_markers(layout, iph, &fin.refined_ids);
            }
        }
    }
    if hoja.is_none() {
        hoja = identify_sheet(&warp, layout, s, local.as_ref());
    }
    // una hoja que se sabe ajena no se identifica por eliminación
    if hoja.is_none() && !foreign {
        if let Some(hojas) = layout.get("hojas").and_then(|v| v.as_array()) {
            if hojas.len() == 1 {
                let numero = hojas[0].get("numero").and_then(|v| v.as_i64());
                let reclamada = numero.and_then(|n| claimed_sheets.get(&n));
                match reclamada {
                    Some(otro) if otro != scan_name => {
                        warn!("No identity found and sheet {} was already claimed by '{}': this scan goes to 'unidentified' to avoid overwriting it.", numero.unwrap(), otro);
                    }
                    _ => {
                        hoja = Some((&hojas[0], "only sheet in the layout".into()));
                        warn!("No marker identity or readable QR: sheet identified by elimination (the layout has a single sheet). Verify in the report that this scan belongs to this project.");
                    }
                }
            }
        }
    }

    let plantilla: Option<&Value> = hoja.as_ref().map(|(h, _)| *h).or_else(|| {
        layout
            .get("hojas")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
    });

    // Miniatura de diagnóstico (antes de decidir el error, como la original).
    // En layouts sin QR, los bboxes del overlay se restringen a los IDs de la
    // hoja identificada; con la unión de todas las hojas, cada posición se
    // pintaría también en rojo por los IDs ajenos "no detectados".
    let overlay_bboxes: Value = match &markers.ids_por_hoja {
        Some(iph) => {
            let ids: Vec<u32> = hoja
                .as_ref()
                .and_then(|(h, _)| h.get("numero").and_then(|n| n.as_i64()))
                .and_then(|n| iph.get(&n).cloned())
                .unwrap_or_else(|| fin.refined_ids.iter().cloned().collect());
            let mut map = serde_json::Map::new();
            for id in ids {
                if let Some(b) = markers.bboxes.get(id.to_string()) {
                    map.insert(id.to_string(), b.clone());
                }
            }
            Value::Object(map)
        }
        None => markers.bboxes.clone(),
    };
    let overlay = build_overlay(
        &warp,
        s,
        &overlay_bboxes,
        &fin.refined_ids,
        plantilla,
        local.as_ref(),
    );

    // Relleno y borrado de marcadores: después del overlay (que muestra los
    // marcadores tal como se escanearon) y de identificar la hoja, antes de
    // recortar. El color del papel solo se mide si alguna opción lo usa.
    let fill_ctx: Option<FillCtx> = if opts.fill != FillMode::Legacy || opts.erase_markers {
        let paper = bleedfill::paper_colour(&warp, source.as_ref());
        if opts.erase_markers {
            let rects: Vec<[f64; 4]> = overlay_bboxes
                .as_object()
                .map(|o| {
                    o.values()
                        .filter_map(layoutfile::bbox_of)
                        .map(|b| [b[0] * s, b[1] * s, b[2] * s, b[3] * s])
                        .collect()
                })
                .unwrap_or_default();
            bleedfill::erase_rects(&mut warp, &rects, source.as_ref(), paper);
        }
        (opts.fill != FillMode::Legacy).then(|| FillCtx {
            mode: opts.fill,
            paper,
            source: source.clone(),
        })
    } else {
        None
    };

    let (hoja, via) = match hoja {
        Some(hv) => hv,
        None => {
            warn!("Sheet not identified: crops saved as 'unidentified'.");
            if let Some(pl) = plantilla {
                if let Some(fs) = pl.get("frames").and_then(|v| v.as_object()) {
                    let mut items: Vec<(&String, &Value)> = fs.iter().collect();
                    items.sort_by_key(|(_, info)| {
                        info.get("celda").and_then(|c| c.as_i64()).unwrap_or(0)
                    });
                    for (i, (_lab, info)) in items.iter().enumerate() {
                        if let Some(b) = layoutfile::bbox_of(&info["bbox"]) {
                            if let Some(crop) = crop_frame_filled(
                                &warp,
                                b,
                                s,
                                opts.bleed,
                                local.as_ref(),
                                fill_ctx.as_ref(),
                            ) {
                                let stem = scan_name
                                    .rsplit_once('.')
                                    .map(|(a, _)| a)
                                    .unwrap_or(scan_name);
                                sink(
                                    CropKind::Unidentified,
                                    format!("{}_celda{}", stem, i + 1),
                                    crop,
                                );
                            }
                        }
                    }
                }
            }
            res["error"] =
                json!("The sheet could not be identified (no marker identity or readable QR).");
            return ScanOutput {
                result: res,
                frames: frames_out,
                unidentified,
                overlay,
            };
        }
    };

    res["hoja_numero"] = hoja.get("numero").cloned().unwrap_or(Value::Null);
    res["archivo_hoja"] = hoja.get("archivo_hoja").cloned().unwrap_or(Value::Null);
    res["via"] = json!(via);

    // 7. Recortar cada fotograma.
    if let Some(fs) = hoja.get("frames").and_then(|v| v.as_object()) {
        for (etiqueta, info) in fs {
            let b = match layoutfile::bbox_of(&info["bbox"]) {
                Some(b) => b,
                None => continue,
            };
            let mut crop =
                match crop_frame_filled(&warp, b, s, opts.bleed, local.as_ref(), fill_ctx.as_ref())
                {
                    Some(c) => c,
                    None => {
                        warn!("Empty crop for '{etiqueta}'.");
                        continue;
                    }
                };
            if opts.resize_to_original {
                if let Some(op) = info.get("orig_px").and_then(|v| v.as_array()) {
                    if op.len() == 2 {
                        // orig_px sale del layout: se mide en u64 y se compara
                        // con el tope ANTES de estrechar a usize, que en wasm32
                        // trunca a 32 bits y luego desborda dentro del remuestreo.
                        let ow = op[0].as_u64().unwrap_or(0);
                        let oh = op[1].as_u64().unwrap_or(0);
                        if fits_image_budget(ow, oh) {
                            crop = crate::img::resize_dyn(
                                &crop,
                                ow as usize,
                                oh as usize,
                                crate::img::Filter::Lanczos3,
                            );
                        } else if ow > 0 && oh > 0 {
                            warn!("'{etiqueta}': the layout asks to restore an impossible original size ({ow}×{oh} px); the crop is left at scan resolution.");
                        }
                    }
                }
            }
            sink(CropKind::Frame, etiqueta.clone(), crop);
            n_frames += 1;
        }
    }
    res["ok"] = json!(n_frames > 0);
    ScanOutput {
        result: res,
        frames: frames_out,
        unidentified,
        overlay,
    }
}

/// Procesa UN escaneo contra un layout normalizado v2 (camino todo-en-WASM).
/// `claimed_sheets`: hojas ya identificadas en el lote (nº → escaneo).
pub fn process_scan(
    img: DynImg,
    scan_name: &str,
    layout: &Value,
    opts: &ScanOptions,
    claimed_sheets: &HashMap<i64, String>,
) -> ScanOutput {
    let mut frames: Vec<(String, DynImg)> = Vec::new();
    let mut unidentified: Vec<(String, DynImg)> = Vec::new();
    let mut out = process_scan_with(
        img,
        scan_name,
        layout,
        opts,
        claimed_sheets,
        &mut |kind, label, crop| match kind {
            CropKind::Frame => frames.push((label, crop)),
            CropKind::Unidentified => unidentified.push((label, crop)),
        },
    );
    out.frames = frames;
    out.unidentified = unidentified;
    out
}

/// `process_scan` que entrega cada recorte a `sink` en cuanto lo corta (ver
/// `finish_scan_with`).
pub fn process_scan_with(
    mut img: DynImg,
    scan_name: &str,
    layout: &Value,
    opts: &ScanOptions,
    claimed_sheets: &HashMap<i64, String>,
    sink: &mut dyn FnMut(CropKind, String, DynImg),
) -> ScanOutput {
    let markers = resolve_markers(layout);
    let mut res = base_report(scan_name);
    let det = match detect_scan(&mut img, layout, opts, &markers, &mut res) {
        Some(d) => d,
        None => {
            return ScanOutput {
                result: res,
                frames: Vec::new(),
                unidentified: Vec::new(),
                overlay: None,
            }
        }
    };
    let warp = crate::geometry::warp_perspective(&img, &det.m, det.out_w, det.out_h);
    let (sw, sh) = img.size();
    drop(img);
    let fin = FinishInput {
        s: det.s,
        refined_ids: det.read_ids,
        local: det.local,
        source: crate::geometry::invert_h(&det.m).map(|minv| SourceBounds {
            minv,
            w: sw as f64,
            h: sh as f64,
        }),
    };
    finish_scan_with(
        warp,
        scan_name,
        layout,
        opts,
        claimed_sheets,
        &markers,
        fin,
        res,
        sink,
    )
}

/// Mide la tira de grises en la hoja enderezada: el color (8 bits, para que
/// una medición de un escaneo de 8 bits sirva a uno de 16 y al revés) de cada
/// parche, en el orden del layout, y sus niveles impresos. `None` si falta
/// algún parche o la tira no tiene contraste (pintada encima, fuera del
/// escaneo).
fn measure_patches(
    warp: &DynImg,
    patch_info: &Value,
    s: f64,
    local: Option<&LocalShift>,
) -> Option<(Vec<[f64; 3]>, Vec<i64>)> {
    let bboxes = patch_info.get("bboxes")?.as_array()?;
    let niveles: Vec<i64> = patch_info
        .get("niveles")?
        .as_array()?
        .iter()
        .filter_map(|x| x.as_i64())
        .collect();
    if niveles.len() < 2 || bboxes.len() != niveles.len() {
        return None;
    }
    let maxv = match warp {
        DynImg::U8(_) => 255.0f64,
        DynImg::U16(_) => 65535.0,
    };
    // mediana y no media: una pincelada o una mancha sobre el parche no lo
    // arrastra mientras cubra menos de la mitad
    let median_of = |b: &Value| -> Option<[f64; 3]> {
        let bb = layoutfile::bbox_of(b)?;
        let crop = crop_frame(warp, bb, s, 0.25, local)?;
        let mut ch: [Vec<f64>; 3] = Default::default();
        match &crop {
            DynImg::U8(i) => {
                for p in i.data.as_chunks::<3>().0 {
                    for c in 0..3 {
                        ch[c].push(p[c] as f64);
                    }
                }
            }
            DynImg::U16(i) => {
                for p in i.data.as_chunks::<3>().0 {
                    for c in 0..3 {
                        ch[c].push(p[c] as f64);
                    }
                }
            }
        }
        if ch[0].is_empty() {
            return None;
        }
        let mut out = [0.0; 3];
        for c in 0..3 {
            let v = &mut ch[c];
            v.sort_by(|a, b| a.total_cmp(b));
            out[c] = v[v.len() / 2] * 255.0 / maxv;
        }
        Some(out)
    };
    let measured = bboxes.iter().map(median_of).collect::<Option<Vec<_>>>()?;
    let lo = niveles.iter().enumerate().min_by_key(|(_, &n)| n)?.0;
    let hi = niveles.iter().enumerate().max_by_key(|(_, &n)| n)?.0;
    if (0..3).any(|c| measured[hi][c] - measured[lo][c] < 255.0 * 0.05) {
        return None;
    }
    Some((measured, niveles))
}

/// Curvas por canal (en 8 bits) que llevan los colores de una copia a los de
/// la tira objetivo. Tramos lineales entre parches; fuera de la tira, la
/// pendiente del tramo del extremo.
pub type LevelCurves = [Vec<(f64, f64)>; 3];

/// Construye las curvas de normalización con la tira de grises.
///
/// Modo normal: el negro y el blanco medidos vuelven a sus grises impresos,
/// canal a canal (lo que se imprimió es conocido). Sólo los extremos: los
/// grises intermedios impresos llevan la ganancia de punto de la impresora y
/// no son los digitales.
///
/// Cianotipia: lo impreso NO es conocido. La tira es un negativo y su copia
/// sale del azul y el papel de esa química, esa exposición y ese lavado, que
/// cambian de una copia a otra; forzar el parche oscuro a negro volvía gris
/// la copia azul. Cada copia se lleva a la tira de la copia de referencia que
/// elige el usuario (`reference`), con todos los parches y no sólo los
/// extremos: así también se igualan los medios tonos de una copia más o menos
/// expuesta (con sólo los extremos, una copia subexpuesta seguía a 31 niveles
/// de la referencia; con los cinco, a 1,5).
pub fn patch_curves(
    measured: &[[f64; 3]],
    niveles: &[i64],
    cyan: bool,
    reference: Option<&[[f64; 3]]>,
) -> Option<LevelCurves> {
    if measured.len() != niveles.len() || niveles.len() < 2 {
        return None;
    }
    let target: Vec<[f64; 3]> = if cyan {
        let r = reference?;
        if r.len() != niveles.len() {
            return None;
        }
        r.to_vec()
    } else {
        niveles.iter().map(|&n| [n as f64; 3]).collect()
    };
    let mut order: Vec<usize> = (0..niveles.len()).collect();
    order.sort_by_key(|&i| niveles[i]);
    if !cyan {
        order = vec![order[0], order[order.len() - 1]];
    }
    // puntos de control sólo donde medido y objetivo suben los dos: dos
    // parches que salieron iguales (luces quemadas, sombras empastadas) no
    // dan un tramo vertical ni invertido
    let mut curves: LevelCurves = Default::default();
    for c in 0..3 {
        let pts = &mut curves[c];
        for &i in &order {
            let (x, y) = (measured[i][c], target[i][c]);
            match pts.last() {
                Some(&(px, py)) if x - px < 255.0 * 0.01 || y <= py => {}
                _ => pts.push((x, y)),
            }
        }
        if pts.len() < 2 {
            return None;
        }
    }
    Some(curves)
}

/// Aplica las curvas a una imagen RGB de 8 o 16 bits, en el sitio.
pub fn apply_level_curves(img: &mut DynImg, curves: &LevelCurves) {
    let map = |c: usize, v: f64| -> f64 {
        let pts = &curves[c];
        let k = pts
            .partition_point(|&(x, _)| x <= v)
            .clamp(1, pts.len() - 1);
        let ((x0, y0), (x1, y1)) = (pts[k - 1], pts[k]);
        y0 + (v - x0) * (y1 - y0) / (x1 - x0)
    };
    match img {
        DynImg::U8(i) => {
            let luts: Vec<Vec<u8>> = (0..3)
                .map(|c| {
                    (0..256)
                        .map(|v| map(c, v as f64).round().clamp(0.0, 255.0) as u8)
                        .collect()
                })
                .collect();
            for p in i.data.as_chunks_mut::<3>().0 {
                for c in 0..3 {
                    p[c] = luts[c][p[c] as usize];
                }
            }
        }
        DynImg::U16(i) => {
            // tabla también aquí: una búsqueda por píxel y canal costaba
            // decenas de millones por recorte de 16 bits
            const K: f64 = 65535.0 / 255.0;
            let luts: Vec<Vec<u16>> = (0..3)
                .map(|c| {
                    (0..65536)
                        .map(|v| (map(c, v as f64 / K) * K).round().clamp(0.0, 65535.0) as u16)
                        .collect()
                })
                .collect();
            for p in i.data.as_chunks_mut::<3>().0 {
                for c in 0..3 {
                    p[c] = luts[c][p[c] as usize];
                }
            }
        }
    }
}

/// Miniatura de diagnóstico: verde = marcador detectado, rojo = perdido,
/// azul = frames, naranja = QRs (misma convención que el informe original).
fn build_overlay(
    warp: &DynImg,
    s: f64,
    layout_bboxes: &Value,
    refined_ids: &HashSet<u32>,
    plantilla: Option<&Value>,
    local: Option<&LocalShift>,
) -> Option<Rgb> {
    let (w, h) = warp.size();
    let k = (1600.0 / w.max(h) as f64).min(1.0);
    let (mini, _f) = warp.proxy_rgb8((w.max(h) as f64 * k) as usize);
    let mut mini = mini;
    let t = 2i64;
    let mut rect = |bbox: [f64; 4], color: [u8; 3], thick: i64, shift: bool| {
        let mut b = [bbox[0] * s, bbox[1] * s, bbox[2] * s, bbox[3] * s];
        if shift {
            if let Some(ls) = local {
                let (dx, dy) = ls.shift(b);
                b[0] += dx;
                b[2] += dx;
                b[1] += dy;
                b[3] += dy;
            }
        }
        let kk = mini.w as f64 / w as f64;
        mini.stroke_rect(
            (b[0] * kk) as i64,
            (b[1] * kk) as i64,
            (b[2] * kk) as i64,
            (b[3] * kk) as i64,
            thick,
            color,
        );
    };
    if let Some(obj) = layout_bboxes.as_object() {
        for (mid, bb) in obj {
            if let Some(b) = layoutfile::bbox_of(bb) {
                let ok = mid
                    .parse::<u32>()
                    .ok()
                    .is_some_and(|id| refined_ids.contains(&id));
                rect(
                    b,
                    if ok { [0, 200, 0] } else { [230, 0, 0] },
                    if ok { t } else { t * 2 },
                    false,
                );
            }
        }
    }
    if let Some(pl) = plantilla {
        if let Some(fs) = pl.get("frames").and_then(|v| v.as_object()) {
            for (_, info) in fs {
                if let Some(b) = layoutfile::bbox_of(&info["bbox"]) {
                    rect(b, [0, 140, 255], t, true);
                }
            }
        }
        if let Some(qs) = pl.get("qrs").and_then(|v| v.as_object()) {
            for (_, info) in qs {
                if let Some(b) = layoutfile::bbox_of(&info["bbox"]) {
                    rect(b, [255, 165, 0], t, true);
                }
            }
        }
    }
    Some(mini)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_budget_survives_a_32_bit_wrap() {
        // El caso del informe: lienzo de 5462×5462 px con escala ×12 da un
        // enderezado de 65544×65544. El área real son 4_296_015_936 px, pero en
        // usize de 32 bits (wasm32, sin overflow-checks) da la vuelta a
        // 1_048_640 y colaba por debajo del tope.
        let (w, h) = (5462u64 * 12, 5462u64 * 12);
        let wrapped = (w * h) % (1u64 << 32);
        assert!(
            wrapped < MAX_IMAGE_PIXELS as u64,
            "el guard viejo lo dejaba pasar"
        );
        assert!(!fits_image_budget(w, h));
        // un lienzo degenerado (todo el tope de ancho, la escala máxima de
        // alto) tampoco entra
        assert!(!fits_image_budget(
            MAX_IMAGE_PIXELS as u64,
            SCALE_MAX as u64
        ));
    }

    #[test]
    fn professional_scan_sizes_are_accepted_or_refused_on_memory() {
        use crate::codecs::MAX_CORE_BYTES;
        let gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
        // El requisito: A4 a 1200 dpi en 16 bits tiene que entrar.
        let a4_1200 = rectify_bytes(9921, 14031, true);
        assert!(
            a4_1200 <= MAX_CORE_BYTES,
            "A4@1200 16 bits pide {:.2} GiB",
            gib(a4_1200)
        );
        // A3 a 600 dpi en 16 bits también.
        assert!(rectify_bytes(7016, 9921, true) <= MAX_CORE_BYTES);
        // A3 a 1200 dpi en 16 bits NO cabe: dos copias son más de lo que
        // wasm32 puede direccionar. Se rechaza con mensaje, no abortando.
        assert!(rectify_bytes(14031, 19843, true) > MAX_CORE_BYTES);
        // pero el mismo A3 a 1200 dpi en 8 bits sí, que es justo la salida que
        // ofrece el mensaje de error.
        assert!(rectify_bytes(14031, 19843, false) <= MAX_CORE_BYTES);
    }

    #[test]
    fn image_budget_accepts_real_scans_and_rejects_the_degenerate() {
        // A4 a 600 dpi enderezado sigue entrando
        assert!(fits_image_budget(4960, 7016));
        assert!(fits_image_budget(MAX_IMAGE_PIXELS as u64, 1));
        assert!(!fits_image_budget(0, 100));
        assert!(!fits_image_budget(100, 0));
        // orig_px del layout: un u64 que en wasm32 se truncaría a 1 px al
        // estrecharlo a usize se rechaza antes de llegar al remuestreo
        assert!(!fits_image_budget((1u64 << 32) + 1, 1));
    }
}
