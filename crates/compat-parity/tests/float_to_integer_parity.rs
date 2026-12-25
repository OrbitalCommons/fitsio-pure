//! Floats written to integer images and table columns, against cfitsio: it
//! truncates them where there is no scaling, and rounds them where there is.

use std::path::Path;

use fitsio_pure::compat;

/// What to write a float to.
#[derive(Clone, Copy, Debug)]
struct Target {
    column: bool,
    /// Which of `types`.
    kind: usize,
    /// The `BSCALE` and `BZERO`, or `TSCAL1` and `TZERO1`, to give it.
    scaling: Option<(f64, f64)>,
    /// Whether to write an `f32` rather than an `f64`.
    single: bool,
}

/// The least and greatest value of each integer type.
const RANGES: [(f64, f64); 8] = [
    (0.0, 255.0),
    (-128.0, 127.0),
    (-32_768.0, 32_767.0),
    (0.0, 65_535.0),
    (-2_147_483_648.0, 2_147_483_647.0),
    (0.0, 4_294_967_295.0),
    (-9.2e18, 9.2e18),
    (0.0, 9.2e18),
];

macro_rules! write_floats {
    ($name:ident, $fitsio:ident) => {
        /// Write `value` to a new file, or give the cfitsio status of failing.
        fn $name(path: &Path, target: Target, value: f64) -> Result<(), i32> {
            use $fitsio::images::{ImageDescription, ImageType};
            use $fitsio::tables::{ColumnDataType, ColumnDescription};
            let types = [
                (Some(ImageType::UnsignedByte), ColumnDataType::Byte),
                (Some(ImageType::Byte), ColumnDataType::SignedByte),
                (Some(ImageType::Short), ColumnDataType::Short),
                (
                    Some(ImageType::UnsignedShort),
                    ColumnDataType::UnsignedShort,
                ),
                (Some(ImageType::Long), ColumnDataType::Int),
                (Some(ImageType::UnsignedLong), ColumnDataType::UnsignedLong),
                (Some(ImageType::LongLong), ColumnDataType::LongLong),
                // `fitsio` has no type for such an image.
                (None, ColumnDataType::UnsignedLongLong),
            ];
            let (image, column) = types[target.kind].clone();
            let mut f = $fitsio::FitsFile::create(path).overwrite().open().unwrap();
            let (hdu, keys) = if target.column {
                let column = ColumnDescription::new("A")
                    .with_type(column)
                    .create()
                    .unwrap();
                let hdu = f.create_table("X".to_string(), &[column]).unwrap();
                (hdu, ["TSCAL1", "TZERO1"])
            } else {
                let desc = ImageDescription {
                    data_type: image.unwrap(),
                    dimensions: &[1],
                };
                (f.create_image("X", &desc).unwrap(), ["BSCALE", "BZERO"])
            };
            if let Some((scale, zero)) = target.scaling {
                hdu.write_key(&mut f, keys[0], scale).unwrap();
                hdu.write_key(&mut f, keys[1], zero).unwrap();
            }
            // cfitsio takes the scaling from the header when it is opened.
            drop(f);
            let mut f = $fitsio::FitsFile::edit(path).unwrap();
            let hdu = f.hdu("X").unwrap();
            let f = &mut f;
            let written = match (target.column, target.single) {
                (true, true) => hdu.write_col(f, "A", &[value as f32]).map(|_| ()),
                (true, false) => hdu.write_col(f, "A", &[value]).map(|_| ()),
                (false, true) => hdu.write_image(f, &[value as f32]),
                (false, false) => hdu.write_image(f, &[value]),
            };
            written.map_err(|e| match e {
                $fitsio::errors::Error::Fits(e) => e.status,
                e => panic!("{e:?}"),
            })
        }
    };
}

write_floats!(write_cfitsio, fitsio);
write_floats!(write_pure, compat);

/// The data unit of the last HDU of the file at `path`.
fn stored(path: &Path) -> Vec<u8> {
    let bytes = std::fs::read(path).unwrap();
    let hdu = fitsio_pure::hdu::parse_fits(&bytes)
        .unwrap()
        .hdus
        .pop()
        .unwrap();
    bytes[hdu.data_start..][..hdu.data_len].to_vec()
}

#[test]
fn floats_are_stored_in_integer_images_and_columns_as_cfitsio_stores_them() {
    let dir = tempfile::tempdir().unwrap();
    let [c, p] = ["c.fits", "p.fits"].map(|name| dir.path().join(name));
    let near_zero = [0.4, 0.5, 0.6, 1.5, 2.5, 100.9];
    let (mut fit, mut overflow) = (0, 0);
    for (kind, (least, greatest)) in RANGES.into_iter().enumerate() {
        let mut values = vec![0.0, least, greatest];
        values.extend(near_zero.iter().flat_map(|&v| [v, -v]));
        for past in [0.3, 0.48, 0.495, 0.5, 0.6, 1.0] {
            values.extend([greatest + past, greatest - past, least + past, least - past]);
        }
        let mut scalings = vec![None];
        if least < 0.0 && kind != 1 || kind == 0 {
            scalings.extend([(1.0, 10.0), (2.0, 0.0), (0.5, 3.25), (-1.0, 0.0)].map(Some));
        }
        for scaling in scalings {
            for (column, single) in [(false, false), (false, true), (true, false), (true, true)] {
                if kind == 7 && !column {
                    continue;
                }
                let target = Target {
                    column,
                    kind,
                    scaling,
                    single,
                };
                for &value in &values {
                    let cfitsio = write_cfitsio(&c, target, value).map(|()| stored(&c));
                    let pure = write_pure(&p, target, value).map(|()| stored(&p));
                    assert_eq!(pure, cfitsio, "{value} in {target:?}");
                    match pure {
                        Ok(_) => fit += 1,
                        Err(status) => {
                            assert_eq!(status, 412);
                            overflow += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(fit > 1000 && overflow > 200, "{fit}, {overflow}");
}
