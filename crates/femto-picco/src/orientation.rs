//! Lossless transforms between logical view and calibrated portrait coordinates.
use crate::{Error, HEIGHT, PLANE_BYTES, WIDTH};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Orientation {
    #[default]
    Portrait,
    /// The physical device is turned clockwise from its portrait position.
    Clockwise,
    Inverted,
    Counterclockwise,
}
impl Orientation {
    pub const fn dimensions(self) -> (usize, usize) {
        match self {
            Self::Portrait | Self::Inverted => (HEIGHT, WIDTH),
            Self::Clockwise | Self::Counterclockwise => (WIDTH, HEIGHT),
        }
    }
    pub fn to_portrait(self, x: usize, y: usize) -> Option<(usize, usize)> {
        let (width, height) = self.dimensions();
        if x >= width || y >= height {
            return None;
        }
        Some(match self {
            Self::Portrait => (x, y),
            Self::Clockwise => (y, WIDTH - 1 - x),
            Self::Inverted => (HEIGHT - 1 - x, WIDTH - 1 - y),
            Self::Counterclockwise => (HEIGHT - 1 - y, x),
        })
    }
    pub fn from_portrait(self, x: usize, y: usize) -> Option<(usize, usize)> {
        if x >= HEIGHT || y >= WIDTH {
            return None;
        }
        Some(match self {
            Self::Portrait => (x, y),
            Self::Clockwise => (WIDTH - 1 - y, x),
            Self::Inverted => (HEIGHT - 1 - x, WIDTH - 1 - y),
            Self::Counterclockwise => (y, HEIGHT - 1 - x),
        })
    }
    /// Calls `write(native_byte_index, pixels)` for every byte of a native
    /// plane with the eight view pixels of its bits, most significant first.
    /// A view row is a run of native bits along a native row or a native
    /// column, forwards or backwards. Bytes are visited so that the view is
    /// read in at most eight sequential streams, because the frame is far
    /// larger than the data cache.
    fn bytes(self, pixels: &[u8], mut write: impl FnMut(usize, [u8; 8])) {
        let (width, _) = self.dimensions();
        let view = |row: usize, column: usize| {
            let (x, y) = self
                .from_portrait(HEIGHT - 1 - row, column)
                .expect("bounded native coordinates");
            y * width + x
        };
        let stride = WIDTH / 8;
        if width == WIDTH {
            // A view row is a native row.
            for row in 0..HEIGHT {
                let (first, last) = (view(row, 0), view(row, WIDTH - 1));
                let run = &pixels[first.min(last)..=first.max(last)];
                for (index, &(mut group)) in run.as_chunks::<8>().0.iter().enumerate() {
                    let column = if first < last {
                        index
                    } else {
                        group.reverse();
                        stride - 1 - index
                    };
                    write(row * stride + column, group);
                }
            }
        } else {
            // A view row is a native column, so a byte spans eight view rows.
            for column in 0..stride {
                let (first, last) = (view(0, column * 8), view(HEIGHT - 1, column * 8));
                let runs: [&[u8; HEIGHT]; 8] = core::array::from_fn(|bit| {
                    let start = view(0, column * 8 + bit).min(view(HEIGHT - 1, column * 8 + bit));
                    pixels[start..start + HEIGHT]
                        .try_into()
                        .expect("one view row")
                });
                for index in 0..HEIGHT {
                    let row = if first < last {
                        index
                    } else {
                        HEIGHT - 1 - index
                    };
                    write(row * stride + column, runs.map(|run| run[index]));
                }
            }
        }
    }

    /// Packs already quantized pixels without resampling or an intermediate frame.
    /// Invalid sizes or encodings leave the output unchanged.
    pub fn monochrome(
        self,
        pixels: &[u8],
        plane: &mut [u8],
    ) -> Result<(), Error<core::convert::Infallible>> {
        if pixels.len() != WIDTH * HEIGHT || plane.len() != PLANE_BYTES {
            return Err(Error::FrameSize);
        }
        if !quantized(pixels, 0x7f, 0x7f) {
            return Err(Error::FrameEncoding);
        }
        self.bytes(pixels, |native, group| {
            plane[native] = group
                .iter()
                .fold(0, |byte, pixel| (byte << 1) | (pixel >> 7));
        });
        Ok(())
    }
    /// Packs four-level pixels into the panel's absolute high and low planes.
    pub fn grayscale(
        self,
        pixels: &[u8],
        msb: &mut [u8],
        lsb: &mut [u8],
    ) -> Result<(), Error<core::convert::Infallible>> {
        if pixels.len() != WIDTH * HEIGHT || msb.len() != PLANE_BYTES || lsb.len() != PLANE_BYTES {
            return Err(Error::FrameSize);
        }
        // 0, 85, 170 and 255 repeat their two-bit level four times.
        if !quantized(pixels, 0x3f, 0x15) {
            return Err(Error::FrameEncoding);
        }
        // The level is in bits 7 and 6.
        self.bytes(pixels, |native, group| {
            let (mut high, mut low) = (0, 0);
            for pixel in group {
                high = (high << 1) | (pixel >> 7);
                low = (low << 1) | ((pixel >> 6) & 1);
            }
            msb[native] = high;
            lsb[native] = low;
        });
        Ok(())
    }
}

/// Whether every pixel repeats its top bits below them: the bits under
/// `low` equal the bits above them times `unit`. The frame is checked in
/// one pass without an early exit, a word at a time, since it is valid in
/// every ordinary call.
fn quantized(pixels: &[u8], low: u8, unit: u8) -> bool {
    let level = low.count_ones();
    let spread = |byte: u8| u32::from_ne_bytes([byte; 4]);
    let (words, rest) = pixels.as_chunks::<4>();
    let wrong = |word: [u8; 4]| {
        let word = u32::from_ne_bytes(word);
        (word & spread(low)) ^ (((word >> level) & spread(0xff >> level)) * u32::from(unit))
    };
    // Zero is quantized, so it pads the last word.
    let last = core::array::from_fn(|i| rest.get(i).copied().unwrap_or(0));
    words
        .iter()
        .fold(wrong(last), |bad, &word| bad | wrong(word))
        == 0
}
