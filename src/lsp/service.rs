//! The LSP service state: what the app holds per running server and open
//! document. Filled out in Slice 19 Task 4.

/// A request in flight: the server, its id there (for `$/cancelRequest`)
/// and its seq.
#[derive(Debug, Clone)]
pub struct Inflight {
    pub server: String,
    pub id: i64,
    pub seq: u64,
}
