use crate::stream::read::{Decoder, Encoder};
use std::io::Read;

#[test]
fn test_error_handling() {
    let invalid_input = b"Abcdefghabcdefgh";

    let mut decoder = Decoder::new(&invalid_input[..]).unwrap();
    let output = decoder.read_to_end(&mut Vec::new());

    assert!(output.is_err());
}

#[test]
fn test_cycle() {
    let input = b"Abcdefghabcdefgh";

    let mut encoder = Encoder::new(&input[..], 1).unwrap();
    let mut buffer = Vec::new();
    encoder.read_to_end(&mut buffer).unwrap();

    let mut decoder = Decoder::new(&buffer[..]).unwrap();
    let mut buffer = Vec::new();
    decoder.read_to_end(&mut buffer).unwrap();

    assert_eq!(input, &buffer[..]);
}

#[test]
fn test_encoder_flush() {
    use std::io::Write;

    let input = b"Abcdefghabcdefgh".repeat(20_000);
    let mut encoder = Encoder::with_buffer(&input[..], 1).unwrap();
    // Leave output buffered with more input still to read.
    let mut compressed = vec![0];
    encoder.read_exact(&mut compressed).unwrap();
    let consumed = input.len() - encoder.get_ref().len();
    assert!(consumed > 0 && consumed < input.len());

    let mut buf = vec![0; Encoder::<&[u8]>::recommended_output_size()];
    assert_eq!(encoder.flush(&mut buf[..1]).unwrap(), 1);
    compressed.push(buf[0]);
    assert_eq!(
        encoder.flush(&mut []).unwrap_err().kind(),
        std::io::ErrorKind::WriteZero
    );
    let n = encoder.flush(&mut buf).unwrap();
    assert!(n > 0);
    compressed.extend_from_slice(&buf[..n]);
    assert_eq!(encoder.flush(&mut buf).unwrap(), 0);
    assert_eq!(encoder.flush(&mut []).unwrap(), 0);

    let mut decoder = crate::stream::write::Decoder::new(Vec::new()).unwrap();
    decoder.write_all(&compressed).unwrap();
    decoder.flush().unwrap();
    assert_eq!(decoder.into_inner(), &input[..consumed]);

    encoder.read_to_end(&mut compressed).unwrap();
    assert_eq!(
        zstd_safe::find_frame_compressed_size(&compressed).unwrap(),
        compressed.len()
    );
    assert_eq!(crate::decode_all(&compressed[..]).unwrap(), input);
}

#[test]
fn test_encoder_flush_after_input_eof() {
    let input = b"Abcdefghabcdefgh";
    check_flush_after_input_eof(Encoder::new(&input[..], 1).unwrap(), input);
}

#[cfg(feature = "zstdmt")]
#[test]
fn test_encoder_flush_after_input_eof_with_workers() {
    let input = b"Abcdefghabcdefgh";
    let mut encoder = Encoder::new(&input[..], 1).unwrap();
    encoder.multithread(2).unwrap();
    check_flush_after_input_eof(encoder, input);
}

fn check_flush_after_input_eof<R: std::io::BufRead>(
    mut encoder: Encoder<'_, R>,
    input: &[u8],
) {
    // The source ends before this read has any output: the frame is then
    // being ended, with most of it still to write.
    let mut compressed = vec![0];
    encoder.read_exact(&mut compressed).unwrap();

    // Flush in two parts, to stop in the middle of the end of the frame.
    let mut buf = [0; 64];
    assert_eq!(encoder.flush(&mut buf[..1]).unwrap(), 1);
    compressed.push(buf[0]);
    let n = encoder.flush(&mut buf).unwrap();
    assert!(n > 0);
    compressed.extend_from_slice(&buf[..n]);
    assert_eq!(encoder.flush(&mut buf).unwrap(), 0);

    // The flush wrote the end of the frame: no second frame follows.
    assert_eq!(encoder.read(&mut buf).unwrap(), 0);
    assert_eq!(
        zstd_safe::find_frame_compressed_size(&compressed).unwrap(),
        compressed.len()
    );
    assert_eq!(crate::decode_all(&compressed[..]).unwrap(), input);
}

#[cfg(feature = "zstdmt")]
#[test]
fn test_encoder_flush_with_workers() {
    use std::io::Write;

    // The source never ends: how much the first read takes from it depends on
    // the workers, but it cannot reach the end of the frame.
    let source = std::io::repeat(7).take(u64::MAX);
    let mut encoder = Encoder::new(source, 1).unwrap();
    encoder.multithread(2).unwrap();
    let mut compressed = vec![0];
    encoder.read_exact(&mut compressed).unwrap();
    let source = encoder.get_ref();
    let unread = source.get_ref().limit() + source.buffer().len() as u64;
    let consumed = (u64::MAX - unread) as usize;

    let mut buf = [0; 7];
    loop {
        let n = encoder.flush(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        compressed.extend_from_slice(&buf[..n]);
    }

    let mut decoder = crate::stream::write::Decoder::new(Vec::new()).unwrap();
    decoder.write_all(&compressed).unwrap();
    decoder.flush().unwrap();
    assert!(decoder.into_inner() == vec![7; consumed]);
}

#[test]
fn test_read_to_end_over_several_blocks() {
    // The `NoOp` test in `zio::reader` covers the buffer bookkeeping on its
    // own. This puts real block boundaries under it, which is what the
    // chunked initialization actually has to interleave with.
    let block = zstd_safe::BLOCKSIZE_MAX as usize;
    let input: Vec<u8> =
        (0..block * 2 + 1234).map(|i| (i % 251) as u8).collect();
    let compressed = crate::bulk::compress(&input, 1).unwrap();

    // Vary what the destination already holds, and how much room it has: the
    // implementation treats "no spare capacity" and "some spare capacity"
    // differently, and has to append rather than overwrite either way.
    for spare in [0, 1, block, input.len() + 1] {
        let mut output = Vec::with_capacity(6 + spare);
        output.extend_from_slice(b"prefix");

        let mut decoder = Decoder::new(&compressed[..]).unwrap();
        let read = decoder.read_to_end(&mut output).unwrap();

        assert_eq!(read, input.len(), "spare {}", spare);
        assert_eq!(&output[..6], b"prefix", "spare {}", spare);
        assert_eq!(&output[6..], &input[..], "spare {}", spare);

        // Reading again after the end appends nothing.
        assert_eq!(decoder.read_to_end(&mut output).unwrap(), 0);
        assert_eq!(output.len(), 6 + input.len());
    }
}

#[test]
fn test_read_to_end_leaves_no_padding_on_error() {
    // A frame that stops early: whatever was decoded stays, but none of the
    // space the implementation initialized may show up as data.
    let input = vec![7u8; 100_000];
    let compressed = crate::bulk::compress(&input, 1).unwrap();
    let truncated = &compressed[..compressed.len() / 2];

    // Spare capacity matters: with none, the implementation probes with a
    // stack buffer and never initializes anything. It is the resize path that
    // could leave zeros behind.
    let mut output = Vec::with_capacity(6 + input.len());
    output.extend_from_slice(b"prefix");
    let mut decoder = Decoder::new(truncated).unwrap();

    assert!(decoder.read_to_end(&mut output).is_err());
    assert_eq!(&output[..6], b"prefix");
    assert!(
        input.starts_with(&output[6..]),
        "padding leaked into the output"
    );
}

/// The first read starts the frame before it asks the source for anything:
/// with or without worker threads, a source that ends there is then reported
/// as shorter than the pledged size.
#[cfg(feature = "zstdmt")]
#[test]
fn test_pledged_size_checked_on_an_empty_source() {
    for workers in [0, 2] {
        for size in [1000, 1_000_000] {
            let mut encoder = Encoder::new(&[][..], 3).unwrap();
            encoder.multithread(workers).unwrap();
            encoder.set_pledged_src_size(Some(size)).unwrap();
            encoder.read_to_end(&mut Vec::new()).unwrap_err();
        }
    }
}
