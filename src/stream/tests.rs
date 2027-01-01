use super::{copy_encode, decode_all, encode_all};
use super::{Decoder, Encoder};

use partial_io::{PartialOp, PartialWrite};

use std::io;
use std::iter;

#[test]
fn test_end_of_frame() {
    use std::io::{Read, Write};

    let mut enc = Encoder::new(Vec::new(), 1).unwrap();
    enc.write_all(b"foo").unwrap();
    let mut compressed = enc.finish().unwrap();

    // Add footer/whatever to underlying storage.
    compressed.push(0);

    // Drain zstd stream until end-of-frame.
    let mut dec = Decoder::new(&compressed[..]).unwrap().single_frame();
    let mut buf = Vec::new();
    dec.read_to_end(&mut buf).unwrap();
    assert_eq!(&buf, b"foo", "Error decoding a single frame.");
}

#[test]
fn test_concatenated_frames() {
    let mut buffer = Vec::new();
    copy_encode(&b"foo"[..], &mut buffer, 1).unwrap();
    copy_encode(&b"bar"[..], &mut buffer, 2).unwrap();
    copy_encode(&b"baz"[..], &mut buffer, 3).unwrap();

    assert_eq!(
        &decode_all(&buffer[..]).unwrap(),
        b"foobarbaz",
        "Error decoding concatenated frames."
    );
}

#[test]
fn test_flush() {
    use std::io::Write;

    let buf = Vec::new();
    let mut z = Encoder::new(buf, 19).unwrap();

    z.write_all(b"hello").unwrap();

    z.flush().unwrap(); // Might corrupt stream
    let buf = z.finish().unwrap();

    let s = decode_all(&buf[..]).unwrap();
    assert_eq!(s, b"hello", "Error decoding after flush.");
}

#[test]
fn test_try_finish() {
    use std::io::Write;
    let mut z = setup_try_finish();

    z.get_mut().set_ops(iter::repeat(PartialOp::Unlimited));

    // flush() should continue to work even though write() doesn't.
    z.flush().unwrap();

    let buf = match z.try_finish() {
        Ok(buf) => buf.into_inner(),
        Err((_z, e)) => panic!("try_finish failed with {:?}", e),
    };

    // Make sure the multiple try_finish calls didn't screw up the internal
    // buffer and continued to produce valid compressed data.
    assert_eq!(&decode_all(&buf[..]).unwrap(), b"hello", "Error decoding");
}

#[test]
#[should_panic]
fn test_write_after_try_finish() {
    use std::io::Write;
    let mut z = setup_try_finish();
    z.write_all(b"hello world").unwrap();
}

fn setup_try_finish() -> Encoder<'static, PartialWrite<Vec<u8>>> {
    use std::io::Write;

    let buf =
        PartialWrite::new(Vec::new(), iter::repeat(PartialOp::Unlimited));
    let mut z = Encoder::new(buf, 19).unwrap();

    z.write_all(b"hello").unwrap();

    z.get_mut()
        .set_ops(iter::repeat(PartialOp::Err(io::ErrorKind::WouldBlock)));

    let (z, err) = z.try_finish().unwrap_err();
    assert_eq!(
        err.kind(),
        io::ErrorKind::WouldBlock,
        "expected WouldBlock error"
    );

    z
}

#[test]
fn test_failing_write() {
    use std::io::Write;

    let buf = PartialWrite::new(
        Vec::new(),
        iter::repeat(PartialOp::Err(io::ErrorKind::WouldBlock)),
    );
    let mut z = Encoder::new(buf, 1).unwrap();

    // Fill in enough data to make sure the buffer gets written out.
    let input = vec![b'b'; 128 * 1024];
    // This should work even though the inner writer rejects writes.
    assert_eq!(
        z.write(&input).unwrap(),
        128 * 1024,
        "did not write all input buffer"
    );

    // The next write would fail (the buffer still has some data in it).
    assert_eq!(
        z.write(b"abc").unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "expected WouldBlock error"
    );

    z.get_mut().set_ops(iter::repeat(PartialOp::Unlimited));

    // This shouldn't have led to any corruption.
    let buf = z.finish().unwrap().into_inner();
    assert_eq!(
        &decode_all(&buf[..]).unwrap(),
        &input,
        "WouldBlock errors should not corrupt stream"
    );
}

#[test]
fn test_invalid_frame() {
    use std::io::Read;

    // I really hope this data is invalid...
    let data = &[1u8, 2u8, 3u8, 4u8, 5u8];
    let mut dec = Decoder::new(&data[..]).unwrap();
    assert_eq!(
        dec.read_to_end(&mut Vec::new()).err().map(|e| e.kind()),
        Some(io::ErrorKind::Other),
        "did not encounter expected 'invalid frame' error"
    );
}

#[test]
fn test_incomplete_frame() {
    use std::io::{Read, Write};

    let mut enc = Encoder::new(Vec::new(), 1).unwrap();
    enc.write_all(b"This is a regular string").unwrap();
    let mut compressed = enc.finish().unwrap();

    let half_size = compressed.len() - 2;
    compressed.truncate(half_size);

    let mut dec = Decoder::new(&compressed[..]).unwrap();
    assert_eq!(
        dec.read_to_end(&mut Vec::new()).err().map(|e| e.kind()),
        Some(io::ErrorKind::UnexpectedEof),
        "did not encounter expected EOF error"
    );
}

#[test]
fn test_decode_all_retries_interrupted_header_read() {
    use partial_io::PartialRead;

    let frame = encode_all(&b"hello"[..], 1).unwrap();
    let interrupted = || PartialOp::Err(io::ErrorKind::Interrupted);
    let source = PartialRead::new(&frame[..], [interrupted(), interrupted()]);
    assert_eq!(decode_all(source).unwrap(), b"hello");

    let ops = [interrupted(), PartialOp::Err(io::ErrorKind::WouldBlock)];
    let source = PartialRead::new(&frame[..], ops);
    assert_eq!(
        decode_all(source).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn test_decode_all_reads_the_end_of_its_source_once() {
    use super::copy_decode;

    // A source that goes on after it reported its end, the way a terminal
    // or a message-oriented socket does.
    struct Resuming<'a> {
        ended: bool,
        next: &'a [u8],
    }

    impl io::Read for Resuming<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.ended {
                self.ended = true;
                return Ok(0);
            }
            self.next.read(buf)
        }
    }

    let frame = encode_all(&b"next"[..], 1).unwrap();

    // An empty source is an error, the same one from both functions, and
    // what follows its end is left for the next call.
    let mut source = Resuming {
        ended: false,
        next: &frame,
    };
    let expected = copy_decode(&mut source, io::sink()).unwrap_err();
    assert_eq!(decode_all(&mut source).unwrap(), b"next");

    let mut source = Resuming {
        ended: false,
        next: &frame,
    };
    let error = decode_all(&mut source).unwrap_err();
    assert_eq!(error.kind(), expected.kind());
    assert_eq!(error.to_string(), expected.to_string());
    assert_eq!(decode_all(&mut source).unwrap(), b"next");
}

#[test]
fn test_cli_compatibility() {
    let input = include_bytes!("../../assets/example.txt.zst");

    let output = decode_all(&input[..]).unwrap();

    let expected = include_bytes!("../../assets/example.txt");

    assert_eq!(
        &output[..],
        &expected[..],
        "error decoding cli-compressed data"
    );
}

#[cfg(feature = "legacy")]
#[test]
fn test_legacy() {
    use std::fs;
    use std::io::Read;

    // Read the content from that file
    let expected = include_bytes!("../../assets/example.txt");

    for version in 5..=8 {
        let filename = format!("assets/example.txt.v{}.zst", version);
        let file = fs::File::open(filename).unwrap();
        let mut decoder = Decoder::new(file).unwrap();

        let mut buffer = Vec::new();
        if let Err(error) = decoder.read_to_end(&mut buffer) {
            let is_legacy = version < 8;
            assert!(
                is_legacy && is_unsupported_by_system(&error),
                "error decompressing legacy version {}: {}",
                version,
                error
            );
            eprintln!(
                "skipping legacy version {}: the system library was built \
                 without legacy support",
                version
            );
            continue;
        }

        assert_eq!(
            &expected[..],
            &buffer[..],
            "error decompressing legacy version {}",
            version
        );
    }
}

/// Whether a system library reported a frame format that it was built
/// without: the `legacy` feature only applies to the bundled source.
#[cfg(feature = "legacy")]
fn is_unsupported_by_system(error: &io::Error) -> bool {
    use zstd_safe::zstd_sys::ZSTD_ErrorCode::ZSTD_error_prefix_unknown;

    cfg!(all(
        feature = "pkg-config",
        not(feature = "vendored"),
        not(feature = "rust-backend")
    )) && error
        .get_ref()
        .and_then(|error| error.downcast_ref::<crate::Error>())
        .map_or(false, |error| error.is(ZSTD_error_prefix_unknown))
}

// Check that compressing+decompressing some data gives back the original
fn test_full_cycle(input: &[u8], level: i32) {
    crate::test_cycle_unwrap(
        input,
        |data| encode_all(data, level),
        |data| decode_all(data),
    );
}

#[test]
fn test_empty() {
    // Test compressing empty data
    for level in 1..19 {
        test_full_cycle(b"", level);
    }
}

#[test]
fn test_ll_source() {
    // Where could I find some long text?...
    let data = include_bytes!("../../zstd-safe/zstd-sys/src/bindings_zstd.rs");
    // Test a few compression levels.
    // TODO: check them all?
    for level in 1..5 {
        // Test compressing actual data
        test_full_cycle(data, level);
    }
}

#[test]
fn reader_to_writer() {
    use std::io::{Read, Write};

    let clear = include_bytes!("../../assets/example.txt");
    // Compress using reader
    let mut encoder = super::read::Encoder::new(&clear[..], 1).unwrap();

    let mut compressed_buffer = Vec::new();
    encoder.read_to_end(&mut compressed_buffer).unwrap();

    // eprintln!("Compressed Buffer: {:?}", compressed_buffer);

    // Decompress using writer
    let mut decompressed_buffer = Vec::new();
    let mut decoder =
        super::write::Decoder::new(&mut decompressed_buffer).unwrap();
    decoder.write_all(&compressed_buffer[..]).unwrap();
    decoder.flush().unwrap();
    // eprintln!("{:?}", decompressed_buffer);

    assert_eq!(clear, &decompressed_buffer[..]);
}

#[test]
fn test_finish_empty_encoder() {
    use std::io::Write;
    let mut enc = Encoder::new(Vec::new(), 0).unwrap();
    enc.do_finish().unwrap();
    enc.write_all(b"this should not work").unwrap_err();
    enc.finish().unwrap();
}

#[test]
fn test_empty_read_buffer() {
    // `Read::read` must return `Ok(0)` for an empty buffer rather than
    // reporting that it could not make progress.
    // https://github.com/gyscos/zstd-rs/issues/318
    use std::io::Read;

    let compressed = encode_all(&b"some data to decompress"[..], 3).unwrap();

    let mut decoder = Decoder::new(&compressed[..]).unwrap();
    assert_eq!(decoder.read(&mut []).unwrap(), 0);
    // Reading normally still works afterwards.
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, b"some data to decompress");

    // Same on the way in: a read-based encoder.
    let mut encoder =
        crate::stream::read::Encoder::new(&b"some data"[..], 3).unwrap();
    assert_eq!(encoder.read(&mut []).unwrap(), 0);
    let mut encoded = Vec::new();
    encoder.read_to_end(&mut encoded).unwrap();
    assert_eq!(decode_all(&encoded[..]).unwrap(), b"some data");
}

#[test]
fn test_compress_sized() {
    let data = &include_bytes!("../../assets/example.txt")[..];

    let frame = super::compress_sized(data, 3, data.len() as u64).unwrap();

    // The point of it: the size is in the frame, so a reader can size its
    // buffer without guessing.
    assert_eq!(super::decompressed_size(&frame), Some(data.len() as u64));
    assert_eq!(super::decode_all(&frame[..]).unwrap(), data);

    let empty = super::compress_sized(&b""[..], 3, 0).unwrap();
    assert_eq!(super::decompressed_size(&empty), Some(0));
    assert_eq!(super::decode_all(&empty[..]).unwrap(), b"");

    // encode_all, for contrast, cannot record it for a long stream.
    let long = data.repeat(1 + (128 << 10) / data.len());
    let streamed = super::encode_all(&long[..], 3).unwrap();
    assert_eq!(super::decompressed_size(&streamed), None);
}

#[test]
fn test_decompressed_size_is_only_a_claim() {
    // A frame header and nothing else, which says 2^50 bytes are coming.
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0xE0];
    frame.extend_from_slice(&(1u64 << 50).to_le_bytes());

    // There is nothing to check the header against, so that is the answer.
    let size = super::decompressed_size(&frame).unwrap();
    assert_eq!(size, 1 << 50);

    // Reserving within a cap, as the documentation of decompressed_size
    // does, leaves this to fail like any other bad frame. Reserving the
    // claim itself would abort instead.
    const MAX_RESERVED: u64 = 32 << 20;
    let mut output = Vec::with_capacity(size.min(MAX_RESERVED) as usize);
    assert!(super::copy_decode(&frame[..], &mut output).is_err());

    // decode_all reserves for itself, and gets there the same way.
    assert!(super::decode_all(&frame[..]).is_err());
}

/// encode_all and copy_encode record the size of a source shorter than what
/// they buffer in one go, whichever way the source hands it out.
#[test]
fn test_encode_all_records_short_sizes() {
    use partial_io::{PartialOp, PartialRead};

    const MAX: usize = 128 << 10;
    let data: Vec<u8> = (0..MAX + 1).map(|i| (i % 251) as u8).collect();

    for (len, recorded) in [
        (0, true),
        (1000, true),
        (MAX - 1, true),
        (MAX, false),
        (MAX + 1, false),
    ] {
        let input = &data[..len];
        let expected = if recorded { Some(len as u64) } else { None };

        let frame = super::encode_all(input, 3).unwrap();
        assert_eq!(super::decompressed_size(&frame), expected, "{}", len);
        assert_eq!(super::decode_all(&frame[..]).unwrap(), input);

        // A source that only ever hands out a few bytes at a time.
        let ops = std::iter::repeat(PartialOp::Limited(7));
        let frame =
            super::encode_all(PartialRead::new(input, ops), 3).unwrap();
        assert_eq!(super::decompressed_size(&frame), expected, "{}", len);
        assert_eq!(super::decode_all(&frame[..]).unwrap(), input);
    }
}

#[test]
fn test_compress_with_wrong_size() {
    let data = &include_bytes!("../../assets/example.txt")[..];

    // Claiming the wrong length has to fail rather than write a frame whose
    // header lies about its contents.
    assert!(super::compress_sized(data, 3, data.len() as u64 + 1).is_err());
    assert!(super::compress_sized(data, 3, data.len() as u64 - 1).is_err());
    assert!(super::compress_sized(&b""[..], 3, 100).is_err());
}

#[test]
fn test_compress_file() {
    let expected = &include_bytes!("../../assets/example.txt")[..];

    let frame = super::compress_file("assets/example.txt", 3).unwrap();

    assert_eq!(
        super::decompressed_size(&frame),
        Some(expected.len() as u64)
    );
    assert_eq!(super::decode_all(&frame[..]).unwrap(), expected);
}

#[test]
fn test_compress_from_missing_file() {
    assert!(super::compress_file("assets/does-not-exist", 3).is_err());
}

#[test]
fn test_compress_sized_into() {
    let data = &include_bytes!("../../assets/example.txt")[..];

    let mut frame = Vec::new();
    super::compress_sized_into(data, &mut frame, 3, data.len() as u64)
        .unwrap();

    // Same frame as the Vec-returning version, size and all.
    assert_eq!(super::decompressed_size(&frame), Some(data.len() as u64));
    assert_eq!(super::decode_all(&frame[..]).unwrap(), data);
    assert_eq!(
        frame,
        super::compress_sized(data, 3, data.len() as u64).unwrap()
    );
}

#[test]
fn test_copy_compress_with_wrong_size() {
    let data = &include_bytes!("../../assets/example.txt")[..];

    let mut frame = Vec::new();
    assert!(super::compress_sized_into(
        data,
        &mut frame,
        3,
        data.len() as u64 + 1
    )
    .is_err());
}

#[test]
fn test_compress_file_into() {
    let expected = &include_bytes!("../../assets/example.txt")[..];

    let mut frame = Vec::new();
    super::compress_file_into("assets/example.txt", &mut frame, 3).unwrap();

    assert_eq!(
        super::decompressed_size(&frame),
        Some(expected.len() as u64)
    );
    assert_eq!(super::decode_all(&frame[..]).unwrap(), expected);

    // Same frame as the Vec-returning version, which is built on this one.
    assert_eq!(
        frame,
        super::compress_file("assets/example.txt", 3).unwrap()
    );
}

#[test]
fn test_copy_compress_from_missing_file() {
    let mut frame = Vec::new();
    assert!(
        super::compress_file_into("assets/does-not-exist", &mut frame, 3)
            .is_err()
    );
}

#[test]
fn test_encoder_with_context_starts_a_new_frame() {
    use std::io::Write;

    // An encoder is given up before `finish()`...
    let mut cctx = zstd_safe::CCtx::create();
    Encoder::with_context(Vec::new(), &mut cctx)
        .write_all(b"first job")
        .unwrap();

    // ... and the next one on the same context does not inherit its input.
    let mut encoder = Encoder::with_context(Vec::new(), &mut cctx);
    encoder.write_all(b"second job").unwrap();
    let second = encoder.finish().unwrap();
    assert_eq!(decode_all(&second[..]).unwrap(), b"second job");
}

#[test]
fn test_decoder_with_context_starts_a_new_frame() {
    use std::io::Read;

    let first = encode_all(&b"first job"[..], 1).unwrap();
    let second = encode_all(&b"second job"[..], 1).unwrap();

    // A decoder is given up before all of its output has been read...
    let mut dctx = zstd_safe::DCtx::create();
    Decoder::with_context(&first[..], &mut dctx)
        .read_exact(&mut [0u8; 5])
        .unwrap();

    // ... and the next one on the same context does not inherit the rest.
    let mut output = Vec::new();
    Decoder::with_context(&second[..], &mut dctx)
        .read_to_end(&mut output)
        .unwrap();
    assert_eq!(output, b"second job");
}
