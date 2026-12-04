//! The NDJSON framing both ends of the socket use: one JSON value per line.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// The most bytes one frame (one line, before its newline) may hold.
///
/// Both ends read frames into memory whole, so a bound is what keeps a peer
/// from holding an unbounded amount of it. The bound has to stay above the
/// biggest honest frame: a message can carry pasted images inline, base64 in
/// JSON, and the client accepts a picture up to 40 MiB (the TUI's clipboard
/// cap), which is ~53 MiB once base64 puts four bytes on every three. Two of
/// those and the envelope still fit under 128 MiB; anything bigger is refused
/// by the reader, not absorbed by it.
pub const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;

/// Serialized JSON size, without allocating a frame. Stops at `limit`.
pub fn frame_size<T: Serialize>(value: &T, limit: usize) -> serde_json::Result<usize> {
    struct Counter {
        bytes: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes) {
                return Err(std::io::Error::other("frame exceeds the bound"));
            }
            self.bytes += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.bytes)
}

/// `value` as one line of JSON, with the newline that ends it, as bytes: the
/// same bytes as [`encode_line`]. Stops at `limit` bytes before the newline,
/// so a value past the bound is refused without being allocated whole.
pub fn encode_frame<T: Serialize>(value: &T, limit: usize) -> serde_json::Result<Vec<u8>> {
    struct Bounded {
        line: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.line.len()) {
                return Err(std::io::Error::other("frame exceeds the bound"));
            }
            self.line.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Bounded {
        line: Vec::with_capacity(128),
        limit,
    };
    serde_json::to_writer(&mut out, value)?;
    out.line.push(b'\n');
    // A line can wait in a connection's queue a while, and growing by
    // doubling leaves up to half of it unused. A short line keeps its slack:
    // giving back a few bytes would cost a copy per streamed delta.
    let slack = out.line.capacity() - out.line.len();
    if slack > 256 && slack > out.line.len() / 4 {
        out.line.shrink_to_fit();
    }
    Ok(out.line)
}

/// `value` as one line of JSON, with the newline that ends it.
pub fn encode_line<T: Serialize>(value: &T) -> serde_json::Result<String> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// One line read from the socket, without its newline, as a `T`.
pub fn decode_line<T: DeserializeOwned>(line: &str) -> serde_json::Result<T> {
    serde_json::from_str(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientRequest, ServerEvent};

    #[test]
    fn frame_size_counts_escaped_bytes_and_rejects_before_allocation() {
        let value = "a\n\"😀";
        let size = encode_line(&value).unwrap().len() - 1;
        assert_eq!(frame_size(&value, size).unwrap(), size);
        assert!(frame_size(&value, size - 1).is_err());
    }

    #[test]
    fn an_encoded_frame_is_the_line_and_stops_at_the_bound() {
        let value = ("a\n\"😀", 1, ClientRequest::GetVersion);
        let line = encode_line(&value).unwrap();
        let size = line.len() - 1;
        assert_eq!(encode_frame(&value, size).unwrap(), line.as_bytes());
        assert!(encode_frame(&value, size - 1).is_err());
    }

    #[test]
    fn a_line_is_one_json_value_and_a_newline() {
        let line = encode_line(&ClientRequest::GetVersion).unwrap();
        assert_eq!(line, "\"GetVersion\"\n");
        let back: ClientRequest = decode_line(line.trim_end_matches('\n')).unwrap();
        assert!(matches!(back, ClientRequest::GetVersion));
    }

    #[test]
    fn a_line_that_is_not_the_type_is_an_error() {
        assert!(decode_line::<ServerEvent>("{\"NoSuchEvent\":{}}").is_err());
        assert!(decode_line::<ServerEvent>("not json").is_err());
    }
}
