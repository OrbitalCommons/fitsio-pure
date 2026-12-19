//! Times `FitsReader::read_physical` (streaming from a file) against
//! `image::read_physical` on the file read into memory, for whole images and
//! a central box. Both include reading the file, so the ratio shows what the
//! stream path costs over loading the file first.
//!
//! ```text
//! cargo run --release -p fits-benchmark --features parallel --bin physical-benchmark -- [--max-ratio R] [FILE...]
//! ```
//!
//! Without files, a 6000×4000 `RICE_1` image is written to the temp dir and
//! read. With `--max-ratio`, it exits non-zero if a whole-image stream read
//! takes more than `R` times the in-memory one.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use fitsio_pure::compress::{write_compressed_image, TileCompression};
use fitsio_pure::hdu::{parse_fits, Hdu};
use fitsio_pure::header::serialize_header;
use fitsio_pure::image::{image_dimensions, read_physical, Blank, Region};
use fitsio_pure::primary::build_primary_header_extend;
use fitsio_pure::stream::FitsReader;

const RUNS: usize = 9;

fn median_ms(mut f: impl FnMut() -> usize) -> (f64, usize) {
    let mut times = Vec::with_capacity(RUNS);
    let mut pixels = 0;
    for _ in 0..RUNS {
        let start = Instant::now();
        pixels = f();
        times.push(start.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    (times[RUNS / 2], pixels)
}

fn first_image(hdus: &[Hdu]) -> &Hdu {
    hdus.iter()
        .find(|hdu| image_dimensions(hdu).is_ok_and(|d| !d.is_empty()))
        .expect("no image HDU")
}

fn memory(path: &Path, region: &Region) -> usize {
    let bytes = std::fs::read(path).unwrap();
    let fits = parse_fits(&bytes).unwrap();
    read_physical::<f32>(&bytes, first_image(&fits.hdus), region, Blank::Nan)
        .unwrap()
        .len()
}

fn stream(path: &Path, region: &Region) -> usize {
    let mut reader = FitsReader::open(path).unwrap();
    reader.next_image_hdu().unwrap().expect("no image HDU");
    reader
        .read_physical::<f32>(region, Blank::Nan)
        .unwrap()
        .len()
}

/// The middle half of each axis.
fn central_box(path: &Path) -> Region {
    let bytes = std::fs::read(path).unwrap();
    let fits = parse_fits(&bytes).unwrap();
    let dims = image_dimensions(first_image(&fits.hdus)).unwrap();
    Region::Box(dims.iter().map(|&n| n / 4..n / 4 + n / 2).collect())
}

fn synthetic() -> PathBuf {
    let (width, height) = (6000, 4000);
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let pixels: Vec<i16> = (0..width * height)
        .map(|i| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let (x, y) = (i % width, i / width);
            (1000 + (x + y) / 20 + (state % 64) as usize) as i16
        })
        .collect();
    let path = std::env::temp_dir().join("physical-benchmark-rice.fits");
    let mut file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let primary = build_primary_header_extend(8, &[]).unwrap();
    file.write_all(&serialize_header(&primary).unwrap())
        .unwrap();
    write_compressed_image(
        file,
        &[width, height],
        &pixels,
        &TileCompression::rice(),
        &[],
    )
    .unwrap();
    path
}

fn main() {
    let mut max_ratio = None;
    let mut paths = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--max-ratio" {
            max_ratio = Some(
                args.next()
                    .and_then(|r| r.parse::<f64>().ok())
                    .expect("--max-ratio R"),
            );
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    if paths.is_empty() {
        paths.push(synthetic());
    }

    let mut worst: f64 = 0.0;
    for path in &paths {
        println!("{}", path.display());
        for (name, region) in [("whole", Region::Whole), ("box", central_box(path))] {
            let (m, pixels) = median_ms(|| memory(path, &region));
            let (s, _) = median_ms(|| stream(path, &region));
            println!(
                "  {name:5} {pixels:>10} px  memory {m:7.1} ms  stream {s:7.1} ms  ratio {:.2}",
                s / m
            );
            if matches!(region, Region::Whole) {
                worst = worst.max(s / m);
            }
        }
    }
    if let Some(max) = max_ratio {
        if worst > max {
            eprintln!("whole-image stream reads are {worst:.2}x the in-memory ones, above {max}");
            std::process::exit(1);
        }
    }
}
