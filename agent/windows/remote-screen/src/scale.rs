//! Bilinear downscaling of 4-byte pixels on the CPU, for the software
//! encoder: the GPU path scales in the D3D11 video processor instead.

/// How a frame is sampled into a smaller picture: for each picture column and
/// row, the two source pixels around its centre and the second one's weight
/// out of 256. Columns are byte offsets into a row.
pub(crate) struct Scale {
    columns: Vec<(usize, usize, u16)>,
    rows: Vec<(usize, usize, u16)>,
    /// One source row blended from two, reused for each picture row.
    between: Vec<u8>,
}

impl Scale {
    /// Samples a `source` sized frame into a `target` sized picture.
    pub(crate) fn new(source: (u32, u32), target: (u32, u32)) -> Self {
        let samples = |source: usize, target: usize| {
            let source = source.max(1);
            (0..target).map(move |index| {
                // The centre of target pixel `index`, in source pixels times
                // 256, less half a pixel.
                let centre = ((2 * index + 1) * source * 256 / (2 * target)).saturating_sub(128);
                let first = (centre >> 8).min(source - 1);
                (first, (first + 1).min(source - 1), (centre & 255) as u16)
            })
        };
        Self {
            columns: samples(source.0 as usize, target.0 as usize)
                .map(|(left, right, weight)| (left * 4, right * 4, weight))
                .collect(),
            rows: samples(source.1 as usize, target.1 as usize).collect(),
            between: vec![0; source.0 as usize * 4],
        }
    }

    /// Scales `source`, whose rows are `pitch` bytes apart, into `target`,
    /// whose rows are packed. Each byte of a pixel is blended on its own, so
    /// the channel order does not matter.
    pub(crate) fn frame(&mut self, source: &[u8], pitch: usize, target: &mut [u8]) {
        let width = self.columns.len() * 4;
        let length = self.between.len();
        for (output, &(above, below, weight)) in
            target.chunks_exact_mut(width).zip(self.rows.iter())
        {
            let line = |row: usize| &source[row * pitch..][..length];
            let row = if weight == 0 {
                line(above)
            } else {
                // Byte by byte in 16 bits, which the products fit, so it
                // vectorizes.
                let keep = 256 - weight;
                for ((out, &first), &second) in
                    self.between.iter_mut().zip(line(above)).zip(line(below))
                {
                    *out =
                        ((u16::from(first) * keep + u16::from(second) * weight + 128) >> 8) as u8;
                }
                &self.between[..]
            };
            for (out, &(left, right, weight)) in output.chunks_exact_mut(4).zip(&self.columns) {
                let keep = 256 - weight;
                let (left, right) = (&row[left..left + 4], &row[right..right + 4]);
                for byte in 0..4 {
                    out[byte] =
                        ((u16::from(left[byte]) * keep + u16::from(right[byte]) * weight + 128)
                            >> 8) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Scale;

    #[test]
    fn half_size_averages_each_pair_and_a_flat_picture_stays_flat() {
        // Four pixels a row, two rows, with padding after each row.
        let pitch = 20;
        let mut source = vec![0_u8; pitch * 2];
        for (index, value) in [0_u8, 100, 200, 50].into_iter().enumerate() {
            for row in 0..2 {
                source[row * pitch + index * 4..][..4].fill(value);
            }
        }
        let mut target = vec![0_u8; 2 * 4];
        Scale::new((4, 2), (2, 1)).frame(&source, pitch, &mut target);
        assert_eq!(target, [50, 50, 50, 50, 125, 125, 125, 125]);

        let flat = vec![77_u8; 64 * 48 * 4];
        let mut target = vec![0_u8; 48 * 36 * 4];
        Scale::new((64, 48), (48, 36)).frame(&flat, 64 * 4, &mut target);
        assert!(target.iter().all(|&byte| byte == 77));
    }
}
