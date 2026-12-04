//! Catalog of compiled service double extensions.

use std::sync::Arc;

use hubdouble_ext::ExtensionFactory;

/// Returns every extension compiled into this build via Cargo features.
#[must_use]
pub fn catalog() -> Vec<Arc<dyn ExtensionFactory>> {
    vec![
        #[cfg(feature = "aikido")]
        hubdouble_ext_aikido::factory(),
    ]
}
