//! Stream capability descriptors (`Look` and `Width`), delegated to
//! [`surco_core::look`] with Yunta's golden `Look` constructor.

pub use surco_core::look::{Look, Width};

/// Builds the [`Look`] for a golden [`Environment`](crate::golden::Environment).
#[cfg(any(test, feature = "golden"))]
pub fn of(environment: &crate::golden::Environment) -> Look {
    environment.look()
}
