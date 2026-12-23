//! Fotos con etiqueta de orientación, de punta a punta: el archivo como lo
//! escribe un teléfono (píxeles tal como salen del sensor más una etiqueta
//! que dice cómo girarlos) → cabecera → secuencia del video final. El
//! navegador enseña esas fotos ya derechas; el núcleo tiene que coincidir.
//!
//! Lo que puede fallar, escrito antes que el código:
//!  1. la cabecera da el tamaño del sensor y no el que se ve: la celda de la
//!     hoja y el lienzo del video salen apaisados para una foto vertical;
//!  2. los píxeles salen girados aunque la vista previa se vea derecha;
//!  3. giro a la derecha y a la izquierda (6 y 8) intercambiados, o las
//!     variantes espejadas (2, 4, 5 y 7) sin espejar;
//!  4. cabecera y píxeles no coinciden: el fotograma se encaja con bandas
//!     blancas en un lienzo de otra forma;
//!  5. un TIFF con la etiqueta se trata distinto de un JPEG;
//!  6. girar un TIFF de 16 bits lo baja a 8;
//!  7. la foto sirve también de escaneo o de fotograma de una hoja: los otros
//!     dos caminos de decodificado se olvidan de la etiqueta;
//!  8. una etiqueta fuera de 1..=8 tumba el archivo en vez de ignorarse.

use image::codecs::jpeg::JpegEncoder;
use image::ImageEncoder;
use mxm_core::codecs::{decode, decode_rgba8};
use mxm_core::conform::{conform_png, probe};
use mxm_core::img::DynImg;

/// La escena, como se ve: vertical, con un color por cuadrante.
const W: usize = 96;
const H: usize = 160;
const QUADRANTS: [[u8; 3]; 4] = [[210, 40, 40], [40, 180, 60], [50, 70, 210], [220, 200, 60]];

fn scene(x: usize, y: usize) -> [u8; 3] {
    QUADRANTS[(x >= W / 2) as usize + 2 * (y >= H / 2) as usize]
}

/// Los píxeles que guarda el sensor para que, con la etiqueta `tag`, la foto
/// se vea como `scene`. Tabla de la norma EXIF (y de TIFF 6.0): a qué lado
/// de la imagen visible corresponden la primera fila y la primera columna.
fn stored(tag: u16) -> (usize, usize, Vec<u8>) {
    let (w, h) = if (5..=8).contains(&tag) {
        (H, W)
    } else {
        (W, H)
    };
    let mut data = Vec::with_capacity(w * h * 3);
    for row in 0..h {
        for col in 0..w {
            let (x, y) = match tag {
                2 => (W - 1 - col, row),         // arriba, derecha
                3 => (W - 1 - col, H - 1 - row), // abajo, derecha
                4 => (col, H - 1 - row),         // abajo, izquierda
                5 => (row, col),                 // izquierda, arriba
                6 => (W - 1 - row, col),         // derecha, arriba
                7 => (W - 1 - row, H - 1 - col), // derecha, abajo
                8 => (row, H - 1 - col),         // izquierda, abajo
                _ => (col, row),
            };
            data.extend_from_slice(&scene(x, y));
        }
    }
    (w, h, data)
}

/// Un directorio TIFF en little-endian. Cada entrada: etiqueta, tipo
/// (3 = SHORT, 4 = LONG), cuántos y valor.
fn tiff_ifd(entries: &[(u16, u16, u32, u32)]) -> Vec<u8> {
    let mut b = b"II\x2a\x00\x08\x00\x00\x00".to_vec();
    b.extend((entries.len() as u16).to_le_bytes());
    for &(tag, kind, count, value) in entries {
        b.extend(tag.to_le_bytes());
        b.extend(kind.to_le_bytes());
        b.extend(count.to_le_bytes());
        b.extend(value.to_le_bytes());
    }
    b.extend([0; 4]);
    b
}

fn phone_jpeg(tag: u16) -> Vec<u8> {
    let (w, h, data) = stored(tag);
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, 92);
    enc.set_exif_metadata(tiff_ifd(&[(0x0112, 3, 1, tag as u32)]))
        .unwrap();
    enc.write_image(&data, w as u32, h as u32, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

/// TIFF sin comprimir de 16 bits: cada muestra lleva un byte bajo que no
/// sobrevive a un paso por 8 bits.
fn tiff16(tag: u16) -> Vec<u8> {
    let (w, h, data) = stored(tag);
    let entries = |bits_at: u32, data_at: u32| {
        tiff_ifd(&[
            (256, 4, 1, w as u32),
            (257, 4, 1, h as u32),
            (258, 3, 3, bits_at),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (273, 4, 1, data_at),
            (274, 3, 1, tag as u32),
            (277, 3, 1, 3),
            (278, 4, 1, h as u32),
            (279, 4, 1, (data.len() * 2) as u32),
        ])
    };
    let head = entries(0, 0).len() as u32;
    let mut out = entries(head, head + 6);
    out.extend([16u8, 0, 16, 0, 16, 0]);
    for v in &data {
        out.extend(low_byte(*v).to_le_bytes());
    }
    out
}

fn low_byte(v: u8) -> u16 {
    ((v as u16) << 8) | 0x5A
}

/// El centro de cada cuadrante, y los cuatro bordes (ahí se verían bandas).
fn probes() -> Vec<(usize, usize)> {
    let mut p = Vec::new();
    for y in [2, H / 4, 3 * H / 4, H - 3] {
        for x in [2, W / 4, 3 * W / 4, W - 3] {
            p.push((x, y));
        }
    }
    p
}

fn close(got: [u8; 3], want: [u8; 3]) -> bool {
    (0..3).all(|c| got[c].abs_diff(want[c]) <= 12)
}

#[test]
fn tagged_photos_reach_the_video_as_they_are_seen() {
    for tag in 1..=8u16 {
        let (jpeg, tiff) = (phone_jpeg(tag), tiff16(tag));
        for (kind, bytes) in [("jpeg", &jpeg), ("tiff16", &tiff)] {
            let what = format!("{kind}, orientación {tag}");

            // 1 y 5: la cabecera dice el tamaño que se ve
            let info = probe(bytes).unwrap();
            assert_eq!((info.w, info.h), (W as u32, H as u32), "{what}: cabecera");
            assert_eq!(info.sixteen, kind == "tiff16", "{what}: profundidad");

            // 2, 3 y 4: el fotograma del video, al tamaño de la cabecera
            let png = conform_png(bytes, info.w, info.h, info.sixteen, false).unwrap();
            let out = image::load_from_memory(&png).unwrap();
            let rgb = out.to_rgb8();
            for (x, y) in probes() {
                let got = rgb.get_pixel(x as u32, y as u32).0;
                assert!(
                    close(got, scene(x, y)),
                    "{what}: en ({x}, {y}) sale {got:?} y se ve {:?}",
                    scene(x, y)
                );
            }

            // 7: el camino de los escaneos y el de los fotogramas de la hoja
            let (scan, _) = decode(bytes).unwrap();
            assert_eq!(scan.size(), (W, H), "{what}: escaneo");
            let (rgba, w, h, ..) = decode_rgba8(bytes).unwrap();
            assert_eq!((w, h), (W, H), "{what}: fotograma");
            for (x, y) in probes() {
                let i = (y * w + x) * 4;
                let frame = [rgba[i], rgba[i + 1], rgba[i + 2]];
                assert!(close(frame, scene(x, y)), "{what}: fotograma ({x}, {y})");
                let s = scan.to_rgb8().px(x, y);
                assert!(close(s, scene(x, y)), "{what}: escaneo ({x}, {y})");
            }

            // 6: los 16 bits llegan enteros al video y al escaneo
            if kind == "tiff16" {
                let want = scene(3, 5).map(low_byte);
                assert_eq!(out.to_rgb16().get_pixel(3, 5).0, want, "{what}: video");
                match &scan {
                    DynImg::U16(i) => assert_eq!(i.data[(5 * W + 3) * 3..][..3], want),
                    DynImg::U8(_) => panic!("{what}: el escaneo bajó a 8 bits"),
                }
            }
        }
    }

    // 8: una etiqueta imposible no dice nada
    for bytes in [phone_jpeg(0), phone_jpeg(99), tiff16(99)] {
        let info = probe(&bytes).unwrap();
        assert_eq!((info.w, info.h), (W as u32, H as u32));
        conform_png(&bytes, info.w, info.h, false, false).unwrap();
    }
}
