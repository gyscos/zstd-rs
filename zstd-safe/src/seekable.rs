//! The seekable format splits the compressed data into a series of "frames",
//! each compressed individually so that decompression of a section in the
//! middle of an archive only requires zstd to decompress at most a frame's
//! worth of extra data, instead of the entire archive.

use core::{marker::PhantomData, ptr::NonNull};

use crate::{
    parse_code, ptr_mut, ptr_void, CompressionLevel, ErrorCode, InBuffer,
    OutBuffer, Poison, SafeResult, WriteBuf, SEEKABLE_FRAMEINDEX_TOOLARGE,
    STAGE_WRONG_ERROR,
};

/// The error code zstd itself uses for a context that should have been
/// initialized first (`-ZSTD_error_init_missing` as a `size_t`).
const INIT_MISSING_ERROR: ErrorCode =
    (zstd_sys::ZSTD_ErrorCode::ZSTD_error_init_missing as usize)
        .wrapping_neg();

/// The error code zstd itself returns for a frame index past the last frame
/// (`-ZSTD_error_frameIndex_tooLarge` as a `size_t`).
const FRAMEINDEX_TOOLARGE_ERROR: ErrorCode =
    (zstd_sys::ZSTD_ErrorCode::ZSTD_error_frameIndex_tooLarge as usize)
        .wrapping_neg();

/// Indicates that the passed frame index is too large.
///
/// This happens when `frame_index > num_frames()`.
#[derive(Debug, PartialEq)]
pub struct FrameIndexTooLargeError;

impl core::fmt::Display for FrameIndexTooLargeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Frame index too large")
    }
}

/// Required to tracking streaming operation.
///
/// Streaming objects are reusable to avoid allocation and deallocation,
/// to start a new compression operation call `init()`.
///
/// A stream with no operation in progress, one that was never initialized or
/// whose archive `end_stream()` finished, refuses to write with an
/// `init_missing` error. While `end_frame()` or `end_stream()` still has data
/// to flush, the calls that would add to the archive fail with a `stage_wrong`
/// error, and leave the stream as it was.
///
/// Once an operation fails, the stream refuses to carry on, and hands the same
/// error back until `init()` starts a new one.
pub struct SeekableCStream(NonNull<zstd_sys::ZSTD_seekable_CStream>, Stage);

/// How far a `SeekableCStream` got in writing its archive.
///
/// zstd accepts every call in every stage and reports success, and the calls
/// that this refuses leave an archive that does not hold what was written:
/// - Without a frame size to fill, before the first `init()`, it writes an
///   empty frame per call and reads no input.
/// - Input given while a frame is ending goes into that frame after its end.
/// - Once the seek table is started, frames land in or after it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    /// Never initialized.
    Idle,
    /// Initialized, taking input.
    Writing,
    /// `end_frame()` has data left to flush.
    EndingFrame,
    /// `end_stream()` has data left to flush.
    EndingStream,
    /// `end_stream()` returned 0: the archive is complete.
    Finished,
    /// A call failed with this error.
    ///
    /// A call that fails may have written to the output first, and counted
    /// these bytes as part of the frame: `ZSTD_seekable_endFrame()` ends the
    /// frame, and only then fails to log it. The position of the output is
    /// put back for a failed call, so the bytes are lost, and the frames that
    /// follow would not be where the seek table says.
    Failed(ErrorCode),
}

impl Stage {
    /// The error for a call that this stage does not allow.
    fn refusal(self) -> ErrorCode {
        match self {
            Stage::Idle | Stage::Finished => INIT_MISSING_ERROR,
            Stage::Writing | Stage::EndingFrame | Stage::EndingStream => {
                STAGE_WRONG_ERROR
            }
            Stage::Failed(code) => code,
        }
    }
}

// Safety: the stream is an owned heap allocation with no thread-local state,
// and every method that advances it takes `&mut self`.
unsafe impl Send for SeekableCStream {}
unsafe impl Sync for SeekableCStream {}

impl Default for SeekableCStream {
    fn default() -> Self {
        SeekableCStream::create()
    }
}

impl SeekableCStream {
    /// Tries to create a new `SeekableCStream`.
    ///
    /// Returns `None` if zstd returns a NULL pointer - may happen if allocation fails.
    pub fn try_create() -> Option<Self> {
        // Safety: Just FFI
        Some(SeekableCStream(
            NonNull::new(unsafe { zstd_sys::ZSTD_seekable_createCStream() })?,
            Stage::Idle,
        ))
    }

    /// Creates a new `SeekableCStream`.
    ///
    /// # Panics
    ///
    /// If zstd returns a NULL pointer.
    pub fn create() -> Self {
        Self::try_create()
            .expect("zstd returned null pointer when creating new seekable compression stream")
    }

    /// Wraps the `ZSTD_seekable_initCStream()` function.
    ///
    /// Call this to initialize a `SeekableCStream` object for a new compression operation.
    /// - `max_frame_size` indicates the size at which to automatically start a new seekable
    ///   frame. `max_frame_size == 0` implies the default maximum size. Smaller frame sizes allow
    ///   faster decompression of small segments, since retrieving a single byte requires
    ///   decompression of the full frame where the byte belongs. In general, size the frames
    ///   to roughly correspond to the access granularity (when it's known). But small sizes
    ///   also reduce compression ratio. Avoid really tiny frame sizes (< 1 KB), that would
    ///   hurt compression ratio considerably.
    /// - `checksum_flag` indicates whether or not the seek table should include frame
    ///   checksums on the uncompressed data for verification.
    ///
    /// Returns a size hint for input to provide for compression, or an error code.
    ///
    /// This starts a new archive in any stage, also after an error.
    pub fn init(
        &mut self,
        compression_level: CompressionLevel,
        checksum_flag: bool,
        max_frame_size: u32,
    ) -> SafeResult {
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_initCStream(
                self.0.as_ptr(),
                compression_level,
                checksum_flag as i32,
                max_frame_size,
            )
        };
        // Only the last initialization counts: a failed one has already
        // dropped the frames logged so far, but not the frame in progress.
        self.record(parse_code(code), |_| Stage::Writing)
    }

    /// Wraps the `ZSTD_seekable_compressStream()` function.
    ///
    /// Call this repetitively to consume input stream. The function will automatically
    /// update both `pos` fields. Note that it may not consume the entire input, in which
    /// case `pos < size`, and it's up to the caller to present again remaining data.
    ///
    /// Returns a size hint, preferred number of bytes to use as input for the next call
    /// or an error code. Note that it's just a hint, to help latency a little, any other
    /// value will work fine.
    ///
    /// Fails without consuming input before `init()`, after `end_stream()`,
    /// and while `end_frame()` has data left to flush.
    pub fn compress_stream<C: WriteBuf + ?Sized>(
        &mut self,
        output: &mut OutBuffer<'_, C>,
        input: &mut InBuffer<'_>,
    ) -> SafeResult {
        if self.1 != Stage::Writing {
            return Err(self.1.refusal());
        }
        let mut output = output.wrap();
        let mut input = input.wrap();
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_compressStream(
                self.0.as_ptr(),
                ptr_mut(&mut output),
                ptr_mut(&mut input),
            )
        };
        let res = output.check(parse_code(code));
        // A frame that this call ended, once full, may have data left to
        // flush: the next call flushes it before it takes more input.
        self.record(input.check(res), |_| Stage::Writing)
    }

    /// Wraps the `ZSTD_seekable_endFrame()` function.
    ///
    /// Call this any time to end the current frame and start a new one.
    ///
    /// Returns a number > 0 if it was unable to flush all the necessary data
    /// to `output`. In this case, call it again until it returns 0, before any
    /// other input.
    ///
    /// Fails before `init()`, and once `end_stream()` was called.
    pub fn end_frame<C: WriteBuf + ?Sized>(
        &mut self,
        output: &mut OutBuffer<'_, C>,
    ) -> SafeResult {
        match self.1 {
            Stage::Writing | Stage::EndingFrame => {}
            stage => return Err(stage.refusal()),
        }
        let mut output = output.wrap();
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_endFrame(
                self.0.as_ptr(),
                ptr_mut(&mut output),
            )
        };
        self.record(output.check(parse_code(code)), |left| match left {
            0 => Stage::Writing,
            _ => Stage::EndingFrame,
        })
    }

    /// Wraps the `ZSTD_seekable_endStream()` function.
    ///
    /// This will end the current frame, and then write the seek table so that
    /// decompressors can efficiently find compressed frames.
    ///
    /// Returns a number > 0 if it was unable to flush all the necessary data to `output`.
    /// In this case, it should be called again until all remaining data is flushed out and
    /// 0 is returned.
    ///
    /// Once it returned 0, the archive is complete: calling it again returns 0
    /// and writes nothing, and the stream needs `init()` to write another one.
    /// Fails before `init()`.
    pub fn end_stream<C: WriteBuf + ?Sized>(
        &mut self,
        output: &mut OutBuffer<'_, C>,
    ) -> SafeResult {
        match self.1 {
            Stage::Writing | Stage::EndingFrame | Stage::EndingStream => {}
            Stage::Finished => return Ok(0),
            stage => return Err(stage.refusal()),
        }
        let mut output = output.wrap();
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_endStream(
                self.0.as_ptr(),
                ptr_mut(&mut output),
            )
        };
        self.record(output.check(parse_code(code)), |left| match left {
            0 => Stage::Finished,
            _ => Stage::EndingStream,
        })
    }

    /// Moves to the stage that `res` leads to, and passes it through: `next`
    /// gives the stage for a success, from the value it returns.
    fn record(
        &mut self,
        res: SafeResult,
        next: impl FnOnce(usize) -> Stage,
    ) -> SafeResult {
        self.1 = match res {
            Ok(value) => next(value),
            Err(code) => Stage::Failed(code),
        };
        res
    }
}

impl Drop for SeekableCStream {
    fn drop(&mut self) {
        // Safety: Just FFI
        unsafe {
            zstd_sys::ZSTD_seekable_freeCStream(self.0.as_ptr());
        }
    }
}

/// How far a `FrameLog` got in writing its seek table.
///
/// zstd keeps how much of the table it has written in the log itself, and only
/// `ZSTD_seekable_initCStream()` puts that back, which a log of its own never
/// gets. So zstd finds the table already written and answers the calls that
/// would need it written again, rather than refusing them:
/// - Writing the table a second time finds nothing left to write, so it writes
///   no bytes and reports the whole table as written. The archive built from
///   it holds frames and no seek table, and no reader finds its frames.
/// - A frame logged after the table was written grows the table, so writing it
///   again resumes in the middle of the new entries: those bytes are a
///   fragment of an entry rather than a table.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TableStage {
    /// Taking frames: no byte of the table has been written yet.
    Logging,
    /// `write_seek_table()` has data left to write.
    Writing,
    /// `write_seek_table()` returned 0: the table is out.
    Written,
}

/// Allows for the seek table to be constructed directly.
///
/// This table can then be appended to a file of concatenated frames. This allows the
/// frames to be compressed independently, even in parallel, and compiled together
/// afterward into a seekable archive.
///
/// A log writes its table once: it takes frames until `write_seek_table()`
/// writes the first bytes, and another archive needs another log.
pub struct FrameLog(NonNull<zstd_sys::ZSTD_frameLog>, TableStage);

// Safety: as for `SeekableCStream` - owned, not thread-bound, and only mutated
// through `&mut self`.
unsafe impl Send for FrameLog {}
unsafe impl Sync for FrameLog {}

impl FrameLog {
    /// Tries to create a new `FrameLog`.
    ///
    /// Returns `None` if zstd returns a NULL pointer - may happen if allocation fails.
    pub fn try_create(checksum_flag: bool) -> Option<Self> {
        Some(FrameLog(
            // Safety: Just FFI
            NonNull::new(unsafe {
                zstd_sys::ZSTD_seekable_createFrameLog(checksum_flag as i32)
            })?,
            TableStage::Logging,
        ))
    }

    /// Creates a new `FrameLog`.
    ///
    /// # Panics
    ///
    /// If zstd returns a NULL pointer.
    pub fn create(checksum_flag: bool) -> Self {
        Self::try_create(checksum_flag)
            .expect("Zstd returned null pointer when creating new frame log")
    }

    /// Needs to be called once for each frame in the archive.
    ///
    /// If the `FrameLog` was created with `checksum_flag == false`, the `checksum` may be none
    /// and any value assigned to it will be ignored. If the `FrameLog` was created with
    /// `checksum_flag == true`, it should be the least significant 32 bits of the XXH64
    /// hash of the uncompressed data.
    ///
    /// Fails with a `stage_wrong` error once `write_seek_table()` wrote some of
    /// the table, which cannot describe a frame logged after that.
    pub fn log_frame(
        &mut self,
        compressed_size: u32,
        decompressed_size: u32,
        checksum: Option<u32>,
    ) -> SafeResult {
        if self.1 != TableStage::Logging {
            return Err(STAGE_WRONG_ERROR);
        }
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_logFrame(
                self.0.as_ptr(),
                compressed_size,
                decompressed_size,
                checksum.unwrap_or_default(),
            )
        };
        parse_code(code)
    }

    /// Writes the seek table to `output`.
    ///
    /// Returns 0 if the entire table was written. Otherwise, it will be equal to the number
    /// of bytes left to write.
    ///
    /// Call this again while it has bytes left. Before the first byte is
    /// written, a call with no room in `output` only returns the size of the
    /// table, and the log still takes frames.
    ///
    /// Once it returned 0, the table is out, and calling it again fails with a
    /// `stage_wrong` error: it would write no bytes and report the whole table
    /// as written.
    pub fn write_seek_table<C: WriteBuf + ?Sized>(
        &mut self,
        output: &mut OutBuffer<'_, C>,
    ) -> SafeResult {
        if self.1 == TableStage::Written {
            return Err(STAGE_WRONG_ERROR);
        }
        let start = output.pos();
        let mut output = output.wrap();
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_writeSeekTable(
                self.0.as_ptr(),
                ptr_mut(&mut output),
            )
        };
        let res = output.check(parse_code(code));
        // A call that wrote part of the table, or that failed after it, left
        // zstd's write position inside the table: only the rest of it can
        // follow those bytes.
        self.1 = match res {
            Ok(0) => TableStage::Written,
            Ok(_) if output.pos == start => self.1,
            _ => TableStage::Writing,
        };
        res
    }
}

impl Drop for FrameLog {
    fn drop(&mut self) {
        // Safety: Just FFI
        unsafe {
            zstd_sys::ZSTD_seekable_freeFrameLog(self.0.as_ptr());
        }
    }
}

/// A seekable decompression object.
///
/// The lifetime references the potential buffer that holds the data of this seekable.
///
/// It needs to be initialized, with `init_buff()` or `init_advanced()`, before it can be used.
// zstd only allocates the seek table when an initialization succeeds, and then
// reads it without checking that it is there. So this starts out poisoned, and
// stays so until an initialization succeeds.
pub struct Seekable<'a>(
    NonNull<zstd_sys::ZSTD_seekable>,
    PhantomData<&'a ()>,
    Poison,
);

// Safety: as for `SeekableCStream`. Note the decompression methods, which do
// drive the C context, all take `&mut self`.
unsafe impl Send for Seekable<'_> {}
unsafe impl Sync for Seekable<'_> {}

impl Default for Seekable<'_> {
    fn default() -> Self {
        Seekable::create()
    }
}

impl<'a> Seekable<'a> {
    /// Tries to create a new `Seekable`.
    ///
    /// Returns `None` if zstd returns a NULL pointer - may happen if allocation fails.
    pub fn try_create() -> Option<Self> {
        // Safety: Just FFI
        Some(Seekable(
            NonNull::new(unsafe { zstd_sys::ZSTD_seekable_create() })?,
            PhantomData,
            Poison(Some(INIT_MISSING_ERROR)),
        ))
    }

    /// Creates a new `Seekable`.
    ///
    /// # Panics
    ///
    /// If zstd returns a NULL pointer.
    pub fn create() -> Self {
        Self::try_create()
            .expect("Zstd returned null pointer when creating new seekable")
    }

    /// Initializes this `Seekable` with the the seek table provided in `src`.
    ///
    /// The data contained in `src` should be the entire seekable file, including the seek table.
    /// Consider using `init_advanced()`, if it not feasible to have the entire seekable file in
    /// memory.
    pub fn init_buff(&mut self, src: &'a [u8]) -> SafeResult {
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_initBuff(
                self.0.as_ptr(),
                ptr_void(src),
                src.len(),
            )
        };

        // Only the last initialization counts: a failed one has already
        // replaced the source, whatever seek table was there before.
        self.2.clear();
        self.2.record(parse_code(code))
    }

    /// Decompresses the length of `dst` at decompressed offset `offset`.
    ///
    /// May have to decompress the entire prefix of the frame before the desired data if it has
    /// not already processed this section. If this is called multiple times for a consecutive
    /// range of data, it will efficiently retain the decompressor object and avoid
    /// redecompressing frame prefixes.
    ///
    /// Returns the number of bytes decompressed, or an error code. This is less than the length
    /// of `dst` if the data ends first, and `0` if `offset` is at or past the end of the data.
    pub fn decompress<C: WriteBuf + ?Sized>(
        &mut self,
        dst: &mut C,
        offset: u64,
    ) -> SafeResult {
        self.2.guard()?;
        // `ZSTD_seekable_decompress()` does cut the length down to what is left
        // of the data, but with unchecked arithmetic: for an `offset` past the
        // end it wraps around and either claims to have written bytes it did
        // not write (possibly far more than `dst` can hold), or never returns.
        // So only ever ask it for a range that lies within the data.
        let remaining = self.decompressed_size().saturating_sub(offset);
        unsafe {
            dst.write_from(|buffer, capacity| {
                if remaining == 0 {
                    return Ok(0);
                }
                parse_code(zstd_sys::ZSTD_seekable_decompress(
                    self.0.as_ptr(),
                    buffer,
                    // No more than `capacity`, so this fits a `usize`.
                    remaining.min(capacity as u64) as usize,
                    offset,
                ))
            })
        }
    }

    /// Get the decompressed size of all the frames together, i.e. the end of
    /// the data as the seek table describes it.
    ///
    /// Returns `0` if the seekable is not initialized.
    fn decompressed_size(&self) -> u64 {
        let last_frame = match self.num_frames().checked_sub(1) {
            Some(last_frame) => last_frame,
            None => return 0,
        };

        // Safety: Just FFI. `last_frame` is in range, so neither is an error.
        let offset = unsafe {
            zstd_sys::ZSTD_seekable_getFrameDecompressedOffset(
                self.0.as_ptr(),
                last_frame,
            )
        };
        let size = unsafe {
            zstd_sys::ZSTD_seekable_getFrameDecompressedSize(
                self.0.as_ptr(),
                last_frame,
            )
        };

        // The seek table stores cumulative offsets in wrapping `u64`
        // arithmetic, so this gives exactly the end-of-stream value zstd
        // compares against, even for a table whose sizes do not add up.
        offset.wrapping_add(size as u64)
    }

    /// Decompresses the frame with index `frame_index` into `dst`.
    ///
    /// Returns an error if `frame_index` is larger than the value returned by `num_frames()`.
    pub fn decompress_frame<C: WriteBuf + ?Sized>(
        &mut self,
        dst: &mut C,
        frame_index: u32,
    ) -> SafeResult {
        self.2.guard()?;
        unsafe {
            dst.write_from(|buffer, capacity| {
                parse_code(zstd_sys::ZSTD_seekable_decompressFrame(
                    self.0.as_ptr(),
                    buffer,
                    capacity,
                    frame_index,
                ))
            })
        }
    }

    /// Get the number of frames of this seekable object.
    ///
    /// Returns `0` if the seekable is not initialized.
    pub fn num_frames(&self) -> u32 {
        unsafe { zstd_sys::ZSTD_seekable_getNumFrames(self.0.as_ptr()) }
    }

    /// Get the offset of the compressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_compressed_offset(
        &self,
        frame_index: u32,
    ) -> Result<u64, FrameIndexTooLargeError> {
        let offset = unsafe {
            zstd_sys::ZSTD_seekable_getFrameCompressedOffset(
                self.0.as_ptr(),
                frame_index,
            )
        };

        if offset == SEEKABLE_FRAMEINDEX_TOOLARGE {
            return Err(FrameIndexTooLargeError);
        }

        Ok(offset)
    }

    /// Get the offset of the decompressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_decompressed_offset(
        &self,
        frame_index: u32,
    ) -> Result<u64, FrameIndexTooLargeError> {
        let offset = unsafe {
            zstd_sys::ZSTD_seekable_getFrameDecompressedOffset(
                self.0.as_ptr(),
                frame_index,
            )
        };

        if offset == SEEKABLE_FRAMEINDEX_TOOLARGE {
            return Err(FrameIndexTooLargeError);
        }

        Ok(offset)
    }

    /// Get the size of the compressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_compressed_size(&self, frame_index: u32) -> SafeResult {
        let code = unsafe {
            zstd_sys::ZSTD_seekable_getFrameCompressedSize(
                self.0.as_ptr(),
                frame_index,
            )
        };

        parse_code(code)
    }

    /// Get the size of the decompressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_decompressed_size(&self, frame_index: u32) -> SafeResult {
        self.2.guard()?;
        // zstd only rejects `frame_index > num_frames()`, and reads past the
        // end of the seek table for `frame_index == num_frames()`.
        if frame_index >= self.num_frames() {
            return Err(FRAMEINDEX_TOOLARGE_ERROR);
        }
        let code = unsafe {
            zstd_sys::ZSTD_seekable_getFrameDecompressedSize(
                self.0.as_ptr(),
                frame_index,
            )
        };

        parse_code(code)
    }

    /// Get the frame at the given offset.
    ///
    /// Returns `0` if the seekable is not initialized.
    pub fn offset_to_frame_index(&self, offset: u64) -> u32 {
        if self.2.guard().is_err() {
            return 0;
        }
        unsafe {
            zstd_sys::ZSTD_seekable_offsetToFrameIndex(self.0.as_ptr(), offset)
        }
    }
}

impl<'a> Drop for Seekable<'a> {
    fn drop(&mut self) {
        // Safety: Just FFI
        unsafe {
            zstd_sys::ZSTD_seekable_free(self.0.as_ptr());
        }
    }
}

#[cfg(feature = "std")]
pub struct AdvancedSeekable<'a, F> {
    inner: Seekable<'a>,
    // We can't use a Box since it'd break rust aliasing rules when calling
    // advanced_read/advanced_seek through the C code.
    src: *mut AdvancedSource<F>,
}

/// What `advanced_read` and `advanced_seek` receive as `opaque`.
#[cfg(feature = "std")]
struct AdvancedSource<F> {
    src: std::boxed::Box<F>,
    // A panic from `src`, held here until the C code has returned.
    panic: Option<std::boxed::Box<dyn core::any::Any + Send>>,
}

// `panic` is always `None` outside of the C calls: it should not prevent an
// `AdvancedSeekable` from being `UnwindSafe`, which is still up to `F`.
#[cfg(feature = "std")]
impl<F> std::panic::RefUnwindSafe for AdvancedSource<F> where
    F: std::panic::RefUnwindSafe
{
}

#[cfg(feature = "std")]
// Safety: this owns both the `Seekable`, which is `Send`, and the `F` behind
// `src`, so it can move between threads exactly when `F` can.
unsafe impl<F> Send for AdvancedSeekable<'_, F> where F: Send {}
#[cfg(feature = "std")]
// Safety: `F` is only ever reached from the C callbacks, which run under the
// `&mut self` methods, so a shared reference here never touches it. The `F:
// Sync` bound is more than that needs.
unsafe impl<F> Sync for AdvancedSeekable<'_, F> where F: Sync {}

/// Only `Deref` is implemented, deliberately: handing out a `&mut Seekable`
/// would let safe code `mem::swap()` the inner context out of here, leaving the
/// swapped-out context holding a pointer to a `src` that this struct still owns
/// and frees on drop. See https://github.com/gyscos/zstd-rs/issues/366.
/// The `&mut self` methods are re-exposed above instead.
#[cfg(feature = "std")]
impl<'a, F> core::ops::Deref for AdvancedSeekable<'a, F> {
    type Target = Seekable<'a>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(feature = "std")]
impl<'a, F> AdvancedSeekable<'a, F> {
    /// Decompresses the data at `offset` into `dst`.
    ///
    /// See [`Seekable::decompress()`].
    pub fn decompress<C: WriteBuf + ?Sized>(
        &mut self,
        dst: &mut C,
        offset: u64,
    ) -> SafeResult {
        let result = self.inner.decompress(dst, offset);
        self.resume_panic();
        result
    }

    /// Decompresses the frame with index `frame_index` into `dst`.
    ///
    /// See [`Seekable::decompress_frame()`].
    pub fn decompress_frame<C: WriteBuf + ?Sized>(
        &mut self,
        dst: &mut C,
        frame_index: u32,
    ) -> SafeResult {
        let result = self.inner.decompress_frame(dst, frame_index);
        self.resume_panic();
        result
    }

    /// Resumes a panic caught in `advanced_read` or `advanced_seek`.
    ///
    /// To be called after every C call that may use these callbacks.
    fn resume_panic(&mut self) {
        // Safety: `src` is valid until drop, and only the callbacks access it;
        // none is running, since the C code has returned.
        if let Some(panic) = unsafe { (*self.src).panic.take() } {
            std::panic::resume_unwind(panic);
        }
    }
}

#[cfg(feature = "std")]
impl<'a, F> Drop for AdvancedSeekable<'a, F> {
    fn drop(&mut self) {
        use std::boxed::Box;
        // this drops the box
        let _: Box<AdvancedSource<F>> = unsafe { Box::from_raw(self.src) };
    }
}

impl<'a> Seekable<'a> {
    /// A general API allowing the client to provide its own read and seek implementations.
    ///
    /// Initializes this seekable without having the complete compressed data in memory,
    /// but seeks and reads `src` as required. Use this function if you are looking for
    /// an alternative to the `ZSTD_seekable_initFile()` function.
    ///
    /// If `src` panics, here or in a later decompression, the operation fails and the
    /// panic is then propagated to the caller.
    #[cfg(feature = "std")]
    #[cfg_attr(feature = "doc-cfg", doc(cfg(feature = "std")))]
    pub fn init_advanced<F>(
        self,
        src: std::boxed::Box<F>,
    ) -> Result<AdvancedSeekable<'a, F>, crate::ErrorCode>
    where
        F: std::io::Read + std::io::Seek,
    {
        let opaque =
            std::boxed::Box::into_raw(std::boxed::Box::new(AdvancedSource {
                src,
                panic: None,
            }));
        let custom_file = zstd_sys::ZSTD_seekable_customFile {
            opaque: opaque as *mut core::ffi::c_void,
            read: Some(advanced_read::<F>),
            seek: Some(advanced_seek::<F>),
        };
        // This owns `opaque` from here on: if the initialization fails or
        // panics, dropping it takes the box back rather than leaking it (and
        // whatever `F` holds, like a file descriptor).
        let mut seekable = AdvancedSeekable {
            inner: self,
            src: opaque,
        };
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekable_initAdvanced(
                seekable.inner.0.as_ptr(),
                custom_file,
            )
        };
        seekable.resume_panic();

        if crate::is_error(code) {
            return Err(code);
        }

        seekable.inner.2.clear();
        Ok(seekable)
    }
}

/// Calls `f` on the source behind `opaque`, on behalf of a C callback.
///
/// A panic cannot unwind out of an `extern "C"` function: it aborts the whole
/// process, and was undefined behaviour before Rust 1.81. So it is caught
/// here, reported to zstd as a failure, and resumed by
/// `AdvancedSeekable::resume_panic()` once the C code has returned.
///
/// Only the first panic is kept: if zstd called back again after a failure,
/// within the same call, one would still be pending, and any later one is
/// leaked. Dropping a payload runs arbitrary code, which could
/// panic too, and nothing may unwind from here.
///
/// Returns a non-negative value in case of success, and a negative value in case of failure.
#[cfg(feature = "std")]
unsafe fn advanced_call<F, T>(
    opaque: *mut core::ffi::c_void,
    f: impl FnOnce(&mut F) -> std::io::Result<T>,
) -> ::core::ffi::c_int {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    // Safety: `init_advanced()` ensures that `opaque` points to an `AdvancedSource<F>`
    let source = &mut *opaque.cast::<AdvancedSource<F>>();
    let src = &mut *source.src;
    // The result is also dropped in there, in case this panics.
    match catch_unwind(AssertUnwindSafe(|| f(src).is_ok())) {
        Ok(true) => 0,
        Ok(false) => -1,
        Err(panic) => {
            if source.panic.is_none() {
                source.panic = Some(panic);
            } else {
                core::mem::forget(panic);
            }
            -1
        }
    }
}

/// Seeks the read head to `offset` from `origin`, where origin is either `SEEK_SET`
/// (beginning of file), `SEEK_CUR` (current position) or `SEEK_END` (end of file),
/// as defined in `stdio.h`.
///
/// Returns a non-negative value in case of success, and a negative value in case of failure.
#[cfg(feature = "std")]
unsafe extern "C" fn advanced_seek<S: std::io::Seek>(
    opaque: *mut core::ffi::c_void,
    offset: ::core::ffi::c_longlong,
    origin: ::core::ffi::c_int,
) -> ::core::ffi::c_int {
    use core::convert::TryFrom;
    use std::io::SeekFrom;

    // as defined in stdio.h
    const SEEK_SET: i32 = 0;
    const SEEK_CUR: i32 = 1;
    const SEEK_END: i32 = 2;

    let pos = match origin {
        SEEK_SET => {
            // `let .. else` would read better, but it needs Rust 1.65.
            let offset = match u64::try_from(offset) {
                Ok(offset) => offset,
                Err(_) => return -1,
            };
            SeekFrom::Start(offset)
        }
        SEEK_CUR => SeekFrom::Current(offset),
        SEEK_END => SeekFrom::End(offset),
        // not possible
        _ => return -1,
    };

    // Safety: The trait boundaries in `init_advanced()` ensure that the source is an S
    advanced_call(opaque, |seeker: &mut S| seeker.seek(pos))
}

/// Reads exactly `n` bytes into `buffer`.
///
/// Returns a non-negative value in case of success, and a negative value in case of failure.
#[cfg(feature = "std")]
unsafe extern "C" fn advanced_read<R: std::io::Read>(
    opaque: *mut core::ffi::c_void,
    buffer: *mut core::ffi::c_void,
    n: usize,
) -> ::core::ffi::c_int {
    // Safety: zstd ensures the buffer is allocated and safe to use
    let buf = std::slice::from_raw_parts_mut(buffer as *mut u8, n);
    // Safety: The trait boundaries in `init_advanced()` ensure that the source is a R
    advanced_call(opaque, |reader: &mut R| reader.read_exact(buf))
}

/// Indicates that the seek table could not be created.
#[derive(Debug, PartialEq)]
pub struct SeekTableCreateError;

impl core::fmt::Display for SeekTableCreateError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Zstd returned null pointer when creating new seektable from seekable")
    }
}

pub struct SeekTable(NonNull<zstd_sys::ZSTD_seekTable>);

// Safety: a seek table is built once and only read afterwards.
unsafe impl Send for SeekTable {}
unsafe impl Sync for SeekTable {}

impl SeekTable {
    /// Try to create a `SeekTable` from a `Seekable`.
    ///
    /// Memory constrained use cases that manage multiple archives benefit from retaining
    /// multiple archive seek tables without retaining a `Seekable` instance for each.
    pub fn try_from_seekable<'a>(
        value: &Seekable<'a>,
    ) -> Result<Self, SeekTableCreateError> {
        // Safety: Just FFI
        let ptr = unsafe {
            zstd_sys::ZSTD_seekTable_create_fromSeekable(value.0.as_ptr())
        };
        let ptr = NonNull::new(ptr).ok_or(SeekTableCreateError)?;

        Ok(Self(ptr))
    }

    /// Get the number of frames of the underlying seekable object.
    pub fn num_frames(&self) -> u32 {
        // Safety: Just FFI
        unsafe { zstd_sys::ZSTD_seekTable_getNumFrames(self.0.as_ptr()) }
    }

    /// Get the offset of the compressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_compressed_offset(
        &self,
        frame_index: u32,
    ) -> Result<u64, FrameIndexTooLargeError> {
        // Safety: Just FFI
        let offset = unsafe {
            zstd_sys::ZSTD_seekTable_getFrameCompressedOffset(
                self.0.as_ptr(),
                frame_index,
            )
        };

        if offset == SEEKABLE_FRAMEINDEX_TOOLARGE {
            return Err(FrameIndexTooLargeError);
        }

        Ok(offset)
    }

    /// Get the offset of the decompressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_decompressed_offset(
        &self,
        frame_index: u32,
    ) -> Result<u64, FrameIndexTooLargeError> {
        // Safety: Just FFI
        let offset = unsafe {
            zstd_sys::ZSTD_seekTable_getFrameDecompressedOffset(
                self.0.as_ptr(),
                frame_index,
            )
        };

        if offset == SEEKABLE_FRAMEINDEX_TOOLARGE {
            return Err(FrameIndexTooLargeError);
        }

        Ok(offset)
    }

    /// Get the size of the compressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_compressed_size(&self, frame_index: u32) -> SafeResult {
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekTable_getFrameCompressedSize(
                self.0.as_ptr(),
                frame_index,
            )
        };

        parse_code(code)
    }

    /// Get the size of the decompressed frame.
    ///
    /// Returns an error if `frame_index` is out of range.
    pub fn frame_decompressed_size(&self, frame_index: u32) -> SafeResult {
        // See `Seekable::frame_decompressed_size()`.
        if frame_index >= self.num_frames() {
            return Err(FRAMEINDEX_TOOLARGE_ERROR);
        }
        // Safety: Just FFI
        let code = unsafe {
            zstd_sys::ZSTD_seekTable_getFrameDecompressedSize(
                self.0.as_ptr(),
                frame_index,
            )
        };

        parse_code(code)
    }

    /// Get the frame at the given offset.
    pub fn offset_to_frame_index(&self, offset: u64) -> u32 {
        // Safety: Just FFI
        unsafe {
            zstd_sys::ZSTD_seekTable_offsetToFrameIndex(
                self.0.as_ptr(),
                offset,
            )
        }
    }
}

impl Drop for SeekTable {
    fn drop(&mut self) {
        // Safety: Just FFI
        unsafe {
            zstd_sys::ZSTD_seekTable_free(self.0.as_ptr());
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::{advanced_read, AdvancedSource};
    use std::boxed::Box;
    use std::io::{Read, Result};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    /// zstd stops at the first failed callback, but nothing in the callback
    /// relies on that: a second panic must not drop the pending payload in
    /// there, since its destructor could panic and abort the process.
    #[test]
    fn second_panic_in_one_call_does_not_drop_the_first() {
        // A panic payload that panics when dropped, while armed.
        struct Bomb(Arc<AtomicBool>);
        impl Drop for Bomb {
            fn drop(&mut self) {
                if self.0.load(Ordering::SeqCst) {
                    panic!("payload dropped");
                }
            }
        }

        struct Reader(Arc<AtomicBool>);
        impl Read for Reader {
            fn read(&mut self, _: &mut [u8]) -> Result<usize> {
                std::panic::panic_any(Bomb(self.0.clone()))
            }
        }

        let armed = Arc::new(AtomicBool::new(true));
        let source = Box::into_raw(Box::new(AdvancedSource {
            src: Box::new(Reader(armed.clone())),
            panic: None,
        }));
        let mut buffer = [0u8; 8];
        for _ in 0..2 {
            // Safety: `source` points to an `AdvancedSource<Reader>`, and
            // `buffer` is valid for its length.
            let code = unsafe {
                advanced_read::<Reader>(
                    source.cast(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            assert!(code < 0);
        }

        // Safety: from `Box::into_raw` above, and no longer used by anything.
        let source = unsafe { Box::from_raw(source) };
        armed.store(false, Ordering::SeqCst);
        assert!(source
            .panic
            .as_ref()
            .unwrap()
            .downcast_ref::<Bomb>()
            .is_some());
    }
}
