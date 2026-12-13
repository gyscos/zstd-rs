//! Rust binding to the [zstd library][zstd].
//!
//! This crate provides:
//!
//! * An [encoder](stream/write/struct.Encoder.html) to compress data using zstd
//!   and send the output to another write.
//! * A [decoder](stream/read/struct.Decoder.html) to read input data from a `Read`
//!   and decompress it.
//! * Convenient functions for common tasks.
//!
//! # Example
//!
//! ```no_run
//! use std::io;
//!
//! // Uncompress input and print the result.
//! zstd::stream::copy_decode(io::stdin(), io::stdout()).unwrap();
//! ```
//!
//! # Cargo features
//!
//! Enabled by default: `legacy`, `arrays`, `zdict_builder`.
//!
//! | Feature | Default | Description |
//! | --- | --- | --- |
//! | `arrays` | yes | Use fixed-size arrays (`[u8; N]`) as output buffers. |
//! | `legacy` | yes | Decode frames written by zstd versions older than 0.8. A system library (`pkg-config`) decodes them only if it was built with legacy support, which zstd 1.6.0 leaves out by default. |
//! | `zdict_builder` | yes | Train new dictionaries. *Using* a dictionary always works. |
//! | `experimental` | | Expose zstd's experimental API, which has no stability guarantees. |
//! | `zstdmt` | | Multi-threaded compression inside the C library. |
//! | `thin` | | Build a smaller C library, at some cost in speed and error reporting. |
//! | `debug` | | Enable zstd's debug logs. |
//! | `no_asm` | | Do not build the x86-64 assembly. |
//! | `fat-lto`, `thin-lto` | | Cross-language LTO. Only works if `clang` builds the C library. |
//! | `bindgen` | | Generate the bindings at build time rather than using the pre-generated ones. |
//! | `pkg-config` | | Link against a system-installed libzstd instead of building the bundled source. |
//! | `vendored` | | Always build the bundled source, even when `pkg-config` is also enabled. |
//! | `cmake` | | Build the C library with zstd's own CMake files instead of the `cc` crate. |
//! | `rust-backend` | | Use [libzstd-rs-sys], a Rust port of zstd, instead of the C library. Experimental. |
//!
//! See the [readme] for more about the build-related ones.
//!
//! [zstd]: https://github.com/meta/zstd
//! [readme]: https://github.com/gyscos/zstd-rs#cargo-features
//! [libzstd-rs-sys]: https://github.com/trifectatechfoundation/libzstd-rs-sys
#![deny(missing_docs)]
#![cfg_attr(feature = "doc-cfg", feature(doc_cfg))]

// Re-export the zstd-safe crate.
pub use zstd_safe;

pub mod bulk;
pub mod dict;

#[macro_use]
pub mod stream;

use std::io;

/// Default compression level.
pub use zstd_safe::CLEVEL_DEFAULT as DEFAULT_COMPRESSION_LEVEL;

/// The accepted range of compression levels.
pub fn compression_level_range(
) -> std::ops::RangeInclusive<zstd_safe::CompressionLevel> {
    zstd_safe::min_c_level()..=zstd_safe::max_c_level()
}

/// How large a buffer a compressed block might need, at worst.
///
/// This is what to reserve before [`bulk::compress_to_buffer()`], which writes
/// into a destination you provide rather than allocating one.
///
/// Re-exported from `zstd_safe`, where it lives alongside the rest of the
/// direct bindings.
pub use zstd_safe::compress_bound;

#[doc(no_inline)]
pub use crate::stream::{
    compress_file, compress_file_into, compress_sized, compress_sized_into,
    decode_all, decompressed_size, encode_all, Decoder, Encoder,
};

/// An error reported by the zstd library.
///
/// When zstd itself fails, the `io::Error` this crate returns carries one of
/// these, so you can tell what went wrong without matching on the message.
/// The exception is zstd running out of memory: that is an error of kind
/// [`io::ErrorKind::OutOfMemory`], with nothing inside, since wrapping the
/// code would need an allocation. (With `rust-backend`, the Rust port of
/// zstd reports some of those as other errors.)
///
/// ```
/// let mut small = [0u8; 4];
/// let err = zstd::bulk::compress_to_buffer(&[42u8; 1000], &mut small[..], 3)
///     .unwrap_err();
/// let zstd_err = err
///     .get_ref()
///     .and_then(|e| e.downcast_ref::<zstd::Error>())
///     .unwrap();
/// use zstd::zstd_safe::zstd_sys::ZSTD_ErrorCode;
/// assert!(zstd_err.is(ZSTD_ErrorCode::ZSTD_error_dstSize_tooSmall));
/// ```
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Error {
    code: zstd_safe::ErrorCode,
}

impl Error {
    /// Returns whether this is an error of the given kind.
    ///
    /// See [`zstd_safe::is_error_kind()`].
    pub fn is(&self, kind: zstd_safe::zstd_sys::ZSTD_ErrorCode) -> bool {
        zstd_safe::is_error_kind(self.code, kind)
    }
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Error")
            .field(&zstd_safe::get_error_name(self.code))
            .finish()
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(zstd_safe::get_error_name(self.code))
    }
}

impl std::error::Error for Error {}

/// Wraps a zstd error code in an `io::Error`, as an [`Error`].
///
/// Except when zstd could not allocate memory: wrapping the code would need
/// another allocation, which aborts the process if the allocator still fails.
/// That one is a plain `OutOfMemory` error, as for the allocations this crate
/// makes itself.
fn map_error_code(code: usize) -> io::Error {
    use zstd_safe::zstd_sys::ZSTD_ErrorCode::ZSTD_error_memory_allocation;
    if zstd_safe::is_error_kind(code, ZSTD_error_memory_allocation) {
        return io::Error::from(io::ErrorKind::OutOfMemory);
    }
    io::Error::new(io::ErrorKind::Other, Error { code })
}

/// Returns an empty `Vec` with room for exactly `capacity` bytes.
///
/// Unlike `Vec::with_capacity`, this fails with an `OutOfMemory` error instead
/// of aborting the process when that much memory cannot be allocated.
fn vec_with_capacity(capacity: usize) -> io::Result<Vec<u8>> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(capacity)
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    Ok(vec)
}

/// Creates a compression context.
///
/// Unlike `zstd_safe::CCtx::create`, this fails with an error instead of
/// panicking when zstd cannot allocate the context.
fn create_cctx<'a>() -> io::Result<zstd_safe::CCtx<'a>> {
    zstd_safe::CCtx::try_create()
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))
}

/// Creates a decompression context.
///
/// Unlike `zstd_safe::DCtx::create`, this fails with an error instead of
/// panicking when zstd cannot allocate the context.
fn create_dctx<'a>() -> io::Result<zstd_safe::DCtx<'a>> {
    zstd_safe::DCtx::try_create()
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))
}

// Some helper functions to write full-cycle tests.

#[cfg(test)]
fn test_cycle<F, G>(data: &[u8], f: F, g: G)
where
    F: Fn(&[u8]) -> Vec<u8>,
    G: Fn(&[u8]) -> Vec<u8>,
{
    let mid = f(data);
    let end = g(&mid);
    assert_eq!(data, &end[..]);
}

#[cfg(test)]
fn test_cycle_unwrap<F, G>(data: &[u8], f: F, g: G)
where
    F: Fn(&[u8]) -> io::Result<Vec<u8>>,
    G: Fn(&[u8]) -> io::Result<Vec<u8>>,
{
    test_cycle(data, |data| f(data).unwrap(), |data| g(data).unwrap())
}

/// Compressible data, `len` bytes, different for each seed.
///
/// The worker thread tests use it in the sizes that keep a job busy long
/// enough to be caught running.
#[cfg(all(test, feature = "zstdmt"))]
fn test_words(len: usize, seed: u64) -> Vec<u8> {
    let words: [&[u8]; 6] =
        [b"lorem ", b"ipsum ", b"dolor ", b"sit ", b"amet ", b"elit "];
    let mut x = seed | 1;
    let mut data = Vec::with_capacity(len + 8);
    while data.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        data.extend_from_slice(words[(x % 6) as usize]);
    }
    data.truncate(len);
    data
}

#[test]
fn default_compression_level_in_range() {
    assert!(compression_level_range().contains(&DEFAULT_COMPRESSION_LEVEL));
}
