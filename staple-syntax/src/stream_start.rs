//! Where a token stream that was cut from a longer one starts.
//!
//! A token's span is a byte offset into the text of the file it was read from.
//! A stream that holds only a slice of that file, such as a macro argument sent
//! to another process, can't rebuild the file's text, so positions in it would
//! be counted from the wrong place. Recording where the slice starts lets the
//! parser count from there instead.
//!
//! The record is kept by stream, not by node: every node of a stream shares
//! its tokens, and code that gives a node new tokens makes a new stream, which
//! has no record and so can't inherit a stale one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use crate::SyntaxToken;

/// The byte offset of a stream's first token in the text it was cut from, and
/// the line and column there (both from 1, the column counted in characters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamStart {
    pub offset: usize,
    pub line: usize,
    pub column: usize,
}

impl StreamStart {
    /// The start of a whole file.
    pub const FILE: Self = Self {
        offset: 0,
        line: 1,
        column: 1,
    };
}

type Starts = HashMap<usize, (Weak<[SyntaxToken]>, StreamStart)>;

/// Records by stream address. A stream can be read on another thread than the
/// one that recorded it, so the table is shared.
static STARTS: Mutex<Option<Starts>> = Mutex::new(None);

fn key(stream: &Arc<[SyntaxToken]>) -> usize {
    Arc::as_ptr(stream).cast::<SyntaxToken>() as usize
}

/// Records where `stream` starts, for as long as it lives.
pub fn set_stream_start(stream: &Arc<[SyntaxToken]>, start: StreamStart) {
    let mut starts = STARTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let starts = starts.get_or_insert_with(HashMap::new);
    // Drop dead streams whenever the table doubles, so it stays proportional to
    // the live ones.
    if starts.len() >= 1024 && starts.len().is_power_of_two() {
        starts.retain(|_, (stream, _)| stream.strong_count() > 0);
    }
    starts.insert(key(stream), (Arc::downgrade(stream), start));
}

/// Where `stream` starts, when that was recorded.
pub fn stream_start(stream: &Arc<[SyntaxToken]>) -> Option<StreamStart> {
    let starts = STARTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (recorded, start) = starts.as_ref()?.get(&key(stream))?;
    // An address is reused once its stream is freed, so the record must still
    // name this stream.
    recorded
        .upgrade()
        .is_some_and(|live| Arc::ptr_eq(&live, stream))
        .then_some(*start)
}
