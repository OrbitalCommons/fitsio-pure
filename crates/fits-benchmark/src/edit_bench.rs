//! Times small edits of a large file, and creating it plane by plane, with
//! cfitsio, `FitsFile::edit` and `FitsFile::edit_in_place`.
//!
//! ```text
//! cargo run --release -p fits-benchmark --features cfitsio --bin edit-benchmark -- DIR [PLANES] [RUNS]
//! ```
//!
//! The file, made in DIR, has an `f32` cube of PLANES planes (default 256) of
//! 1024 x 1024 pixels: 1 GiB. DIR needs room for two of them. Each of RUNS
//! runs (default 7) opens the file, edits it and closes it in a process of its
//! own, whose peak resident memory and bytes read and written (by `rchar` and
//! `wchar` of `/proc/self/io`, so Linux only) are reported with its time. The
//! file is in the page cache, and nothing is fsynced while timed.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

const SIDE: usize = 1024;
const PIXELS: usize = SIDE * SIDE;
const OPS: [(&str, &str); 4] = [
    ("key", "Change one key"),
    ("append", "Append a 2 KB table"),
    ("plane", "Write one plane"),
    ("create", "Create the cube plane by plane"),
];

/// The edits, on the `FitsFile` of either crate.
macro_rules! edits {
    ($name:ident, $($fitsio:ident)::+) => {
        mod $name {
            use super::{PIXELS, SIDE};
            use $($fitsio)::+::images::{ImageDescription, ImageType};
            use $($fitsio)::+::tables::{ColumnDataType, ColumnDescription};
            use $($fitsio)::+::FitsFile;

            pub fn key(f: &mut FitsFile) {
                let hdu = f.hdu("CUBE").unwrap();
                // Another value each run, as `edit` doesn't save a file that
                // hasn't changed.
                hdu.write_key(f, "RUN", i64::from(std::process::id()))
                    .unwrap();
            }

            pub fn append(f: &mut FitsFile) {
                let columns = ["X", "Y"].map(|name| {
                    ColumnDescription::new(name)
                        .with_type(ColumnDataType::Double)
                        .create()
                        .unwrap()
                });
                let hdu = f.create_table("SOURCES".to_string(), &columns).unwrap();
                for name in ["X", "Y"] {
                    hdu.write_col(f, name, &[1.5f64; 128]).unwrap();
                }
            }

            pub fn plane(f: &mut FitsFile, plane: usize) {
                let hdu = f.hdu("CUBE").unwrap();
                let start = plane * PIXELS;
                hdu.write_section(f, start, start + PIXELS, &vec![plane as f32; PIXELS])
                    .unwrap();
            }

            pub fn create(f: &mut FitsFile, planes: usize) {
                let desc = ImageDescription {
                    data_type: ImageType::Float,
                    dimensions: &[planes, SIDE, SIDE],
                };
                f.create_image("CUBE", &desc).unwrap();
                for i in 0..planes {
                    plane(f, i);
                }
            }

            pub fn run(op: &str, planes: usize, f: &mut FitsFile) {
                match op {
                    "key" => key(f),
                    "append" => append(f),
                    "plane" => plane(f, planes / 2),
                    "create" => create(f, planes),
                    _ => panic!("no operation {op}"),
                }
            }
        }
    };
}

#[cfg(feature = "cfitsio")]
edits!(cfitsio, fitsio);
edits!(pure, fitsio_pure::compat);

/// Opens, edits and closes the file at `path`.
fn edit(mode: &str, op: &str, planes: usize, path: &Path) {
    use fitsio_pure::compat::FitsFile;
    match (mode, op) {
        #[cfg(feature = "cfitsio")]
        ("cfitsio", "create") => cfitsio::run(
            op,
            planes,
            &mut fitsio::FitsFile::create(path).open().unwrap(),
        ),
        #[cfg(feature = "cfitsio")]
        ("cfitsio", _) => cfitsio::run(op, planes, &mut fitsio::FitsFile::edit(path).unwrap()),
        ("edit", "create") => pure::run(op, planes, &mut FitsFile::create(path).open().unwrap()),
        ("edit", _) => pure::run(op, planes, &mut FitsFile::edit(path).unwrap()),
        ("in place", "create") => pure::run(
            op,
            planes,
            &mut FitsFile::create(path).in_place().open().unwrap(),
        ),
        ("in place", _) => pure::run(op, planes, &mut FitsFile::edit_in_place(path).unwrap()),
        _ => panic!("no mode {mode}"),
    }
}

/// The number after `field` in a file of `/proc/self`.
fn proc_self(file: &str, field: &str) -> f64 {
    let text = std::fs::read_to_string(Path::new("/proc/self").join(file)).unwrap();
    let line = text.lines().find_map(|line| line.strip_prefix(field));
    let number = line.unwrap().split_whitespace().next().unwrap();
    number.parse().unwrap()
}

/// Runs one edit in this process and prints its time in ms, peak resident
/// memory in MB, and MB read and written.
fn child(mode: &str, op: &str, planes: usize, path: &Path) {
    let [read, written] = ["rchar:", "wchar:"].map(|field| proc_self("io", field));
    let start = Instant::now();
    edit(mode, op, planes, path);
    let ms = start.elapsed().as_secs_f64() * 1e3;
    let read = (proc_self("io", "rchar:") - read) / 1e6;
    let written = (proc_self("io", "wchar:") - written) / 1e6;
    let rss = proc_self("status", "VmHWM:") * 1024.0 / 1e6;
    println!("{ms} {rss} {read} {written}");
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

/// The medians of what `runs` processes print.
fn measure(mode: &str, op: &str, planes: usize, runs: usize, dir: &Path) -> [f64; 4] {
    let cube = dir.join("cube.fits");
    let new = dir.join("new.fits");
    let path = if op == "create" { &new } else { &cube };
    let len = std::fs::metadata(&cube).unwrap().len();
    let mut columns: [Vec<f64>; 4] = Default::default();
    for _ in 0..runs {
        // What earlier runs wrote isn't written back during this one.
        std::fs::File::open(&cube).unwrap().sync_all().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--child", mode, op, &planes.to_string()])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{mode} {op}: {output:?}");
        let printed = String::from_utf8(output.stdout).unwrap();
        for (column, value) in columns.iter_mut().zip(printed.split_whitespace()) {
            column.push(value.parse().unwrap());
        }
        match op {
            "create" => std::fs::remove_file(&new).unwrap(),
            "append" => {
                let file = std::fs::OpenOptions::new().write(true).open(&cube).unwrap();
                file.set_len(len).unwrap();
            }
            _ => {}
        }
    }
    columns.map(median)
}

fn load() -> String {
    let text = std::fs::read_to_string("/proc/loadavg").unwrap();
    text.split_whitespace().next().unwrap().to_string()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, mode, op, planes, path] = args.as_slice() {
        if flag == "--child" {
            return child(mode, op, planes.parse().unwrap(), Path::new(path));
        }
    }
    let dir = Path::new(args.first().expect("a directory for the files"));
    let number = |i: usize, default| args.get(i).map_or(default, |n| n.parse().unwrap());
    let (planes, runs) = (number(1, 256), number(2, 7));

    let cube = dir.join("cube.fits");
    edit("in place", "create", planes, &cube);
    println!(
        "{:.0} MB file, medians of {runs} runs, load average {} at the start",
        std::fs::metadata(&cube).unwrap().len() as f64 / 1e6,
        load(),
    );
    println!("\n| operation | with | ms | peak RSS, MB | MB read | MB written |");
    println!("|---|---|---:|---:|---:|---:|");
    for (op, title) in OPS {
        for mode in ["cfitsio", "edit", "in place"] {
            if mode == "cfitsio" && !cfg!(feature = "cfitsio") {
                continue;
            }
            let [ms, rss, read, written] = measure(mode, op, planes, runs, dir);
            println!("| {title} | {mode} | {ms:.2} | {rss:.1} | {read:.3} | {written:.3} |");
        }
    }
    println!("\nload average {} at the end", load());
    std::fs::remove_file(&cube).unwrap();
}
