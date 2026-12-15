use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ndarray::ArrayD;
use serde_json::{Map, Value};

use super::io::{GeoTransform, TiffMeta, probe_tiff, read_window_f64};
use crate::zarr::tree::{ZarrNodeKind, ZarrTree, tree_from_arrays};

/// Root metadata file of a COG-tree product.
pub const ATTRS_FILE: &str = "attrs.json";

/// Maximum directory depth searched when detecting a COG-tree product.
const DETECT_MAX_DEPTH: usize = 4;

/// GeoTIFF file backing a hierarchy array leaf.
#[derive(Clone, Debug)]
pub struct CogSource {
    /// Absolute path to the `.tif` file.
    pub file: PathBuf,
    /// Pixel → CRS affine transform, when georeferenced.
    pub transform: Option<GeoTransform>,
    /// CRS identifier (`EPSG:<code>`).
    pub crs: Option<String>,
    /// Whether the CRS is projected (metres) rather than geographic (degrees).
    pub projected: bool,
}

/// Geo-referencing of a window of a COG array: CRS plus pixel-centre coordinates.
#[derive(Clone, Debug)]
pub struct CogWindowGeoref {
    /// CRS identifier (`EPSG:<code>`), when known.
    pub crs: Option<String>,
    /// Whether coordinates are projected metres rather than degrees.
    pub projected: bool,
    /// Pixel-centre Y coordinates for the requested rows.
    pub y: Vec<f64>,
    /// Pixel-centre X coordinates for the requested columns.
    pub x: Vec<f64>,
}

/// A directory-tree product of GeoTIFF / COG files with a root `attrs.json`.
#[derive(Clone, Debug)]
pub struct CogStore {
    /// Absolute path to the product directory.
    pub root_path: String,
    /// Hierarchy: sub-directories become groups, `.tif` files become 2-D arrays.
    pub tree: ZarrTree,
    /// Tree path → GeoTIFF source.
    pub arrays: HashMap<String, CogSource>,
}

/// Returns `true` when `path` is a directory with `attrs.json` and at least one GeoTIFF below it.
pub fn is_cog_product_dir(path: &Path) -> bool {
    path.is_dir() && path.join(ATTRS_FILE).is_file() && contains_tiff(path, DETECT_MAX_DEPTH)
}

fn is_tiff_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("tiff"))
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'))
}

fn contains_tiff(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if is_hidden(&path) {
            continue;
        }
        if path.is_file() && is_tiff_file(&path) {
            return true;
        }
        if path.is_dir() {
            subdirs.push(path);
        }
    }
    depth > 0 && subdirs.iter().any(|d| contains_tiff(d, depth - 1))
}

/// Recursively collect GeoTIFF files as `(relative dir segments, stem, absolute path)`.
fn collect_tiffs(root: &Path) -> Result<Vec<(Vec<String>, String, PathBuf)>> {
    fn walk(
        dir: &Path,
        rel: &mut Vec<String>,
        out: &mut Vec<(Vec<String>, String, PathBuf)>,
    ) -> Result<()> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("list {}", dir.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| !is_hidden(p))
            .collect();
        entries.sort();
        for path in entries {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.is_dir() {
                rel.push(name.to_string());
                walk(&path, rel, out)?;
                rel.pop();
            } else if is_tiff_file(&path)
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                out.push((rel.clone(), stem.to_string(), path.clone()));
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    walk(root, &mut Vec::new(), &mut out)?;
    Ok(out)
}

impl CogStore {
    /// Open a COG-tree product directory: parse `attrs.json` and probe every GeoTIFF header.
    pub fn open(path: &Path) -> Result<Self> {
        if !is_cog_product_dir(path) {
            bail!(
                "expected a directory with {ATTRS_FILE} and GeoTIFF files: {}",
                path.display()
            );
        }

        let attrs_path = path.join(ATTRS_FILE);
        let attrs_text = std::fs::read_to_string(&attrs_path)
            .with_context(|| format!("read {}", attrs_path.display()))?;
        let root_attributes = match serde_json::from_str::<Value>(&attrs_text)
            .with_context(|| format!("parse {}", attrs_path.display()))?
        {
            Value::Object(map) => map,
            other => {
                let mut map = Map::new();
                map.insert("attrs".to_string(), other);
                map
            }
        };
        let quantization = root_attributes
            .get("quantization")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let mut arrays = HashMap::new();
        let mut leaves = Vec::new();

        for (rel_dirs, stem, file) in collect_tiffs(path)? {
            let tree_path = format!(
                "/{}",
                rel_dirs
                    .iter()
                    .map(String::as_str)
                    .chain(std::iter::once(stem.as_str()))
                    .collect::<Vec<_>>()
                    .join("/")
            );
            if arrays.contains_key(&tree_path) {
                log::warn!(
                    "duplicate GeoTIFF stem {tree_path}; skipping {}",
                    file.display()
                );
                continue;
            }
            let meta = match probe_tiff(&file) {
                Ok(meta) => meta,
                Err(err) => {
                    log::warn!("skipping unreadable GeoTIFF {}: {err:#}", file.display());
                    continue;
                }
            };

            let relative = file
                .strip_prefix(path)
                .unwrap_or(&file)
                .to_string_lossy()
                .into_owned();
            let kind = array_kind(&meta, &relative, quantization.get(&stem));

            arrays.insert(
                tree_path.clone(),
                CogSource {
                    file,
                    transform: meta.transform,
                    crs: meta.crs.clone(),
                    projected: meta.projected,
                },
            );
            leaves.push((tree_path, kind));
        }

        if leaves.is_empty() {
            bail!("no readable GeoTIFF files under {}", path.display());
        }

        Ok(Self {
            root_path: path.display().to_string(),
            tree: tree_from_arrays(root_attributes, leaves),
            arrays,
        })
    }

    fn source(&self, path: &str) -> Result<&CogSource> {
        let normalized = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        self.arrays
            .get(&normalized)
            .with_context(|| format!("unknown COG array path {normalized}"))
    }

    /// Read array data at a hierarchy path for the given `[rows, cols]` ranges.
    pub fn read_array_subset_f64(&self, path: &str, ranges: &[Range<u64>]) -> Result<ArrayD<f64>> {
        let source = self.source(path)?;
        let [rows, cols] = ranges else {
            bail!("COG arrays are 2-D; got {} ranges for {path}", ranges.len());
        };
        read_window_f64(&source.file, rows.clone(), cols.clone())
    }

    /// Pixel-centre coordinates and CRS for a window of a georeferenced array.
    pub fn georef_for(
        &self,
        path: &str,
        y_range: &Range<u64>,
        x_range: &Range<u64>,
    ) -> Option<CogWindowGeoref> {
        let source = self.source(path).ok()?;
        let transform = source.transform?;
        Some(CogWindowGeoref {
            crs: source.crs.clone(),
            projected: source.projected,
            y: transform.y_centers(y_range),
            x: transform.x_centers(x_range),
        })
    }
}

/// Build array node metadata. GeoTIFF scale/offset win over `attrs.json` quantization.
fn array_kind(meta: &TiffMeta, relative: &str, quantization: Option<&Value>) -> ZarrNodeKind {
    let mut attributes = Map::new();

    let (scale, offset) = if meta.scale.is_some() || meta.offset.is_some() {
        (meta.scale, meta.offset)
    } else if let Some(q) = quantization {
        (
            q.get("gain").and_then(Value::as_f64),
            q.get("offset").and_then(Value::as_f64),
        )
    } else {
        (None, None)
    };
    if let Some(scale) = scale {
        attributes.insert("scale_factor".to_string(), Value::from(scale));
    }
    if let Some(offset) = offset {
        attributes.insert("add_offset".to_string(), Value::from(offset));
    }

    let fill_value = meta.nodata.filter(|v| v.is_finite()).map(Value::from);
    if let Some(fill) = &fill_value {
        attributes.insert("_FillValue".to_string(), fill.clone());
    }

    if let Some(crs) = &meta.crs {
        attributes.insert("crs".to_string(), Value::String(crs.clone()));
    }
    if let Some(citation) = &meta.crs_citation {
        attributes.insert("crs_name".to_string(), Value::String(citation.clone()));
    }
    if let Some(t) = meta.transform {
        attributes.insert(
            "geotransform".to_string(),
            serde_json::json!([t.x0, t.dx, 0.0, t.y0, 0.0, t.dy]),
        );
    }
    attributes.insert(
        "source_file".to_string(),
        Value::String(relative.to_string()),
    );
    attributes.insert(
        "compression".to_string(),
        Value::String(meta.compression.clone()),
    );
    if meta.samples_per_pixel > 1 {
        attributes.insert(
            "samples_per_pixel".to_string(),
            Value::from(meta.samples_per_pixel),
        );
        attributes.insert(
            "note".to_string(),
            Value::String("multi-band GeoTIFF: only band 1 is shown".to_string()),
        );
    }
    if !meta.gdal_items.is_empty() {
        attributes.insert(
            "gdal_metadata".to_string(),
            Value::Object(meta.gdal_items.clone()),
        );
    }
    if let Some(q) = quantization {
        attributes.insert("quantization".to_string(), q.clone());
    }

    ZarrNodeKind::Array {
        shape: vec![meta.height, meta.width],
        chunks: vec![
            meta.chunk_height.min(meta.height.max(1)),
            meta.chunk_width.min(meta.width.max(1)),
        ],
        dtype: meta.dtype.clone(),
        dimension_names: vec!["y".to_string(), "x".to_string()],
        attributes,
        fill_value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    fn write_tif(path: &Path, scale_xml: Option<&str>) {
        write_tif_with_nodata(path, scale_xml, None);
    }

    fn write_tif_with_nodata(path: &Path, scale_xml: Option<&str>, nodata: Option<&str>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder = TiffEncoder::new(File::create(path).unwrap()).unwrap();
        let mut image = encoder.new_image::<colortype::Gray8>(3, 2).unwrap();
        if let Some(xml) = scale_xml {
            image
                .encoder()
                .write_tag(Tag::from_u16_exhaustive(42112), xml)
                .unwrap();
        }
        if let Some(nodata) = nodata {
            image.encoder().write_tag(Tag::GdalNodata, nodata).unwrap();
        }
        image.write_data(&[1u8, 2, 3, 4, 5, 6]).unwrap();
    }

    fn sample_product() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join(ATTRS_FILE),
            r#"{"identification": {"mission": "TEST"},
                "quantization": {"a": {"gain": 0.01, "offset": 1.0},
                                 "b": {"gain": 0.5, "offset": 0.0}}}"#,
        )
        .unwrap();
        write_tif_with_nodata(&root.join("measurements/a.tif"), None, Some("6"));
        write_tif(
            &root.join("quality/sub/b.tif"),
            Some(
                r#"<GDALMetadata><Item name="SCALE" sample="0" role="scale">2</Item></GDALMetadata>"#,
            ),
        );
        std::fs::write(root.join("quicklook.jpg"), b"not a tiff").unwrap();
        std::fs::write(root.join("quality/sub/b.xml"), b"<x/>").unwrap();
        dir
    }

    #[test]
    fn detects_cog_product_dir() {
        let dir = sample_product();
        assert!(is_cog_product_dir(dir.path()));
        assert!(!is_cog_product_dir(&dir.path().join("measurements")));
    }

    #[test]
    fn builds_tree_from_directory_layout() {
        let dir = sample_product();
        let store = CogStore::open(dir.path()).unwrap();
        assert_eq!(
            store.tree.root.collect_paths(),
            vec![
                "/measurements",
                "/measurements/a",
                "/quality",
                "/quality/sub",
                "/quality/sub/b",
            ]
        );
        let ZarrNodeKind::Group { attributes } = &store.tree.root.kind else {
            panic!("root is a group");
        };
        assert!(attributes.contains_key("identification"));

        let a = store.tree.root.find_by_path("/measurements/a").unwrap();
        let ZarrNodeKind::Array {
            shape, attributes, ..
        } = &a.kind
        else {
            panic!("array");
        };
        assert_eq!(shape, &vec![2, 3]);
        let ZarrNodeKind::Array { fill_value, .. } = &a.kind else {
            unreachable!()
        };
        assert_eq!(fill_value, &Some(Value::from(6.0)));
        assert_eq!(attributes["_FillValue"], Value::from(6.0));
        // No GDAL scale in the TIFF: falls back to attrs.json quantization.
        assert_eq!(attributes["scale_factor"], Value::from(0.01));
        assert_eq!(attributes["add_offset"], Value::from(1.0));

        let b = store.tree.root.find_by_path("/quality/sub/b").unwrap();
        let ZarrNodeKind::Array { attributes, .. } = &b.kind else {
            panic!("array");
        };
        // GeoTIFF scale wins over attrs.json quantization.
        assert_eq!(attributes["scale_factor"], Value::from(2.0));
        assert!(!attributes.contains_key("add_offset"));

        let values = store
            .read_array_subset_f64("/quality/sub/b", &[1..2, 0..3])
            .unwrap();
        assert_eq!(
            values.iter().copied().collect::<Vec<_>>(),
            vec![4.0, 5.0, 6.0]
        );
    }
}
