//! What a level would save, from a sample of the real files.

use crate::Result;
use crate::cut::{self, Sizes};
use crate::pack::{FRAME, skips};
use crate::tree::{self, What};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

/// A build folder to judge, and its parts that only make building again faster.
pub struct Folder<'a> {
    pub path: &'a Path,
    pub speed: &'a [String],
}

/// Of `bytes` in all, and of those `needed` without the parts that only make building faster.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
    /// The bytes of all files, and those without the parts that only make building again faster.
    pub len: u64,
    pub needed: u64,
    /// What was read of them.
    pub read: u64,
    /// What the store would take of all of it at the first level given; of what is needed at the second.
    pub fast: u64,
    pub small: u64,
}

const PART: u64 = 4 << 20;

/// Bytes of a file from a place on, and whether they are only for speed.
struct Part {
    path: PathBuf,
    off: u64,
    len: u64,
    only_speed: bool,
}

/// Compress about `budget` bytes of the folders' files at both levels. What repeats is in the sample as often as it is
/// there: files with the same path in their folder, and files of the same length, are taken together or not at all.
/// Repeats inside files of other lengths (an object and the library around it) are not seen, so a build with many of
/// them ends up smaller than the estimate says.
pub fn estimate(folders: &[Folder<'_>], budget: u64, levels: (i32, i32), threads: usize) -> Result<Sample> {
    let mut out = Sample::default();
    let mut files = Vec::new();
    let mut alike = Alike::default();
    for f in folders {
        let Ok(tree) = tree::read(f.path, &|_| false) else { continue };
        let speed = skips(f.speed);
        for e in tree.entries {
            let What::File { len, .. } = e.what else { continue };
            let only_speed = speed(&String::from_utf8_lossy(&e.path));
            out.len += len;
            out.needed += if only_speed { 0 } else { len };
            files.push((tree::path_in(f.path, &e.path), len, only_speed));
            alike.add(e.path, len);
        }
    }
    // (files alike, place) → all that have it.
    let mut parts: HashMap<[u8; 32], Vec<Part>> = HashMap::new();
    for (i, (path, len, only_speed)) in files.into_iter().enumerate() {
        let name = alike.name(i).to_vec();
        for off in (0..len).step_by(PART as usize) {
            let key = blake3::Hasher::new().update(&name).update(&off.to_le_bytes()).finalize();
            parts.entry(*key.as_bytes()).or_default().push(Part { path: path.clone(), off, len: PART.min(len - off), only_speed });
        }
    }
    // The hash of a name says nothing about what is in it: taking the smallest is taking at random.
    let mut keys: Vec<_> = parts.keys().copied().collect();
    keys.sort_unstable();
    let mut taken = Vec::new();
    for k in keys {
        if out.read >= budget {
            break;
        }
        let some = parts.remove(&k).unwrap_or_default();
        out.read += some.iter().map(|p| p.len).sum::<u64>();
        taken.extend(some);
    }
    let pool = crate::pool(threads, true)?;
    let mut seen: [HashSet<[u8; 32]>; 2] = Default::default();
    let mut filling = [Vec::new(), Vec::new()];
    let (mut small, mut needed) = ([0u64; 2], 0);
    for batch in taken.chunks(32) {
        let read: Vec<(Vec<u8>, bool)> = pool.install(|| {
            batch
                .par_iter()
                .filter_map(|p| {
                    let mut b = vec![0; p.len as usize];
                    // A build may go on: what is gone meanwhile is not in the sample.
                    std::fs::File::open(&p.path).and_then(|f| f.read_exact_at(&mut b, p.off)).ok().map(|()| (b, p.only_speed))
                })
                .collect()
        });
        let mut full: Vec<(usize, Vec<u8>)> = Vec::new();
        for (data, speed) in &read {
            needed += if *speed { 0 } else { data.len() as u64 };
            for piece in cut::pieces(data, Sizes::default()) {
                let hash = *blake3::hash(piece).as_bytes();
                for i in 0..2 {
                    if (i == 0 || !speed) && seen[i].insert(hash) {
                        filling[i].extend_from_slice(piece);
                        if filling[i].len() >= FRAME {
                            full.push((i, std::mem::take(&mut filling[i])));
                        }
                    }
                }
            }
        }
        add(&pool, &full, levels, &mut small);
    }
    let rest: Vec<(usize, Vec<u8>)> = filling.into_iter().enumerate().collect();
    add(&pool, &rest, levels, &mut small);
    let of = |all: u64, small: u64, read: u64| if read == 0 { all } else { (all as f64 * (small as f64 / read as f64)) as u64 };
    out.fast = of(out.len, small[0], out.read);
    out.small = of(out.needed, small[1], needed);
    Ok(out)
}

/// Files that belong together because their path or their length is the same.
#[derive(Default)]
struct Alike {
    /// Of each file, one it belongs to; itself when it is the first.
    to: Vec<usize>,
    names: Vec<Vec<u8>>,
    by_path: HashMap<Vec<u8>, usize>,
    by_len: HashMap<u64, usize>,
}

impl Alike {
    fn add(&mut self, path: Vec<u8>, len: u64) {
        let i = self.to.len();
        self.to.push(i);
        let same_path = *self.by_path.entry(path.clone()).or_insert(i);
        let same_len = *self.by_len.entry(len).or_insert(i);
        self.names.push(path);
        for other in [same_path, same_len] {
            let (a, b) = (self.first(i), self.first(other));
            self.to[a.max(b)] = a.min(b);
        }
    }

    fn first(&mut self, mut i: usize) -> usize {
        while self.to[i] != i {
            self.to[i] = self.to[self.to[i]];
            i = self.to[i];
        }
        i
    }

    fn name(&mut self, i: usize) -> &[u8] {
        let first = self.first(i);
        &self.names[first]
    }
}

fn add(pool: &rayon::ThreadPool, frames: &[(usize, Vec<u8>)], levels: (i32, i32), small: &mut [u64; 2]) {
    let lens: Vec<(usize, u64)> = pool.install(|| frames.par_iter().map(|(i, f)| (*i, zstd::bulk::compress(f, if *i == 0 { levels.0 } else { levels.1 }).map_or(f.len(), |c| c.len()) as u64)).collect());
    for (i, n) in lens {
        small[i] += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What no compression makes smaller.
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut out);
        out
    }

    #[test]
    fn a_small_sample_sees_what_repeats() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        const MB: usize = 1 << 20;
        for f in [&a, &b] {
            std::fs::create_dir(f).unwrap();
            for i in 0..40u64 {
                let data = noise(i, MB + i as usize);
                // Under two names in each folder: four times in all.
                std::fs::write(f.join(format!("lib{i}.rlib")), &data).unwrap();
                std::fs::write(f.join(format!("{i}.o")), &data).unwrap();
            }
            std::fs::create_dir(f.join("incremental")).unwrap();
            std::fs::write(f.join("incremental/x"), vec![7; 8 * MB]).unwrap();
        }
        let speed = ["incremental".to_string()];
        let folders = [Folder { path: &a, speed: &speed }, Folder { path: &b, speed: &speed }];
        let s = estimate(&folders, 40 * MB as u64, (3, 3), 2).unwrap();
        assert!(s.read < 70 * MB as u64 && s.len > 175 * MB as u64 && s.needed < 161 * MB as u64, "{s:?}");
        // 40 MB are really different.
        let near = |n: u64| (30..=50).contains(&(n / MB as u64));
        assert!(near(s.small), "{s:?}");
        assert!(s.fast < 60 * MB as u64, "{s:?}");
    }

    #[test]
    fn nothing_is_nothing() {
        let t = tempfile::tempdir().unwrap();
        let folders = [Folder { path: t.path(), speed: &[] }, Folder { path: Path::new("/no/such/folder"), speed: &[] }];
        assert_eq!(estimate(&folders, 1 << 20, (3, 10), 2).unwrap(), Sample::default());
    }
}
