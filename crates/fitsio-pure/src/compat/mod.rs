//! Compatibility layer mirroring the [`fitsio`](https://crates.io/crates/fitsio) crate API.
//!
//! # Durability
//!
//! Saves (`flush`, and the save when a writable
//! [`FitsFile`](crate::compat::FitsFile) is dropped) match
//! cfitsio's durability: each replaces the file atomically, through a
//! temporary file and a rename, so other readers never see a partly written
//! file, but nothing is fsynced. After a power loss or OS crash the latest
//! save may be lost, as with cfitsio. For saves that also survive a crash,
//! opt in with [`NewFitsFile::durable`](crate::compat::fitsfile::NewFitsFile::durable) or
//! [`FitsFile::set_durable`](crate::compat::FitsFile::set_durable), at the cost of two
//! fsyncs per save.
//!
//! # Editing in memory or in place
//!
//! [`FitsFile::edit`](crate::compat::FitsFile::edit) and
//! [`FitsFile::create`](crate::compat::FitsFile::create) hold the file in
//! memory whole, and save it as above, so changing one key of a file reads
//! and rewrites all of it.
//! [`FitsFile::edit_in_place`](crate::compat::FitsFile::edit_in_place) and
//! [`NewFitsFile::in_place`](crate::compat::fitsfile::NewFitsFile::in_place)
//! write each change to the file where it is, as cfitsio does, which takes
//! little memory and only as much time as the change needs. That is not
//! atomic: a crash or a failed write partway through a change can corrupt the
//! file, and other readers can see it half changed. Use them for files too
//! large for the first two, or that can be made again. The finished file has
//! the same bytes either way.
#![allow(missing_docs)]

mod compression;
mod disk;
pub mod errors;
/// FITS file open/create/save operations.
pub mod fitsfile;
/// HDU handle and metadata queries.
pub mod hdu;
mod hdu_index;
/// Header keyword read/write traits.
pub mod headers;
/// Image pixel read/write traits and types.
pub mod images;
/// ndarray integration (requires the `array` feature).
#[cfg(feature = "array")]
pub mod ndarray_compat;
mod storage;
mod stored;
pub mod sys;
/// Table column read/write traits and types.
pub mod tables;

/// Crate-root re-exports matching `fitsio`'s, so `use fitsio::FitsFile;` ports as
/// `use fitsio_pure::compat::FitsFile;`.
pub use fitsfile::{FileOpenMode, FitsFile};
pub use headers::HeaderValue;

#[cfg(test)]
mod tests {
    #[test]
    fn reexports_core() {
        assert_eq!(crate::BLOCK_SIZE, 2880);
    }

    #[test]
    fn fitsio_root_reexports() {
        use crate::compat::images::{ImageDescription, ImageType};
        use crate::compat::{FileOpenMode, FitsFile, HeaderValue};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reexports.fits");
        {
            let mut f = FitsFile::create(&path).open().unwrap();
            let desc = ImageDescription {
                data_type: ImageType::Short,
                dimensions: &[2, 3],
            };
            let hdu = f.create_image("SCI", &desc).unwrap();
            hdu.write_key(&mut f, "EXPTIME", 42i64).unwrap();
        }

        let f = FitsFile::open(&path).unwrap();
        assert_eq!(f.mode(), FileOpenMode::ReadOnly);
        let hdu = f.hdu("SCI").unwrap();
        let exptime = HeaderValue {
            value: hdu.read_key::<i64>(&f, "EXPTIME").unwrap(),
            comment: None,
        };
        assert_eq!(exptime.value, 42);
    }
}
