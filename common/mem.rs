//! Memory: transparent huge pages for large tables, and allocations that
//! are never freed.

/// Requests transparent huge pages for a mapped byte range on Linux-based
/// targets.
///
/// # Safety
///
/// `data..data + size` must describe a live mapping.
#[cfg(any(target_os = "android", target_os = "linux"))]
pub(crate) unsafe fn madvise_hugepage(data: *mut u8, size: usize) {
    // SAFETY: guaranteed by the caller; MADV_HUGEPAGE is only a kernel hint.
    let _ = unsafe { libc::madvise(data.cast(), size, libc::MADV_HUGEPAGE) };
}

/// No-op on targets that do not support Linux's `MADV_HUGEPAGE` advice.
///
/// # Safety
///
/// Kept identical to the supported-target signature.
#[cfg(not(any(target_os = "android", target_os = "linux")))]
pub(crate) unsafe fn madvise_hugepage(_data: *mut u8, _size: usize) {}

/// Advise the kernel before filling a large vector in parallel. The
/// allocation can include uninitialized spare capacity. Avoid advising
/// boundary pages that may also contain unrelated allocations.
pub fn madvise_hugepage_for_vec<T>(values: &Vec<T>) {
    let data = values.as_ptr().cast::<u8>();
    let size = values.capacity() * size_of::<T>();
    // SAFETY: the vector owns the allocation covering its full capacity.
    unsafe { madvise_hugepage_interior(data, size) };
}

/// Requests transparent huge pages for the whole pages strictly inside an
/// allocation, leaving possible allocator metadata in its boundary pages
/// untouched.
///
/// # Safety
///
/// `data..data + size` must describe a live allocation.
#[cfg(any(target_os = "android", target_os = "linux"))]
unsafe fn madvise_hugepage_interior(data: *const u8, size: usize) {
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size == 0 || page_size <= 0 {
        return;
    }

    let page_size = page_size as usize;
    let start = data.addr();
    let Some(end) = start.checked_add(size) else {
        return;
    };
    let Some(rounded) = start.checked_add(page_size - 1) else {
        return;
    };
    let first_page = rounded / page_size * page_size;
    let last_page = end / page_size * page_size;
    if first_page < last_page {
        // SAFETY: these complete pages lie strictly inside the caller's
        // allocation.
        unsafe { madvise_hugepage(data.with_addr(first_page).cast_mut(), last_page - first_page) };
    }
}

/// No-op on targets that do not support Linux's `MADV_HUGEPAGE` advice.
///
/// # Safety
///
/// Kept identical to the supported-target signature.
#[cfg(not(any(target_os = "android", target_os = "linux")))]
unsafe fn madvise_hugepage_interior(_data: *const u8, _size: usize) {}

/// Turns off transparent huge pages for this process once the kernel fails
/// to provide them.
///
/// If free memory is fragmented, the first access to each 2 MiB range that
/// we or mimalloc advised makes the kernel compact memory before it falls
/// back to 4 KiB pages. All threads contend for the same kernel locks
/// there, which can take longer than the rest of the link. The kernel
/// doesn't tell us about that, so a thread asks for one huge page from time
/// to time to see if it gets it.
#[cfg(any(target_os = "android", target_os = "linux"))]
pub fn watch_huge_pages() {
    // The size of a huge page depends on that of a regular page.
    // SAFETY: sysconf only returns a system parameter.
    if unsafe { libc::sysconf(libc::_SC_PAGESIZE) } != 4096 {
        return;
    }
    // Huge pages stay on if we can't create the thread.
    let _ = std::thread::Builder::new().spawn(|| {
        while can_get_huge_page() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // SAFETY: this changes only the current process's THP setting.
        unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) };
    });
}

/// No-op on targets that do not support Linux's `PR_SET_THP_DISABLE`.
#[cfg(not(any(target_os = "android", target_os = "linux")))]
pub fn watch_huge_pages() {}

#[cfg(any(target_os = "android", target_os = "linux"))]
fn can_get_huge_page() -> bool {
    const SIZE: usize = 2 << 20;
    // A mapping of twice the size contains an aligned range.
    let Ok(mut map) = memmap2::MmapMut::map_anon(SIZE * 2) else {
        return false;
    };
    let start = map.as_ptr().align_offset(SIZE);
    let range = &mut map[start..start + SIZE];
    // SAFETY: the range is a part of the mapping.
    unsafe { madvise_hugepage(range.as_mut_ptr(), SIZE) };

    // Writing to the first page makes the last one resident only if a
    // huge page backs them both.
    range[0] = 1;
    let last = range[SIZE - 4096..].as_mut_ptr();
    let mut resident = 0;
    // SAFETY: the page is mapped, and mincore writes one byte per page.
    unsafe { libc::mincore(last.cast(), 4096, &mut resident) == 0 && resident & 1 != 0 }
}

/// Leaks a value for the rest of the process's lifetime.
///
/// Input files, symbol names and a few other objects must outlive every
/// data structure of a link, and the process exits as soon as the link is
/// done, so never freeing them is both simplest and cheapest.
pub fn leak<T>(value: T) -> &'static T {
    Box::leak(Box::new(value))
}

/// Leaks a byte string for the rest of the process's lifetime.
pub fn leak_bytes(bytes: Vec<u8>) -> &'static [u8] {
    Vec::leak(bytes)
}
