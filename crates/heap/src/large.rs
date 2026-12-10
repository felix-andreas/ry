//! Large-vector mappings and global allocator wrapper: blocks at or above [`MAPPED_BYTES`] get
//! anonymous mappings returned to the kernel on free, with a size-bounded reuse pool (`mremap`)
//! to avoid repeated page faults.

use std::{
    alloc::{GlobalAlloc, Layout},
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

pub(crate) const MAPPED_BYTES: usize = 1 << 20;

pub(crate) struct MappedPool {
    mappings: Vec<Mapping>,
    bytes: usize,
    pub limit: usize,
}

struct Mapping {
    address: NonNull<u8>,
    length: usize,
}

impl MappedPool {
    pub fn new(limit: usize) -> MappedPool {
        MappedPool {
            mappings: Vec::new(),
            bytes: 0,
            limit,
        }
    }

    pub unsafe fn allocate(&mut self, size: usize, zeroed: usize) -> Option<NonNull<u8>> {
        let length = page_rounded(size)?;
        if let Some(address) = self.reuse(length) {
            std::ptr::write_bytes(address.as_ptr(), 0, zeroed.min(size));
            return Some(address);
        }
        map(length)
    }

    pub unsafe fn release(&mut self, address: NonNull<u8>, size: usize) {
        let Some(length) = page_rounded(size) else {
            return;
        };
        if self.bytes + length <= self.limit {
            self.mappings.push(Mapping { address, length });
            self.bytes += length;
        } else {
            unmap(address, length);
        }
    }

    pub fn flush(&mut self) {
        self.drop_to(0);
    }

    pub fn trim(&mut self) {
        self.drop_to(self.limit);
    }

    fn drop_to(&mut self, limit: usize) {
        while self.bytes > limit {
            let Some(mapping) = self.mappings.pop() else {
                break;
            };
            self.bytes -= mapping.length;
            // SAFETY: a kept mapping is owned by the pool alone.
            unsafe { unmap(mapping.address, mapping.length) };
        }
    }

    unsafe fn reuse(&mut self, length: usize) -> Option<NonNull<u8>> {
        let lengths = || {
            self.mappings
                .iter()
                .map(|mapping| mapping.length)
                .enumerate()
        };
        if let Some((chosen, _)) = lengths()
            .filter(|&(_, kept)| kept >= length)
            .min_by_key(|&(_, kept)| kept)
        {
            let mapping = self.mappings.swap_remove(chosen);
            self.bytes -= mapping.length;
            return resize(mapping, length);
        }
        let (chosen, _) = lengths().max_by_key(|&(_, kept)| kept)?;
        let mapping = self.mappings.swap_remove(chosen);
        // Flush remaining idle mappings before growing so peak RSS does not exceed unpooled peak.
        self.flush();
        resize(mapping, length)
    }
}

unsafe fn resize(mapping: Mapping, length: usize) -> Option<NonNull<u8>> {
    if mapping.length == length {
        return Some(mapping.address);
    }
    let resized = remap(mapping.address, mapping.length, length);
    if resized.is_none() {
        unmap(mapping.address, mapping.length);
    }
    resized
}

impl Drop for MappedPool {
    fn drop(&mut self) {
        self.flush();
    }
}

pub struct Mapped<A>(pub A);

unsafe impl<A: GlobalAlloc> GlobalAlloc for Mapped<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_mapped(layout) {
            return page_rounded(layout.size())
                .and_then(|length| Some(advise_huge(map(length)?, length)))
                .map_or(std::ptr::null_mut(), NonNull::as_ptr);
        }
        self.0.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if is_mapped(layout) {
            return self.alloc(layout);
        }
        self.0.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, address: *mut u8, layout: Layout) {
        match NonNull::new(address) {
            Some(address) if is_mapped(layout) => {
                if let Some(length) = page_rounded(layout.size()) {
                    unmap_block(address, length);
                }
            }
            _ => self.0.dealloc(address, layout),
        }
    }

    unsafe fn realloc(&self, address: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
            return std::ptr::null_mut();
        };
        match (
            is_mapped(layout),
            is_mapped(new_layout),
            NonNull::new(address),
        ) {
            (false, false, _) => self.0.realloc(address, layout, new_size),
            (true, true, Some(block)) => {
                match (page_rounded(layout.size()), page_rounded(new_size)) {
                    (Some(length), Some(new_length)) if length == new_length => address,
                    (Some(length), Some(new_length)) => remap(block, length, new_length)
                        .map(|moved| advise_huge(moved, new_length))
                        .map_or(std::ptr::null_mut(), NonNull::as_ptr),
                    _ => std::ptr::null_mut(),
                }
            }
            _ => {
                let moved = self.alloc(new_layout);
                if !moved.is_null() {
                    std::ptr::copy_nonoverlapping(address, moved, layout.size().min(new_size));
                    self.dealloc(address, layout);
                }
                moved
            }
        }
    }
}

/// Scopes `MADV_HUGEPAGE` advice on [`Mapped`] allocations (process-wide for worker threads).
pub fn huge_pages() -> HugePages {
    HUGE_PAGE_SCOPES.fetch_add(1, Ordering::Relaxed);
    HugePages(())
}

pub struct HugePages(());

impl Drop for HugePages {
    fn drop(&mut self) {
        HUGE_PAGE_SCOPES.fetch_sub(1, Ordering::Relaxed);
    }
}

static HUGE_PAGE_SCOPES: AtomicUsize = AtomicUsize::new(0);

fn is_mapped(layout: Layout) -> bool {
    cfg!(target_os = "linux") && layout.size() >= MAPPED_BYTES && layout.align() <= page_size()
}

/// Aborts on `munmap` failure because `GlobalAlloc::dealloc` must not unwind.
unsafe fn unmap_block(address: NonNull<u8>, length: usize) {
    if !try_unmap(address, length) {
        std::process::abort();
    }
}

fn page_rounded(size: usize) -> Option<usize> {
    size.checked_next_multiple_of(page_size())
}

#[cfg(target_os = "linux")]
fn page_size() -> usize {
    use std::sync::OnceLock;
    static PAGE_SIZE: OnceLock<usize> = OnceLock::new();
    // SAFETY: `sysconf` has no preconditions.
    *PAGE_SIZE.get_or_init(|| match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        size if size > 0 => size as usize,
        _ => 4096,
    })
}

#[cfg(target_os = "linux")]
unsafe fn map(length: usize) -> Option<NonNull<u8>> {
    let address = libc::mmap(
        std::ptr::null_mut(),
        length,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1,
        0,
    );
    (address != libc::MAP_FAILED)
        .then(|| NonNull::new(address.cast()))
        .flatten()
}

#[cfg(target_os = "linux")]
unsafe fn remap(address: NonNull<u8>, length: usize, new_length: usize) -> Option<NonNull<u8>> {
    let resized = libc::mremap(
        address.as_ptr().cast(),
        length,
        new_length,
        libc::MREMAP_MAYMOVE,
    );
    (resized != libc::MAP_FAILED)
        .then(|| NonNull::new(resized.cast()))
        .flatten()
}

#[cfg(target_os = "linux")]
const HUGE_PAGE_BYTES: usize = 2 << 20;

#[cfg(target_os = "linux")]
unsafe fn advise_huge(address: NonNull<u8>, length: usize) -> NonNull<u8> {
    if length >= HUGE_PAGE_BYTES && HUGE_PAGE_SCOPES.load(Ordering::Relaxed) > 0 {
        libc::madvise(address.as_ptr().cast(), length, libc::MADV_HUGEPAGE);
    }
    address
}

#[cfg(target_os = "linux")]
unsafe fn try_unmap(address: NonNull<u8>, length: usize) -> bool {
    libc::munmap(address.as_ptr().cast(), length) == 0
}

#[cfg(target_os = "linux")]
unsafe fn unmap(address: NonNull<u8>, length: usize) {
    if !try_unmap(address, length) {
        panic!(
            "munmap of a large vector's {length} bytes failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn page_size() -> usize {
    16
}

#[cfg(not(target_os = "linux"))]
unsafe fn map(length: usize) -> Option<NonNull<u8>> {
    NonNull::new(std::alloc::alloc_zeroed(Layout::from_size_align_unchecked(
        length, 16,
    )))
}

#[cfg(not(target_os = "linux"))]
unsafe fn advise_huge(address: NonNull<u8>, _length: usize) -> NonNull<u8> {
    address
}

#[cfg(not(target_os = "linux"))]
unsafe fn remap(_address: NonNull<u8>, _length: usize, _new_length: usize) -> Option<NonNull<u8>> {
    None
}

#[cfg(not(target_os = "linux"))]
unsafe fn try_unmap(address: NonNull<u8>, length: usize) -> bool {
    unmap(address, length);
    true
}

#[cfg(not(target_os = "linux"))]
unsafe fn unmap(address: NonNull<u8>, length: usize) {
    std::alloc::dealloc(
        address.as_ptr(),
        Layout::from_size_align_unchecked(length, 16),
    );
}
