//! Test fixtures: a minimal GeoTIFF writer and a miniature COG-tree product.
//!
//! `tiff::encoder` cannot write tiled or ZSTD files, so this module writes classic
//! little-endian, single-IFD TIFFs itself, mirroring the variants found in real COG-tree
//! L1C / L2A products (tiled ZSTD COGs, Deflate / uncompressed strips, LZW tiles with
//! planar configuration 2, user-defined GeoKeys, GDAL scale / offset / nodata tags).
//!
//! Only `std`, `serde_json` and the codec crates are used so the file can also be included
//! by integration tests (`#[path = "../src/cog/fixture.rs"] mod cog_fixture;`).
#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};

/// Width of the full-resolution fixture grid (3 tiles of 16, the last one partial).
pub const WIDTH: u32 = 40;
/// Height of the full-resolution fixture grid (3 tiles of 16, the last one partial).
pub const HEIGHT: u32 = 36;
/// Tile size used by tiled fixture rasters.
pub const TILE: u32 = 16;
/// Pixel size (metres) of the full-resolution grid.
pub const PIXEL_SIZE: f64 = 60.0;
/// Upper-left corner easting (UTM 33S, tile 33KWP).
pub const X0: f64 = 499_980.0;
/// Upper-left corner northing (UTM 33S, tile 33KWP).
pub const Y0: f64 = 7_400_020.0;
/// Nodata value of the `uint16` rasters.
pub const NODATA_U16: u16 = 65535;
/// GDAL scale of the LST raster.
pub const LST_SCALE: f64 = 0.005;
/// GDAL offset of the LST raster.
pub const LST_OFFSET: f64 = 150.0;
/// Pixels of the LST raster set to nodata (`(row, col)`).
pub const LST_NODATA_PIXELS: [(u32, u32); 3] = [(0, 0), (0, 1), (35, 39)];
/// Name of the fixture product directory.
pub const PRODUCT_NAME: &str = "COGTREE_L2A_20180808T091333_T33KWP_FIXTURE";
/// Name of the composite (cloud-screening) sub-directory.
pub const COMPOSITE_DIR: &str = "COMPOSITE_L2A_T33KWP";

/// Deterministic `uint16` pixel value at `(row, col)`.
pub fn value_u16(row: u32, col: u32) -> u16 {
    (30_000 + row * 64 + col) as u16
}

/// Deterministic `uint8` pixel value at `(row, col)`.
pub fn value_u8(row: u32, col: u32) -> u8 {
    ((row * 7 + col) % 250) as u8
}

/// Compression codec of a fixture raster.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    /// No compression (TIFF code 1).
    None,
    /// LZW (TIFF code 5).
    Lzw,
    /// Deflate / zlib (TIFF code 8).
    Deflate,
    /// ZSTD (TIFF code 50000).
    Zstd,
}

impl Codec {
    fn code(self) -> u16 {
        match self {
            Self::None => 1,
            Self::Lzw => 5,
            Self::Deflate => 8,
            Self::Zstd => 50000,
        }
    }

    fn encode(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::None => data.to_vec(),
            Self::Lzw => weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
                .encode(data)
                .expect("LZW encode"),
            Self::Deflate => {
                let mut enc =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(data).expect("deflate encode");
                enc.finish().expect("deflate finish")
            }
            Self::Zstd => zstd::stream::encode_all(data, 3).expect("zstd encode"),
        }
    }
}

/// Chunk layout of a fixture raster.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Layout {
    /// Square tiles of the given size (edge tiles are zero-padded).
    Tiled(u32),
    /// Strips of the given number of rows (the last strip may be shorter).
    Stripped(u32),
}

/// Pixel buffer (row-major, `width * height` values).
#[derive(Clone, Debug)]
pub enum Pixels {
    /// 8-bit unsigned samples.
    U8(Vec<u8>),
    /// 16-bit unsigned samples.
    U16(Vec<u16>),
}

impl Pixels {
    /// Fill a `width × height` grid with [`value_u16`].
    pub fn u16_pattern(width: u32, height: u32) -> Self {
        Self::U16(grid(width, height, value_u16))
    }

    /// Fill a `width × height` grid with [`value_u8`].
    pub fn u8_pattern(width: u32, height: u32) -> Self {
        Self::U8(grid(width, height, value_u8))
    }

    fn bits(&self) -> u16 {
        match self {
            Self::U8(_) => 8,
            Self::U16(_) => 16,
        }
    }

    fn sample_bytes(&self, index: Option<usize>) -> Vec<u8> {
        match (self, index) {
            (Self::U8(v), Some(i)) => vec![v[i]],
            (Self::U16(v), Some(i)) => v[i].to_le_bytes().to_vec(),
            (Self::U8(_), None) => vec![0],
            (Self::U16(_), None) => vec![0, 0],
        }
    }
}

fn grid<T>(width: u32, height: u32, f: impl Fn(u32, u32) -> T) -> Vec<T> {
    (0..height)
        .flat_map(|r| (0..width).map(move |c| (r, c)))
        .map(|(r, c)| f(r, c))
        .collect()
}

/// GeoKey directory entries (`[key, location, count, value]`) plus GeoAsciiParams.
#[derive(Clone, Debug, Default)]
pub struct GeoKeys {
    /// Key entries, written after the `[1, 1, 0, n]` header.
    pub entries: Vec<[u16; 4]>,
    /// GeoAsciiParams content referenced by entries with location 34737.
    pub ascii: String,
}

impl GeoKeys {
    /// Projected CRS declared by EPSG code (`ProjectedCSTypeGeoKey`), as GDAL writes it.
    pub fn epsg_projected(code: u16, citation: &str) -> Self {
        let ascii = format!("{citation}|WGS 84|");
        Self {
            entries: vec![
                [1024, 0, 1, 1],
                [1025, 0, 1, 1],
                [1026, 34737, citation.len() as u16 + 1, 0],
                [3072, 0, 1, code],
                [3076, 0, 1, 9001],
            ],
            ascii,
        }
    }

    /// User-defined projected CRS with a UTM `ProjectionGeoKey`, as in some real geometry rasters.
    pub fn user_defined_utm(projection: u16, citation: &str) -> Self {
        let ascii = format!("{citation}|");
        Self {
            entries: vec![
                [1024, 0, 1, 1],
                [1025, 0, 1, 1],
                [1026, 34737, citation.len() as u16 + 1, 0],
                [2048, 0, 1, 32767],
                [2050, 0, 1, 32767],
                [3072, 0, 1, 32767],
                [3074, 0, 1, projection],
                [3076, 0, 1, 9001],
            ],
            ascii,
        }
    }

    fn directory(&self) -> Vec<u16> {
        let mut dir = vec![1, 1, 0, self.entries.len() as u16];
        dir.extend(self.entries.iter().flatten());
        dir
    }
}

/// Everything needed to write one single-band GeoTIFF.
#[derive(Clone, Debug)]
pub struct GeoTiffSpec {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Pixel values.
    pub pixels: Pixels,
    /// Tiles or strips.
    pub layout: Layout,
    /// Compression codec.
    pub codec: Codec,
    /// Write `PlanarConfiguration = 2` (separate planes) instead of 1.
    pub planar_separate: bool,
    /// Pixel size and upper-left corner, written as ModelPixelScale + ModelTiepoint.
    pub georef: Option<(f64, f64, f64)>,
    /// GeoKey directory.
    pub geokeys: Option<GeoKeys>,
    /// GDAL `<GDALMetadata>` XML (tag 42112).
    pub gdal_metadata: Option<String>,
    /// GDAL nodata string (tag 42113).
    pub nodata: Option<String>,
}

impl GeoTiffSpec {
    /// A georeferenced UTM 33S raster on the full-resolution fixture grid.
    pub fn utm33s(pixels: Pixels, layout: Layout, codec: Codec) -> Self {
        Self {
            width: WIDTH,
            height: HEIGHT,
            pixels,
            layout,
            codec,
            planar_separate: false,
            georef: Some((PIXEL_SIZE, X0, Y0)),
            geokeys: Some(GeoKeys::epsg_projected(32733, "WGS 84 / UTM zone 33S")),
            gdal_metadata: None,
            nodata: None,
        }
    }

    /// Set GDAL scale / offset.
    pub fn scale_offset(mut self, scale: f64, offset: f64) -> Self {
        self.gdal_metadata = Some(gdal_scale_offset_xml(scale, offset));
        self
    }

    /// Set the GDAL nodata value.
    pub fn nodata(mut self, nodata: &str) -> Self {
        self.nodata = Some(nodata.to_string());
        self
    }
}

/// `<GDALMetadata>` XML declaring a band scale and offset.
pub fn gdal_scale_offset_xml(scale: f64, offset: f64) -> String {
    format!(
        "<GDALMetadata>\n  <Item name=\"OFFSET\" sample=\"0\" role=\"offset\">{offset}</Item>\n  <Item name=\"SCALE\" sample=\"0\" role=\"scale\">{scale}</Item>\n</GDALMetadata>\n"
    )
}

enum TagValue {
    Short(Vec<u16>),
    Long(Vec<u32>),
    Double(Vec<f64>),
    Ascii(String),
}

impl TagValue {
    fn type_and_bytes(&self) -> (u16, u32, Vec<u8>) {
        match self {
            Self::Short(v) => (
                3,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Self::Long(v) => (
                4,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Self::Double(v) => (
                12,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Self::Ascii(s) => {
                let mut bytes = s.as_bytes().to_vec();
                bytes.push(0);
                (2, bytes.len() as u32, bytes)
            }
        }
    }
}

/// Split the image into chunks (row-major chunk order), padding edge tiles with zeros.
fn chunk_bytes(spec: &GeoTiffSpec) -> Vec<Vec<u8>> {
    let (chunk_w, chunk_h) = match spec.layout {
        Layout::Tiled(size) => (size, size),
        Layout::Stripped(rows) => (spec.width, rows),
    };
    let across = spec.width.div_ceil(chunk_w);
    let down = spec.height.div_ceil(chunk_h);
    let mut chunks = Vec::new();
    for chunk_row in 0..down {
        for chunk_col in 0..across {
            let rows = match spec.layout {
                Layout::Tiled(_) => chunk_h,
                Layout::Stripped(_) => chunk_h.min(spec.height - chunk_row * chunk_h),
            };
            let mut raw = Vec::new();
            for r in 0..rows {
                for c in 0..chunk_w {
                    let (y, x) = (chunk_row * chunk_h + r, chunk_col * chunk_w + c);
                    let index =
                        (y < spec.height && x < spec.width).then(|| (y * spec.width + x) as usize);
                    raw.extend(spec.pixels.sample_bytes(index));
                }
            }
            chunks.push(spec.codec.encode(&raw));
        }
    }
    chunks
}

/// Write a classic little-endian single-IFD GeoTIFF described by `spec`.
pub fn write_geotiff(path: &Path, spec: &GeoTiffSpec) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture dir");
    }

    let mut buf: Vec<u8> = b"II\x2a\x00\0\0\0\0".to_vec();
    let mut offsets = Vec::new();
    let mut counts = Vec::new();
    for chunk in chunk_bytes(spec) {
        offsets.push(buf.len() as u32);
        counts.push(chunk.len() as u32);
        buf.extend(&chunk);
        if buf.len() % 2 == 1 {
            buf.push(0);
        }
    }

    let mut tags: Vec<(u16, TagValue)> = vec![
        (256, TagValue::Long(vec![spec.width])),
        (257, TagValue::Long(vec![spec.height])),
        (258, TagValue::Short(vec![spec.pixels.bits()])),
        (259, TagValue::Short(vec![spec.codec.code()])),
        (262, TagValue::Short(vec![1])),
        (277, TagValue::Short(vec![1])),
        (
            284,
            TagValue::Short(vec![if spec.planar_separate { 2 } else { 1 }]),
        ),
        (339, TagValue::Short(vec![1])),
    ];
    match spec.layout {
        Layout::Tiled(size) => {
            tags.push((322, TagValue::Long(vec![size])));
            tags.push((323, TagValue::Long(vec![size])));
            tags.push((324, TagValue::Long(offsets)));
            tags.push((325, TagValue::Long(counts)));
        }
        Layout::Stripped(rows) => {
            tags.push((273, TagValue::Long(offsets)));
            tags.push((278, TagValue::Long(vec![rows])));
            tags.push((279, TagValue::Long(counts)));
        }
    }
    if let Some((pixel, x0, y0)) = spec.georef {
        tags.push((33550, TagValue::Double(vec![pixel, pixel, 0.0])));
        tags.push((33922, TagValue::Double(vec![0.0, 0.0, 0.0, x0, y0, 0.0])));
    }
    if let Some(keys) = &spec.geokeys {
        tags.push((34735, TagValue::Short(keys.directory())));
        if !keys.ascii.is_empty() {
            tags.push((34737, TagValue::Ascii(keys.ascii.clone())));
        }
    }
    if let Some(xml) = &spec.gdal_metadata {
        tags.push((42112, TagValue::Ascii(xml.clone())));
    }
    if let Some(nodata) = &spec.nodata {
        tags.push((42113, TagValue::Ascii(nodata.clone())));
    }
    tags.sort_by_key(|(tag, _)| *tag);

    // Out-of-line values first, then the IFD.
    let mut entries = Vec::new();
    for (tag, value) in &tags {
        let (ty, count, bytes) = value.type_and_bytes();
        let field = if bytes.len() <= 4 {
            let mut inline = bytes.clone();
            inline.resize(4, 0);
            inline
        } else {
            let offset = buf.len() as u32;
            buf.extend(&bytes);
            if buf.len() % 2 == 1 {
                buf.push(0);
            }
            offset.to_le_bytes().to_vec()
        };
        entries.push((*tag, ty, count, field));
    }

    let ifd_offset = buf.len() as u32;
    buf[4..8].copy_from_slice(&ifd_offset.to_le_bytes());
    buf.extend((entries.len() as u16).to_le_bytes());
    for (tag, ty, count, field) in entries {
        buf.extend(tag.to_le_bytes());
        buf.extend(ty.to_le_bytes());
        buf.extend(count.to_le_bytes());
        buf.extend(field);
    }
    buf.extend(0u32.to_le_bytes());

    std::fs::write(path, buf).expect("write fixture TIFF");
}

/// Build a miniature L2A-like COG-tree product under `parent` and return its directory.
///
/// | Array | Encoding | Exercises |
/// |---|---|---|
/// | `measurements/land_surface_temperature` | u16, 16² tiles, ZSTD, scale/offset, nodata | partial edge tiles, CF decoding, nodata |
/// | `measurements/aerosol_optical_depth_550nm` | u8, one uncompressed strip, TIFF scale 0.005 | TIFF scale wins over `attrs.json` 0.0001 |
/// | `measurements/total_water_vapour_content` | u16, Deflate strips, no GDAL scale | `attrs.json` quantization fallback |
/// | `measurements/water_surface_temperature` | u16, all nodata | "no finite values" plots |
/// | `conditions/geometry/solar_zenith_angle` | u16, LZW tiles, planar config 2, user-defined CRS | right-edge LZW tile fallback, UTM EPSG derivation |
/// | `quality/day_cloud_mask` | u8, Deflate 4-row strips, OTB items | strips, free-form GDAL items |
/// | `quality/detector_footprint_mask_swir_2` | u8, UTM 44N | a raster with another CRS |
/// | `quality/composite/<dir>/CLD` | u8, 120 m, 20×18 | nested groups, other grid |
///
/// Non-raster files (`quicklook_rgb.jpg`, `coordinates/footprints.gpkg`, `*.xml`) are ignored.
pub fn build_cog_tree_product(parent: &Path) -> PathBuf {
    let root = parent.join(PRODUCT_NAME);
    std::fs::create_dir_all(&root).expect("create product dir");

    let attrs = serde_json::json!({
        "identification": {
            "dataset_name": PRODUCT_NAME,
            "mission": "FIXTURE",
            "metadata_level": "L2A"
        },
        "product_characteristics": {
            // Deliberately wrong, like the real sample products: GeoKeys must win.
            "crs_code": "EPSG:32615",
            "global_footprint": [
                [14.9998, -24.5018], [16.0835, -24.5018],
                [16.0835, -23.5063], [14.9998, -23.5063], [14.9998, -24.5018]
            ]
        },
        "quantization": {
            "aerosol_optical_depth_550nm": {"gain": 0.0001, "offset": 0.0},
            "land_surface_temperature": {"gain": LST_SCALE, "offset": LST_OFFSET},
            "total_water_vapour_content": {"gain": 0.0005, "offset": 0.0}
        }
    });
    std::fs::write(
        root.join("attrs.json"),
        serde_json::to_string_pretty(&attrs).expect("attrs json"),
    )
    .expect("write attrs.json");

    let mut lst = grid(WIDTH, HEIGHT, value_u16);
    for (r, c) in LST_NODATA_PIXELS {
        lst[(r * WIDTH + c) as usize] = NODATA_U16;
    }
    write_geotiff(
        &root.join("measurements/land_surface_temperature.tif"),
        &GeoTiffSpec::utm33s(Pixels::U16(lst), Layout::Tiled(TILE), Codec::Zstd)
            .scale_offset(LST_SCALE, LST_OFFSET)
            .nodata("65535"),
    );
    write_geotiff(
        &root.join("measurements/aerosol_optical_depth_550nm.tif"),
        &GeoTiffSpec::utm33s(
            Pixels::u8_pattern(WIDTH, HEIGHT),
            Layout::Stripped(HEIGHT),
            Codec::None,
        )
        .scale_offset(0.005, 0.0),
    );
    write_geotiff(
        &root.join("measurements/total_water_vapour_content.tif"),
        &GeoTiffSpec::utm33s(
            Pixels::u16_pattern(WIDTH, HEIGHT),
            Layout::Stripped(5),
            Codec::Deflate,
        )
        .nodata("65535"),
    );
    write_geotiff(
        &root.join("measurements/water_surface_temperature.tif"),
        &GeoTiffSpec::utm33s(
            Pixels::U16(vec![NODATA_U16; (WIDTH * HEIGHT) as usize]),
            Layout::Tiled(TILE),
            Codec::Zstd,
        )
        .scale_offset(LST_SCALE, LST_OFFSET)
        .nodata("65535"),
    );

    let mut geometry = GeoTiffSpec::utm33s(
        Pixels::u16_pattern(WIDTH, HEIGHT),
        Layout::Tiled(TILE),
        Codec::Lzw,
    )
    .scale_offset(0.005_493_331_705_679_495, 0.0)
    .nodata("65535");
    geometry.planar_separate = true;
    geometry.geokeys = Some(GeoKeys::user_defined_utm(16133, "WGS 84 / UTM zone 33S"));
    write_geotiff(
        &root.join("conditions/geometry/solar_zenith_angle.tif"),
        &geometry,
    );

    let mut cloud = GeoTiffSpec::utm33s(
        Pixels::u8_pattern(WIDTH, HEIGHT),
        Layout::Stripped(4),
        Codec::Deflate,
    );
    cloud.gdal_metadata = Some(
        "<GDALMetadata>\n  <Item name=\"METADATATYPE\">OTB</Item>\n  <Item name=\"OTB_VERSION\">9.1.0</Item>\n</GDALMetadata>\n"
            .to_string(),
    );
    write_geotiff(&root.join("quality/day_cloud_mask.tif"), &cloud);

    let mut other_crs = GeoTiffSpec::utm33s(
        Pixels::u8_pattern(WIDTH, HEIGHT),
        Layout::Stripped(HEIGHT),
        Codec::None,
    );
    other_crs.georef = Some((PIXEL_SIZE, 600_000.0, 3_300_000.0));
    other_crs.geokeys = Some(GeoKeys::epsg_projected(32644, "WGS 84 / UTM zone 44N"));
    write_geotiff(
        &root.join("quality/detector_footprint_mask_swir_2.tif"),
        &other_crs,
    );

    let mut composite = GeoTiffSpec::utm33s(
        Pixels::u8_pattern(WIDTH / 2, HEIGHT / 2),
        Layout::Stripped(8),
        Codec::Deflate,
    );
    composite.width = WIDTH / 2;
    composite.height = HEIGHT / 2;
    composite.georef = Some((PIXEL_SIZE * 2.0, X0, Y0));
    write_geotiff(
        &root.join(format!("quality/composite/{COMPOSITE_DIR}/CLD.tif")),
        &composite,
    );

    for (relative, content) in [
        (
            "quicklook_rgb.jpg",
            &b"\xff\xd8\xff\xe0not really a jpeg"[..],
        ),
        ("coordinates/footprints.gpkg", &b"SQLite format 3\0"[..]),
        (
            &format!("quality/composite/{COMPOSITE_DIR}.xml") as &str,
            &b"<Earth_Explorer_Header/>"[..],
        ),
        (
            &format!("quality/composite/{COMPOSITE_DIR}/CLD.xml"),
            &b"<Earth_Explorer_Header/>"[..],
        ),
    ] {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
        std::fs::write(path, content).expect("write non-raster file");
    }

    root
}

/// Tree paths of every array in the fixture product, sorted.
pub fn fixture_array_paths() -> Vec<String> {
    let mut paths: Vec<String> = [
        "/conditions/geometry/solar_zenith_angle",
        "/measurements/aerosol_optical_depth_550nm",
        "/measurements/land_surface_temperature",
        "/measurements/total_water_vapour_content",
        "/measurements/water_surface_temperature",
        "/quality/day_cloud_mask",
        "/quality/detector_footprint_mask_swir_2",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain(std::iter::once(format!(
        "/quality/composite/{COMPOSITE_DIR}/CLD"
    )))
    .collect();
    paths.sort();
    paths
}
