mod address_template;
#[doc(hidden)]
pub mod alloc;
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
pub mod response;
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

pub(crate) use self::address_template::lines as address_lines;
#[doc(hidden)]
pub use self::bench::geocode as geocode_bench;
#[doc(hidden)]
pub use self::builder::addresses::openaddresses;
#[doc(hidden)]
pub use self::http::{cors, limits};
pub(crate) use self::pack::tiger;
#[doc(hidden)]
pub use self::pack::{
    context, context_postings, enclosing, ids, record_store as records, spatial_index, text_index,
};
pub use self::response as api;
#[doc(hidden)]
pub use self::search::{confidence, rank, structured};
#[doc(hidden)]
pub use self::util::geo;
pub(crate) use self::util::iso;
pub use error::{Error, Result};
