use alloc::alloc::{alloc, alloc_zeroed, dealloc, realloc, Layout};
use core::ffi::{c_int, c_void};

/// Size (and alignment) of the header stored below each allocation, holding
/// the full allocation size so the `Layout` can be rebuilt on free.
///
/// `malloc` returns memory aligned for every type with fundamental alignment,
/// and zstd stores 64-bit fields in what it allocates, so the header is as
/// wide as the alignment it has to preserve, rather than only wide enough for
/// a `usize`: on `wasm32` that alignment is 8, while `usize` is 4. Same header
/// as the `ZSTD_customMem` allocator in `zstd-safe`.
const HEADER: usize = 16;

/// `qsort()` hands the comparator pointers to the items it is sorting, and
/// zstd reads them as the type its array holds: the one call in the library
/// sorts `U32`s, and `COVER_strict_cmp()` in `lib/dictBuilder/cover.c`
/// dereferences both pointers as `U32 const *`. So they have to stay as
/// aligned as the array they come from. `[u8; N]` is 1-aligned, and Rust's
/// sorts move items through a temporary of the item type's alignment and
/// compare that, which left zstd loading a `U32` from a 1-aligned address.
/// An integer of the item's width carries the alignment instead, so pick one
/// by size.
#[no_mangle]
pub unsafe extern "C" fn rust_zstd_wasm_shim_qsort(
    base: *mut c_void,
    n_items: usize,
    size: usize,
    compar: extern "C" fn(*const c_void, *const c_void) -> c_int,
) {
    unsafe {
        match size {
            1 => qsort::<u8>(base, n_items, compar),
            2 => qsort::<u16>(base, n_items, compar),
            4 => qsort::<u32>(base, n_items, compar),
            8 => qsort::<u64>(base, n_items, compar),
            16 => qsort::<u128>(base, n_items, compar),
            _ => panic!("Unsupported qsort item size"),
        }
    }
}

/// Sorts the `n_items` items of type `T` at `base` with `compar`.
///
/// # Safety
///
/// `base` must point at `n_items` initialized `T`, which a C array of items
/// `size_of::<T>()` bytes wide is: `T` has no stricter alignment than the
/// one `malloc` guarantees for an item that size.
unsafe fn qsort<T>(
    base: *mut c_void,
    n_items: usize,
    compar: extern "C" fn(*const c_void, *const c_void) -> c_int,
) {
    let base: &mut [T] =
        core::slice::from_raw_parts_mut(base as *mut T, n_items);
    base.sort_unstable_by(|a, b| {
        match compar(
            a as *const T as *const c_void,
            b as *const T as *const c_void,
        ) {
            ..=-1 => core::cmp::Ordering::Less,
            0 => core::cmp::Ordering::Equal,
            1.. => core::cmp::Ordering::Greater,
        }
    });
}

#[no_mangle]
pub extern "C" fn rust_zstd_wasm_shim_malloc(size: usize) -> *mut c_void {
    wasm_shim_alloc::<false>(size)
}

#[no_mangle]
pub unsafe extern "C" fn rust_zstd_wasm_shim_memcmp(
    str1: *const c_void,
    str2: *const c_void,
    n: usize,
) -> i32 {
    // Safety: function contracts requires str1 and str2 at least `n`-long.
    unsafe {
        let str1: &[u8] = core::slice::from_raw_parts(str1 as *const u8, n);
        let str2: &[u8] = core::slice::from_raw_parts(str2 as *const u8, n);
        match str1.cmp(str2) {
            core::cmp::Ordering::Less => -1,
            core::cmp::Ordering::Equal => 0,
            core::cmp::Ordering::Greater => 1,
        }
    }
}

#[no_mangle]
pub extern "C" fn rust_zstd_wasm_shim_calloc(
    nmemb: usize,
    size: usize,
) -> *mut c_void {
    // note: calloc expects the allocation to be zeroed
    match nmemb.checked_mul(size) {
        Some(size) => wasm_shim_alloc::<true>(size),
        None => core::ptr::null_mut(),
    }
}

#[inline]
fn wasm_shim_alloc<const ZEROED: bool>(size: usize) -> *mut c_void {
    // in order to recover the size upon free, we store the size below the allocation
    // special alignment is never requested via the malloc API, so it's not
    // stored, and the header carries the alignment malloc always provides
    // memory layout: [size] [padding] [allocation]

    let layout = match full_layout(size) {
        Some(layout) => layout,
        None => return core::ptr::null_mut(),
    };

    unsafe {
        let ptr = if ZEROED {
            alloc_zeroed(layout)
        } else {
            alloc(layout)
        };

        if ptr.is_null() {
            // zstd surfaces NULL as a memory_allocation error
            return core::ptr::null_mut();
        }

        // SAFETY: ptr is usize-aligned and we've allocated sufficient memory
        ptr.cast::<usize>().write(layout.size());

        ptr.add(HEADER).cast()
    }
}

/// The layout of an allocation that holds `size` bytes after the header, or
/// `None` if it would not fit in `isize::MAX`.
fn full_layout(size: usize) -> Option<Layout> {
    let full_alloc_size = size.checked_add(HEADER)?;
    // Layout also checks that the aligned size fits in isize::MAX.
    Layout::from_size_align(full_alloc_size, HEADER).ok()
}

/// The start of the allocation behind `ptr`, a pointer that one of the
/// allocation shims returned, and its layout.
///
/// # Safety
///
/// `ptr` must come from `wasm_shim_alloc` or `rust_zstd_wasm_shim_realloc`,
/// and not be freed yet.
unsafe fn allocation(ptr: *mut c_void) -> Allocation {
    let base = ptr.cast::<u8>().sub(HEADER);
    // SAFETY: the allocation routines must uphold having a valid usize below the provided pointer
    let full_alloc_size = base.cast::<usize>().read();
    Allocation {
        base,
        layout: Layout::from_size_align_unchecked(full_alloc_size, HEADER),
    }
}

/// An allocation of the shims, header included.
struct Allocation {
    /// Where the header starts.
    base: *mut u8,
    /// The layout it was allocated with.
    layout: Layout,
}

#[no_mangle]
pub unsafe extern "C" fn rust_zstd_wasm_shim_realloc(
    ptr: *mut c_void,
    size: usize,
) -> *mut c_void {
    // realloc(NULL, size) is malloc(size)
    if ptr.is_null() {
        return wasm_shim_alloc::<false>(size);
    }

    // When it fails, realloc returns NULL and leaves the old allocation as it
    // was: zstd keeps it, and frees it later.
    let new_layout = match full_layout(size) {
        Some(layout) => layout,
        None => return core::ptr::null_mut(),
    };
    let old = allocation(ptr);
    // SAFETY: old.base was allocated with old.layout, and the new size is
    // non-zero (it includes the header) and fits in isize::MAX once aligned.
    let base = realloc(old.base, old.layout, new_layout.size());
    if base.is_null() {
        return core::ptr::null_mut();
    }

    // SAFETY: base is HEADER-aligned, and the allocation holds the header.
    base.cast::<usize>().write(new_layout.size());
    base.add(HEADER).cast()
}

#[no_mangle]
pub unsafe extern "C" fn rust_zstd_wasm_shim_free(ptr: *mut c_void) {
    // the layout for the allocation needs to be recovered for dealloc
    // - the size must be recovered from directly below the allocation
    // - the alignment will always be HEADER

    // free(NULL) is a no-op, and zstd relies on it
    if ptr.is_null() {
        return;
    }

    let allocation = allocation(ptr);
    dealloc(allocation.base, allocation.layout);
}

#[no_mangle]
pub unsafe extern "C" fn rust_zstd_wasm_shim_memcpy(
    dest: *mut c_void,
    src: *const c_void,
    n: usize,
) -> *mut c_void {
    core::ptr::copy_nonoverlapping(src as *const u8, dest as *mut u8, n);
    dest
}

#[no_mangle]
pub unsafe extern "C" fn rust_zstd_wasm_shim_memmove(
    dest: *mut c_void,
    src: *const c_void,
    n: usize,
) -> *mut c_void {
    core::ptr::copy(src as *const u8, dest as *mut u8, n);
    dest
}

#[no_mangle]
pub unsafe extern "C" fn rust_zstd_wasm_shim_memset(
    dest: *mut c_void,
    c: c_int,
    n: usize,
) -> *mut c_void {
    core::ptr::write_bytes(dest as *mut u8, c as u8, n);
    dest
}
