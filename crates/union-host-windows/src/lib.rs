//! Portable Media Foundation producer contract and typed writer adapter.
#![forbid(unsafe_code)]

pub mod codec;
pub mod consent;
pub mod elevated;
pub mod stream;
#[cfg(test)]
mod stream_tests;
pub mod writer;
