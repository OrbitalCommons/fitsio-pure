//! mwalib's read pattern: for every (timestep, coarse channel), open the file,
//! move to the timestep's HDU and read its visibilities into a buffer. Open
//! plus HDU move, and the read, are timed separately.
//!
//! ```text
//! reopen-benchmark make DIR            # DIR/mwax.fits and DIR/single.fits
//! reopen-benchmark pure FILE [ROUNDS]  # compat FitsFile
//! reopen-benchmark cfitsio FILE [ROUNDS] (with --features cfitsio)
//! ```
//!
//! `mwax.fits` is shaped as an MWAX correlator file: an empty primary HDU,
//! then 60 timesteps of a 9.2 MB `BITPIX = -32` visibility HDU and its small
//! weights HDU, 121 HDUs in all. `single.fits` holds one visibility HDU, read
//! 60 times, as a control: the same bytes read, without the HDUs to walk.
//! Put them on a tmpfs (`/dev/shm`) to time the library rather than the disk.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use fitsio_pure::header::{serialize_header, Card};
use fitsio_pure::value::Value;

/// Baselines of a 128-tile array, and floats per baseline: 35 fine channels
/// of 4 polarisations as real and imaginary parts.
const BASELINES: usize = 8256;
const FLOATS_PER_BASELINE: usize = 280;
const TIMESTEPS: usize = 60;

fn card(keyword: &str, value: Value) -> Card {
    Card::new(keyword, value).unwrap()
}

fn image_header(naxes: [usize; 2], extra: &[Card]) -> Vec<u8> {
    let mut cards = vec![
        card("XTENSION", Value::String("IMAGE".into())),
        card("BITPIX", Value::Integer(-32)),
        card("NAXIS", Value::Integer(2)),
        card("NAXIS1", Value::Integer(naxes[0] as i64)),
        card("NAXIS2", Value::Integer(naxes[1] as i64)),
        card("PCOUNT", Value::Integer(0)),
        card("GCOUNT", Value::Integer(1)),
    ];
    cards.extend_from_slice(extra);
    serialize_header(&cards).unwrap()
}

fn write_image(out: &mut impl Write, naxes: [usize; 2], extra: &[Card], seed: usize) {
    out.write_all(&image_header(naxes, extra)).unwrap();
    let n = naxes[0] * naxes[1];
    let mut bytes = Vec::with_capacity(n * 4);
    for i in 0..n {
        bytes.extend_from_slice(&(((i * 7 + seed) % 1000) as f32 * 0.25).to_be_bytes());
    }
    bytes.resize(fitsio_pure::block::padded_byte_len(bytes.len()), 0);
    out.write_all(&bytes).unwrap();
}

fn make(dir: &Path) {
    let primary = || {
        serialize_header(&[
            card("SIMPLE", Value::Logical(true)),
            card("BITPIX", Value::Integer(8)),
            card("NAXIS", Value::Integer(0)),
            card("EXTEND", Value::Logical(true)),
            card("CORR_VER", Value::Integer(2)),
        ])
        .unwrap()
    };
    let timestep = |t: usize| {
        vec![
            card("TIME", Value::Integer(1_244_973_688 + t as i64)),
            card("MILLITIM", Value::Integer(500)),
            card("MARKER", Value::Integer(t as i64)),
        ]
    };
    let vis = [FLOATS_PER_BASELINE, BASELINES];
    let weights = [4, BASELINES];

    let mut out = std::io::BufWriter::new(std::fs::File::create(dir.join("mwax.fits")).unwrap());
    out.write_all(&primary()).unwrap();
    for t in 0..TIMESTEPS {
        write_image(&mut out, vis, &timestep(t), t);
        write_image(&mut out, weights, &timestep(t), t);
    }
    out.flush().unwrap();

    let mut out = std::io::BufWriter::new(std::fs::File::create(dir.join("single.fits")).unwrap());
    out.write_all(&primary()).unwrap();
    write_image(&mut out, vis, &timestep(0), 0);
    out.flush().unwrap();
}

trait Backend {
    /// Opens `path` and moves to HDU `index` (0 = primary), ready to read.
    fn open(path: &Path, index: usize) -> Self;
    /// Reads the HDU's image into `buf`.
    fn read(&mut self, buf: &mut [f32]);
}

struct Pure(
    fitsio_pure::compat::FitsFile,
    fitsio_pure::compat::hdu::FitsHdu,
);

impl Backend for Pure {
    fn open(path: &Path, index: usize) -> Self {
        let file = fitsio_pure::compat::FitsFile::open(path).unwrap();
        let hdu = file.hdu(index).unwrap();
        Pure(file, hdu)
    }

    fn read(&mut self, buf: &mut [f32]) {
        use fitsio_pure::compat::images::ReadImageIntoBuffer;
        f32::read_image_into_buffer(&self.0, &self.1, buf).unwrap();
    }
}

#[cfg(feature = "cfitsio")]
struct Cfitsio(fitsio::FitsFile);

#[cfg(feature = "cfitsio")]
impl Backend for Cfitsio {
    fn open(path: &Path, index: usize) -> Self {
        let mut file = fitsio::FitsFile::open(path).unwrap();
        file.hdu(index).unwrap();
        Cfitsio(file)
    }

    /// As mwalib reads with cfitsio: `ffgpv` straight into the buffer.
    fn read(&mut self, buf: &mut [f32]) {
        let (mut status, mut anynul, mut nulval) = (0, 0, 0f32);
        unsafe {
            fitsio::sys::ffgpv(
                self.0.as_raw(),
                42, // TFLOAT
                1,
                buf.len() as _,
                (&mut nulval as *mut f32).cast(),
                buf.as_mut_ptr().cast(),
                &mut anynul,
                &mut status,
            );
        }
        assert_eq!(status, 0, "ffgpv status");
    }
}

fn run<B: Backend>(path: &Path, rounds: usize) {
    let single = path.file_name().is_some_and(|n| n == "single.fits");
    let hdus: Vec<usize> = if single {
        vec![1; TIMESTEPS]
    } else {
        (0..TIMESTEPS).map(|t| 1 + 2 * t).collect()
    };
    let mut buf = vec![0f32; BASELINES * FLOATS_PER_BASELINE];
    let (mut open, mut read) = (Duration::ZERO, Duration::ZERO);
    let mut sum = 0f64;
    for _ in 0..rounds {
        for &index in &hdus {
            let start = Instant::now();
            let mut file = B::open(path, index);
            let opened = Instant::now();
            file.read(&mut buf);
            read += opened.elapsed();
            open += opened - start;
            sum += f64::from(buf[buf.len() / 2]);
        }
    }
    let reads = (rounds * hdus.len()) as f64;
    println!(
        "{} reads: open+hdu {:.1} ms ({:.1} us each), read {:.1} ms ({:.2} ms each)  [{sum}]",
        reads,
        open.as_secs_f64() * 1e3,
        open.as_secs_f64() * 1e6 / reads,
        read.as_secs_f64() * 1e3,
        read.as_secs_f64() * 1e3 / reads,
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let usage = "usage: reopen-benchmark make DIR | pure FILE [ROUNDS] | cfitsio FILE [ROUNDS]";
    let path = Path::new(args.get(2).expect(usage));
    let rounds = args.get(3).map_or(1, |r| r.parse().expect("ROUNDS"));
    match args[1].as_str() {
        "make" => make(path),
        "pure" => run::<Pure>(path, rounds),
        #[cfg(feature = "cfitsio")]
        "cfitsio" => run::<Cfitsio>(path, rounds),
        _ => panic!("{usage}"),
    }
}
