//! How much memory the GPU has.

/// The GPU's memory in bytes, as the driver reports it, or `None` where it
/// does not.
///
/// There is no portable GL query for this - Apple answers it from the kernel's
/// own device tree, which is not a thing this host has - so it comes from
/// whichever vendor extension the driver carries, and from nothing at all when
/// neither is there. Only with a context current: `glGetIntegerv` without one
/// is undefined, and asking is how a caller finds out there is no GPU yet
/// rather than a GPU with no memory.
pub fn total_bytes() -> Option<u64> {
    // The last driver answer, since the question is often asked before any
    // context exists - a launcher checking the hardware before the game makes
    // one - and a GPU's memory does not change between contexts.
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(bytes) = memory_from_driver() {
        LAST.store(bytes, std::sync::atomic::Ordering::Relaxed);
        return Some(bytes);
    }
    match LAST.load(std::sync::atomic::Ordering::Relaxed) {
        0 => memory_from_sysfs().or_else(memory_from_system),
        bytes => Some(bytes),
    }
}

/// With no context: the largest dedicated memory a DRM driver reports, which
/// amdgpu and xe publish as `mem_info_vram_total`, in bytes.
fn memory_from_sysfs() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let cards = std::fs::read_dir("/sys/class/drm").ok()?;
    cards
        .filter_map(Result::ok)
        .filter_map(|card| {
            std::fs::read_to_string(card.path().join("device/mem_info_vram_total")).ok()
        })
        .filter_map(|text| text.trim().parse::<u64>().ok())
        .max()
}

/// A GPU that names no memory of its own (Intel's integrated ones under i915 and crocus) shares
/// the system's: its total, as the kernel counts it.
fn memory_from_system() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kilobytes: u64 = info
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kilobytes.saturating_mul(1024))
}

/// The current context's driver, through a vendor extension.
fn memory_from_driver() -> Option<u64> {
    /// `GL_GPU_MEMORY_INFO_DEDICATED_VIDMEM_NVX`, in kilobytes.
    const NVX_DEDICATED_VIDMEM: u32 = 0x9047;
    /// `GL_TEXTURE_FREE_MEMORY_ATI`, whose first word is the free pool in
    /// kilobytes. Free rather than total, which is the only thing this
    /// extension reports.
    const ATI_TEXTURE_FREE_MEMORY: u32 = 0x87FC;

    crate::video::gl_current_version()?;
    let f = crate::video::gl_proc_address(c"glGetIntegerv")?;
    // SAFETY: `void glGetIntegerv(GLenum, GLint *)`.
    let get: unsafe extern "C" fn(u32, *mut i32) = unsafe { std::mem::transmute(f) };
    let read = |name| {
        let mut value = [-1_i32; 4];
        // SAFETY: four writable words, which is more than either name writes.
        unsafe { get(name, value.as_mut_ptr()) };
        value[0]
    };
    let kilobytes = if crate::video::gl_extension_supported(c"GL_NVX_gpu_memory_info") {
        read(NVX_DEDICATED_VIDMEM)
    } else if crate::video::gl_extension_supported(c"GL_ATI_meminfo") {
        read(ATI_TEXTURE_FREE_MEMORY)
    } else {
        return None;
    };
    u64::try_from(kilobytes)
        .ok()
        .filter(|&kilobytes| kilobytes > 0)
        .map(|kilobytes| kilobytes * 1024)
}
