pub(crate) mod bits;
mod bounded;
pub use bounded::decompress_snappy;
pub(crate) mod copy;
pub(crate) mod field_path;
pub(crate) mod msg;
pub(crate) mod reader;
/// Bitstream encoding utilities used by demo rewriting.
pub mod writer;
