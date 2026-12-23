//! Copia de un frame NV12 a un búfer contiguo (plano Y y luego CbCr, sin
//! relleno entre filas), escalándolo si el tamaño de destino es otro.
//!
//! El escalado es bilineal en la CPU: lo usan las calidades de Twitch Enhanced
//! que codifican el lienzo a una resolución menor.

use super::cv::{PixelBuffer, Plane, format};

/// Bytes de un frame NV12 contiguo de `width`×`height` (lados pares).
pub(crate) fn frame_len(width: usize, height: usize) -> usize {
    width * height * 3 / 2
}

/// Escribe `src` en `dst` como NV12 contiguo de `width`×`height`. `false` si
/// `src` no es NV12, los lados no son pares o `dst` no mide `frame_len`.
pub(crate) fn write(src: &PixelBuffer, dst: &mut [u8], width: usize, height: usize) -> bool {
    let nv12 = matches!(src.pixel_format(), format::NV12_VIDEO_RANGE | format::NV12_FULL_RANGE);
    if !nv12 || width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) || dst.len() != frame_len(width, height) {
        return false;
    }
    let Some(lock) = src.lock_read() else { return false };
    let (Some(luma), Some(chroma)) = (lock.plane(0), lock.plane(1)) else { return false };
    let (y_dst, uv_dst) = dst.split_at_mut(width * height);
    scale_plane::<1>(&luma, y_dst, width, height);
    scale_plane::<2>(&chroma, uv_dst, width / 2, height / 2);
    true
}

/// Escala un plano de muestras de `C` bytes (1 en Y, 2 en CbCr) a
/// `width`×`height` muestras, filas contiguas.
///
/// Bilineal separable: primero mezcla las dos filas de origen en `mixed`
/// (bucle lineal que el compilador vectoriza) y después interpola en
/// horizontal. Sin redondeos intermedios, da lo mismo que interpolar las
/// cuatro muestras de golpe.
fn scale_plane<const C: usize>(src: &Plane<'_>, dst: &mut [u8], width: usize, height: usize) {
    let (row_len, src_len) = (width * C, src.width * C);
    if src.width == width && src.height == height {
        for (y, row) in dst.chunks_exact_mut(row_len).enumerate() {
            row.copy_from_slice(src.row(y, row_len));
        }
        return;
    }
    let columns = taps(src.width, width);
    let mut mixed = vec![[0u16; C]; src.width];
    for (y, row) in dst.chunks_exact_mut(row_len).enumerate() {
        let (top, bottom, fy) = tap(y, src.height, height);
        mix_rows(src.row(top, src_len), src.row(bottom, src_len), fy, mixed.as_flattened_mut());
        for (out, &(left, right, fx)) in row.as_chunks_mut::<C>().0.iter_mut().zip(&columns) {
            let (a, b) = (mixed[left], mixed[right]);
            for c in 0..C {
                // Dos interpolaciones: el resultado lleva 16 bits de fracción.
                out[c] = ((lerp(a[c].into(), b[c].into(), fx) + (1 << 15)) >> 16).min(255) as u8;
            }
        }
    }
}

/// `mixed[i]` = interpolación vertical de `top[i]` y `bottom[i]` con peso
/// `fy` (8 bits de fracción, cabe en `u16`). Las filas cortas dejan ceros.
fn mix_rows(top: &[u8], bottom: &[u8], fy: u32, mixed: &mut [u16]) {
    let len = top.len().min(bottom.len()).min(mixed.len());
    mixed[len..].fill(0);
    for ((m, &t), &b) in mixed.iter_mut().zip(top).zip(bottom) {
        *m = lerp(t.into(), b.into(), fy) as u16;
    }
}

/// Unidad de los pesos de interpolación (8 bits de fracción).
const ONE: u32 = 256;

/// Muestras vecinas en el origen y peso de la segunda, para cada muestra de destino.
fn taps(src_len: usize, dst_len: usize) -> Vec<(usize, usize, u32)> {
    (0..dst_len).map(|i| tap(i, src_len, dst_len)).collect()
}

/// Centros alineados: la muestra `i` del destino cae en `(i + ½)·src/dst − ½` del origen.
fn tap(i: usize, src_len: usize, dst_len: usize) -> (usize, usize, u32) {
    let last = src_len.saturating_sub(1);
    let pos = ((2 * i + 1) * src_len * ONE as usize / (2 * dst_len)).saturating_sub(ONE as usize / 2);
    let first = (pos / ONE as usize).min(last);
    let weight = if first == last { 0 } else { (pos % ONE as usize) as u32 };
    (first, (first + 1).min(last), weight)
}

/// `a` + (`b` − `a`)·`t`, multiplicado por `ONE` (8 bits más de fracción).
fn lerp(a: u32, b: u32, t: u32) -> u32 {
    a * (ONE - t) + b * t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::{BufferPool, ColorMatrix};

    fn frame(width: u32, height: u32, luma: impl Fn(usize, usize) -> u8, cb: u8, cr: u8) -> PixelBuffer {
        let pool = BufferPool::new(width, height, format::NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        let mut buffer = pool.next_mut().unwrap();
        let mut lock = buffer.lock().unwrap();
        let y = lock.plane_mut(0).unwrap();
        for row in 0..y.height {
            for col in 0..y.width {
                y.data[row * y.stride + col] = luma(col, row);
            }
        }
        let uv = lock.plane_mut(1).unwrap();
        for pair in uv.data.as_chunks_mut::<2>().0 {
            *pair = [cb, cr];
        }
        buffer.into_shared()
    }

    #[test]
    fn same_size_copies_planes_without_padding() {
        let src = frame(4, 2, |x, y| (y * 4 + x) as u8, 90, 200);
        let mut dst = vec![0; frame_len(4, 2)];
        assert!(write(&src, &mut dst, 4, 2));
        assert_eq!(dst, [0, 1, 2, 3, 4, 5, 6, 7, 90, 200, 90, 200]);
    }

    #[test]
    fn downscale_keeps_flat_colors_and_interpolates_gradients() {
        let src = frame(8, 4, |x, _| (x * 32) as u8, 16, 240);
        let mut dst = vec![0; frame_len(4, 2)];
        assert!(write(&src, &mut dst, 4, 2));
        // Cada muestra de destino es la media de dos columnas: (0+32)/2, (64+96)/2…
        assert_eq!(&dst[..4], &[16, 80, 144, 208]);
        assert_eq!(&dst[4..8], &[16, 80, 144, 208]);
        assert!(dst[8..].as_chunks::<2>().0.iter().all(|p| *p == [16, 240]));
    }

    #[test]
    fn rejects_odd_sizes_wrong_lengths_and_bgra() {
        let src = frame(4, 4, |_, _| 0, 128, 128);
        assert!(!write(&src, &mut vec![0; frame_len(4, 4) + 1], 4, 4));
        assert!(!write(&src, &mut [0; 15], 3, 3));
        let pool = BufferPool::new(4, 4, format::BGRA, ColorMatrix::Bt709).unwrap();
        let bgra = pool.next_mut().unwrap().into_shared();
        assert!(!write(&bgra, &mut vec![0; frame_len(4, 4)], 4, 4));
    }
}
