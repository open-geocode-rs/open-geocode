mod address_template;
#[doc(hidden)]
pub mod alloc;
pub mod api;
mod asks;
#[doc(hidden)]
pub mod batch;
#[doc(hidden)]
pub mod bench;
#[doc(hidden)]
pub mod builder;
#[doc(hidden)]
pub mod calibration;
#[doc(hidden)]
pub mod categories;
mod compat;
#[doc(hidden)]
pub mod container;
#[cfg(test)]
mod contract_tests;
#[doc(hidden)]
pub mod country;
pub mod error;
#[doc(hidden)]
pub mod extsort;
mod feature_properties;
#[doc(hidden)]
pub mod geo;
mod house;
mod http;
#[doc(hidden)]
pub mod licences;
#[doc(hidden)]
pub mod memory;
#[doc(hidden)]
pub mod pack;
#[doc(hidden)]
pub mod parse;
mod pinned;
#[doc(hidden)]
pub mod record;
#[doc(hidden)]
pub mod regions;
#[doc(hidden)]
pub mod resources;
#[doc(hidden)]
pub mod reverse;
#[doc(hidden)]
pub mod runtime;
#[doc(hidden)]
pub mod search;
mod stop;
#[cfg(test)]
mod test_support;
mod util;

#[doc(hidden)]
pub use self::http::{cors, limits};
pub use error::{Error, Result};
