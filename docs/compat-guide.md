# Compat API: drop-in replacement for fitsio

Enable the `compat` feature to get an API that mirrors the [`fitsio`](https://github.com/simonrw/rust-fitsio) crate. In most cases, switching only requires changing your dependency and `use` paths.

## Cargo.toml

Replace your `fitsio` dependency:

```toml
# Before
[dependencies]
fitsio = "0.21"

# After
[dependencies]
fitsio-pure = { git = "https://github.com/OrbitalCommons/fitsio-pure", features = ["compat"] }
```

## Import changes

```rust
// Before (fitsio)
use fitsio::FitsFile;
use fitsio::images::{ImageDescription, ImageType, ReadImage, WriteImage};
use fitsio::hdu::HduInfo;
use fitsio::headers::ReadsKey;
use fitsio::tables::{ColumnDescription, ColumnDataDescription, ColumnDataType, ReadsCol};

// After (fitsio-pure with compat feature)
use fitsio_pure::compat::fitsfile::FitsFile;
use fitsio_pure::compat::images::{ImageDescription, ImageType, ReadImage, WriteImage};
use fitsio_pure::compat::hdu::HduInfo;
use fitsio_pure::compat::headers::ReadsKey;
use fitsio_pure::compat::tables::{ColumnDescription, ColumnDataDescription, ColumnDataType, ReadsCol};
```

## Examples

### Creating a FITS file and writing an image

```rust
use fitsio_pure::compat::fitsfile::FitsFile;
use fitsio_pure::compat::images::{ImageDescription, ImageType, WriteImage};

let mut fitsfile = FitsFile::create("output.fits")
    .overwrite()
    .open()
    .unwrap();

let description = ImageDescription {
    data_type: ImageType::Float,
    dimensions: &[100, 100],
};

let hdu = fitsfile.create_image("SCI", &description).unwrap();

let pixels: Vec<f32> = vec![0.0; 100 * 100];
f32::write_image(&mut fitsfile, &hdu, &pixels).unwrap();
```

As in `fitsio`, `ImageDescription` borrows its `dimensions` (`&[100, 100]`, or `&dims` for a `Vec`), and `create_image` takes any name that converts into a `String`. `dimensions` and the `shape` that `info()` reports are row-major, slowest axis first: `[rows, columns]` for a 2-D image, the reverse of FITS `NAXISn` order. `read_region` ranges are the exception and, as in cfitsio, list `NAXIS1` (columns) first.

### Reading image data

```rust
use fitsio_pure::compat::fitsfile::FitsFile;

let fitsfile = FitsFile::open("input.fits").unwrap();
let hdu = fitsfile.hdu("SCI").unwrap();

let pixels: Vec<f32> = hdu.read_image(&fitsfile).unwrap();
```

As in `fitsio`, `ReadImage` is implemented by what a read returns, `Vec<T>` (or `ArrayD<T>` with the `array` feature), so generic code bounds on `T: ReadImage`. The per-pixel reads, such as `f32::read_image(&fitsfile, &hdu)`, are on the `ReadPixels` trait.

### Reading and writing header keywords

```rust
use fitsio_pure::compat::{FitsFile, HeaderValue};

let mut fitsfile = FitsFile::edit("data.fits").unwrap();
let hdu = fitsfile.primary_hdu().unwrap();

// Write keywords, by value as in fitsio
hdu.write_key(&mut fitsfile, "OBJECT", "NGC 1234").unwrap();
hdu.write_key(&mut fitsfile, "NPOLS", 4u32).unwrap();
hdu.write_key(&mut fitsfile, "EXPTIME", (30.0, "seconds")).unwrap();

// Read them back
let object: String = hdu.read_key(&fitsfile, "OBJECT").unwrap();
let exptime: HeaderValue<f64> = hdu.read_key(&fitsfile, "EXPTIME").unwrap();
assert_eq!(exptime.comment.as_deref(), Some("seconds"));
```

`write_key` accepts the value types `fitsio` does: every integer type from `i8` to `u64`, `f32`, `f64`, `bool`, `&str` and `String`, each
on its own or as `(value, comment)`. `read_key` returns `i32`, `i64`, `f32`, `f64`, `bool` and `String`, or `HeaderValue` of any of
these to get the comment too. A reference to a value also works, so code written for releases before 0.16, which passed `&value`,
still compiles.

### Reading table columns

```rust
use fitsio_pure::compat::fitsfile::FitsFile;
use fitsio_pure::compat::tables::ReadsCol;

let fitsfile = FitsFile::open("catalog.fits").unwrap();
let hdu = fitsfile.hdu("CATALOG").unwrap();

let ra: Vec<f64> = f64::read_col(&fitsfile, &hdu, "RA").unwrap();
let dec: Vec<f64> = f64::read_col(&fitsfile, &hdu, "DEC").unwrap();
```

### Editing in memory or in place

`fitsio` edits a file where it is on disk. fitsio-pure does so only if asked:

| | `FitsFile::edit(path)`, `create(path)` | `FitsFile::edit_in_place(path)`, `create(path).in_place()` |
|---|---|---|
| Edits | a copy in memory, saved whole on `flush` or drop | the file itself, before each call returns |
| Memory | the whole file | about 1 MiB, and your own buffers |
| Bytes written | the whole file per save | what changes (see below) |
| After a crash, a full disk or a failed write | the file as last saved | **maybe a corrupt file** |
| Other readers see | the last save | changes as they are made, even half made |

```rust
use fitsio_pure::compat::images::{ImageDescription, ImageType};
use fitsio_pure::compat::FitsFile;

// Change a key without reading or rewriting the pixels.
let mut f = FitsFile::edit_in_place("cube.fits").unwrap();
let hdu = f.primary_hdu().unwrap();
hdu.write_key(&mut f, "OBJECT", "NGC 1234").unwrap();

// Write a cube larger than memory a plane at a time.
let cube = ImageDescription { data_type: ImageType::Float, dimensions: &[5000, 2048, 2048] };
let mut f = FitsFile::create("new.fits").with_custom_primary(&cube).in_place().open().unwrap();
let hdu = f.primary_hdu().unwrap();
let pixels = 2048 * 2048;
for plane in 0..5000 {
    hdu.write_section(&mut f, plane * pixels, (plane + 1) * pixels, &vec![0f32; pixels]).unwrap();
}
```

Use `edit` and `create` unless the file is too large for them, or can be made again if it is lost. Both ways give the same results and the same bytes. In place:

- Filling a header past its last 2880-byte block, or growing a table past its last block, moves everything after it in the file. Appending HDUs, or rows to the last table, doesn't.
- The file keeps its inode, hard links and permissions, and symbolic links are followed.
- `create(path).overwrite().in_place()` empties the old file as soon as it is opened.
- gzip-compressed files, and `[compress …]` specs, are refused. Use `edit` or `create`.
- Change a file through one handle at a time. An HDU whose header or place another handle has changed is an error to use (on Unix) until the file is opened again. So is `data()`, if it had read the file before another handle wrote to it.

Whichever you use, call `flush` before dropping the file. Dropping it saves it too, but can't return an error, so one is lost, and with it maybe the changes.

## API comparison: fitsio vs fitsio-pure compat

| Operation | fitsio | fitsio-pure compat |
|---|---|---|
| Open file | `FitsFile::open(path)?` | `FitsFile::open(path)?` |
| Edit file | `FitsFile::edit(path)?` | `FitsFile::edit(path)?` (in memory), or `FitsFile::edit_in_place(path)?` (on disk, as `fitsio` does) |
| Create file | `FitsFile::create(path).open()?` | `FitsFile::create(path).open()?` |
| Overwrite | `FitsFile::create(path).overwrite().open()?` | `FitsFile::create(path).overwrite().open()?` |
| Get primary HDU | `f.primary_hdu()?` | `f.primary_hdu()?` |
| Get HDU by name | `f.hdu("SCI")?` | `f.hdu("SCI")?` |
| Get HDU by index | `f.hdu(0)?` | `f.hdu(0usize)?` |
| Read header key | `hdu.read_key::<T>(&mut f, name)?` | `hdu.read_key::<T>(&f, name)?` |
| Write header key | `hdu.write_key(&mut f, name, val)?` | `hdu.write_key(&mut f, name, val)?` |
| Read image | `hdu.read_image(&mut f)?` | `hdu.read_image(&mut f)?` |
| Read section / rows / region | `hdu.read_section(&mut f, start, end)?` … | the same |
| Write image | `hdu.write_image(&mut f, &data)?` | `hdu.write_image(&mut f, &data)?` |
| Write section / region | `hdu.write_section(&mut f, start, end, &data)?` … | the same |
| Read column | `hdu.read_col::<T>(&mut f, name)?` | `hdu.read_col::<T>(&f, name)?` |
| HDU info | `hdu.info` | `hdu.info` (or `hdu.info(&f)?` for the current state) |
| HDU number / name | `hdu.number`, `hdu.name(&mut f)?` | the same |
| Number of HDUs | `f.num_hdus()?` | `f.num_hdus()?` |

### Key differences from fitsio

- No mutable borrow required for read operations (reads take `&FitsFile`, not `&mut FitsFile`); passing `&mut f` still works.
- Region ranges are one per axis, `NAXIS1` first, which is the order `fitsio` actually passes to cfitsio.
- Image writes convert to the image's type through its `BZERO`/`BSCALE`, as cfitsio does, and a value that doesn't fit is an error.
- Not provided: `resize`, `copy_to`, `delete`, `columns`, `row`/`read_row`, `write_col_range`, and the column add/insert/delete methods.
