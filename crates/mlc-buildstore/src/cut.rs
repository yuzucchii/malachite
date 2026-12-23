//! Where a file is cut into pieces: by its content (FastCDC with normalized chunking), so that a few bytes more at the
//! front of a file change one piece and not all that follow.

/// How long the pieces are. Measured on Rust, Node and Swift builds (docs/specs/build-store.md): shorter pieces find
/// little more that repeats and cost more index than they save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizes {
    pub min: usize,
    pub avg: usize,
    pub max: usize,
}

impl Sizes {
    /// `avg`: a power of two.
    pub const fn around(avg: usize) -> Self { Self { min: avg / 4, avg, max: avg * 4 } }
}

impl Default for Sizes {
    fn default() -> Self { Self::around(64 << 10) }
}

/// One random number per byte value. The pieces of what is stored depend on it: it never changes.
static GEAR: [u64; 256] = gear();

/// splitmix64.
const fn gear() -> [u64; 256] {
    let mut out = [0u64; 256];
    let mut state = 0x6d6c_635f_6275_696cu64;
    let mut i = 0;
    while i < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        out[i] = z ^ (z >> 31);
        i += 1;
    }
    out
}

/// The length of the first piece of `data` (all of it when it is short).
fn first(data: &[u8], s: Sizes) -> usize {
    if data.len() <= s.min {
        return data.len();
    }
    let bits = s.avg.trailing_zeros();
    // The high bits of the hash see the last 64 bytes; harder to cut before the average, easier after it.
    let (hard, easy) = (!0u64 << (64 - bits - 2), !0u64 << (64 - bits + 2));
    let end = data.len().min(s.max);
    let middle = end.min(s.avg);
    let mut h = 0u64;
    for (i, b) in data[..end].iter().enumerate().skip(s.min) {
        h = (h << 1).wrapping_add(GEAR[usize::from(*b)]);
        if h & (if i < middle { hard } else { easy }) == 0 {
            return i + 1;
        }
    }
    end
}

/// The pieces of `data`, in order.
pub fn pieces(data: &[u8], sizes: Sizes) -> impl Iterator<Item = &[u8]> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (piece, more) = rest.split_at(first(rest, sizes));
        rest = more;
        Some(piece)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 7u64;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                (x >> 33) as u8
            })
            .collect()
    }

    #[test]
    fn pieces_are_the_file_and_keep_to_their_sizes() {
        let s = Sizes::around(16 << 10);
        let data = noise(3 << 20);
        let got: Vec<&[u8]> = pieces(&data, s).collect();
        assert_eq!(got.concat(), data);
        assert!(got[..got.len() - 1].iter().all(|p| p.len() > s.min && p.len() <= s.max));
        let avg = data.len() / got.len();
        assert!((s.avg / 2..s.avg * 2).contains(&avg), "{avg}");
        assert_eq!(pieces(&[], s).count(), 0);
        // The same byte over and over is cut at the longest.
        assert!(pieces(&vec![0; 1 << 20], s).count() <= (1 << 20) / s.min);
    }

    #[test]
    fn something_more_at_the_front_changes_one_piece() {
        let s = Sizes::around(16 << 10);
        let data = noise(2 << 20);
        let before: HashSet<&[u8]> = pieces(&data, s).collect();
        let longer = [b"a few bytes more".as_slice(), &data].concat();
        let new = pieces(&longer, s).filter(|p| !before.contains(p)).count();
        assert!(new <= 3, "{new} of {}", before.len());
    }
}
