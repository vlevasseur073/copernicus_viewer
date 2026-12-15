use std::path::Path;

use anyhow::{Result, bail};

use super::Product;
use crate::zarr::{open_store, resolve_zarr_product_path};

#[cfg(not(feature = "safe"))]
const SAFE_DISABLED_MSG: &str =
    "Sentinel-3 SAFE support was disabled at compile time (rebuild with --features safe)";

#[cfg(not(feature = "safe"))]
fn looks_like_safe_dir(path: &Path) -> bool {
    path.is_dir()
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".SEN3"))
        && path.join("xfdumanifest.xml").is_file()
}

#[cfg(not(feature = "cog"))]
const COG_DISABLED_MSG: &str =
    "COG/GeoTIFF tree product support was disabled at compile time (rebuild with --features cog)";

#[cfg(not(feature = "cog"))]
fn looks_like_cog_dir(path: &Path) -> bool {
    path.is_dir() && path.join("attrs.json").is_file() && !path.join(".zgroup").exists()
}

/// Open an EOPF Zarr product, a Sentinel-3 SAFE directory, or a COG-tree directory.
pub fn open_product(input: &str) -> Result<Product> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("product path cannot be empty");
    }

    if trimmed.starts_with("s3://") {
        return open_store(trimmed).map(Product::Zarr);
    }

    let path = Path::new(trimmed);

    #[cfg(feature = "safe")]
    {
        use crate::safe::{SafeStore, is_safe_product_dir};

        if is_safe_product_dir(path) {
            return SafeStore::open(path).map(Product::Safe);
        }

        let resolved = resolve_zarr_product_path(path);
        if is_safe_product_dir(&resolved) {
            return SafeStore::open(&resolved).map(Product::Safe);
        }
    }

    #[cfg(not(feature = "safe"))]
    {
        if looks_like_safe_dir(path) {
            bail!(SAFE_DISABLED_MSG);
        }
        let resolved = resolve_zarr_product_path(path);
        if looks_like_safe_dir(&resolved) {
            bail!(SAFE_DISABLED_MSG);
        }
    }

    #[cfg(feature = "cog")]
    {
        use crate::cog::{CogStore, is_cog_product_dir};

        if is_cog_product_dir(path) {
            return CogStore::open(path).map(Product::Cog);
        }
    }

    #[cfg(not(feature = "cog"))]
    {
        if looks_like_cog_dir(path) {
            bail!(COG_DISABLED_MSG);
        }
    }

    open_store(trimmed).map(Product::Zarr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "cog")]
    #[test]
    fn dispatches_cog_tree_product() {
        use crate::cog::fixture::{self, build_cog_tree_product, fixture_array_paths};
        use crate::zarr::ZarrNodeKind;
        use serde_json::Value;

        let dir = tempfile::tempdir().unwrap();
        let path = build_cog_tree_product(dir.path());
        let product = open_product(path.to_str().unwrap()).expect("open cog tree");
        assert!(matches!(product, Product::Cog(_)));

        let root = &product.tree().root;
        let arrays: Vec<String> = root
            .collect_paths()
            .into_iter()
            .filter(|p| root.find_by_path(p).is_some_and(|n| n.is_array()))
            .collect();
        assert_eq!(
            arrays,
            fixture_array_paths(),
            "non-TIFF files must be ignored"
        );

        let ZarrNodeKind::Array {
            shape,
            chunks,
            attributes,
            fill_value,
            ..
        } = &root
            .find_by_path("/measurements/land_surface_temperature")
            .unwrap()
            .kind
        else {
            panic!("lst is an array");
        };
        assert_eq!(shape, &vec![36, 40]);
        assert_eq!(chunks, &vec![16, 16]);
        assert_eq!(attributes["scale_factor"], Value::from(fixture::LST_SCALE));
        assert_eq!(attributes["add_offset"], Value::from(fixture::LST_OFFSET));
        assert_eq!(attributes["compression"], Value::from("zstd"));
        // GeoKeys win over the (wrong) attrs.json crs_code.
        assert_eq!(attributes["crs"], Value::from("EPSG:32733"));
        assert_eq!(fill_value, &Some(Value::from(65535.0)));

        let scale_of = |path: &str| {
            let ZarrNodeKind::Array { attributes, .. } = &root.find_by_path(path).unwrap().kind
            else {
                panic!("{path} is an array");
            };
            attributes.get("scale_factor").cloned()
        };
        // TIFF scale (0.005) wins over attrs.json quantization (0.0001).
        assert_eq!(
            scale_of("/measurements/aerosol_optical_depth_550nm"),
            Some(Value::from(0.005))
        );
        // No GDAL scale in the TIFF: attrs.json quantization fallback.
        assert_eq!(
            scale_of("/measurements/total_water_vapour_content"),
            Some(Value::from(0.0005))
        );
        assert_eq!(scale_of("/quality/day_cloud_mask"), None);

        // Window across tile boundaries and the partial bottom-right tile.
        let window = product
            .read_array_subset_f64("/measurements/land_surface_temperature", &[14..36, 30..40])
            .expect("read across tiles");
        assert_eq!(window.shape(), &[22, 10]);
        assert_eq!(window[[0, 0]], f64::from(fixture::value_u16(14, 30)));
        assert_eq!(window[[21, 9]], f64::from(fixture::NODATA_U16));

        let cog = product.as_cog().unwrap();
        let geo = cog
            .georef_for("/measurements/land_surface_temperature", &(0..1), &(0..2))
            .unwrap();
        assert_eq!(geo.crs.as_deref(), Some("EPSG:32733"));
        assert_eq!(geo.x, vec![fixture::X0 + 30.0, fixture::X0 + 90.0]);
        assert_eq!(geo.y, vec![fixture::Y0 - 30.0]);

        let composite = format!("/quality/composite/{}/CLD", fixture::COMPOSITE_DIR);
        let geo = cog.georef_for(&composite, &(0..1), &(0..1)).unwrap();
        assert_eq!(geo.x, vec![fixture::X0 + 60.0]);
    }

    #[test]
    fn dispatches_sample_zarr() {
        let path = Path::new("sample_data/S03OLCEFR_sample.zarr");
        if !path.exists() {
            return;
        }
        let product = open_product(path.to_str().unwrap()).expect("open");
        assert!(matches!(product, Product::Zarr(_)));
    }

    #[cfg(feature = "safe")]
    #[test]
    fn dispatches_sl_lst_safe_when_present() {
        let path = Path::new(
            "/home/vincent/Data/SLSTR/S3A_SL_2_LST____20260622T102053_20260622T102353_20260622T123949_0179_141_008_2160_PS1_O_NR_005.SEN3",
        );
        if !path.exists() {
            return;
        }
        let product = open_product(path.to_str().unwrap()).expect("open safe");
        assert!(matches!(product, Product::Safe(_)));
        let lst = product
            .tree()
            .root
            .find_by_path("/measurements/lst")
            .expect("lst path");
        assert!(lst.is_array());
    }
}
