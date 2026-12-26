use serde::de::StdError;

pub type Error = Box<dyn StdError + Send + Sync>;

pub mod key_file_cache;
pub mod redaction;
