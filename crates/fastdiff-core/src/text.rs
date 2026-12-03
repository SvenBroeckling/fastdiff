//! Loaded text file: decoded UTF-8 text plus a line index.

use std::io;
use std::ops::Range;
use std::path::Path;

use encoding_rs::{Encoding, UTF_8};

/// Line ending style detected in a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Eol {
    /// `\n`
    #[default]
    Lf,
    /// `\r\n`
    CrLf,
    /// `\r` alone
    Cr,
    /// Several kinds of line endings.
    Mixed,
    /// File has at most one line and no line terminator.
    None,
}

/// Terminator of a single line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LineEnd {
    /// No terminator (only possible for the last line).
    None = 0,
    /// `\n`
    Lf = 1,
    /// `\r\n`
    CrLf = 2,
    /// `\r` alone
    Cr = 3,
}

impl LineEnd {
    /// Length of the terminator in bytes.
    pub fn len(self) -> usize {
        match self {
            LineEnd::None => 0,
            LineEnd::Lf | LineEnd::Cr => 1,
            LineEnd::CrLf => 2,
        }
    }

    /// True for [`LineEnd::None`].
    pub fn is_empty(self) -> bool {
        self == LineEnd::None
    }
}

/// Number of leading bytes inspected for NUL bytes when sniffing binary content.
const BINARY_SNIFF_LEN: usize = 8000;
/// Number of leading bytes fed to the encoding detector.
const DETECT_LEN: usize = 1 << 20;

/// Line start offsets. `u32` offsets halve the index size; texts over 4 GiB fall back to `u64`.
#[derive(Clone, Debug)]
enum LineStarts {
    Small(Vec<u32>),
    Large(Vec<u64>),
}

impl LineStarts {
    /// Number of stored offsets (line count + 1 sentinel).
    fn len(&self) -> usize {
        match self {
            LineStarts::Small(v) => v.len(),
            LineStarts::Large(v) => v.len(),
        }
    }

    #[inline]
    fn get(&self, i: usize) -> usize {
        match self {
            LineStarts::Small(v) => v[i] as usize,
            LineStarts::Large(v) => v[i] as usize,
        }
    }
}

/// An immutable, decoded text file with a line index.
///
/// Binary files are detected (NUL byte in the first 8000 bytes) and are not decoded:
/// `is_binary()` is true and the file has zero lines.
///
/// The decoded text is stored once; lines are addressed through an offset index, so a
/// line costs 4 bytes of index memory (8 for texts over 4 GiB).
#[derive(Clone, Debug)]
pub struct TextFile {
    text: String,
    /// `line_count + 1` entries: the start of every line plus a sentinel equal to
    /// `text.len()`. Line `i` (with its terminator) is `starts[i]..starts[i + 1]`.
    starts: LineStarts,
    byte_len: u64,
    encoding: &'static Encoding,
    has_bom: bool,
    binary: bool,
    eol: Eol,
    decode_errors: bool,
    max_line_len: usize,
    /// xxh3-128 of the raw bytes; only computed for binary files.
    binary_hash: Option<u128>,
}

impl TextFile {
    /// Decode raw bytes: BOM sniffing → UTF-8 validation → chardetng → encoding_rs.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        let byte_len = bytes.len() as u64;

        let (text, encoding, has_bom, decode_errors) = match Encoding::for_bom(&bytes) {
            Some((enc, bom_len)) if enc == UTF_8 => {
                let (text, errors) = decode_utf8(bytes, bom_len);
                (text, UTF_8, true, errors)
            }
            Some((enc, bom_len)) => {
                // UTF-16 with BOM: NUL bytes are expected, never binary.
                let (cow, errors) = enc.decode_without_bom_handling(&bytes[bom_len..]);
                (cow.into_owned(), enc, true, errors)
            }
            None => {
                if has_nul_prefix(&bytes) {
                    return Self {
                        text: String::new(),
                        starts: LineStarts::Small(vec![0]),
                        byte_len,
                        encoding: UTF_8,
                        has_bom: false,
                        binary: true,
                        eol: Eol::None,
                        decode_errors: false,
                        max_line_len: 0,
                        binary_hash: Some(xxhash_rust::xxh3::xxh3_128(&bytes)),
                    };
                }
                if simdutf8::basic::from_utf8(&bytes).is_ok() {
                    // SAFETY: `bytes` was just validated as UTF-8 by simdutf8. Skipping the
                    // second validation in `String::from_utf8` matters for large files.
                    let text = unsafe { String::from_utf8_unchecked(bytes) };
                    (text, UTF_8, false, false)
                } else {
                    let mut det =
                        chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
                    // The first MiB is plenty to tell legacy encodings apart and bounds the
                    // detector's cost on huge files.
                    det.feed(&bytes[..bytes.len().min(DETECT_LEN)], true);
                    // UTF-8 was already ruled out above.
                    let enc = det.guess(None, chardetng::Utf8Detection::Deny);
                    let (cow, errors) = enc.decode_without_bom_handling(&bytes);
                    (cow.into_owned(), enc, false, errors)
                }
            }
        };
        let index = build_index(text.as_bytes());
        Self {
            text,
            starts: index.starts,
            byte_len,
            encoding,
            has_bom,
            binary: false,
            eol: index.eol,
            decode_errors,
            max_line_len: index.max_line_len,
            binary_hash: None,
        }
    }

    /// Read and decode a file from disk.
    pub fn load(path: &Path) -> io::Result<Self> {
        Ok(Self::from_bytes(std::fs::read(path)?))
    }

    /// An empty (zero-line) text.
    pub fn empty() -> Self {
        Self::from_bytes(Vec::new())
    }

    /// Build a text file directly from an already decoded string (UTF-8, no BOM).
    pub fn from_string(text: String) -> Self {
        let byte_len = text.len() as u64;
        let index = build_index(text.as_bytes());
        Self {
            text,
            starts: index.starts,
            byte_len,
            encoding: UTF_8,
            has_bom: false,
            binary: false,
            eol: index.eol,
            decode_errors: false,
            max_line_len: index.max_line_len,
            binary_hash: None,
        }
    }

    /// The file was detected as binary (and has no lines).
    pub fn is_binary(&self) -> bool {
        self.binary
    }
    /// Size of the original raw bytes.
    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }
    /// xxh3-128 hash of the raw bytes, for binary files only (text files: None).
    pub fn binary_hash(&self) -> Option<u128> {
        self.binary_hash
    }
    /// Name of the detected encoding, e.g. "UTF-8", "windows-1252", "UTF-16LE".
    pub fn encoding_name(&self) -> &'static str {
        self.encoding.name()
    }
    /// The detected encoding (for re-encoding on save).
    pub fn encoding(&self) -> &'static Encoding {
        self.encoding
    }
    /// The file started with a byte order mark.
    pub fn has_bom(&self) -> bool {
        self.has_bom
    }
    /// Line ending style of the file.
    pub fn eol(&self) -> Eol {
        self.eol
    }
    /// True if the last line is terminated by an EOL.
    pub fn ends_with_newline(&self) -> bool {
        matches!(self.text.as_bytes().last(), Some(b'\n' | b'\r'))
    }
    /// True if decoding replaced invalid sequences.
    pub fn had_decode_errors(&self) -> bool {
        self.decode_errors
    }

    /// The whole decoded text.
    pub fn text(&self) -> &str {
        &self.text
    }
    /// Number of lines. `"a\n"` has one line, an empty file none.
    pub fn line_count(&self) -> u32 {
        (self.starts.len() - 1) as u32
    }
    /// Line text without its EOL. Panics if out of range.
    pub fn line(&self, idx: u32) -> &str {
        &self.text[self.line_range(idx)]
    }
    /// Byte range of the line in `text()`, EOL excluded.
    pub fn line_range(&self, idx: u32) -> Range<usize> {
        let i = idx as usize;
        assert!(i < self.starts.len() - 1, "line {idx} out of range");
        let start = self.starts.get(i);
        let end = self.starts.get(i + 1);
        start..end - line_end_at(self.text.as_bytes(), start, end).len()
    }
    /// Terminator of line `idx`. Panics if out of range.
    pub fn line_end(&self, idx: u32) -> LineEnd {
        let i = idx as usize;
        assert!(i < self.starts.len() - 1, "line {idx} out of range");
        line_end_at(
            self.text.as_bytes(),
            self.starts.get(i),
            self.starts.get(i + 1),
        )
    }
    /// Length in bytes of the longest line (used to cap highlighting).
    pub fn max_line_len(&self) -> usize {
        self.max_line_len
    }
    /// Lines `range` joined with '\n' (for copy to clipboard).
    pub fn lines_text(&self, range: Range<u32>) -> String {
        let end = range.end.min(self.line_count());
        let mut out = String::new();
        for (n, i) in (range.start..end).enumerate() {
            if n > 0 {
                out.push('\n');
            }
            out.push_str(self.line(i));
        }
        out
    }
}

impl Default for TextFile {
    fn default() -> Self {
        Self::empty()
    }
}

/// True if `bytes` would be treated as binary by [`TextFile::from_bytes`]: a NUL byte in the
/// first 8000 bytes and no byte order mark.
pub fn is_binary_bytes(bytes: &[u8]) -> bool {
    Encoding::for_bom(bytes).is_none() && has_nul_prefix(bytes)
}

fn has_nul_prefix(bytes: &[u8]) -> bool {
    memchr::memchr(0, &bytes[..bytes.len().min(BINARY_SNIFF_LEN)]).is_some()
}

/// Decode UTF-8 after skipping `skip` BOM bytes, replacing invalid sequences.
fn decode_utf8(mut bytes: Vec<u8>, skip: usize) -> (String, bool) {
    bytes.drain(..skip);
    match String::from_utf8(bytes) {
        Ok(s) => (s, false),
        Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
    }
}

/// Terminator of the line spanning `start..end` (terminator included) in `text`.
#[inline]
fn line_end_at(text: &[u8], start: usize, end: usize) -> LineEnd {
    if end == start {
        return LineEnd::None;
    }
    match text[end - 1] {
        b'\n' if end - start >= 2 && text[end - 2] == b'\r' => LineEnd::CrLf,
        b'\n' => LineEnd::Lf,
        b'\r' => LineEnd::Cr,
        _ => LineEnd::None,
    }
}

struct LineIndex {
    starts: LineStarts,
    eol: Eol,
    max_line_len: usize,
}

fn build_index(text: &[u8]) -> LineIndex {
    // Rough estimate (avg. 40 bytes/line) to avoid repeated growth on big files.
    let estimate = text.len() / 40 + 2;
    let mut starts: Vec<usize> = Vec::new();
    let mut small: Vec<u32> = Vec::new();
    let large = text.len() > u32::MAX as usize;
    if large {
        starts.reserve(estimate);
    } else {
        small.reserve(estimate);
    }
    let mut push = |pos: usize| {
        if large {
            starts.push(pos);
        } else {
            small.push(pos as u32);
        }
    };

    let mut seen = [false; 3]; // Lf, CrLf, Cr
    let mut max_line_len = 0;
    let mut line_start = 0;
    let mut pos = 0;
    if !text.is_empty() {
        push(0);
    }
    while let Some(off) = memchr::memchr2(b'\n', b'\r', &text[pos..]) {
        let at = pos + off;
        max_line_len = max_line_len.max(at - line_start);
        let next = if text[at] == b'\r' {
            if text.get(at + 1) == Some(&b'\n') {
                seen[1] = true;
                at + 2
            } else {
                seen[2] = true;
                at + 1
            }
        } else {
            seen[0] = true;
            at + 1
        };
        if next < text.len() {
            push(next);
        }
        line_start = next;
        pos = next;
    }
    max_line_len = max_line_len.max(text.len() - line_start);
    push(text.len());

    let eol = match seen {
        [false, false, false] => Eol::None,
        [true, false, false] => Eol::Lf,
        [false, true, false] => Eol::CrLf,
        [false, false, true] => Eol::Cr,
        _ => Eol::Mixed,
    };
    let starts = if large {
        LineStarts::Large(starts.into_iter().map(|s| s as u64).collect())
    } else {
        small.shrink_to_fit();
        LineStarts::Small(small)
    };
    LineIndex {
        starts,
        eol,
        max_line_len,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(t: &TextFile) -> Vec<&str> {
        (0..t.line_count()).map(|i| t.line(i)).collect()
    }

    #[test]
    fn empty_file() {
        let t = TextFile::empty();
        assert_eq!(t.line_count(), 0);
        assert!(!t.is_binary());
        assert!(!t.ends_with_newline());
        assert_eq!(t.eol(), Eol::None);
        assert_eq!(t.lines_text(0..5), "");
    }

    #[test]
    fn single_line_with_newline() {
        let t = TextFile::from_bytes(b"a\n".to_vec());
        assert_eq!(t.line_count(), 1);
        assert_eq!(t.line(0), "a");
        assert!(t.ends_with_newline());
        assert_eq!(t.eol(), Eol::Lf);
        assert_eq!(t.line_end(0), LineEnd::Lf);
    }

    #[test]
    fn only_newline() {
        let t = TextFile::from_bytes(b"\n".to_vec());
        assert_eq!(lines(&t), vec![""]);
        assert!(t.ends_with_newline());
    }

    #[test]
    fn no_trailing_newline() {
        let t = TextFile::from_bytes(b"a\nbc".to_vec());
        assert_eq!(lines(&t), vec!["a", "bc"]);
        assert!(!t.ends_with_newline());
        assert_eq!(t.line_end(1), LineEnd::None);
        assert_eq!(t.max_line_len(), 2);
        let t = TextFile::from_bytes(b"abc".to_vec());
        assert_eq!(t.eol(), Eol::None);
        assert_eq!(lines(&t), vec!["abc"]);
    }

    #[test]
    fn crlf_and_cr() {
        let t = TextFile::from_bytes(b"a\r\nb\r\n\r\n".to_vec());
        assert_eq!(lines(&t), vec!["a", "b", ""]);
        assert_eq!(t.eol(), Eol::CrLf);
        assert_eq!(t.line_range(1), 3..4);
        let t = TextFile::from_bytes(b"a\rb\r".to_vec());
        assert_eq!(lines(&t), vec!["a", "b"]);
        assert_eq!(t.eol(), Eol::Cr);
        let t = TextFile::from_bytes(b"a\r\nb\nc\rd".to_vec());
        assert_eq!(lines(&t), vec!["a", "b", "c", "d"]);
        assert_eq!(t.eol(), Eol::Mixed);
        assert_eq!(t.line_end(0), LineEnd::CrLf);
        assert_eq!(t.line_end(1), LineEnd::Lf);
        assert_eq!(t.line_end(2), LineEnd::Cr);
        assert_eq!(t.lines_text(1..4), "b\nc\nd");
    }

    #[test]
    fn utf8_with_bom() {
        let t = TextFile::from_bytes(b"\xEF\xBB\xBFh\xC3\xA4\n".to_vec());
        assert!(t.has_bom());
        assert_eq!(t.encoding_name(), "UTF-8");
        assert_eq!(t.line(0), "hä");
        assert_eq!(t.byte_len(), 7);
    }

    #[test]
    fn utf16_le_and_be() {
        let mut le = vec![0xFF, 0xFE];
        for u in "hä\r\nx".encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        let t = TextFile::from_bytes(le);
        assert!(!t.is_binary());
        assert_eq!(t.encoding_name(), "UTF-16LE");
        assert_eq!(lines(&t), vec!["hä", "x"]);
        assert_eq!(t.eol(), Eol::CrLf);

        let mut be = vec![0xFE, 0xFF];
        for u in "a\nb".encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        let t = TextFile::from_bytes(be);
        assert_eq!(t.encoding_name(), "UTF-16BE");
        assert_eq!(lines(&t), vec!["a", "b"]);
    }

    #[test]
    fn windows_1252() {
        // "Grüße, café – naïve" in windows-1252
        let bytes = b"Gr\xFC\xDFe, caf\xE9 \x96 na\xEFve\nZweite Zeile f\xFCr \xC4rger\n".to_vec();
        let t = TextFile::from_bytes(bytes);
        assert!(!t.is_binary());
        assert_eq!(t.encoding_name(), "windows-1252");
        assert_eq!(t.line(0), "Grüße, café – naïve");
        assert!(!t.had_decode_errors());
    }

    #[test]
    fn binary_detection() {
        let t = TextFile::from_bytes(b"abc\0def\n".to_vec());
        assert!(t.is_binary());
        assert_eq!(t.line_count(), 0);
        assert_eq!(t.byte_len(), 8);
        // NUL beyond the sniff window is not binary.
        let mut big = vec![b'a'; BINARY_SNIFF_LEN];
        big.push(0);
        assert!(!TextFile::from_bytes(big).is_binary());
    }

    #[test]
    fn invalid_utf8_with_bom_is_lossy() {
        let t = TextFile::from_bytes(b"\xEF\xBB\xBFa\xFFb".to_vec());
        assert!(t.had_decode_errors());
        assert_eq!(t.line(0), "a\u{FFFD}b");
    }

    #[test]
    #[should_panic]
    fn line_out_of_range_panics() {
        TextFile::from_bytes(b"a\n".to_vec()).line(1);
    }
}
