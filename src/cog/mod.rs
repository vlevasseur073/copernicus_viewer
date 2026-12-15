//! Directory-tree products made of GeoTIFF / Cloud-Optimized GeoTIFF files.
//!
//! A product is a local directory holding a root `attrs.json` (product metadata) and
//! single-band GeoTIFFs in sub-directories (e.g. L1C / L2A tiles). Sub-directories map
//! to groups and each `.tif` maps to a 2-D array named after its file stem.

#[cfg(test)]
pub(crate) mod fixture;
mod io;
mod store;

pub use io::GeoTransform;
pub use store::{ATTRS_FILE, CogSource, CogStore, CogWindowGeoref, is_cog_product_dir};
