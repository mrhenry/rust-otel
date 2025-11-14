#![cfg_attr(
    docsrs,
    // Allows displaying cfgs/feature flags in the documentation.
    feature(doc_cfg),
    // Allows adding traits to RustDoc's list of "notable traits"
    feature(doc_notable_trait),


)]
// Fail the docs build if any intra-docs links are broken
#![deny(rustdoc::broken_intra_doc_links)]

pub mod auto;

// Reexport for convenience;
pub use opentelemetry;
pub use opentelemetry_sdk;
pub use tracing_opentelemetry;

pub mod integrations {
	#[cfg(feature = "http")]
	pub mod http;

	#[cfg(feature = "tower")]
	pub mod tower;

	#[cfg(feature = "reqwest")]
	pub mod reqwest;
}
