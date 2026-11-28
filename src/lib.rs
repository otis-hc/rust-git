#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod archive;
pub mod blame;
pub mod client;
mod crypto;
pub mod delta;
pub mod diff;
mod error;
pub mod gc;
pub mod merge;
pub mod object;
mod oid;
pub mod pack;
pub mod pkt_line;
pub mod refs;
pub mod server;
pub mod signed;
pub mod store;
pub mod walk;

pub use error::{Error, Result};
pub use oid::{ObjectFormat, Oid};

/// Bounds on what a pack may make this crate hold in memory. Every received pack is checked
/// against them before and while it is decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Most objects in one pack, and in one pack sent.
    pub objects: usize,
    /// Largest object, or delta, in bytes.
    pub object_size: usize,
    /// Most bytes all of one pack's objects may inflate to.
    pub expanded_size: usize,
    /// Longest delta chain within one pack.
    pub delta_depth: u8,
}

impl Default for Limits {
    /// Ten million objects, 512 MiB per object and 2 GiB per pack, and git's own
    /// `pack.depth` of 50.
    fn default() -> Self {
        Self {
            objects: 10_000_000,
            object_size: 512 << 20,
            expanded_size: 2 << 30,
            delta_depth: 50,
        }
    }
}
