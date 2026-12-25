use crate::error::CodecError;

pub const MAX_DIMENSION: u32 = 16_384;
const BLACK_LUMA: u8 = 16;
const NEUTRAL_CHROMA: u8 = 128;
const BGRA_BYTES: usize = 4;

#[derive(Clone, PartialEq, Eq)]
pub struct I420Frame {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

fn validate(width: u32, height: u32) -> Result<(), CodecError> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(CodecError::InvalidDimensions { width, height });
    }
    Ok(())
}

fn luma_from_rgb(red: i32, green: i32, blue: i32) -> u8 {
    (((66 * red + 129 * green + 25 * blue + 128) >> 8) + 16) as u8
}

fn chroma_from_rgb(red: i32, green: i32, blue: i32) -> (u8, u8) {
    let u = ((-38 * red - 74 * green + 112 * blue + 128) >> 8) + 128;
    let v = ((112 * red - 94 * green - 18 * blue + 128) >> 8) + 128;
    (u as u8, v as u8)
}

fn luma_row(bgra: &[u8], luma: &mut [u8]) {
    for (pixel, value) in bgra.as_chunks::<BGRA_BYTES>().0.iter().zip(luma) {
        *value = luma_from_rgb(
            i32::from(pixel[2]),
            i32::from(pixel[1]),
            i32::from(pixel[0]),
        );
    }
}

fn chroma_rows(top: &[u8], bottom: &[u8], u_row: &mut [u8], v_row: &mut [u8]) {
    const PAIR_BYTES: usize = 2 * BGRA_BYTES;
    let (top_pairs, top_rest) = top.as_chunks::<PAIR_BYTES>();
    let (bottom_pairs, bottom_rest) = bottom.as_chunks::<PAIR_BYTES>();
    for (((above, below), u), v) in top_pairs
        .iter()
        .zip(bottom_pairs)
        .zip(u_row.iter_mut())
        .zip(v_row.iter_mut())
    {
        let average = |channel: usize| {
            let sum = i32::from(above[channel])
                + i32::from(above[channel + BGRA_BYTES])
                + i32::from(below[channel])
                + i32::from(below[channel + BGRA_BYTES]);
            (sum + 2) >> 2
        };
        (*u, *v) = chroma_from_rgb(average(2), average(1), average(0));
    }
    if let (Some(u), Some(v), [above, ..]) = (
        u_row.get_mut(top_pairs.len()),
        v_row.get_mut(top_pairs.len()),
        top_rest.as_chunks::<BGRA_BYTES>().0,
    ) {
        let below = bottom_rest.as_chunks::<BGRA_BYTES>().0[0];
        let average =
            |channel: usize| (i32::from(above[channel]) + i32::from(below[channel]) + 1) >> 1;
        (*u, *v) = chroma_from_rgb(average(2), average(1), average(0));
    }
}

fn clamp_channel(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

impl I420Frame {
    pub fn black(width: u32, height: u32) -> Result<Self, CodecError> {
        validate(width, height)?;
        let luma_len = width as usize * height as usize;
        let chroma_len = Self::chroma_len(width, height);
        let mut data = vec![BLACK_LUMA; luma_len + 2 * chroma_len];
        data[luma_len..].fill(NEUTRAL_CHROMA);
        Ok(Self {
            width,
            height,
            data,
        })
    }

    pub(crate) fn chroma_width_of(width: u32) -> usize {
        width.div_ceil(2) as usize
    }

    pub(crate) fn chroma_height_of(height: u32) -> usize {
        height.div_ceil(2) as usize
    }

    fn chroma_len(width: u32, height: u32) -> usize {
        Self::chroma_width_of(width) * Self::chroma_height_of(height)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn chroma_width(&self) -> usize {
        Self::chroma_width_of(self.width)
    }

    pub fn chroma_height(&self) -> usize {
        Self::chroma_height_of(self.height)
    }

    fn luma_len(&self) -> usize {
        self.width as usize * self.height as usize
    }

    pub fn y(&self) -> &[u8] {
        &self.data[..self.luma_len()]
    }

    pub fn u(&self) -> &[u8] {
        let start = self.luma_len();
        &self.data[start..start + Self::chroma_len(self.width, self.height)]
    }

    pub fn v(&self) -> &[u8] {
        let start = self.luma_len() + Self::chroma_len(self.width, self.height);
        &self.data[start..]
    }

    pub(crate) fn planes_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let luma_len = self.luma_len();
        let chroma_len = Self::chroma_len(self.width, self.height);
        let (y, rest) = self.data.split_at_mut(luma_len);
        let (u, v) = rest.split_at_mut(chroma_len);
        (y, u, v)
    }

    pub(crate) fn as_ptr(&self) -> *const u8 {
        self.data.as_ptr()
    }

    pub fn from_bgra(
        width: u32,
        height: u32,
        bgra: &[u8],
        stride: usize,
    ) -> Result<Self, CodecError> {
        let mut frame = Self::black(width, height)?;
        frame.write_bgra(bgra, stride, |_| true)?;
        Ok(frame)
    }

    pub fn update_from_bgra(
        &mut self,
        previous: &[u8],
        current: &[u8],
        stride: usize,
    ) -> Result<bool, CodecError> {
        let row_bytes = self.width as usize * BGRA_BYTES;
        let rows = self.height as usize;
        if previous.len() != current.len() {
            return Err(CodecError::BufferTooSmall);
        }
        self.write_bgra(current, stride, |chroma_row| {
            let first = 2 * chroma_row;
            (first..(first + 2).min(rows)).any(|row| {
                let line = row * stride..row * stride + row_bytes;
                previous[line.clone()] != current[line]
            })
        })
    }

    fn write_bgra(
        &mut self,
        bgra: &[u8],
        stride: usize,
        wanted: impl Fn(usize) -> bool,
    ) -> Result<bool, CodecError> {
        let columns = self.width as usize;
        let rows = self.height as usize;
        let row_bytes = columns * BGRA_BYTES;
        if stride < row_bytes || bgra.len() < stride * (rows - 1) + row_bytes {
            return Err(CodecError::BufferTooSmall);
        }
        let chroma_width = self.chroma_width();
        let chroma_height = self.chroma_height();
        let (y_plane, u_plane, v_plane) = self.planes_mut();
        let mut changed = false;
        for chroma_row in 0..chroma_height {
            if !wanted(chroma_row) {
                continue;
            }
            changed = true;
            let top = 2 * chroma_row;
            let bottom = (top + 1).min(rows - 1);
            let line = |row: usize| &bgra[row * stride..row * stride + row_bytes];
            luma_row(line(top), &mut y_plane[top * columns..(top + 1) * columns]);
            if bottom != top {
                luma_row(
                    line(bottom),
                    &mut y_plane[bottom * columns..(bottom + 1) * columns],
                );
            }
            let chroma = chroma_row * chroma_width..(chroma_row + 1) * chroma_width;
            chroma_rows(
                line(top),
                line(bottom),
                &mut u_plane[chroma.clone()],
                &mut v_plane[chroma],
            );
        }
        Ok(changed)
    }

    pub fn to_bgra(&self) -> Vec<u8> {
        let columns = self.width as usize;
        let rows = self.height as usize;
        let chroma_width = self.chroma_width();
        let (y_plane, u_plane, v_plane) = (self.y(), self.u(), self.v());
        let mut out = vec![0u8; columns * rows * BGRA_BYTES];
        for y in 0..rows {
            for x in 0..columns {
                let c = i32::from(y_plane[y * columns + x]) - 16;
                let chroma_index = (y / 2) * chroma_width + x / 2;
                let d = i32::from(u_plane[chroma_index]) - 128;
                let e = i32::from(v_plane[chroma_index]) - 128;
                let offset = (y * columns + x) * BGRA_BYTES;
                out[offset] = clamp_channel((298 * c + 516 * d + 128) >> 8);
                out[offset + 1] = clamp_channel((298 * c - 100 * d - 208 * e + 128) >> 8);
                out[offset + 2] = clamp_channel((298 * c + 409 * e + 128) >> 8);
                out[offset + 3] = 255;
            }
        }
        out
    }
}

impl std::fmt::Debug for I420Frame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("I420Frame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn gradient_bgra(width: u32, height: u32, shift: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                out.push((((x + shift) % width) * 255 / width) as u8);
                out.push((y * 255 / height) as u8);
                out.push(((x + y) * 255 / (width + height)) as u8);
                out.push(255);
            }
        }
        out
    }

    #[test]
    fn black_frame_has_expected_plane_sizes_for_odd_dimensions() {
        let frame = I420Frame::black(5, 3).unwrap();
        assert_eq!(frame.y().len(), 15);
        assert_eq!(frame.chroma_width(), 3);
        assert_eq!(frame.chroma_height(), 2);
        assert_eq!(frame.u().len(), 6);
        assert_eq!(frame.v().len(), 6);
        assert!(frame.y().iter().all(|&value| value == 16));
        assert!(frame.u().iter().chain(frame.v()).all(|&value| value == 128));
    }

    #[test]
    fn primary_colors_convert_to_studio_range_reference_values() {
        let cases: [([u8; 4], (u8, u8, u8)); 5] = [
            ([0, 0, 0, 255], (16, 128, 128)),
            ([255, 255, 255, 255], (235, 128, 128)),
            ([0, 0, 255, 255], (82, 90, 240)),
            ([0, 255, 0, 255], (144, 54, 34)),
            ([255, 0, 0, 255], (41, 240, 110)),
        ];
        for (bgra, (y, u, v)) in cases {
            let frame = I420Frame::from_bgra(1, 1, &bgra, 4).unwrap();
            assert_eq!((frame.y()[0], frame.u()[0], frame.v()[0]), (y, u, v));
        }
    }

    #[test]
    fn bgra_round_trip_of_flat_colors_is_close() {
        for color in [[0u8, 0, 0], [255, 255, 255], [30, 120, 200], [200, 10, 90]] {
            let bgra: Vec<u8> = std::iter::repeat_n([color[0], color[1], color[2], 255], 16)
                .flatten()
                .collect();
            let restored = I420Frame::from_bgra(4, 4, &bgra, 16).unwrap().to_bgra();
            for (original, back) in bgra.iter().zip(&restored) {
                assert!(
                    original.abs_diff(*back) <= 3,
                    "{color:?}: {original} vs {back}"
                );
            }
        }
    }

    #[test]
    fn from_bgra_honours_row_stride_padding() {
        let mut padded = vec![0u8; 2 * 16];
        padded[..8].copy_from_slice(&[255, 255, 255, 255, 255, 255, 255, 255]);
        padded[16..24].copy_from_slice(&[255, 255, 255, 255, 255, 255, 255, 255]);
        let frame = I420Frame::from_bgra(2, 2, &padded, 16).unwrap();
        assert!(frame.y().iter().all(|&value| value == 235));
    }

    #[test]
    fn from_bgra_rejects_invalid_input() {
        assert_eq!(
            I420Frame::from_bgra(0, 4, &[], 0),
            Err(CodecError::InvalidDimensions {
                width: 0,
                height: 4
            })
        );
        assert_eq!(
            I420Frame::black(MAX_DIMENSION + 1, 1),
            Err(CodecError::InvalidDimensions {
                width: MAX_DIMENSION + 1,
                height: 1
            })
        );
        assert_eq!(
            I420Frame::from_bgra(2, 2, &[0u8; 15], 8),
            Err(CodecError::BufferTooSmall)
        );
        assert_eq!(
            I420Frame::from_bgra(2, 2, &[0u8; 16], 7),
            Err(CodecError::BufferTooSmall)
        );
    }

    #[test]
    fn gradient_survives_conversion_round_trip() {
        let bgra = gradient_bgra(16, 16, 0);
        let restored = I420Frame::from_bgra(16, 16, &bgra, 64).unwrap().to_bgra();
        let worst = bgra
            .iter()
            .zip(&restored)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap();
        assert!(worst <= 40, "worst channel error {worst}");
    }

    fn reference_conversion(width: usize, height: usize, bgra: &[u8]) -> I420Frame {
        let mut frame = I420Frame::black(width as u32, height as u32).unwrap();
        let chroma_width = frame.chroma_width();
        let chroma_height = frame.chroma_height();
        let (y_plane, u_plane, v_plane) = frame.planes_mut();
        let channel = |x: usize, y: usize, c: usize| i32::from(bgra[(y * width + x) * 4 + c]);
        for y in 0..height {
            for x in 0..width {
                y_plane[y * width + x] =
                    luma_from_rgb(channel(x, y, 2), channel(x, y, 1), channel(x, y, 0));
            }
        }
        for cy in 0..chroma_height {
            for cx in 0..chroma_width {
                let mut sums = [0i32; 3];
                let mut count = 0;
                for y in 2 * cy..(2 * cy + 2).min(height) {
                    for x in 2 * cx..(2 * cx + 2).min(width) {
                        for (c, sum) in sums.iter_mut().enumerate() {
                            *sum += channel(x, y, c);
                        }
                        count += 1;
                    }
                }
                let [b, g, r] = sums.map(|sum| (sum + count / 2) / count);
                (
                    u_plane[cy * chroma_width + cx],
                    v_plane[cy * chroma_width + cx],
                ) = chroma_from_rgb(r, g, b);
            }
        }
        frame
    }

    fn scattered_bgra(width: usize, height: usize, seed: u32) -> Vec<u8> {
        let mut value = seed;
        (0..width * height * 4)
            .map(|_| {
                value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (value >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn conversion_matches_the_reference_for_even_and_odd_sizes() {
        for (width, height) in [(1, 1), (2, 1), (1, 2), (5, 3), (16, 16), (33, 17), (64, 31)] {
            let bgra = scattered_bgra(width, height, 7);
            assert_eq!(
                I420Frame::from_bgra(width as u32, height as u32, &bgra, width * 4).unwrap(),
                reference_conversion(width, height, &bgra),
                "{width}x{height}"
            );
        }
    }

    #[test]
    fn partial_update_equals_a_full_conversion_and_reports_changes() {
        let (width, height) = (33usize, 17usize);
        let previous = scattered_bgra(width, height, 3);
        for row in 0..height {
            let mut current = previous.clone();
            current[(row * width + 32) * 4] ^= 0xff;
            let mut frame =
                I420Frame::from_bgra(width as u32, height as u32, &previous, width * 4).unwrap();
            assert!(
                frame
                    .update_from_bgra(&previous, &current, width * 4)
                    .unwrap()
            );
            assert_eq!(frame, reference_conversion(width, height, &current));
        }
        let mut frame =
            I420Frame::from_bgra(width as u32, height as u32, &previous, width * 4).unwrap();
        assert!(
            !frame
                .update_from_bgra(&previous, &previous, width * 4)
                .unwrap()
        );
        assert_eq!(
            frame.update_from_bgra(&previous[..8], &previous, width * 4),
            Err(CodecError::BufferTooSmall)
        );
    }
}
