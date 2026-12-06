//! `wcs::Wcs` against astropy.wcs (WCSLIB) on fits-test-cases' WCS fixtures:
//! the `wcs/wcs_proj_*` projection fixtures, with pixel -> world and
//! world -> pixel truth on a grid, and the earlier `wcs/*` and
//! `scirs/wcs_tan_*` fixtures' truth points. Skipped without the corpus.
//!
//! Run with `--nocapture` to see the largest differences from astropy per
//! fixture.

use std::path::{Path, PathBuf};

use fitsio_pure::hdu::{parse_fits, Hdu};
use fitsio_pure::wcs::{Wcs, WcsError, WcsKeys};
use serde_json::Value as Json;

fn corpus_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("FITS_TEST_CASES") {
        return Some(PathBuf::from(dir));
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fits-test-cases");
    dir.join("wcs").is_dir().then_some(dir)
}

const PROJECTION_FIXTURES: [&str; 13] = [
    "wcs_proj_tan",
    "wcs_proj_sin_slant",
    "wcs_proj_arc_pole",
    "wcs_proj_zea",
    "wcs_proj_stg_lonpole",
    "wcs_proj_car_wide",
    "wcs_proj_ait_wide",
    "wcs_proj_mer",
    "wcs_proj_cea_lonpole",
    "wcs_proj_tan_sip_inverse",
    "wcs_proj_tan_sip_forward",
    "wcs_proj_vrad_stokes",
    "wcs_proj_wave_swapped",
];

/// Tolerances against astropy: 1e-9° on the sky, 1e-6 px.
const DEGREES: f64 = 1e-9;
const PIXELS: f64 = 1e-6;

/// `<dir>/<name>.fits`'s primary HDU and `<name>.wcs.json`.
fn load(dir: &Path, name: &str) -> (Hdu, Json) {
    let bytes = std::fs::read(dir.join(format!("{name}.fits"))).unwrap();
    let hdu = parse_fits(&bytes).unwrap().hdus.remove(0);
    let json = std::fs::read(dir.join(format!("{name}.wcs.json"))).unwrap();
    (hdu, serde_json::from_slice(&json).unwrap())
}

fn floats(v: &Json) -> Vec<f64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_f64().unwrap())
        .collect()
}

/// The largest difference between two world points: the angle between the
/// celestial positions (degrees, small-angle), and the relative difference
/// of every other axis.
fn world_difference(wcs: &Wcs, a: &[f64], b: &[f64]) -> (f64, f64) {
    let mut sky = 0.0;
    let mut other: f64 = 0.0;
    let celestial = wcs.celestial_axes();
    if let Some((lon, lat)) = celestial {
        let dlon = (a[lon] - b[lon] + 540.0).rem_euclid(360.0) - 180.0;
        let cos = b[lat].to_radians().cos();
        sky = (dlon * cos).hypot(a[lat] - b[lat]);
    }
    for i in 0..a.len() {
        if celestial.is_some_and(|(lon, lat)| i == lon || i == lat) {
            continue;
        }
        let scale = a[i].abs().max(b[i].abs());
        if scale > 0.0 {
            other = other.max((a[i] - b[i]).abs() / scale);
        }
    }
    (sky, other)
}

fn pixel_difference(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max)
}

/// The largest differences from astropy found in one fixture.
#[derive(Default, Debug)]
struct Worst {
    sky: f64,
    other: f64,
    pixel: f64,
    round_trip: f64,
    refused: usize,
    /// `world_to_pixel_sip_inverse` against astropy's `sip_foc2pix`.
    raw_ap: f64,
}

/// Every truth point of every projection fixture, in both directions, to
/// 1e-9° and 1e-6 px (world -> pixel against `all_world2pix`, and the raw
/// `AP`/`BP` inverse against `sip_foc2pix`); where astropy has no answer
/// (outside the projection's domain), an error. The native pole and
/// `LONPOLE` are WCSLIB's.
#[test]
fn projections_match_astropy() {
    let Some(dir) = corpus_dir() else {
        return;
    };
    for name in PROJECTION_FIXTURES {
        let (hdu, truth) = load(&dir.join("wcs"), name);
        let keys = WcsKeys::from_hdu(&hdu, None).unwrap().unwrap();
        let wcs = Wcs::new(&keys).unwrap_or_else(|e| panic!("{name}: {e}"));
        let lonpole = truth["lonpole"].as_f64().unwrap();
        let latpole = truth["latpole"].as_f64().unwrap();
        assert!(
            (wcs.lonpole().unwrap() - lonpole).abs() < 1e-9,
            "{name} LONPOLE {:?} vs {lonpole}",
            wcs.lonpole()
        );
        assert!(
            (wcs.native_pole().unwrap().1 - latpole).abs() < 1e-9,
            "{name} native pole {:?} vs LATPOLE {latpole}",
            wcs.native_pole()
        );
        let mut worst = Worst::default();
        for point in truth["pixel_to_world"].as_array().unwrap() {
            let pixel = floats(&point["pixel"]);
            let got = wcs.pixel_to_world(&pixel);
            if point["world"].is_null() {
                assert_eq!(got, Err(WcsError::OutOfDomain), "{name} pixel {pixel:?}");
                worst.refused += 1;
                continue;
            }
            let want = floats(&point["world"]);
            let got = got.unwrap_or_else(|e| panic!("{name} pixel {pixel:?}: {e}"));
            let (sky, other) = world_difference(&wcs, &got, &want);
            assert!(
                sky < DEGREES && other < 1e-12,
                "{name} pixel {pixel:?}: {got:?} vs astropy {want:?}"
            );
            worst.sky = worst.sky.max(sky);
            worst.other = worst.other.max(other);
            // And back, to the pixel it came from.
            let back = wcs.world_to_pixel(&got).unwrap();
            worst.round_trip = worst.round_trip.max(pixel_difference(&back, &pixel));
        }
        for point in truth["world_to_pixel"].as_array().unwrap() {
            let world = floats(&point["world"]);
            let got = wcs.world_to_pixel(&world);
            // The header's AP/BP alone, as astropy's sip_foc2pix gives it.
            if let Some(ap) = point.get("pixel_ap") {
                let raw = wcs.world_to_pixel_sip_inverse(&world).unwrap();
                let d = pixel_difference(&raw, &floats(ap));
                assert!(
                    d < PIXELS,
                    "{name} world {world:?} AP/BP: {raw:?} vs {ap:?}"
                );
                worst.raw_ap = worst.raw_ap.max(d);
            }
            // astropy's all_world2pix.
            let want = &point["pixel"];
            if want.is_null() {
                assert_eq!(got, Err(WcsError::OutOfDomain), "{name} world {world:?}");
                worst.refused += 1;
                continue;
            }
            let want = floats(want);
            let got = got.unwrap_or_else(|e| panic!("{name} world {world:?}: {e}"));
            let d = pixel_difference(&got, &want);
            assert!(
                d < PIXELS,
                "{name} world {world:?}: {got:?} vs astropy {want:?}"
            );
            worst.pixel = worst.pixel.max(d);
        }
        assert!(
            worst.round_trip < PIXELS,
            "{name} round trip {}",
            worst.round_trip
        );
        println!("{name}: {worst:?}");
    }
}

/// Without `AP`/`BP`, world -> pixel inverts `A`/`B` exactly, as astropy's
/// `all_world2pix` does.
#[test]
fn sip_without_inverse_matches_all_world2pix() {
    let Some(dir) = corpus_dir() else {
        return;
    };
    let (hdu, truth) = load(&dir.join("wcs"), "wcs_proj_tan_sip_inverse");
    let mut keys = WcsKeys::from_hdu(&hdu, None).unwrap().unwrap();
    let sip = keys.sip.as_mut().unwrap();
    (sip.ap, sip.bp) = (None, None);
    let wcs = Wcs::new(&keys).unwrap();
    let mut worst: f64 = 0.0;
    for point in truth["world_to_pixel"].as_array().unwrap() {
        let world = floats(&point["world"]);
        let want = floats(&point["pixel"]);
        let got = wcs.world_to_pixel(&world).unwrap();
        worst = worst.max(pixel_difference(&got, &want));
    }
    assert!(worst < PIXELS, "{worst}");
    println!("wcs_proj_tan_sip_inverse without AP/BP: {worst:e} px");
}

/// The earlier fixtures' truth points: `wcs/*` (PC x CDELT, CROTA2,
/// TAN-SIP, a RA/DEC/FREQ cube) and `scirs/wcs_tan_*`, pixel -> world to
/// 1e-9°, and back to the pixel to 1e-6 px. The `wcs_tan_sip` fixture's
/// AP/BP are random, not an inverse, so its round trip shows that
/// `world_to_pixel` refines them on A/B, as `all_world2pix` does, where
/// AP/BP alone are 0.52 px out.
#[test]
fn earlier_fixtures_match_astropy() {
    let Some(dir) = corpus_dir() else {
        return;
    };
    let fixtures = [
        ("wcs", "wcs_pc_cdelt"),
        ("wcs", "wcs_crota2"),
        ("wcs", "wcs_tan_sip"),
        ("wcs", "wcs_sin_freq_cube"),
        ("scirs", "wcs_tan_cd_hst"),
        ("scirs", "wcs_tan_cd_wide"),
        ("scirs", "wcs_tan_pc_cdelt"),
    ];
    for (sub, name) in fixtures {
        let (hdu, truth) = load(&dir.join(sub), name);
        let keys = WcsKeys::from_hdu(&hdu, None).unwrap().unwrap();
        let wcs = Wcs::new(&keys).unwrap_or_else(|e| panic!("{name}: {e}"));
        let points = match truth.get("wcs") {
            Some(entries) => entries[0]["points"].clone(),
            None => truth["points"].clone(),
        };
        let mut worst = Worst::default();
        for point in points.as_array().unwrap() {
            let pixel = floats(&point["pixel"]);
            let want = floats(&point["world"]);
            let got = wcs.pixel_to_world(&pixel).unwrap();
            let (sky, other) = world_difference(&wcs, &got, &want);
            assert!(
                sky < DEGREES && other < 1e-12,
                "{name} pixel {pixel:?}: {got:?} vs astropy {want:?}"
            );
            worst.sky = worst.sky.max(sky);
            worst.other = worst.other.max(other);
            let back = wcs.world_to_pixel(&want).unwrap();
            let d = pixel_difference(&back, &pixel);
            assert!(d < PIXELS, "{name} world {want:?}: {back:?} vs {pixel:?}");
            worst.round_trip = worst.round_trip.max(d);
            let raw = wcs.world_to_pixel_sip_inverse(&want).unwrap();
            worst.raw_ap = worst.raw_ap.max(pixel_difference(&raw, &pixel));
        }
        println!("{name}: {worst:?}");
    }
}

/// A WCS this module can't compute is an error, never a wrong answer.
#[test]
fn unsupported_wcs_are_refused() {
    let Some(dir) = corpus_dir() else {
        return;
    };
    let (hdu, _) = load(&dir.join("wcs"), "wcs_proj_tan");
    let base = WcsKeys::from_hdu(&hdu, None).unwrap().unwrap();
    let refused = |edit: &dyn Fn(&mut WcsKeys)| {
        let mut keys = base.clone();
        edit(&mut keys);
        Wcs::new(&keys)
    };
    let projection = |code: &'static str| {
        move |k: &mut WcsKeys| k.celestial.as_mut().unwrap().projection = code.into()
    };
    for code in ["AZP", "ZPN", "TPV", "HPX", "COE", "MOL", "XYZ"] {
        assert!(
            matches!(refused(&projection(code)), Err(WcsError::Unsupported(_))),
            "{code}"
        );
    }
    let pv =
        |axis, m, value| move |k: &mut WcsKeys| k.pv.push(fitsio_pure::wcs::Pv { axis, m, value });
    // TAN takes no parameters; SCAMP's TPV-style PV terms are refused.
    assert!(matches!(
        refused(&pv(2, 1, 1e-3)),
        Err(WcsError::Unsupported(_))
    ));
    // Moving the reference point off the native origin.
    assert!(matches!(
        refused(&pv(1, 1, 10.0)),
        Err(WcsError::Unsupported(_))
    ));
    assert!(matches!(
        refused(&pv(1, 2, 45.0)),
        Err(WcsError::Unsupported(_))
    ));
    // Restating the defaults is fine.
    assert!(refused(&pv(1, 2, 90.0)).is_ok());
    // Lookup-table distortion.
    assert!(matches!(
        refused(&|k: &mut WcsKeys| k.distortion.push("CPDIS1".into())),
        Err(WcsError::Unsupported(_))
    ));
    // A singular linear part.
    assert!(matches!(
        refused(&|k: &mut WcsKeys| k.cd = vec![1.0, 2.0, 2.0, 4.0]),
        Err(WcsError::Invalid(_))
    ));
    // The wrong number of coordinates.
    let wcs = Wcs::new(&base).unwrap();
    assert_eq!(
        wcs.pixel_to_world(&[1.0]),
        Err(WcsError::Axes {
            expected: 2,
            got: 1
        })
    );
}
