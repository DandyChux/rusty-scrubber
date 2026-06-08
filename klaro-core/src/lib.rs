#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod file_parser;
pub mod license;
pub mod ner;
pub mod pii_detector;
pub mod scrubber;
pub mod streaming;
