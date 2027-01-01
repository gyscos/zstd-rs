#![cfg(all(
    feature = "with-rust-allocator",
    feature = "std",
    feature = "zstdmt",
    not(feature = "rust-backend"),
))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use zstd_safe::zstd_sys::ZSTD_EndDirective::ZSTD_e_continue;
use zstd_safe::{CCtx, CParameter, InBuffer, OutBuffer, ResetDirective};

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
fn resize_oom_stops_using_the_workers() {
    // Older versions crash on some of these failures themselves. Ask the
    // library: `pkg-config` is not the only way to link the system's.
    if zstd_safe::version_number() < 10_600 {
        return;
    }

    // Starts a frame of unknown size: zstd always uses the workers for it.
    let start_frame = |cctx: &mut CCtx<'_>| {
        let mut output = OutBuffer::around(&mut [][..]);
        let mut input = InBuffer::around(b"hello");
        cctx.compress_stream2(&mut output, &mut input, ZSTD_e_continue)
    };
    let mut dst = [0u8; 64];
    let mut out = [0u8; 16];

    // Nothing is left behind when zstd had no workers yet: try again.
    let mut cctx = CCtx::create();
    cctx.set_parameter(CParameter::NbWorkers(4)).unwrap();
    let fresh = cctx.sizeof();
    FAIL_COUNTDOWN.store(0, Relaxed);
    let res = start_frame(&mut cctx);
    FAIL_COUNTDOWN.store(usize::MAX, Relaxed);
    res.unwrap_err();
    cctx.reset(ResetDirective::SessionOnly).unwrap();
    start_frame(&mut cctx).unwrap();
    cctx.reset(ResetDirective::SessionOnly).unwrap();
    assert!(cctx.sizeof() > fresh);

    // Nor when it already had as many as it is asked for.
    for (workers, fails) in [(1, false), (4, false), (4, true), (4, false)] {
        cctx.reset(ResetDirective::SessionOnly).unwrap();
        cctx.set_parameter(CParameter::NbWorkers(workers)).unwrap();
        // For a larger buffer.
        let level = if fails { 19 } else { 1 };
        cctx.set_parameter(CParameter::CompressionLevel(level))
            .unwrap();
        FAIL_COUNTDOWN.store(if fails { 0 } else { usize::MAX }, Relaxed);
        let res = start_frame(&mut cctx);
        FAIL_COUNTDOWN.store(usize::MAX, Relaxed);
        assert_eq!(res.is_err(), fails);
    }

    // Allocations 0..=2 inside `ZSTDMT_resize()` cover `POOL_resize`,
    // `ZSTDMT_expandJobsTable`, and `ZSTDMT_createBufferPool`'s struct
    // allocation (which leaves `mtctx->bufPool == NULL`). Stop before
    // allocation 3 (`bufPool->buffers`), where zstd 1.6.0 itself frees
    // `bufPool` before setting `bufPool->cMem`.
    for fail_at in 0..=2 {
        let mut cctx = CCtx::create();
        cctx.set_parameter(CParameter::NbWorkers(1)).unwrap();
        start_frame(&mut cctx).unwrap();
        cctx.reset(ResetDirective::SessionOnly).unwrap();
        let before = cctx.sizeof();

        cctx.set_parameter(CParameter::NbWorkers(4)).unwrap();
        FAIL_COUNTDOWN.store(fail_at, Relaxed);
        let res = start_frame(&mut cctx);
        FAIL_COUNTDOWN.store(usize::MAX, Relaxed);

        res.unwrap_err();
        assert_eq!(cctx.sizeof(), before);

        // The workers cannot be used anymore, with either number of them.
        cctx.reset(ResetDirective::SessionOnly).unwrap();
        start_frame(&mut cctx).unwrap_err();
        cctx.set_parameter(CParameter::NbWorkers(1)).unwrap_err();
        assert_eq!(cctx.sizeof(), before);

        // The calling thread can.
        cctx.set_parameter(CParameter::NbWorkers(0)).unwrap();
        let written = cctx.compress2(&mut dst[..], b"hello").unwrap();
        let dec =
            zstd_safe::decompress(&mut out[..], &dst[..written]).unwrap();
        assert_eq!(&out[..dec], b"hello");
        assert_eq!(cctx.sizeof(), before);
    }
}
