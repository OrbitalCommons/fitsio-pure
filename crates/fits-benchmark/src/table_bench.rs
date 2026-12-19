//! Times reading three `E` columns of a binary table, one column at a time
//! with `read_binary_column` and `read_binary_column_range`, against one pass
//! with `read_binary_columns_into`, and counts the allocations of each.
//!
//! ```text
//! cargo run --release -p fits-benchmark --bin table-benchmark -- [ROWS] [CHUNK] [COLUMNS]
//! ```
//!
//! The table is built in memory: ROWS rows (default 4,000,000) of COLUMNS
//! columns (default 20, at least 4): a `D`, the three `E` columns read, then
//! `J`, `E` and `K` columns in turn, each with `TTYPEn`, `TUNITn`, `TLMINn`
//! and `TLMAXn` cards. Chunked reads take CHUNK rows a call (default 4,096),
//! as a reader that streams a large table in cache-sized batches would.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use fitsio_pure::bintable::{
    binary_type_byte_size, build_binary_table_cards, parse_binary_table_columns,
    read_binary_column, read_binary_column_range, read_binary_columns_into, serialize_binary_table,
    BinaryColumnBuffer, BinaryColumnData, BinaryColumnDescriptor, BinaryColumnType,
};
use fitsio_pure::hdu::{parse_fits, Hdu, HduInfo};
use fitsio_pure::header::{serialize_header, Card};
use fitsio_pure::primary::build_primary_header_extend;
use fitsio_pure::value::Value;

struct Counting;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const RUNS: usize = 9;
/// Indices of the three `E` columns.
const FLOATS: [usize; 3] = [1, 2, 3];

/// Median time in ms, the allocations of one run and its checksum.
fn measure(mut f: impl FnMut() -> u64) -> (f64, usize, u64) {
    let mut times = Vec::with_capacity(RUNS);
    let mut allocations = 0;
    let mut sum = 0;
    for _ in 0..RUNS {
        let before = ALLOCATIONS.load(Relaxed);
        let start = Instant::now();
        sum = black_box(f());
        times.push(start.elapsed().as_secs_f64() * 1e3);
        allocations = ALLOCATIONS.load(Relaxed) - before;
    }
    times.sort_by(f64::total_cmp);
    (times[RUNS / 2], allocations, sum)
}

fn floats(data: BinaryColumnData) -> Vec<f32> {
    match data {
        BinaryColumnData::Float(v) => v,
        other => panic!("expected an E column, got {other:?}"),
    }
}

fn table(rows: usize, ncols: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    let (types, data): (Vec<_>, Vec<_>) = (0..ncols)
        .map(|i| match i {
            0 => (
                BinaryColumnType::Double,
                BinaryColumnData::Double((0..rows).map(|r| r as f64 * 0.1).collect()),
            ),
            1..=3 => (
                BinaryColumnType::Float,
                BinaryColumnData::Float((0..rows).map(|_| 100.0 * next()).collect()),
            ),
            _ if i % 3 == 1 => (BinaryColumnType::Int, BinaryColumnData::Int(vec![1; rows])),
            _ if i % 3 == 2 => (
                BinaryColumnType::Float,
                BinaryColumnData::Float(vec![0.5; rows]),
            ),
            _ => (
                BinaryColumnType::Long,
                BinaryColumnData::Long((0..rows as i64).collect()),
            ),
        })
        .unzip();
    let columns: Vec<BinaryColumnDescriptor> = types
        .into_iter()
        .enumerate()
        .map(|(i, col_type)| BinaryColumnDescriptor {
            name: Some(format!("COL{}", i + 1)),
            repeat: 1,
            col_type,
            byte_width: binary_type_byte_size(&col_type),
            tdim: None,
        })
        .collect();
    let mut cards = build_binary_table_cards(&columns, rows, 0).unwrap();
    for i in 1..=ncols {
        cards.push(Card::new(&format!("TUNIT{i}"), Value::String("deg".into())).unwrap());
        cards.push(Card::new(&format!("TLMIN{i}"), Value::Float(0.0)).unwrap());
        cards.push(Card::new(&format!("TLMAX{i}"), Value::Float(1e6)).unwrap());
    }
    let mut fits = serialize_header(&build_primary_header_extend(8, &[]).unwrap()).unwrap();
    fits.extend(serialize_header(&cards).unwrap());
    fits.extend(serialize_binary_table(&columns, &data, rows).unwrap());
    fits
}

fn main() {
    let arg = |n: usize, default: usize| {
        std::env::args()
            .nth(n)
            .map_or(default, |s| s.parse().expect("arguments are numbers"))
    };
    let (rows, chunk, ncols) = (arg(1, 4_000_000), arg(2, 4096), arg(3, 20));
    assert!(chunk > 0 && ncols >= 4, "CHUNK > 0 and COLUMNS >= 4");
    let fits = table(rows, ncols);
    let hdu: Hdu = parse_fits(&fits).unwrap().hdus.remove(1);
    let HduInfo::BinaryTable { tfields, .. } = hdu.info else {
        unreachable!()
    };
    // Order-independent checksum, so chunked and whole reads compare exactly.
    let sum3 = |a: &[f32], b: &[f32], c: &[f32]| -> u64 {
        a.iter().chain(b).chain(c).map(|x| x.to_bits() as u64).sum()
    };

    let whole_each = measure(|| {
        let [a, b, c] = FLOATS.map(|i| floats(read_binary_column(&fits, &hdu, i).unwrap()));
        sum3(&a, &b, &c)
    });
    let chunked_each = measure(|| {
        let mut sum = 0;
        for start in (0..rows).step_by(chunk) {
            let n = chunk.min(rows - start);
            let [a, b, c] =
                FLOATS.map(|i| floats(read_binary_column_range(&fits, &hdu, i, start, n).unwrap()));
            sum += sum3(&a, &b, &c);
        }
        sum
    });
    let whole_into = measure(|| {
        let columns = parse_binary_table_columns(&hdu.cards, tfields).unwrap();
        let (mut a, mut b, mut c) = (vec![0f32; rows], vec![0f32; rows], vec![0f32; rows]);
        read_binary_columns_into(
            &fits,
            &hdu,
            &columns,
            0,
            rows,
            &mut [
                (FLOATS[0], BinaryColumnBuffer::Float(&mut a)),
                (FLOATS[1], BinaryColumnBuffer::Float(&mut b)),
                (FLOATS[2], BinaryColumnBuffer::Float(&mut c)),
            ],
        )
        .unwrap();
        sum3(&a, &b, &c)
    });
    let chunked_into = measure(|| {
        let columns = parse_binary_table_columns(&hdu.cards, tfields).unwrap();
        let (mut a, mut b, mut c) = (vec![0f32; chunk], vec![0f32; chunk], vec![0f32; chunk]);
        let mut sum = 0;
        for start in (0..rows).step_by(chunk) {
            let n = chunk.min(rows - start);
            read_binary_columns_into(
                &fits,
                &hdu,
                &columns,
                start,
                n,
                &mut [
                    (FLOATS[0], BinaryColumnBuffer::Float(&mut a[..n])),
                    (FLOATS[1], BinaryColumnBuffer::Float(&mut b[..n])),
                    (FLOATS[2], BinaryColumnBuffer::Float(&mut c[..n])),
                ],
            )
            .unwrap();
            sum += sum3(&a[..n], &b[..n], &c[..n]);
        }
        sum
    });

    let cards = hdu.cards.len();
    println!(
        "{rows} rows, three E columns of {ncols} ({cards} header cards), {chunk} rows a chunk, median of {RUNS} runs"
    );
    println!("{:<52} {:>9} {:>12}", "read", "ms", "allocations");
    for (name, (ms, allocations, sum)) in [
        ("read_binary_column, once per column", whole_each),
        ("read_binary_columns_into, whole table", whole_into),
        (
            "read_binary_column_range, per column and chunk",
            chunked_each,
        ),
        ("read_binary_columns_into, per chunk", chunked_into),
    ] {
        assert_eq!(sum, whole_each.2, "{name} read different values");
        println!("{name:<52} {ms:>9.1} {allocations:>12}");
    }
}
