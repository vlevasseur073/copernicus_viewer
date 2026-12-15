use copernicus_viewer::display::{AttributeNode, InspectorView, parse_root_attributes};
use copernicus_viewer::plot::{
    FlagSelection, PlotData, PlotRequest, load_plot_data, parse_cf_flags,
};
#[cfg(feature = "safe")]
use copernicus_viewer::product::Product;
use copernicus_viewer::product::open_product;
use copernicus_viewer::zarr::ZarrNodeKind;

#[test]
fn opens_sample_product_and_loads_plot() {
    let path = std::path::Path::new("sample_data/S03OLCEFR_sample.zarr");
    if !path.exists() {
        eprintln!("sample data missing — run: cargo run --example create_sample_zarr");
        return;
    }

    let product = open_product("sample_data/S03OLCEFR_sample.zarr").expect("open store");
    let node = product
        .tree()
        .root
        .find_by_path("/measurements/image/oa01_radiance")
        .expect("find array");

    let request = PlotRequest::new("/measurements/image/oa01_radiance");
    let loaded = load_plot_data(&product, &product.tree().root, &node.kind, &request, None)
        .expect("load plot");
    assert!(matches!(loaded.plot, PlotData::Heatmap { .. }));
    assert!(loaded.stats.finite_count > 0);
    assert!(!loaded.preview.rows.is_empty());
    assert!(loaded.georef.is_some());
    let georef = loaded.georef.unwrap();
    assert!(georef.x_coords.is_some());
    assert!(georef.y_coords.is_some());
}

#[test]
fn parses_root_attribute_tree() {
    let path = std::path::Path::new("sample_data/S03OLCEFR_sample.zarr");
    if !path.exists() {
        return;
    }

    let product = open_product("sample_data/S03OLCEFR_sample.zarr").expect("open store");
    let root = &product.tree().root;

    let tree = parse_root_attributes(root, None).expect("root attrs");
    assert!(tree.iter().any(|node| matches!(
        node,
        AttributeNode::Scalar { name, .. } if name == "stac_version"
    )));
    assert!(tree.iter().any(|node| matches!(
        node,
        AttributeNode::Group { name, .. } if name == "properties"
    )));

    let view = InspectorView::from_node(root, "sample");
    assert!(view.root_attributes.is_some());
    assert!(view.footprint.is_some());
}

#[test]
fn parses_product_footprint_from_sample() {
    let path = std::path::Path::new("sample_data/S03OLCEFR_sample.zarr");
    if !path.exists() {
        return;
    }

    let product = open_product("sample_data/S03OLCEFR_sample.zarr").expect("open store");
    let root = &product.tree().root;
    let ZarrNodeKind::Group { attributes, .. } = &root.kind else {
        panic!("root group");
    };

    let footprint =
        copernicus_viewer::display::parse_product_footprint(attributes).expect("footprint");
    assert!(footprint.west() < footprint.east());
    assert!(footprint.south() < footprint.north());
}

#[test]
fn loads_bitmask_flag_plot() {
    let path = std::path::Path::new("sample_data/S03OLCEFR_sample.zarr");
    if !path.exists() {
        return;
    }

    let product = open_product("sample_data/S03OLCEFR_sample.zarr").expect("open store");
    let node = product
        .tree()
        .root
        .find_by_path("/measurements/image/qa_flags")
        .expect("find qa_flags");

    let ZarrNodeKind::Array {
        attributes,
        fill_value,
        ..
    } = &node.kind
    else {
        panic!("qa_flags should be an array");
    };
    let flags = parse_cf_flags(attributes, fill_value.as_ref()).expect("cf flags");
    assert!(flags.uses_bitmasks());
    assert_eq!(flags.meanings.len(), 4);

    let request = PlotRequest {
        array_path: "/measurements/image/qa_flags".to_string(),
        slice_indices: vec![],
        flag_selection: FlagSelection::Flag(2), // cloud bit
        resolution_percent: 100,
        sample_stride: 1,
    };
    let loaded = load_plot_data(&product, &product.tree().root, &node.kind, &request, None)
        .expect("load flag plot");

    let PlotData::Heatmap { binary, values, .. } = loaded.plot else {
        panic!("expected binary heatmap");
    };
    assert!(binary);
    assert!(values.iter().any(|v| (*v - 1.0).abs() < f32::EPSILON));
    assert!(values.iter().any(|v| (*v - 0.0).abs() < f32::EPSILON));
}

#[test]
fn loads_cf_decoded_plot() {
    let path = std::path::Path::new("sample_data/S03OLCEFR_sample.zarr");
    if !path.exists() {
        eprintln!("sample data missing — run: cargo run --example create_sample_zarr");
        return;
    }

    let product = open_product("sample_data/S03OLCEFR_sample.zarr").expect("open store");
    let Some(node) = product.tree().root.find_by_path("/measurements/image/lst") else {
        eprintln!("packed lst missing — run: cargo run --example create_sample_zarr");
        return;
    };

    let request = PlotRequest::new("/measurements/image/lst");
    let loaded = load_plot_data(&product, &product.tree().root, &node.kind, &request, None)
        .expect("load cf-decoded plot");

    assert!(matches!(loaded.plot, PlotData::Heatmap { .. }));
    assert!(loaded.stats.finite_count > 0);
    assert!(loaded.stats.nan_count > 0);

    let min = loaded.stats.min.expect("decoded min");
    let max = loaded.stats.max.expect("decoded max");
    assert!((min - 273.15).abs() < 1e-6, "min was {min}");
    assert!((max - 275.15).abs() < 1e-6, "max was {max}");
}

#[cfg(feature = "safe")]
#[test]
fn opens_sl_lst_safe_when_present() {
    let path = std::path::Path::new(
        "/home/vincent/Data/SLSTR/S3A_SL_2_LST____20260622T102053_20260622T102353_20260622T123949_0179_141_008_2160_PS1_O_NR_005.SEN3",
    );
    if !path.exists() {
        return;
    }

    let product = open_product(path.to_str().unwrap()).expect("open safe");
    assert!(matches!(product, Product::Safe(_)));
    assert!(
        product
            .tree()
            .root
            .find_by_path("/measurements/lst")
            .is_some()
    );

    let node = product
        .tree()
        .root
        .find_by_path("/measurements/lst")
        .unwrap();
    let request = PlotRequest::new("/measurements/lst");
    let loaded = load_plot_data(&product, &product.tree().root, &node.kind, &request, None)
        .expect("plot lst from safe");
    assert!(matches!(loaded.plot, PlotData::Heatmap { .. }));
}

#[cfg(feature = "cog")]
#[path = "../src/cog/fixture.rs"]
mod cog_fixture;

/// Open the miniature COG-tree fixture product (tiled ZSTD, Deflate / uncompressed strips,
/// LZW planar-2 tiles, user-defined GeoKeys, …) and push every array through the plot pipeline.
#[cfg(feature = "cog")]
#[test]
fn opens_and_plots_cog_tree_product() {
    use copernicus_viewer::display::parse_product_footprint;

    let dir = tempfile::tempdir().unwrap();
    let path = cog_fixture::build_cog_tree_product(dir.path());
    let product = open_product(path.to_str().unwrap()).expect("open cog tree");
    let root = &product.tree().root;

    let ZarrNodeKind::Group { attributes } = &root.kind else {
        panic!("root is a group");
    };
    let footprint = parse_product_footprint(attributes).expect("footprint from attrs.json");
    assert_eq!(footprint.bbox, [14.9998, -24.5018, 16.0835, -23.5063]);
    assert_eq!(
        footprint.product_id.as_deref(),
        Some(cog_fixture::PRODUCT_NAME)
    );

    let mut plotted = Vec::new();
    root.visit_nodes(&mut |node| {
        if !node.is_array() {
            return;
        }
        let request = PlotRequest::new(&node.path);
        let loaded = load_plot_data(&product, root, &node.kind, &request, None)
            .unwrap_or_else(|e| panic!("plot {}: {e:#}", node.path));
        let georef = loaded.georef.expect("georef");
        let expected_crs = if node.path.ends_with("detector_footprint_mask_swir_2") {
            "EPSG:32644"
        } else {
            "EPSG:32733"
        };
        assert_eq!(georef.crs.as_deref(), Some(expected_crs), "{}", node.path);
        assert_eq!(georef.x_unit.as_deref(), Some("m"), "{}", node.path);
        assert!(georef.x_coords.is_some() && georef.y_coords.is_some());

        match &loaded.plot {
            PlotData::Heatmap { .. } => {}
            PlotData::Message(msg)
                if node.path == "/measurements/water_surface_temperature"
                    && msg.contains("no finite values") => {}
            other => panic!("{}: unexpected plot {other:?}", node.path),
        }
        plotted.push(node.path.clone());
    });
    plotted.sort();
    assert_eq!(plotted, cog_fixture::fixture_array_paths());

    // LST: exact CF decoding and nodata masking at full resolution.
    let lst = root
        .find_by_path("/measurements/land_surface_temperature")
        .unwrap();
    let loaded = load_plot_data(
        &product,
        root,
        &lst.kind,
        &PlotRequest::new(&lst.path),
        None,
    )
    .unwrap();
    let decode = |r: u32, c: u32| {
        f64::from(cog_fixture::value_u16(r, c)) * cog_fixture::LST_SCALE + cog_fixture::LST_OFFSET
    };
    assert_eq!(loaded.stats.nan_count, cog_fixture::LST_NODATA_PIXELS.len());
    let (min, max) = (loaded.stats.min.unwrap(), loaded.stats.max.unwrap());
    assert!((min - decode(0, 2)).abs() < 1e-9, "min {min}");
    assert!((max - decode(35, 38)).abs() < 1e-9, "max {max}");
    let georef = loaded.georef.unwrap();
    assert_eq!(
        georef.x_coords.as_ref().unwrap()[0],
        cog_fixture::X0 + cog_fixture::PIXEL_SIZE / 2.0
    );

    // Geometry raster: LZW tiles with planar configuration 2 decode to the exact pattern.
    let values = product
        .read_array_subset_f64("/conditions/geometry/solar_zenith_angle", &[0..36, 0..40])
        .unwrap();
    for r in 0..36u32 {
        for c in 0..40u32 {
            assert_eq!(
                values[[r as usize, c as usize]],
                f64::from(cog_fixture::value_u16(r, c))
            );
        }
    }
}
