//! Editing in place holds about a megabyte of the file at a time, whatever
//! the size of the file, HDU or change. By itself, as it counts every
//! allocation the process makes.
#![cfg(feature = "compat")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use fitsio_pure::compat::images::{ImageDescription, ImageType};
use fitsio_pure::compat::tables::{ColumnDataType, ColumnDescription};
use fitsio_pure::compat::FitsFile;

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let held = HELD.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(held, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most `work` holds at once beyond what was held before it.
fn peak(work: impl FnOnce()) -> usize {
    let before = HELD.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    work();
    PEAK.load(Ordering::Relaxed) - before
}

#[test]
fn memory_does_not_grow_with_the_file() {
    const LIMIT: usize = 2 << 20;
    const SIDE: usize = 512;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cube.fits");
    let plane = vec![0.5f32; SIDE * SIDE];
    let created = peak(|| {
        let mut f = FitsFile::create(&path)
            .with_custom_primary(&ImageDescription {
                data_type: ImageType::Float,
                dimensions: &[64, SIDE, SIDE],
            })
            .in_place()
            .open()
            .unwrap();
        let hdu = f.primary_hdu().unwrap();
        for i in 0..64 {
            let start = i * plane.len();
            hdu.write_section(&mut f, start, start + plane.len(), &plane)
                .unwrap();
        }
        let column = ColumnDescription::new("A")
            .with_type(ColumnDataType::Int)
            .create()
            .unwrap();
        f.create_table("ROWS", &[column]).unwrap();
    });
    assert!(created < LIMIT, "{created}");
    assert!(std::fs::metadata(&path).unwrap().len() > 64 << 20);

    let mut f = FitsFile::edit_in_place(&path).unwrap();
    let hdu = f.primary_hdu().unwrap();
    // Grows the header, moving the whole cube.
    let grown = peak(|| hdu.write_comment(&mut f, &"grow ".repeat(500)).unwrap());
    assert!(grown < LIMIT, "{grown}");
    // One call with a whole 64 MiB image: no copy of it is made.
    let pixels = vec![1.0f32; 64 * SIDE * SIDE];
    let written = peak(|| hdu.write_image(&mut f, &pixels).unwrap());
    assert!(written < LIMIT, "{written}");
}
