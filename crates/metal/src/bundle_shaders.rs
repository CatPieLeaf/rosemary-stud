//! Translate the shader libraries an application ships before it asks for
//! them, so its first launch finds them in the shader cache instead of
//! translating each while a frame is being encoded.
//!
//! The cache is keyed by the device's profile, so this runs on the machine
//! that will play, with the environment the application will get.
//!
//! An application may keep many libraries in one pack file, so a file is
//! searched for `MTLB` headers rather than parsed by its own layout.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const MAGIC: &[u8; 4] = b"MTLB";
/// Offset of the library's total length, a little-endian `u64`.
const LENGTH_OFFSET: usize = 16;
/// File extensions which can hold a library.
const EXTENSIONS: [&str; 2] = ["metallib", "pack"];

/// The libraries inside `file`: ranges which start at an `MTLB` header, whose
/// declared length fits, and which the translator can split into modules.
fn carve(file: &[u8]) -> Vec<&[u8]> {
    let mut libraries = Vec::new();
    let mut at = 0;
    while let Some(found) = file[at..]
        .windows(MAGIC.len())
        .position(|window| window == MAGIC)
    {
        let start = at + found;
        at = start + MAGIC.len();
        let library = file
            .get(start + LENGTH_OFFSET..start + LENGTH_OFFSET + size_of::<u64>())
            .map(|bytes| u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
            .and_then(|length| usize::try_from(length).ok())
            .and_then(|length| file.get(start..start.checked_add(length)?))
            .filter(|library| {
                library.len() > MAGIC.len() && metal_translate::metallib_airs(library).is_ok()
            });
        if let Some(library) = library {
            libraries.push(library);
            at = start + library.len();
        }
    }
    libraries
}

fn find_files(path: &Path, files: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            // A link could lead back up the tree.
            if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                find_files(&entry.path(), files);
            }
        }
    } else if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| EXTENSIONS.contains(&extension))
    {
        files.push(path.to_owned());
    }
}

/// Translate every library under `path` into the shader cache, for the device
/// a guest gets by default. Returns how many modules were translated or
/// already cached, and how many the translator refused.
pub fn translate(path: &Path) -> Result<(usize, usize), String> {
    let target = &crate::vulkan::adapters()?
        .first()
        .ok_or("no Vulkan adapter to translate for")?
        .target;
    let mut files = Vec::new();
    find_files(path, &mut files);
    let contents = files
        .iter()
        .filter_map(|file| std::fs::read(file).ok())
        .collect::<Vec<_>>();
    let modules = contents
        .iter()
        .flat_map(|file| carve(file))
        .filter_map(|library| metal_translate::metallib_airs(library).ok())
        .flatten()
        .collect::<Vec<_>>();
    if modules.is_empty() {
        return Err(format!("no Metal shader library under {}", path.display()));
    }
    let next = AtomicUsize::new(0);
    let refused = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(1, usize::from) {
            scope.spawn(|| {
                while let Some(air) = modules.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let input = metal_translate::AirInput::Bitcode(air);
                    if metal_translate::translate_cached(input, target).is_err() {
                        refused.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    metal_translate::cache::flush();
    let refused = refused.into_inner();
    Ok((modules.len() - refused, refused))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_without_a_library_behind_it_is_skipped() {
        assert!(carve(b"").is_empty());
        assert!(carve(b"MTLB").is_empty());
        for length in [0, 1, 64, u64::MAX] {
            let mut file = b"xxMTLB".to_vec();
            file.resize(128, 0);
            file[2 + LENGTH_OFFSET..2 + LENGTH_OFFSET + 8].copy_from_slice(&length.to_le_bytes());
            assert!(carve(&file).is_empty());
        }
    }
}
