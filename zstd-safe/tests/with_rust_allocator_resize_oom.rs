#![cfg(all(
    feature = "with-rust-allocator",
    feature = "std",
    feature = "zstdmt",
    not(feature = "rust-backend"),
    not(feature = "pkg-config"),
))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use zstd_safe::{CCtx, CParameter};

// While `FAIL_COUNTDOWN != usize::MAX`, the `FAIL_COUNTDOWN`-th allocation
// returns null. Only armed across the single FFI call under test, where Rust
// itself does not allocate.
static FAIL_COUNTDOWN: AtomicUsize = AtomicUsize::new(usize::MAX);

struct FailingAllocator;

unsafe impl GlobalAlloc for FailingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut n = FAIL_COUNTDOWN.load(Relaxed);
        while n != usize::MAX {
            let next = if n == 0 { usize::MAX } else { n - 1 };
            match FAIL_COUNTDOWN
                .compare_exchange_weak(n, next, Relaxed, Relaxed)
            {
                Ok(0) => return core::ptr::null_mut(),
                Ok(_) => break,
                Err(cur) => n = cur,
            }
        }
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static GLOBAL: FailingAllocator = FailingAllocator;

#[test]
fn resize_oom_allows_short_retry_and_sizeof() {
    let large = vec![0x5Au8; 600 << 10];
    let mut dst = vec![0u8; zstd_safe::compress_bound(large.len())];
    let mut small_dst = vec![0u8; zstd_safe::compress_bound(16)];
    let mut out = [0u8; 16];
    let mut oom_hits = 0usize;

    // Allocations 0..=2 inside `ZSTDMT_resize()` cover `POOL_resize`,
    // `ZSTDMT_expandJobsTable`, and `ZSTDMT_createBufferPool`'s struct
    // allocation (which leaves `mtctx->bufPool == NULL`). Stop before
    // allocation 3 (`bufPool->buffers`), where zstd 1.6.0 itself frees
    // `bufPool` before setting `bufPool->cMem`.
    for fail_at in 0..=2 {
        let mut cctx = CCtx::create();
        cctx.set_parameter(CParameter::NbWorkers(1)).unwrap();
        cctx.compress2(&mut dst[..], &large).unwrap();
        let before = cctx.sizeof();

        cctx.set_parameter(CParameter::NbWorkers(4)).unwrap();
        FAIL_COUNTDOWN.store(fail_at, Relaxed);
        let res = cctx.compress2(&mut dst[..], &large);
        FAIL_COUNTDOWN.store(usize::MAX, Relaxed);

        if res.is_err() {
            oom_hits += 1;
            assert_eq!(cctx.sizeof(), before);
            let written =
                cctx.compress2(&mut small_dst[..], b"hello").unwrap();
            let dec =
                zstd_safe::decompress(&mut out[..], &small_dst[..written])
                    .unwrap();
            assert_eq!(&out[..dec], b"hello");
            assert_eq!(cctx.sizeof(), before);
        }
    }
    assert!(oom_hits > 0, "expected at least one ZSTDMT_resize OOM");
}
