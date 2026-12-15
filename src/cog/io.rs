//! GeoTIFF / COG probing and windowed reads using the pure-Rust `tiff` crate.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, Result, bail};
use ndarray::{Array2, ArrayD};
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use serde_json::{Map, Value};
use tiff::decoder::{ChunkType, Decoder, DecodingResult};
use tiff::tags::{ByteOrder, Tag};

/// GDAL private tag holding `<GDALMetadata>` XML (scale, offset, free-form items).
const GDAL_METADATA_TAG: u16 = 42112;

const GT_MODEL_TYPE_KEY: u16 = 1024;
const GT_RASTER_TYPE_KEY: u16 = 1025;
const GT_CITATION_KEY: u16 = 1026;
const GEOGRAPHIC_TYPE_KEY: u16 = 2048;
const GEOG_CITATION_KEY: u16 = 2049;
const GEOG_DATUM_KEY: u16 = 2050;
const GEOG_ELLIPSOID_KEY: u16 = 2056;
const PROJECTED_CS_TYPE_KEY: u16 = 3072;
const PCS_CITATION_KEY: u16 = 3073;
const PROJECTION_KEY: u16 = 3074;
const MODEL_TYPE_PROJECTED: u16 = 1;
const EPSG_WGS84: u16 = 4326;
const EPSG_WGS84_DATUM: u16 = 6326;
const EPSG_WGS84_ELLIPSOID: u16 = 7030;
const GEO_ASCII_PARAMS_TAG: u16 = 34737;
const USER_DEFINED: u16 = 32767;
const RASTER_PIXEL_IS_POINT: u16 = 2;
const COMPRESSION_NONE: u16 = 1;
const COMPRESSION_LZW: u16 = 5;
const PLANAR_SEPARATE: u16 = 2;
const PREDICTOR_NONE: u16 = 1;
const PREDICTOR_HORIZONTAL: u16 = 2;

/// North-up affine transform mapping pixel corners to CRS coordinates.
///
/// `x = x0 + col * dx`, `y = y0 + row * dy` (pixel corner; add `0.5` for centres).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeoTransform {
    /// X of the upper-left corner of the upper-left pixel.
    pub x0: f64,
    /// Pixel width along X.
    pub dx: f64,
    /// Y of the upper-left corner of the upper-left pixel.
    pub y0: f64,
    /// Pixel height along Y (negative for north-up images).
    pub dy: f64,
}

impl GeoTransform {
    /// Pixel-centre X coordinates for a column range.
    pub fn x_centers(&self, cols: &Range<u64>) -> Vec<f64> {
        cols.clone()
            .map(|c| self.x0 + (c as f64 + 0.5) * self.dx)
            .collect()
    }

    /// Pixel-centre Y coordinates for a row range.
    pub fn y_centers(&self, rows: &Range<u64>) -> Vec<f64> {
        rows.clone()
            .map(|r| self.y0 + (r as f64 + 0.5) * self.dy)
            .collect()
    }
}

/// Metadata probed from a GeoTIFF header (no pixel data read).
#[derive(Clone, Debug, Default)]
pub struct TiffMeta {
    /// Image width in pixels.
    pub width: u64,
    /// Image height in pixels.
    pub height: u64,
    /// Tile width, or image width for stripped files.
    pub chunk_width: u64,
    /// Tile height, or rows per strip for stripped files.
    pub chunk_height: u64,
    /// Zarr-style data type name (`uint16`, `float32`, …).
    pub dtype: String,
    /// Compression method name.
    pub compression: String,
    /// Number of samples (bands) per pixel; only band 1 is exposed.
    pub samples_per_pixel: u16,
    /// GDAL band scale (`decoded = raw * scale + offset`).
    pub scale: Option<f64>,
    /// GDAL band offset.
    pub offset: Option<f64>,
    /// GDAL nodata value.
    pub nodata: Option<f64>,
    /// Other `<GDALMetadata>` items (name → text).
    pub gdal_items: Map<String, Value>,
    /// Affine pixel → CRS transform.
    pub transform: Option<GeoTransform>,
    /// CRS as `EPSG:<code>` when declared in GeoKeys.
    pub crs: Option<String>,
    /// CRS citation from GeoAsciiParams (e.g. `WGS 84 / UTM zone 33S`).
    pub crs_citation: Option<String>,
    /// Whether the CRS is projected (metres) rather than geographic (degrees).
    pub projected: bool,
}

fn open_decoder(path: &Path) -> Result<Decoder<BufReader<File>>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    Decoder::new(BufReader::new(file)).with_context(|| format!("decode TIFF {}", path.display()))
}

/// Read GeoTIFF header metadata without decoding pixel data.
pub fn probe_tiff(path: &Path) -> Result<TiffMeta> {
    let mut decoder = open_decoder(path)?;
    let (width, height) = decoder.dimensions()?;
    let (chunk_width, chunk_height) = decoder.chunk_dimensions();

    let bits: u16 = decoder
        .find_tag_unsigned_vec::<u16>(Tag::BitsPerSample)?
        .and_then(|v| v.first().copied())
        .unwrap_or(8);
    let sample_format: u16 = decoder
        .find_tag_unsigned_vec::<u16>(Tag::SampleFormat)?
        .and_then(|v| v.first().copied())
        .unwrap_or(1);
    let samples_per_pixel: u16 = decoder
        .find_tag_unsigned(Tag::SamplesPerPixel)?
        .unwrap_or(1);
    let compression: u16 = decoder.find_tag_unsigned(Tag::Compression)?.unwrap_or(1);

    let mut meta = TiffMeta {
        width: u64::from(width),
        height: u64::from(height),
        chunk_width: u64::from(chunk_width).max(1),
        chunk_height: u64::from(chunk_height).max(1),
        dtype: dtype_name(sample_format, bits),
        compression: compression_name(compression),
        samples_per_pixel,
        ..TiffMeta::default()
    };

    if let Some(xml) = find_ascii(&mut decoder, Tag::from_u16_exhaustive(GDAL_METADATA_TAG)) {
        let parsed = parse_gdal_metadata(&xml);
        meta.scale = parsed.scale;
        meta.offset = parsed.offset;
        meta.gdal_items = parsed.items;
    }

    meta.nodata = find_ascii(&mut decoder, Tag::GdalNodata)
        .and_then(|s| s.trim().trim_end_matches('\0').parse::<f64>().ok());

    let geokeys = decoder
        .find_tag_unsigned_vec::<u16>(Tag::GeoKeyDirectoryTag)
        .ok()
        .flatten()
        .unwrap_or_default();
    let ascii_params = find_ascii(&mut decoder, Tag::GeoAsciiParamsTag).unwrap_or_default();
    let keys = parse_geokeys(&geokeys, &ascii_params);

    let pixel_scale = find_f64_vec(&mut decoder, Tag::ModelPixelScaleTag);
    let tiepoint = find_f64_vec(&mut decoder, Tag::ModelTiepointTag);
    let model_transform = find_f64_vec(&mut decoder, Tag::ModelTransformationTag);
    meta.transform = geotransform(
        pixel_scale.as_deref(),
        tiepoint.as_deref(),
        model_transform.as_deref(),
        keys.pixel_is_point,
    );

    meta.projected = keys.is_projected();
    meta.crs = keys.epsg().map(|code| format!("EPSG:{code}"));
    meta.crs_citation = keys.citation.clone();

    Ok(meta)
}

fn find_ascii(decoder: &mut Decoder<BufReader<File>>, tag: Tag) -> Option<String> {
    decoder
        .find_tag(tag)
        .ok()
        .flatten()
        .and_then(|v| v.into_string().ok())
}

fn find_f64_vec(decoder: &mut Decoder<BufReader<File>>, tag: Tag) -> Option<Vec<f64>> {
    decoder
        .find_tag(tag)
        .ok()
        .flatten()
        .and_then(|v| v.into_f64_vec().ok())
}

fn dtype_name(sample_format: u16, bits: u16) -> String {
    match (sample_format, bits) {
        (3, 16) => "float16".to_string(),
        (3, 32) => "float32".to_string(),
        (3, 64) => "float64".to_string(),
        (2, b) => format!("int{b}"),
        (_, b) => format!("uint{b}"),
    }
}

fn compression_name(code: u16) -> String {
    match code {
        1 => "none".to_string(),
        5 => "lzw".to_string(),
        7 => "jpeg".to_string(),
        8 | 32946 => "deflate".to_string(),
        32773 => "packbits".to_string(),
        34925 => "lzma".to_string(),
        50000 => "zstd".to_string(),
        50001 => "webp".to_string(),
        other => format!("code {other}"),
    }
}

/// Parsed `<GDALMetadata>` XML content.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GdalMetadata {
    /// Band scale (`role="scale"`).
    pub scale: Option<f64>,
    /// Band offset (`role="offset"`).
    pub offset: Option<f64>,
    /// Remaining items, keyed by name.
    pub items: Map<String, Value>,
}

/// Parse GDAL's `<GDALMetadata><Item name=… role=…>value</Item></GDALMetadata>` XML.
pub fn parse_gdal_metadata(xml: &str) -> GdalMetadata {
    let mut out = GdalMetadata::default();
    let mut reader = Reader::from_str(xml);

    let mut current: Option<(String, Option<String>)> = None;
    let mut text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == b"Item" => {
                let mut name = String::new();
                let mut role = None;
                for attr in e.attributes().flatten() {
                    let value = attr
                        .unescape_value()
                        .map(|v| v.into_owned())
                        .unwrap_or_default();
                    match attr.key.as_ref() {
                        b"name" => name = value,
                        b"role" => role = Some(value),
                        _ => {}
                    }
                }
                current = Some((name, role));
                text.clear();
            }
            Ok(Event::Text(t)) if current.is_some() => {
                if let Ok(s) = t.unescape() {
                    text.push_str(&s);
                }
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"Item" => {
                if let Some((name, role)) = current.take() {
                    let value = text.trim().to_string();
                    match role.as_deref() {
                        Some("scale") => out.scale = value.parse().ok(),
                        Some("offset") => out.offset = value.parse().ok(),
                        _ if !name.is_empty() => {
                            out.items.insert(name, Value::String(value));
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

#[derive(Debug, Default, PartialEq)]
struct GeoKeys {
    model_type: Option<u16>,
    projected: Option<u16>,
    projection: Option<u16>,
    geographic: Option<u16>,
    citation: Option<String>,
    wgs84: bool,
    pixel_is_point: bool,
}

impl GeoKeys {
    fn is_projected(&self) -> bool {
        self.model_type == Some(MODEL_TYPE_PROJECTED)
            || self.projected.is_some()
            || self.projection.is_some()
    }

    /// EPSG code of the CRS. A user-defined projected CRS that uses a WGS 84 UTM projection
    /// (`ProjectionGeoKey` 16001–16060 / 16101–16160) maps to EPSG:326zz / 327zz.
    fn epsg(&self) -> Option<u32> {
        if let Some(code) = self.projected {
            return Some(u32::from(code));
        }
        if self.is_projected() {
            let projection = u32::from(self.projection?);
            if !self.wgs84 {
                return None;
            }
            return match projection {
                16001..=16060 => Some(32600 + projection - 16000),
                16101..=16160 => Some(32700 + projection - 16100),
                _ => None,
            };
        }
        self.geographic.map(u32::from)
    }
}

fn mentions_wgs84(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("WGS 84") || upper.contains("WGS84") || upper.contains("WGS_1984")
}

fn parse_geokeys(directory: &[u16], ascii_params: &str) -> GeoKeys {
    let mut keys = GeoKeys::default();
    if directory.len() < 4 {
        return keys;
    }
    let count = usize::from(directory[3]);
    let mut gt_citation = None;
    let mut pcs_citation = None;

    for &[key, location, n, value] in directory[4..].as_chunks::<4>().0.iter().take(count) {
        let ascii = || {
            if location != GEO_ASCII_PARAMS_TAG {
                return None;
            }
            let start = usize::from(value);
            let end = (start + usize::from(n)).min(ascii_params.len());
            ascii_params
                .get(start..end)
                .map(|s| s.trim_end_matches(['|', '\0']).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let code = (location == 0 && value != USER_DEFINED && value != 0).then_some(value);
        match key {
            GT_MODEL_TYPE_KEY if location == 0 => keys.model_type = Some(value),
            PROJECTED_CS_TYPE_KEY => keys.projected = code,
            PROJECTION_KEY => keys.projection = code,
            GEOGRAPHIC_TYPE_KEY => {
                keys.geographic = code;
                keys.wgs84 |= code == Some(EPSG_WGS84);
            }
            GEOG_DATUM_KEY => keys.wgs84 |= code == Some(EPSG_WGS84_DATUM),
            GEOG_ELLIPSOID_KEY => keys.wgs84 |= code == Some(EPSG_WGS84_ELLIPSOID),
            GEOG_CITATION_KEY => keys.wgs84 |= ascii().is_some_and(|c| mentions_wgs84(&c)),
            GT_RASTER_TYPE_KEY if location == 0 => {
                keys.pixel_is_point = value == RASTER_PIXEL_IS_POINT;
            }
            PCS_CITATION_KEY => pcs_citation = ascii(),
            GT_CITATION_KEY => gt_citation = ascii(),
            _ => {}
        }
    }
    keys.citation = pcs_citation.or(gt_citation);
    keys.wgs84 |= keys.citation.as_deref().is_some_and(mentions_wgs84);
    keys
}

fn geotransform(
    pixel_scale: Option<&[f64]>,
    tiepoint: Option<&[f64]>,
    model_transform: Option<&[f64]>,
    pixel_is_point: bool,
) -> Option<GeoTransform> {
    let mut transform = if let (Some(scale), Some(tie)) = (pixel_scale, tiepoint)
        && scale.len() >= 2
        && tie.len() >= 6
    {
        GeoTransform {
            x0: tie[3] - tie[0] * scale[0],
            dx: scale[0],
            y0: tie[4] + tie[1] * scale[1],
            dy: -scale[1],
        }
    } else if let Some(m) = model_transform
        && m.len() >= 8
        && m[1] == 0.0
        && m[4] == 0.0
    {
        GeoTransform {
            x0: m[3],
            dx: m[0],
            y0: m[7],
            dy: m[5],
        }
    } else {
        return None;
    };

    if pixel_is_point {
        transform.x0 -= transform.dx / 2.0;
        transform.y0 -= transform.dy / 2.0;
    }
    Some(transform)
}

/// Read a `rows × cols` window of band 1 as `f64`, decoding only intersecting tiles / strips.
pub fn read_window_f64(path: &Path, rows: Range<u64>, cols: Range<u64>) -> Result<ArrayD<f64>> {
    let mut decoder = open_decoder(path)?;
    let (width, height) = decoder.dimensions()?;
    let (width, height) = (u64::from(width), u64::from(height));

    if rows.end > height || cols.end > width || rows.start > rows.end || cols.start > cols.end {
        bail!(
            "window rows {rows:?} cols {cols:?} outside image {height}x{width} ({})",
            path.display()
        );
    }

    let layout = ChunkLayout::read(&mut decoder)?;
    let pixel_stride = layout.pixel_stride();

    let (chunk_w, chunk_h) = decoder.chunk_dimensions();
    let (chunk_w, chunk_h) = (u64::from(chunk_w).max(1), u64::from(chunk_h).max(1));
    let chunks_across = width.div_ceil(chunk_w);

    let out_rows = (rows.end - rows.start) as usize;
    let out_cols = (cols.end - cols.start) as usize;
    let mut out = Array2::<f64>::zeros((out_rows, out_cols));
    if out_rows == 0 || out_cols == 0 {
        return Ok(out.into_dyn());
    }

    for chunk_row in rows.start / chunk_h..=(rows.end - 1) / chunk_h {
        for chunk_col in cols.start / chunk_w..=(cols.end - 1) / chunk_w {
            let index = u32::try_from(chunk_row * chunks_across + chunk_col)
                .context("chunk index overflow")?;
            let (data, row_stride) = read_chunk_values(&mut decoder, &layout, path, index)?;

            let origin_row = chunk_row * chunk_h;
            let origin_col = chunk_col * chunk_w;
            let row_lo = rows.start.max(origin_row);
            let row_hi = rows.end.min(origin_row + chunk_h).min(height);
            let col_lo = cols.start.max(origin_col);
            let col_hi = cols.end.min(origin_col + chunk_w).min(width);

            for r in row_lo..row_hi {
                let src_row = (r - origin_row) * row_stride;
                let dst_row = (r - rows.start) as usize;
                for c in col_lo..col_hi {
                    let src = (src_row + (c - origin_col) * pixel_stride) as usize;
                    let value = *data.get(src).with_context(|| {
                        format!("chunk {index} shorter than expected ({})", path.display())
                    })?;
                    out[[dst_row, (c - cols.start) as usize]] = value;
                }
            }
        }
    }

    Ok(out.into_dyn())
}

/// Chunk geometry and encoding of band 1, read once per window.
struct ChunkLayout {
    chunk_w: u64,
    chunk_h: u64,
    samples_per_pixel: u64,
    planar: u16,
    compression: u16,
    predictor: u16,
    bits: u16,
    sample_format: u16,
    byte_order: ByteOrder,
    offsets: Vec<u64>,
    byte_counts: Vec<u64>,
}

impl ChunkLayout {
    fn read(decoder: &mut Decoder<BufReader<File>>) -> Result<Self> {
        let (chunk_w, chunk_h) = decoder.chunk_dimensions();
        let (offsets_tag, counts_tag) = match decoder.get_chunk_type() {
            ChunkType::Tile => (Tag::TileOffsets, Tag::TileByteCounts),
            ChunkType::Strip => (Tag::StripOffsets, Tag::StripByteCounts),
        };
        Ok(Self {
            chunk_w: u64::from(chunk_w).max(1),
            chunk_h: u64::from(chunk_h).max(1),
            samples_per_pixel: decoder
                .find_tag_unsigned::<u16>(Tag::SamplesPerPixel)?
                .unwrap_or(1)
                .max(1)
                .into(),
            planar: decoder
                .find_tag_unsigned(Tag::PlanarConfiguration)?
                .unwrap_or(1),
            compression: decoder
                .find_tag_unsigned(Tag::Compression)?
                .unwrap_or(COMPRESSION_NONE),
            predictor: decoder
                .find_tag_unsigned(Tag::Predictor)?
                .unwrap_or(PREDICTOR_NONE),
            bits: decoder
                .find_tag_unsigned_vec::<u16>(Tag::BitsPerSample)?
                .and_then(|v| v.first().copied())
                .unwrap_or(8),
            sample_format: decoder
                .find_tag_unsigned_vec::<u16>(Tag::SampleFormat)?
                .and_then(|v| v.first().copied())
                .unwrap_or(1),
            byte_order: decoder.byte_order(),
            offsets: decoder.get_tag_u64_vec(offsets_tag)?,
            byte_counts: decoder.get_tag_u64_vec(counts_tag)?,
        })
    }

    /// Samples between consecutive pixels of band 1 inside a decoded chunk.
    fn pixel_stride(&self) -> u64 {
        // Chunky (interleaved) layout carries every band in each chunk; planar puts band 1 first.
        if self.planar == PLANAR_SEPARATE {
            1
        } else {
            self.samples_per_pixel
        }
    }

    /// Whether a chunk rejected by the `tiff` crate can be decoded from its raw bytes.
    fn lzw_fallback_applies(&self) -> bool {
        self.compression == COMPRESSION_LZW
            && matches!(self.predictor, PREDICTOR_NONE | PREDICTOR_HORIZONTAL)
    }
}

/// Decode one chunk as `f64` samples, returning the values and the row stride (in samples).
///
/// `tiff` 0.11 rejects valid right-column LZW tiles ("no lzw end code found"), as found in
/// real-world geometry (angle) rasters; such chunks are decoded from their raw bytes instead.
fn read_chunk_values(
    decoder: &mut Decoder<BufReader<File>>,
    layout: &ChunkLayout,
    path: &Path,
    index: u32,
) -> Result<(Vec<f64>, u64)> {
    match decoder.read_chunk(index) {
        Ok(result) => {
            let (data_w, _) = decoder.chunk_data_dimensions(index);
            Ok((
                decoding_result_to_f64(result)?,
                u64::from(data_w) * layout.pixel_stride(),
            ))
        }
        Err(err) if layout.lzw_fallback_applies() => {
            let values = read_lzw_chunk_raw(decoder, layout, path, index).with_context(|| {
                format!(
                    "read chunk {index} of {} (tiff decoder: {err})",
                    path.display()
                )
            })?;
            Ok((values, layout.chunk_w * layout.pixel_stride()))
        }
        Err(err) => Err(err).with_context(|| format!("read chunk {index} of {}", path.display())),
    }
}

/// Decode an LZW chunk from its raw bytes into a `chunk_w`-wide (padded) sample grid.
fn read_lzw_chunk_raw(
    decoder: &Decoder<BufReader<File>>,
    layout: &ChunkLayout,
    path: &Path,
    index: u32,
) -> Result<Vec<f64>> {
    let offset = *layout
        .offsets
        .get(index as usize)
        .context("missing chunk offset")?;
    let count = *layout
        .byte_counts
        .get(index as usize)
        .context("missing chunk byte count")?;

    let mut compressed = vec![0u8; usize::try_from(count)?];
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut compressed)?;

    let mut raw = Vec::new();
    let result = weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
        .into_vec(&mut raw)
        .decode(&compressed);
    if let Err(err) = result.status {
        bail!("LZW decode: {err}");
    }

    let pixel_stride = usize::try_from(layout.pixel_stride())?;
    let samples_per_row = usize::try_from(layout.chunk_w)? * pixel_stride;
    let bytes_per_sample = usize::from(layout.bits / 8).max(1);
    // Tiles are always padded to full size; the last strip only holds the remaining rows.
    let (_, data_h) = decoder.chunk_data_dimensions(index);
    let rows = match decoder.get_chunk_type() {
        ChunkType::Tile => usize::try_from(layout.chunk_h)?,
        ChunkType::Strip => usize::try_from(data_h)?,
    };
    let expected = samples_per_row * rows * bytes_per_sample;
    // Tolerate short streams (zero-fill), as libtiff does.
    if raw.len() < expected {
        raw.resize(expected, 0);
    }

    let mut values =
        samples_from_bytes(&raw, layout.bits, layout.sample_format, layout.byte_order)?;
    if layout.predictor == PREDICTOR_HORIZONTAL {
        undo_horizontal_predictor(
            &mut values,
            samples_per_row,
            pixel_stride,
            layout.bits,
            layout.sample_format,
        );
    }
    Ok(values)
}

fn samples_from_bytes(
    raw: &[u8],
    bits: u16,
    sample_format: u16,
    byte_order: ByteOrder,
) -> Result<Vec<f64>> {
    macro_rules! decode {
        ($t:ty, $n:expr) => {
            raw.chunks_exact($n)
                .map(|b| {
                    let arr: [u8; $n] = b.try_into().expect("exact chunk");
                    (match byte_order {
                        ByteOrder::LittleEndian => <$t>::from_le_bytes(arr),
                        ByteOrder::BigEndian => <$t>::from_be_bytes(arr),
                    }) as f64
                })
                .collect()
        };
    }
    Ok(match (sample_format, bits) {
        (1, 8) => raw.iter().map(|&b| f64::from(b)).collect(),
        (2, 8) => raw.iter().map(|&b| f64::from(b as i8)).collect(),
        (1, 16) => decode!(u16, 2),
        (2, 16) => decode!(i16, 2),
        (1, 32) => decode!(u32, 4),
        (2, 32) => decode!(i32, 4),
        (3, 32) => decode!(f32, 4),
        (3, 64) => decode!(f64, 8),
        (format, bits) => bail!("unsupported sample format {format} / {bits} bits"),
    })
}

/// Undo TIFF horizontal differencing (predictor 2) on integer samples, with wrap-around.
fn undo_horizontal_predictor(
    values: &mut [f64],
    samples_per_row: usize,
    samples_per_pixel: usize,
    bits: u16,
    sample_format: u16,
) {
    let modulus = 2f64.powi(i32::from(bits));
    let signed = sample_format == 2;
    for row in values.chunks_mut(samples_per_row) {
        for i in samples_per_pixel..row.len() {
            let mut v = (row[i] + row[i - samples_per_pixel]).rem_euclid(modulus);
            if signed && v >= modulus / 2.0 {
                v -= modulus;
            }
            row[i] = v;
        }
    }
}

fn decoding_result_to_f64(result: DecodingResult) -> Result<Vec<f64>> {
    Ok(match result {
        DecodingResult::U8(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::U16(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::U32(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::U64(v) => v.into_iter().map(|x| x as f64).collect(),
        DecodingResult::I8(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::I16(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::I32(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::I64(v) => v.into_iter().map(|x| x as f64).collect(),
        DecodingResult::F16(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::F32(v) => v.into_iter().map(f64::from).collect(),
        DecodingResult::F64(v) => v,
        #[allow(unreachable_patterns)]
        _ => bail!("unsupported TIFF sample type"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiff::encoder::{TiffEncoder, colortype};

    fn write_gray16(
        path: &Path,
        width: u32,
        height: u32,
        rows_per_strip: u32,
        geo: bool,
        gdal_xml: Option<&str>,
        nodata: Option<&str>,
    ) -> Vec<u16> {
        let data: Vec<u16> = (0..width * height).map(|i| i as u16).collect();
        let file = File::create(path).unwrap();
        let mut encoder = TiffEncoder::new(file).unwrap();
        let mut image = encoder
            .new_image::<colortype::Gray16>(width, height)
            .unwrap();
        image.rows_per_strip(rows_per_strip).unwrap();
        if geo {
            let enc = image.encoder();
            enc.write_tag(Tag::ModelPixelScaleTag, &[60.0f64, 60.0, 0.0][..])
                .unwrap();
            enc.write_tag(
                Tag::ModelTiepointTag,
                &[0.0f64, 0.0, 0.0, 499980.0, 7400020.0, 0.0][..],
            )
            .unwrap();
            let keys: [u16; 16] = [
                1, 1, 0, 3, //
                1024, 0, 1, 1, //
                1025, 0, 1, 1, //
                3072, 0, 1, 32733,
            ];
            enc.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
        }
        if let Some(xml) = gdal_xml {
            image
                .encoder()
                .write_tag(Tag::from_u16_exhaustive(GDAL_METADATA_TAG), xml)
                .unwrap();
        }
        if let Some(nd) = nodata {
            image.encoder().write_tag(Tag::GdalNodata, nd).unwrap();
        }
        image.write_data(&data).unwrap();
        data
    }

    const GDAL_XML: &str = "<GDALMetadata>\n  <Item name=\"OFFSET\" sample=\"0\" role=\"offset\">150</Item>\n  <Item name=\"SCALE\" sample=\"0\" role=\"scale\">0.005</Item>\n  <Item name=\"OTB_VERSION\">9.1.0</Item>\n</GDALMetadata>\n";

    #[test]
    fn parses_gdal_metadata_scale_offset_and_items() {
        let parsed = parse_gdal_metadata(GDAL_XML);
        assert_eq!(parsed.scale, Some(0.005));
        assert_eq!(parsed.offset, Some(150.0));
        assert_eq!(parsed.items["OTB_VERSION"], Value::String("9.1.0".into()));
        assert!(!parsed.items.contains_key("SCALE"));
    }

    #[test]
    fn parses_geokeys_epsg_and_citation() {
        let dir = [
            1, 1, 0, 4, //
            1024, 0, 1, 1, //
            1026, 34737, 22, 0, //
            2054, 0, 1, 9102, //
            3072, 0, 1, 32733,
        ];
        let keys = parse_geokeys(&dir, "WGS 84 / UTM zone 33S|WGS 84|");
        assert_eq!(keys.epsg(), Some(32733));
        assert!(keys.is_projected());
        assert_eq!(keys.citation.as_deref(), Some("WGS 84 / UTM zone 33S"));
        assert!(!keys.pixel_is_point);
    }

    #[test]
    fn derives_utm_epsg_from_user_defined_projected_crs() {
        // GeoKeys as written for real-world geometry rasters (user-defined PCS, UTM 33S projection).
        let dir = [
            1, 1, 0, 6, //
            1024, 0, 1, 1, //
            1026, 34737, 22, 0, //
            2048, 0, 1, 32767, //
            2050, 0, 1, 32767, //
            3072, 0, 1, 32767, //
            3074, 0, 1, 16133,
        ];
        let keys = parse_geokeys(&dir, "WGS 84 / UTM zone 33S|");
        assert_eq!(keys.epsg(), Some(32733));

        let north = [
            1, 1, 0, 3, 1024, 0, 1, 1, 2048, 0, 1, 4326, 3074, 0, 1, 16031,
        ];
        assert_eq!(parse_geokeys(&north, "").epsg(), Some(32631));

        // Unknown datum: do not guess.
        let unknown = [1, 1, 0, 2, 1024, 0, 1, 1, 3074, 0, 1, 16133];
        assert_eq!(parse_geokeys(&unknown, "").epsg(), None);
    }

    #[test]
    fn geographic_crs_is_not_projected() {
        let dir = [1, 1, 0, 2, 1024, 0, 1, 2, 2048, 0, 1, 4326];
        let keys = parse_geokeys(&dir, "");
        assert!(!keys.is_projected());
        assert_eq!(keys.epsg(), Some(4326));
    }

    #[test]
    fn geotransform_from_scale_and_tiepoint() {
        let t = geotransform(
            Some(&[60.0, 60.0, 0.0]),
            Some(&[0.0, 0.0, 0.0, 499980.0, 7400020.0, 0.0]),
            None,
            false,
        )
        .unwrap();
        assert_eq!(t.x_centers(&(0..2)), vec![500010.0, 500070.0]);
        assert_eq!(t.y_centers(&(0..1)), vec![7399990.0]);
    }

    #[test]
    fn probes_and_reads_stripped_tiff_across_strips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tif");
        let data = write_gray16(&path, 7, 10, 3, true, Some(GDAL_XML), Some("65535"));

        let meta = probe_tiff(&path).unwrap();
        assert_eq!((meta.width, meta.height), (7, 10));
        assert_eq!((meta.chunk_width, meta.chunk_height), (7, 3));
        assert_eq!(meta.dtype, "uint16");
        assert_eq!(meta.scale, Some(0.005));
        assert_eq!(meta.offset, Some(150.0));
        assert_eq!(meta.nodata, Some(65535.0));
        assert_eq!(meta.crs.as_deref(), Some("EPSG:32733"));
        assert!(meta.projected);
        assert_eq!(meta.transform.unwrap().x0, 499980.0);

        // Window spanning strips 0..=3 including the short last strip.
        let window = read_window_f64(&path, 2..10, 1..5).unwrap();
        assert_eq!(window.shape(), &[8, 4]);
        for r in 0..8 {
            for c in 0..4 {
                let expected = f64::from(data[(r + 2) * 7 + c + 1]);
                assert_eq!(window[[r, c]], expected, "at {r},{c}");
            }
        }
    }

    #[test]
    fn probe_without_geo_tags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.tif");
        write_gray16(&path, 4, 4, 4, false, None, None);
        let meta = probe_tiff(&path).unwrap();
        assert!(meta.transform.is_none());
        assert!(meta.crs.is_none());
        assert!(meta.scale.is_none());
        assert!(meta.nodata.is_none());
    }

    #[test]
    fn rejects_out_of_bounds_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tif");
        write_gray16(&path, 4, 4, 2, false, None, None);
        assert!(read_window_f64(&path, 0..5, 0..4).is_err());
    }

    use crate::cog::fixture::{
        self, Codec, GeoKeys, GeoTiffSpec, HEIGHT, Layout, Pixels, WIDTH, write_geotiff,
    };

    const CODECS: [Codec; 4] = [Codec::None, Codec::Lzw, Codec::Deflate, Codec::Zstd];
    const LAYOUTS: [Layout; 3] = [
        Layout::Tiled(16),
        Layout::Stripped(5),
        Layout::Stripped(HEIGHT),
    ];

    /// Windows covering full tiles, tile / strip boundaries and the partial bottom-right corner.
    const WINDOWS: [(Range<u64>, Range<u64>); 4] = [
        (0..36, 0..40),
        (10..35, 13..39),
        (31..36, 33..40),
        (15..17, 15..17),
    ];

    fn expected_u16(rows: &Range<u64>, cols: &Range<u64>) -> Vec<f64> {
        rows.clone()
            .flat_map(|r| cols.clone().map(move |c| (r, c)))
            .map(|(r, c)| f64::from(fixture::value_u16(r as u32, c as u32)))
            .collect()
    }

    /// The hand-written fixture TIFFs decode identically with the `tiff` crate
    /// (contiguous layouts). LZW tiles are skipped: the crate rejects their right-edge
    /// tiles, see [`right_edge_lzw_tiles_rejected_by_tiff_crate_are_recovered`].
    #[test]
    fn fixture_writer_agrees_with_tiff_crate() {
        let dir = tempfile::tempdir().unwrap();
        for codec in CODECS {
            for layout in LAYOUTS {
                if codec == Codec::Lzw && matches!(layout, Layout::Tiled(_)) {
                    continue;
                }
                let path = dir.path().join(format!("{codec:?}_{layout:?}.tif"));
                let spec = GeoTiffSpec::utm33s(Pixels::u16_pattern(WIDTH, HEIGHT), layout, codec);
                write_geotiff(&path, &spec);

                let mut decoder = open_decoder(&path).unwrap();
                let image = decoding_result_to_f64(decoder.read_image().unwrap()).unwrap();
                assert_eq!(
                    image,
                    expected_u16(&(0..u64::from(HEIGHT)), &(0..u64::from(WIDTH))),
                    "{codec:?} {layout:?}"
                );
            }
        }
    }

    /// Exact window reads for every codec, chunk layout and planar configuration.
    #[test]
    fn reads_windows_exactly_for_every_codec_and_layout() {
        let dir = tempfile::tempdir().unwrap();
        for codec in CODECS {
            for layout in LAYOUTS {
                for planar_separate in [false, true] {
                    let path = dir
                        .path()
                        .join(format!("{codec:?}_{layout:?}_{planar_separate}.tif"));
                    let mut spec =
                        GeoTiffSpec::utm33s(Pixels::u16_pattern(WIDTH, HEIGHT), layout, codec);
                    spec.planar_separate = planar_separate;
                    write_geotiff(&path, &spec);

                    for (rows, cols) in WINDOWS {
                        let window = read_window_f64(&path, rows.clone(), cols.clone())
                            .unwrap_or_else(|e| {
                                panic!("{codec:?} {layout:?} planar2={planar_separate}: {e:#}")
                            });
                        assert_eq!(
                            window.iter().copied().collect::<Vec<_>>(),
                            expected_u16(&rows, &cols),
                            "{codec:?} {layout:?} planar2={planar_separate} window {rows:?} x {cols:?}"
                        );
                    }
                }
            }
        }
    }

    /// LZW tiles with planar configuration 2 and 128² tiles over a non-square tile grid,
    /// as found in real-world geometry rasters.
    #[test]
    fn planar_separate_lzw_tiles_match_expected_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("geometry.tif");
        let (w, h) = (300, 200);
        let mut spec =
            GeoTiffSpec::utm33s(Pixels::u16_pattern(w, h), Layout::Tiled(128), Codec::Lzw);
        spec.width = w;
        spec.height = h;
        spec.planar_separate = true;
        write_geotiff(&path, &spec);

        let full = read_window_f64(&path, 0..200, 0..300).unwrap();
        assert_eq!(
            full.iter().copied().collect::<Vec<_>>(),
            expected_u16(&(0..200), &(0..300))
        );
    }

    /// Regression: `tiff` 0.11 fails with "no lzw end code found" on right-column LZW tiles
    /// (except the bottom-right one), as in real-world geometry rasters; the raw fallback decodes them.
    #[test]
    fn right_edge_lzw_tiles_rejected_by_tiff_crate_are_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lzw_tiles.tif");
        let spec = GeoTiffSpec::utm33s(
            Pixels::u16_pattern(WIDTH, HEIGHT),
            Layout::Tiled(16),
            Codec::Lzw,
        );
        write_geotiff(&path, &spec);

        // Precondition documenting the upstream bug: right-column tile 2 is rejected.
        let mut decoder = open_decoder(&path).unwrap();
        assert!(
            decoder.read_chunk(2).is_err(),
            "tiff crate now decodes right-edge LZW tiles: the raw fallback may be removable"
        );

        let window = read_window_f64(&path, 0..36, 30..40).unwrap();
        assert_eq!(
            window.iter().copied().collect::<Vec<_>>(),
            expected_u16(&(0..36), &(30..40))
        );
    }

    #[test]
    fn horizontal_predictor_is_undone_in_raw_chunks() {
        let mut values = vec![10.0, 1.0, 1.0, 65535.0, 5.0, 0.0];
        undo_horizontal_predictor(&mut values, 3, 1, 16, 1);
        assert_eq!(values, vec![10.0, 11.0, 12.0, 65535.0, 4.0, 4.0]);
    }

    #[test]
    fn probes_fixture_user_defined_crs_and_gdal_tags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("geometry.tif");
        let mut spec = GeoTiffSpec::utm33s(
            Pixels::u16_pattern(WIDTH, HEIGHT),
            Layout::Tiled(16),
            Codec::Zstd,
        )
        .scale_offset(0.25, -3.0)
        .nodata("65535");
        spec.geokeys = Some(GeoKeys::user_defined_utm(16133, "WGS 84 / UTM zone 33S"));
        write_geotiff(&path, &spec);

        let meta = probe_tiff(&path).unwrap();
        assert_eq!((meta.width, meta.height), (40, 36));
        assert_eq!((meta.chunk_width, meta.chunk_height), (16, 16));
        assert_eq!(meta.compression, "zstd");
        assert_eq!(meta.dtype, "uint16");
        assert_eq!(meta.scale, Some(0.25));
        assert_eq!(meta.offset, Some(-3.0));
        assert_eq!(meta.nodata, Some(65535.0));
        assert_eq!(meta.crs.as_deref(), Some("EPSG:32733"));
        assert_eq!(meta.crs_citation.as_deref(), Some("WGS 84 / UTM zone 33S"));
        assert!(meta.projected);
        let t = meta.transform.unwrap();
        assert_eq!(
            (t.x0, t.dx, t.y0, t.dy),
            (499_980.0, 60.0, 7_400_020.0, -60.0)
        );
    }
}
