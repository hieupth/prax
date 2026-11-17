//! prax — the facade: one namespace for the whole harness.
//!
//! The workspace ships its functionality as two focused crates; this crate
//! re-exports both so consumers write one path prefix:
//!
//! - [`prax::core`] — the Host: boots vetted plugins in order, proves their
//!   services are live, tears everything down deterministically
//!   (crate [`prax-core`])
//! - [`prax::contract`] — the shared vocabulary: data types, error kinds,
//!   and the 22 typed service names (crate [`prax-contract`])
//!
//! ```
//! use prax::core::host::Host;
//! use prax::contract::service::KNOWN_SERVICES;
//!
//! assert_eq!(KNOWN_SERVICES.len(), 22, "the catalogue is closed");
//! let _ = std::marker::PhantomData::<Host>;
//! ```
//!
//! [`prax-core`]: https://docs.rs/prax-core
//! [`prax-contract`]: https://docs.rs/prax-contract

pub use prax_contract as contract;
pub use prax_core as core;
