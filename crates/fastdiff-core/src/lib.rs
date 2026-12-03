//! Text model and diff engine. GUI-agnostic.
//!
//! Line numbers are 0-based `u32` everywhere. Byte ranges inside a line are relative to the
//! start of the line text (EOL excluded).

pub mod align;
pub mod diff;
pub mod diff3;
pub mod inline;
pub mod options;
pub mod text;

pub use align::{AlignedRow, Alignment, RowKind};
pub use diff::{Chunk, ChunkKind, DiffStats, FileDiff, bytes_equal_under_options, diff_texts};
pub use diff3::{Chunk3, Chunk3Kind, Diff3, diff3_texts};
pub use inline::{InlineDiff, inline_diff};
pub use options::{DiffOptions, WhitespaceMode};
pub use text::{Eol, LineEnd, TextFile, is_binary_bytes};
