pub mod ass;
pub mod merge;
pub mod srt;
pub mod webvtt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub lines: Vec<String>,
}
