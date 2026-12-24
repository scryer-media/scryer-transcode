//! A reference core for the worker link: the pass composer Scryer follows,
//! and (for tests) an accepting side that drives a real worker.

pub mod avif;
pub mod caps;
pub mod chunk_store;
pub mod compose;
pub mod facts;
pub mod fixture;
pub mod mkv;
pub mod server;
pub mod standin;

#[cfg(test)]
mod defects;
