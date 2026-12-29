# Changelog

## 0.33.0

A `Header` type makes a new file's header from an existing one's, leaving the cards it copies as they were written, and compat reads quoted numbers as cfitsio does.

**These calls now give different results:** compat's `read_key::<f64>` and `read_key::<f32>` of a quoted number or a logical, which were errors. See Fixed below.

- **cargo-semver-checks against 0.32.0** (`--all-features`): 202 checks, all pass. The API changes are additions.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits builds, and its tests pass but for its existing timing test.

### Added

- **`header::Header`: a header as its 80-byte cards, for making a new file's header from an existing one's.** Going through `Card`s rewrites every value in this crate's layout (`1.50E3` becomes `1500.`); a `Header` leaves each card as it was written until that card is changed. Read one with `Header::from_bytes`, or start with `Header::primary`; then `get`, `get_f64`, `set`, `set_with_comment`, `remove`, `retain`, `append`, `push` and `push_text`, and `to_bytes`. `HIERARCH` names and strings continued over `CONTINUE` cards are found, replaced and removed whole. Works without `std`.
- `header::KeywordClass::of`: what a keyword describes (the HDU's structure, its compression, scaling, columns or checksum, or none of these), to choose the cards to copy. The classes are cfitsio's `fits_get_keyclass`'s, some taken together.
- compat: `FitsHdu::read_header` reads an HDU's `Header`, and `NewFitsFile::with_header` creates a file with one, in memory or in place, its data zeros.
- `Value::to_f64`: a value as a number, converted as cfitsio converts it.

### Fixed

- **compat: `read_key::<f64>` and `read_key::<f32>` read a quoted number (`BMAJ = '0.004'`) and a logical as a number, as cfitsio does.** They were `BAD_C2D` and `BAD_C2F` errors. A string that doesn't start with a number still is, and so is an empty one, which cfitsio reads as 0.

## 0.32.0

Compat can edit files in place, as cfitsio does, and differs from cfitsio in fewer places: files cut short open, and floats written to integer data truncate. Welcome to new contributor Christoph Deil (@cdeil), who added the one-pass table column reads below (#240).

**These calls now give different results:** floats written to unscaled integer images and columns, `write_key` with `HISTORY` or `COMMENT`, `FitsFile::edit` of a write-protected file, and NaN or infinite header values. See Fixed below.

- **cargo-semver-checks against 0.31.3** (`--all-features`): 202 checks, all pass. The API changes are additions; the release is minor because results change.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits builds, and its tests pass but for its existing timing test.
  - 1,992 files cut short at random, made from 166 test files, read with no panic, and every value read equals the whole file's.

### Added

- **`bintable::read_binary_columns_into`: several columns of a row range into caller-owned buffers, in one pass over the rows.** Each `read_binary_column_range` call parses the column cards again, allocates a `Vec` and makes its own pass over the rows, so reading several columns of a large table in chunks parses and allocates per chunk and column. The new function takes the columns from `parse_binary_table_columns` once, and a `BinaryColumnBuffer` per column (`Float(&mut [f32])`, `Double(&mut [f64])`, …). Values equal `read_binary_column_range`'s bit for bit; `TSCALn`, `TZEROn` and `TNULLn` are not applied, as there. Fixed-width columns only (logical, integer, float, complex); string, bit and variable-length columns, and buffers of the wrong type or length, are `Error::InvalidValue`. (#240, thanks @cdeil)
- `table-benchmark` in `fits-benchmark`: times reading three `E` columns of a synthetic table with `read_binary_column`, `read_binary_column_range` per chunk, and `read_binary_columns_into` whole and per chunk, and counts their allocations.
- **compat: `FitsFile::edit_in_place` and `NewFitsFile::in_place` write changes to the file on disk as they are made, as cfitsio does.** `FitsFile::edit` and `create` hold the whole file in memory and rewrite all of it however small the change, which they still do: a crash can't corrupt a file saved that way. In place, memory stays at about 1 MiB plus the caller's own buffers, and only what changes is written, but **a crash or a failed write partway can corrupt the file**. Every operation gives the same results, errors and bytes both ways. The file keeps its inode, links and permissions. gzip-compressed files and `[compress …]` specs are refused. `FitsFile::is_in_place` tells which kind a file is. (#166)

  | 1.07 GB file, median of 9 | cfitsio | `edit` | `edit_in_place` |
  |---|---|---|---|
  | change one key | 1.4 ms, 11 MB RSS | 2,618 ms, 1,082 MB | 0.2 ms, 9 MB |
  | append a 2 KB table | 1.6 ms, 11 MB | 2,537 ms, 1,082 MB | 0.4 ms, 9 MB |
  | write one 4 MB plane | 10.7 ms, 14 MB | 3,040 ms, 1,086 MB | 7.8 ms, 14 MB |
  | create it plane by plane | 2,048 ms, 15 MB | 3,147 ms, 1,086 MB | 1,440 ms, 14 MB |
- `edit-benchmark` in `fits-benchmark`: the table above, with the bytes read and written.

### Changed

- **compat: writing headers and adding HDUs is faster.** Changing one HDU no longer parses the file's other headers again. Creating 500 small images in one file takes 5 ms instead of 486 ms, and 5,000 `write_key` calls on a 50-HDU file 219 ms instead of 1,143 ms.

- **compat: a section, row or region of a tile-compressed image decodes only the tiles it overlaps,** so damage to other tiles no longer makes it fail, as with cfitsio.

### Fixed

- **compat: a file that ends partway through its last HDU's data opens, as it does with cfitsio,** with `open`, `edit`, `edit_in_place` and `from_bytes`. Before, none of its HDUs could be read, or, with `edit`, changed.
  - Headers and the data that is there read normally. Reading missing data fails with cfitsio's status, `END_OF_FILE` (107) or `READ_ERROR` (108), or `NO_COMPRESSED_TILE` (415) if a compressed image's tile table is cut short. A header that claims far more data than the file has costs no memory.
  - cfitsio also fails to read data that is there if the 2880-byte record holding it isn't whole. That data reads here.
  - Keys, and the data that is there, can be changed. Writing data where the file has none, or adding rows or an HDU after it, is an error that leaves the file as it was. cfitsio fills in zeros for the missing data there, or writes an HDU that nothing can find.
  - The core readers, such as `parse_fits`, still refuse these files.
- **compat: writing rows past the end of the last table no longer panics when the file lacks the padding of its last block.** The file is padded as the table grows.
- **compat: `create_image`, `create_table` and `create_ascii_table` never return an HDU that isn't in the file.** On a file whose last HDU lacks its block padding, they returned an earlier HDU, and the new one was written where neither fitsio-pure nor cfitsio could find it, as cfitsio also does. The last HDU is now padded first, which gives the bytes cfitsio writes when the padding is there. Only zeros, or only blanks, after the last HDU are filler, which the new HDU replaces: the file now ends where it does. On a file with any other bytes there, which cfitsio overwrites, they now fail and leave the file as it was.
- **compat: `FitsFile::edit` refuses a write-protected file, as cfitsio and `edit_in_place` do,** with status 104 (`FILE_NOT_OPENED`). It opened one, and saving replaced it, as that needs only permission to write to its directory. Make the file writable first to edit it.
- **compat: `write_key` with `HISTORY` or `COMMENT` adds a card each time, as `fitsio` does through cfitsio, instead of overwriting the last one.** A second commentary write to an HDU, even on a newly created file, replaced the first card's value and kept the old text as a comment, so `HISTORY` records were lost. A `COMMENT` write also overwrote the standard "FITS (Flexible Image Transport System)" comment of a new file. Other keys are still updated in place. The cards written now match `fitsio` 0.21.9 with cfitsio byte for byte, on new files and on files opened for editing.
- **compat: floats written to integer images and columns without scaling are truncated toward zero, as cfitsio stores them, not rounded.** `0.6`, `1.5` and `-0.6` are now stored as `0`, `1` and `0`; they were `1`, `2` and `-1`. Scaled images and columns, which include `i8`, `u16` and `u32` ones, still round, as cfitsio does.
  - `u64` columns truncate too, and keep the low digits: `1.5` and `100.9` were both stored as `0`.
  - Values from 0.49 to 0.5 past the range of the stored type are now errors, as in cfitsio.
- **A NaN or infinite header value is refused instead of written.** `Card::new`, `serialize_header`, `hierarch_cards` and the `edit` functions return `Error::InvalidValue`, and compat `write_key` fails with status 402 (`BAD_F2C`), as `fitsio` does through cfitsio, leaving the header as it was. This covers `f64`, `f32` and complex values. Before, they were written as a bare `NaN` or `inf`, with `Ok` returned; cfitsio can't read such a card, and astropy refuses the whole header. A file that already holds one still reads as before, and compat can still write its other keys or repair that one.

## 0.31.3

A patch release fixing 0.31.2's cache of where each file's HDUs lie: a file rewritten at the same length could reopen with a false "changed on disk" error or the wrong HDU count. 0.31.2 is yanked.

- **cargo-semver-checks against 0.31.2** (`--all-features`, patch release): 229 checks, all pass.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits builds, and its tests pass but for its existing timing test.
  - The probe that found the regression, 1,000 rewrites and reopens per way of rewriting, gives no errors or wrong counts on ext4 or tmpfs.

### Fixed

- **compat: reopening a file rewritten at the same length no longer fails with "the header of HDU n changed on disk after the file was opened", or counts its HDUs wrong.** 0.31.2 cached where each file's HDUs lie, keyed by its device, inode, length and modification time. A file rewritten within one tick of the filesystem's clock (a millisecond on ext4, a second on some filesystems) could keep that key, including after fitsio-pure's own edit and save, or when a removed file's inode was reused. The stale index was then checked only against the first HDU read. A later HDU that differed failed as if it had changed after the open, and `num_hdus` gave the old count. On ext4, rewriting a file and reopening it 1,000 times failed 282 to 861 times, depending on how it was rewritten, and counted alternating 2- and 3-HDU files wrong 465 times.
  - **Settled files only:** only files last modified at least 2 seconds ago are cached. Any later change to one shows in its modification time.
  - **Walked again on mismatch:** an HDU whose header doesn't match the cached index, or that the index lacks, makes `FitsFile` walk the file again and use the new walk. A changed header now fails only for a file walked since it was opened.
  - **Counts from a walk:** `num_hdus`, `iter` and `parsed` walk the file again when its HDUs came from the cache, as the count rests on every header.
  - **Saves drop the file:** a compat save drops the file from the cache, before and after writing it.
  - Reopening an unchanged 121-HDU file still takes 67 µs.

## 0.31.2

A patch release: compat `FitsFile::open` no longer parses every header in full, and reopening a file reuses its HDU index, so reopening a many-HDU file per read is about 10x faster.

- **cargo-semver-checks against 0.31.1** (`--all-features`, patch release): 229 checks, all pass.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits builds, and its tests pass but for its existing timing test.
  - mwalib's fitsio-pure port passes its 396 tests.

### Changed

- **compat: reopening a many-HDU file is about 10x faster: 67 µs instead of 677 µs per open and HDU move on a 121-HDU MWAX-shaped file, against 375 µs for cfitsio.** mwalib reopens its file for every (timestep, coarse channel) read. Each `FitsFile::open` used to parse every header in full, which meant 121 headers and their cards for every 9 MB read.
  - **Skim on open:** `FitsFile::open` now only skims the headers, to find where each HDU lies. Every card is still checked, but only the cards giving an HDU's kind, shape and length are decoded, without their comments. A header's other cards are parsed when its HDU is first used.
  - **Index cache:** what each walk finds is kept for the process, for the last 256 files opened. A file is identified by its device, inode, length and modification time, so reopening an unchanged file reads only the headers of the HDUs it uses. Each of those headers is checked against a hash of the header that was walked. A file whose header has changed is walked again.
  - **`FITSIO_PURE_HDU_INDEX_CACHE`:** set this environment variable to keep another number of files, or to `0` to turn the cache off.
  - **`hdu`:** `FitsFile::hdu` by index reads just that HDU's header. By name, it reads headers in order only until one matches.
  - **Behaviour unchanged:** which files open, their errors and status codes, HDU counts and HDU contents are as before. This was checked against the full parse over the fits-test-cases corpus and 3,761 corrupted and truncated variants of it.

  | 60 reads of a 9.2 MB `BITPIX = -32` HDU, `/dev/shm` | open + HDU | syscalls |
  |---|---|---|
  | 121-HDU file, 0.31.1 | 677 µs | 7,685 |
  | 121-HDU file, now | 67 µs | 607 |
  | 121-HDU file, now, cache off | about 700 µs | 7,748 |
  | 121-HDU file, cfitsio | 375 µs | 10,861 |
  | 1-HDU control, 0.31.1 / now / cfitsio | 48 / 48 / 89 µs | 544 / 488 / 1,419 |

  The reads themselves are unchanged, at 2.7 ms each.

### Added

- `reopen-benchmark` in `fits-benchmark`: mwalib's open-per-read loop over a synthetic 121-HDU MWAX-shaped file and a 1-HDU control, timing open plus HDU move and the read separately, for fitsio-pure and, with `--features cfitsio`, cfitsio.

## 0.31.1

A patch release: with the `parallel` feature, streaming physical reads of tile-compressed images no longer take about twice as long as reading the file into memory first.

- **cargo-semver-checks against 0.31.0** (`--all-features`, patch release): 229 checks, all pass.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits builds, and its tests pass but for its existing timing test.

### Fixed

- **`FitsReader::read_physical` on a tile-compressed image is no longer about twice as slow as reading the file into memory first with the `parallel` feature.** The stream decoded tiles in 1 MB batches, and read each batch only after the one before had decoded, so most cores sat idle between small batches. Batches are now 4 MB, and each is read while the one before it decodes. At most two batches of compressed tiles are held at once.

  On 64 cores, a whole-image read takes:

  | Image | Stream before | Stream after | In memory, with the file read |
  |---|---|---|---|
  | 26 MP `RICE_1` | 111 ms | about 60–70 ms | about 65–80 ms |
  | MWA `RICE_1` | 31 ms | about 18–22 ms | about 17–20 ms |

  Single-threaded reads are unchanged.

### Added

- `physical-benchmark` in `fits-benchmark`: times stream against in-memory physical reads, whole and by box, on given files or a synthetic `RICE_1` image. `--max-ratio R` fails if a whole-image stream read is more than `R` times the in-memory one.

## 0.31.0

A minor release with physical (scaled `f32`/`f64`) reads of a whole image or a region, from memory or any `Read`. Tile-compressed images are decoded one tile at a time. A tile-compressed header that lies about the image size is now an error on every read path.

- **cargo-semver-checks against 0.30.1** (`--all-features`, minor release): 202 checks, all pass. The new items are additions.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits builds, and its tests pass but for its existing timing test, which fails the same way against 0.30.1.

### Added

- **Physical reads: scaled `f32` or `f64` values of a whole image or a region, straight from memory, a file or a stream.**
  - `image::read_physical::<T>(fits_data, hdu, region, blank)` and `read_physical_into`;
  - `FitsReader::read_physical::<T>(region, blank)` and `read_physical_into`, over any `Read`.

  `T` is `f32` or `f64` (`image::Physical`).

  - **`Region`:** `Whole`, `Plane(n)`, `Rows { plane, rows }` or `Box(ranges)`, axes fastest first. `Region::bounds` and `Region::shape` give the region in a given image.
  - **`Blank` policy for undefined pixels:**
    - `Nan` (the default): `BLANK` and NaN pixels read as NaN;
    - `Keep`: `BLANK` is ignored, as with cfitsio's `fits_read_img` and a null value of 0, and as `compat` reads;
    - `NanIfScaled`: `Nan` for a scaled image, `Keep` for an unscaled one, as astropy reads.

  **Values.**
  - **Matching the existing reads:** with `Region::Whole` and `Blank::Nan`, the values are `read_image_physical_f32`'s (`f32`) and `read_image_physical`'s (`f64`), bit for bit. A region equals the same slice of those. This is checked over every image in fits-test-cases and over every codec and BITPIX.
  - **Matching cfitsio:** `fits_read_subset` (`ffgsv`) gives the same values with a NaN null value (`Nan`) and with none (`Keep`, bit for bit).
  - **-0.0 and NaN payloads are kept or canonicalised, by policy.** `Blank::Nan` keeps the existing physical reads' behaviour: every pixel goes through `BZERO + BSCALE * pixel`, so an unscaled float image's `-0.0` reads as `+0.0` and every NaN as the canonical NaN. `Blank::Keep` copies an unscaled float image bit for bit, as cfitsio and `compat` do.
  - **Known differences from cfitsio:**
    - Lossy `HCOMPRESS_1` 8- and 16-bit values are clipped to the stored type's range, as cfitsio's integer reads (and fitsio-pure's existing reads) do; cfitsio's float reads leave them unclipped.
    - A quantized float image's null pixels read as NaN even under `Keep`; cfitsio without null checking dequantizes the `ZBLANK` marker.
    - An `f64` read of a quantized `BITPIX = -32` image gives the image's `f32` values widened, where cfitsio's double read skips the `f32` rounding.

  **Memory and I/O.**
  - A tile-compressed image decodes only the tiles the region overlaps, each straight into the output: no copy of the whole image, raw or compressed.
  - A stream reads only what the region needs:
    - the runs of a plain image's pixels, about 1 MiB at a time;
    - a tile-compressed image's table rows, then its tiles about 1 MiB at a time.

    Seekable readers seek past the rest. A heap stored out of table order is read whole instead.
  - **Measured** on a 24 MP (6000 × 4000) `BITPIX = 16`, `BZERO = 32768` frame, warm cache, default features (best of 5, peak RSS):

    | File | Read | Time | Peak RSS |
    |---|---|---|---|
    | Plain, 48 MB | `fs::read` + `read_image_physical_f32` | 148 ms | 139 MB |
    | | `compat` `read_image` | 259 ms | 94 MB |
    | | stream `read_physical` | 121 ms | 95 MB |
    | | stream, a 1000 × 1000 box | 6 ms (2.0 MB read) | 5.5 MB |
    | `RICE_1` sky frame, 18 MB | `fs::read` + `read_image_physical_f32` | 319 ms | 157 MB |
    | | `compat` `read_image` | 490 ms | 157 MB |
    | | stream `read_physical` | 287 ms (28 reads) | 96 MB |
    | | stream, a 1000 × 1000 box | 55 ms (4.6 MB read) | 7 MB |

- **`FitsData::first_image()` and `FitsReader::next_image_hdu()`** find the first HDU holding an image with pixels, skipping an empty primary.
- **`image::equivalent_bitpix(hdu)`**: cfitsio's `fits_get_img_equivtype`, with 10, 20 and 40 for `i8`, `u16` and `u32`. `compat::ImageType::equivalent` now uses it.
- **`image::physical_range(hdu)`**: the stored type's range through `BSCALE`/`BZERO`, for normalising by type maximum.

### Changed

- Tile-compressed images are decoded one tile at a time. `read_tiled_image` builds on the same per-tile decoder as the physical reads; its output is unchanged for valid files.

### Fixed

- **A tile-compressed image whose header lies about its size is an error on every read path, instead of an abort or wrong pixels.** An image's `ZNAXISn` can be edited without its tile table, or its table can be truncated. Before this release, depending on the path, a read could:
  - abort on an allocation of up to terabytes;
  - return hundreds of millions of fill pixels;
  - return the wrong pixels for a small region.

  The checks:
  - `ZTILEn` must cut `ZNAXISn` into exactly as many tiles as the table has rows, and the `ZNAXISn` product must not overflow. This is checked before anything is allocated for the image.
  - A Rice tile can't claim more pixels than its data can encode.
  - A decoded tile must hold exactly its pixels. A short tile was zero-padded before.
  - Output and tile buffers are allocated fallibly and zeroed by the allocator. A claimed size that can't be allocated is an error, and pages a failed decode never reaches are never touched.

  These cover the physical reads, `read_image_data`, `read_image_physical`, `read_image_physical_f32` and the streaming reads. The four "lying header" fixtures in fits-test-cases `malformed/` are regression tests.

## 0.30.1

A patch release with two performance fixes, plus three small helpers refimage was writing itself:
- compat image reads no longer allocate and fault in a fresh buffer on every read, a regression in 0.30.0 that MWA's reopen-per-read pattern hit hard;
- `HCOMPRESS_1` writing uses about a third of the memory.

- **cargo-semver-checks against 0.30.0** (`--all-features`, patch release): 229 checks, all pass. The new items are additions.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits builds, and its tests pass but for its existing timing test.

### Fixed

- **compat image reads no longer allocate a buffer per read.** 0.30.0's `read_image_into_buffer` allocated a zeroed staging buffer of up to 64 MiB on every read, and `read_image` held the raw and decoded pixels besides its output. With mwalib's reopen-per-read pattern, glibc handed each buffer back to the system and faulted it in again.
  - **How reads work now:** when the output type is at least as wide as the stored pixels, as when an image is read as its own type, the bytes are read straight into the output in one request and converted in place, as d3v-null suggested. A narrower type reads through a reused scratch buffer of at most 8 MiB.
  - **Measured** on a 121-HDU, 512 MB MWAX-shaped file, warm cache, reading HDU by HDU with a reopen per read:
    - minor faults fell from 244k to 4.2k, and `brk` calls from 241 to 6;
    - wall time fell from about 1.0 s to 0.43 s, the same as cfitsio (4.98k faults, 0.40–0.49 s);
    - read calls (15,007) and bytes (553 MB) are unchanged.

### Changed

- **`HCOMPRESS_1` writing uses about a third of the memory, and is faster.** Measured with refimage writing a 6000 × 4000 image with its whole-plane tile (peak RSS, 0.30.0 → now):
  - **u16:** 616 → 241 MB, about 2.7 → 2.1 s;
  - **f32:** 780 → 378 MB, about 3.0 → 2.4 s;
  - **u8 RGB:** 771 → 396 MB, about 7.0 → 4.1 s.

  The output is byte-identical: the fpack fixtures, the cfitsio parity matrix and these images are unchanged. Three changes make the difference:
  - **The transform works in place, in 32-bit integers where they can't overflow**, as cfitsio's `fits_hcompress` does for 8- and 16-bit images. Before, each tile was held three times: the gathered `i32` tile and two `i64` copies, about 20 bytes a pixel against 4.
    - A bound on the transform's growth decides between `i32` and `i64`. It holds for full-range 16-bit tiles up to 8192 pixels on a side, and for quantized floats.
    - Tiles past the bound are transformed in an `i64` copy, as before.
  - **Less copying around the transform.** The noise estimate behind a relative `hcompress_scale` converts a row at a time instead of copying the tile to `f64`, and a quantized float tile is freed before encoding.
  - **`write_compressed_image` streams to its sink.** It writes the header, table and each compressed tile (freed as it goes) to the sink, instead of joining them in a buffer first. `compress_image_hdu` sizes its output exactly.

### Added

- **`header::longstrn_cards()` and `header::needs_longstrn(cards)`.**
  - `longstrn_cards()` gives the `LONGSTRN = 'OGIP 1.0'` card and its four `COMMENT` cards, as cfitsio's `fits_write_key_longwarn` writes them.
  - `needs_longstrn(cards)` says whether a header continues a string over `CONTINUE` cards and lacks them. It knows the 68-character threshold, so callers don't need to.
- **`primary::build_primary_header_extend`**: `build_primary_header` followed by `EXTEND = T`, for a primary HDU that extensions follow.
- **`compress::noise_stats` and `NoiseStats`**: `estimate_noise` with the image's `min`, `max` and non-NaN count from the same pass. A quantizer needs the range where the noise is 0.

## 0.30.0

A minor release that adds `HCOMPRESS_1` writing, a public `HIERARCH` card builder and cfitsio's noise estimator: the pieces refimage needs to write all its FITS through fitsio-pure. It also brings faster reads of many-HDU files on parallel file systems, from Dev Null's (@d3v-null) Lustre patch, and header-parsing fixes found by a differential against refkv.

Header parsing changes in two visible ways:
- A `HIERARCH` long string's `CONTINUE` cards no longer appear in `Hdu::cards`; they are joined into their `HIERARCH` card.
- A string's trailing `&` is now kept when no `CONTINUE` follows.

- **cargo-semver-checks against 0.29.0** (`--all-features`): 202 checks, 201 pass. The one failure is `enum_variant_added` for `compress::Algorithm::Hcompress`, so this is 0.30.0 rather than a patch. Code that matches on `Algorithm` exhaustively needs an arm for it. Everything else is additions.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits, which uses `default-features = false` and the old API, builds; its tests pass but for its existing timing test.

### Changed

- **Faster reads of files with many HDUs on parallel file systems.** (#232) Ported from a patch by Dev Null (@d3v-null, MWATelescope). They measured mwalib reading 12.4 GB of MWAX raw data on Setonix's Lustre: from a cold cache, fitsio-pure took 27.2 s where cfitsio took 13.9 s. With the patch, fitsio-pure is slightly faster than cfitsio.
  - **Header reads skip the 64 KiB cache.** `FitsFile::open` reads each 2880-byte header block, and the `SIMPLE` check, on its own instead of through the 64 KiB block cache. mwalib reopens a file for every buffer read, so for a 121-HDU file each open read about 8 MB to see 350 kB of headers.
  - **Bigger single requests for buffer reads.** `read_image_into_buffer` and random-groups reads now read a run of values in one request up to 64 MiB, up from 1 MiB, so an 8 MiB HDU takes one request instead of eight. Their scratch buffer is never larger than the read asked for.
  - **Measured on a 121-HDU, 512 MB MWAX-shaped file** read HDU by HDU with a reopen per read, as mwalib does: bytes read fell from 1,494 MB to 553 MB, and `pread64` calls from 15,542 to 14,882.

### Fixed

- **Negative counts are errors, not panics.** (#230) `parse_fits` panicked with "capacity overflow" on `NAXIS = -1`. Negative values of these keywords were cast to `usize`: `NAXIS`, `NAXISn`, `PCOUNT`, `GCOUNT`, `TFIELDS`, `ZNAXIS`, `ZNAXISn`, `ZTILEn` and `ZVALn`. They now give `Error::InvalidHeader`, and so does an `NAXIS` over 999. As before, an extension whose header can't be read ends the file at the HDU before it.
- **A trailing `&` is kept when no `CONTINUE` card follows.** (#230) As in cfitsio's `ffgkls`, `&` marks a continued string only when the next card is a `CONTINUE`. Otherwise it is part of the value, as in the last request-URL card of `vizier/II_278_transit.fits`.
- **`HIERARCH` long strings are joined when parsed.** (#230) A `HIERARCH` string continued on `CONTINUE` cards becomes one card, as a standard keyword's long string does. Its text holds the whole value, so `hierarch`, `find_hierarch` and `hierarch_entry` read it in one piece. Writing the header splits it over `CONTINUE` cards again, laid out as cfitsio lays it out. compat's `read_key` still gives the first card's part, as cfitsio's `ffgkys` does.

### Added

- **`HCOMPRESS_1` tile-compressed writing.** (#222) `Algorithm::Hcompress` and `TileCompression::hcompress()` select a new encoder, a port of cfitsio's `fits_hcompress.c` (R. White, STScI). Integer images (`u8`, `i8`, `i16`, `u16`, `i32`, `u32`) are compressed as they are. `f32`/`f64` images are first quantized and dithered as for Rice, with per-tile `ZSCALE`/`ZZERO`, the lossless gzip fallback and `ZBLANK` nulls. Options:
  - **`TileCompression::hcompress_scale(f32)`**, `ZVAL1`, as `fpack -h -s` takes it. 0 is lossless. A positive scale is a multiple of each tile's noise (cfitsio's smallest non-zero MAD estimate). A negative one is an absolute scale.
  - **`TileCompression::hcompress_smooth(bool)`**, `ZVAL2`, asks readers to smooth lossy tiles as they decode.
  - **Tiles follow cfitsio's `HCOMPRESS_1` rules.** Without a tiling, tiles are whole rows: the whole image up to 30 rows, otherwise 16 or a nearby count that leaves at least 4 rows in the last tile. Tiles need exactly two dimensions longer than one pixel, each at least 4, and a tile dimension that would leave 1 to 3 pixels at the image edge is enlarged as cfitsio enlarges it. The other algorithms keep one row per tile by default.
  - **compat's `"file.fits[compress …]"` takes `H` and `HS` (smoothed), and the `s SCALE` option**, as cfitsio's `ffparsecompspec` does.

  Verified against cfitsio:
  - **Byte-identical tiles:**
    - every tile matches `fpack` 4.6.4 for `u8`/`i16`/`i32` at scales 0, 1, 2.5, 8, −20 and −3.5, and for `f32` with NaNs at `-q 4`/`-q 16` and the same scales;
    - in compat-parity, every data unit matches cfitsio's `[compress H…; s N]` for `u8`/`i16`/`u16`/`i32`/`f32`/`f64`, with default, explicit and enlarged tiles, lossless, noise-relative and absolute scales, and smoothing.
  - **New fixtures:** seven `fpack`-written fixtures in fits-test-cases `tile-compression/hcenc_*` are reproduced byte for byte from their uncompressed frames. The frames are non-square 97 × 61, with negative sky, saturated stars, NaNs and partial edge tiles. They cover 2-D 40 × 24 tiles, and 32 × 20 tiles that grow to 33 × 21.
  - **Reading back:** lossless output reads back pixel-exact. funpack, astropy and our decoder read our output as they read fpack's, with these exceptions, all shared by fpack's own files:
    - astropy wraps lossy 8- and 16-bit values that overshoot next to saturated cores, where cfitsio and fitsio-pure clip them;
    - funpack refuses lossy `u8` that overshoots;
    - cfitsio's lossy HCOMPRESS of quantized floats loses NaNs, decoding them as about 2e9.
- **`header::hierarch_cards` is public and in core**, no longer only built with `compat`. (#225) It builds the cards for a `HIERARCH` keyword (a name longer than 8 characters or containing spaces), with or without a `HIERARCH ` prefix on the name. Any value type works, and long strings continue over `CONTINUE` cards. The layout is cfitsio's (`ffpkys`/`ffpkls`): the result matches the `HIERARCH` cards cfitsio 4.3.1 wrote in fits-test-cases `cfitsio-writer/` byte for byte, as compat's `write_key`, which uses it, already matched cfitsio. The cards read back through `header::hierarch`/`find_hierarch`. astropy 8.0.1 reads integer, float, logical, short and long string values with their comments, and verifies the header without warnings.
- **`compress::estimate_noise` and `NoiseEstimate`: cfitsio's noise estimator.** (#226) `estimate_noise(&pixels, nx, ny)`, for `f32` or `f64`, gives the 2nd-, 3rd- and 5th-order MAD noise estimates that `fits_img_stats_float` gives, NaN pixels skipped. In compat-parity they are identical to cfitsio's, including on images too narrow for some estimates. `NoiseEstimate::best()` is the one cfitsio quantizes with. Together with `Quantize::step`, now documented with an example, this quantizes a whole image with one noise-based step, as refimage does, instead of a step per tile. Every tile's `ZSCALE` is then the step, while `ZZERO` and the dither stay per tile, and the tiles match cfitsio's for the same absolute step (a negative `q`).

## 0.29.0

A minor release that changes `Wcs::world_to_pixel`'s results for SIP headers with `AP`/`BP` (#219). There is no API break.

- **cargo-semver-checks against 0.28.0** (`--all-features`): 202 checks, 202 pass, no update required. The API change is one addition, `Wcs::world_to_pixel_sip_inverse`. The release is still minor rather than a patch because results change.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits, which uses `default-features = false` and the old API, builds; its tests pass but for its existing timing test.

### Changed

- **`Wcs::world_to_pixel` now refines a SIP `AP`/`BP` inverse on `A`/`B`, so its results change for every header with `AP`/`BP`.** (#219) 0.28.0 evaluated `AP`/`BP` directly, so it was only as accurate as the header's fitted inverse. Now `AP`/`BP` is the starting point for Newton iteration on the forward `A`/`B`, to 1e-10 px, as astropy's `all_world2pix` does. Headers without `AP`/`BP` are unchanged.

  | fixture (fits-test-cases `wcs/`) | 0.28.0 vs `all_world2pix` | now |
  |---|---|---|
  | `wcs_tan_sip` (random `AP`/`BP`, not an inverse) | 0.52 px | 1.3e-10 px |
  | `wcs_proj_tan_sip_inverse` (`AP`/`BP` fitted to order 5) | 6e-4 px in the image, 0.021 px at the grid's margin | 1.5e-10 px |

  The tests now compare `world_to_pixel` with `all_world2pix` on every SIP fixture, and pixel → world → pixel round trips through `AP`/`BP` headers to within 1e-6 px; 0.28.0 allowed 0.03 px.

### Added

- **`Wcs::world_to_pixel_sip_inverse`**: the header's `AP`/`BP` inverse alone, without the refinement, for anyone who wants 0.28.0's results. It matches astropy's `sip_foc2pix` of `wcs_world2pix` to 1.5e-10 px.

## 0.28.0

A breaking release. It replaces the optional bridge into CDS's `wcs` crate with pure-Rust projections in `fitsio_pure::wcs` (#214).

- **cargo-semver-checks against 0.27.0** (`--all-features`): 202 checks, 200 pass, 2 fail, both expected: the removed `cds-wcs` feature and the new `WcsKeys::distortion` field, which breaks struct literals of `WcsKeys`.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits, which uses `default-features = false` and the old API, builds; its tests pass but for its existing timing test.
- **Migrating from `cds-wcs`:** build a `wcs::Wcs` from the `WcsKeys` and call `pixel_to_world`/`world_to_pixel`. Pixels count from 1, as with the `wcs` crate. SIP headers, which the bridge refused, now work, and world to pixel is right for every CD matrix.

### Added

- **`wcs::Wcs`: pixel ↔ world transformations in pure Rust.** (#214) Built from a `WcsKeys`, `pixel_to_world` and `world_to_pixel` convert one point, one coordinate per WCS axis, FITS pixels counted from 1. It is `no_std` with `alloc`, like the rest of the core, and follows FITS WCS Paper II and WCSLIB:
  - **Projections:** zenithal `TAN`, `SIN` (with the `PV2_1`/`PV2_2` slant), `ARC`, `ZEA`, `STG`; cylindrical `CAR`, `MER`, `CEA` (`PV2_1`); all-sky `AIT`.
  - **Spherical rotation:** the full native ↔ celestial rotation, with Paper II's `LONPOLE` and `LATPOLE` defaults and WCSLIB's choice between two native-pole solutions. `PV1_3`/`PV1_4` stand in for absent `LONPOLE`/`LATPOLE`.
  - **SIP:** forward `A`/`B` with every term, the low-order ones included. World to pixel uses `AP`/`BP` when the header gives both, and otherwise inverts `A`/`B` by Newton iteration.
  - **Linear and spectral axes:** any axes coupled by the linear part. Spectral axes (`FREQ`, `WAVE`, `AWAV`, `VRAD`, `VOPT`, `VELO`, `ZOPT`, `BETA`, `ENER`, `WAVN`) are linear in their own type and scaled from `CUNITi` to SI, as WCSLIB gives them; celestial `CUNITi` in arcmin, arcsec, mas or rad scale to degrees.
  - **Refused with `WcsError::Unsupported`**, never computed wrongly: other projections (`AZP`, `ZPN`, `TPV`, `HPX`, conics, …), non-linear spectral algorithms (`-F2W`, `-LOG`, `-TAB`, …), `PV1_1`/`PV1_2` moving the reference point, any `PVi_m` a projection doesn't take (so SCAMP's TPV-style `PV` terms on `TAN`), and lookup-table distortion. Points outside a projection's domain are `WcsError::OutOfDomain`.
  - There is no frame conversion: celestial coordinates are in the header's own frame.

  Against astropy 8.0.1 (WCSLIB) on 13 new fixtures in fits-test-cases `wcs/` (one or more per projection; a near-pole field; `LONPOLE`/`LATPOLE` overrides; wide-field `CAR` and `AIT` with points outside their domains; TAN-SIP with and without `AP`/`BP`; a 4-axis `VRAD`/`STOKES` cube; and a `WAVE` cube with latitude before longitude), every grid point agrees to 1.3e-10° pixel to world and 1.6e-10 px world to pixel, and every point astropy can't convert is an error. The earlier `wcs/` and `scirs/` WCS fixtures agree too.
- **`WcsKeys::distortion`**: the lookup-table distortion keywords present (`CPDISja`, `CQDISia`, `D2IMDISi`), which `Wcs::new` refuses.

### Removed

- **Feature `cds-wcs` and its `TryFrom<&wcs::WcsKeys>` for the `wcs` crate's `WCSParams`.** (#214) This is a breaking change. The released `wcs` 0.4.2 projects with `mapproj` 0.4.0, which has two bugs whose fixes are merged in cds-mapproj-rust but not released: its SIP polynomial is wrong (cds-mapproj-rust#5), so the bridge had to refuse SIP headers, and its inverse of a non-symmetric CD matrix swaps the off-diagonal terms (cds-mapproj-rust#6, merged 2026-12-01), so world-to-pixel was off by up to 40 px on fits-test-cases' `wcs/` fixtures. Projections move into `fitsio_pure::wcs` itself instead. The optional `wcs` and `serde` dependencies go with the feature.

## 0.27.0

A minor release that adds a typed WCS keyword layer, the scope decided in #202. It also adds an optional bridge into CDS's `wcs` crate for projections.

- **cargo-semver-checks against 0.26.0** (`--all-features`): 202 checks, 202 pass, no update required. The API changes are additions: the `wcs` module and the `cds-wcs` feature.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits, which uses `default-features = false` and the old API, builds; its tests pass but for its existing timing test.
- **The `cds-wcs` bridge refuses headers with SIP distortion.** The `wcs` crate 0.4.2 evaluates SIP with `mapproj` 0.4.0, whose `SipCoeff::p` squares its running powers and never forms the low-order terms, so a SIP header's positions would be wrong (0.77° at a fixture's corner pixel). The fix is merged in `mapproj`'s repository but not yet released. `WcsKeys` reads and writes every SIP coefficient either way.

### Added

- **`wcs::WcsKeys`: World Coordinate System keywords, typed.** (#211, the scope decided in #202) It reads the keyword layer of WCS Papers I and II and SIP from a header, for the primary WCS and alternates `A`–`Z`, and writes it back. It does no projection maths.
  - **Axes:** which axes are celestial longitude and latitude, and their projection code; `CTYPEi`, `CUNITi`, `CRPIXi`, `CRVALi`; the image's `NAXISn`.
  - **Linear part:** one CD matrix, from `CDi_j`, from `PCi_j` × `CDELTi`, or from `CDELTi` + `CROTAi` of the latitude axis. CD wins, then PC, then CROTA, as Paper I tells readers. `form` records the form the header used, and `ignored` the keywords the precedence set aside. Paper I prohibits mixing CD and PC; wcslib, and so astropy, reads such a header as PC × CDELT instead.
  - **Projection and frame:** `LONPOLE`, `LATPOLE`, `PVi_m`, and `RADESYS`/`EQUINOX` (or the older `RADECSYS`/`EPOCH`), with Paper II's defaults from `radesys_or_default` and `equinox_or_default`.
  - **SIP:** `A_ORDER`/`B_ORDER`/`AP_ORDER`/`BP_ORDER` and every coefficient up to the order, the low-order ones (`A_0_0`, `A_1_0`, `A_0_1`) included.
  - **Writing:** `to_cards` writes the same cards in CD form, with SIP and the `-SIP` CTYPE suffix; `to_cards_as` writes PC × CDELT, or CROTA for a WCS read that way.
  - `WcsKeys::from_hdu` reads a tile-compressed image's WCS from its image header.

  On every WCS in fits-test-cases' new `wcs/` fixtures (PC × CDELT with an alternate, CROTA2, TAN-SIP with low-order terms, and a RA/DEC/FREQ cube), the parse matches astropy.wcs's: CD to 1e-14, every SIP coefficient, the axes, the form and the frame. Writing and reading back gives the same WCS in each form.
- **Feature `cds-wcs`: `TryFrom<&WcsKeys>` for the `wcs` crate's `WCSParams`.** This hands a header's WCS to CDS's projection engine ([`wcs`](https://crates.io/crates/wcs) 0.4, Apache-2.0 OR MIT) without the hand-normalisation adopters were doing. Through it, the `wcs` crate puts the corpus truth points at astropy's coordinates to 1e-9° (PC × CDELT, CROTA2, the cube and three TAN headers).
  - A WCS with SIP distortion is refused: `wcs` 0.4.2 evaluates SIP with `mapproj` 0.4.0, whose polynomial is wrong (it squares its running powers and never forms the terms without both `u` and `v`), so its positions would be wrong.
  - So are shapes the `wcs` crate has no fields for, rather than being dropped.
  - The feature is off by default, so default builds keep their dependencies.
  - Pixel to world (`WCS::unproj`) agrees with astropy. World to pixel (`WCS::proj`) in `wcs` 0.4.2 is wrong when the CD matrix isn't symmetric: up to 40 px on the `wcs/` fixtures, because `mapproj` 0.4.0 swaps the off-diagonal terms of its inverse. Its fix is an open pull request upstream, so convert world to pixel another way until a `wcs` release has it.

## 0.26.0

A minor release from porting [cool-japan/scirs](https://github.com/cool-japan/scirs)'s FITS module onto fitsio-pure. It adds two native helpers that adopters were writing themselves, and fixes heap reads for tables and tile-compressed images whose heap follows a gap. Thanks to the scirs port for the reports and fixtures, now in fits-test-cases.

- **cargo-semver-checks against 0.25.1** (`--all-features`): 202 checks, 202 pass, no update required. The API changes are additions: `tiled::uncompressed_header`, `header::hierarch` and `header::find_hierarch`.
- **Checks against this release:**
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged.
  - rustafits, which uses `default-features = false` and the old API, builds; its tests pass but for its existing timing test.

### Added

- **`tiled::uncompressed_header`: the header of the image a tile-compressed HDU holds.** (#201) It returns the header cfitsio's `fits_img_decompress_header` (and so `funpack`) gives it:
  - `ZSIMPLE`/`ZTENSION`/`ZBITPIX`/`ZNAXISn`/`ZEXTEND`/`ZPCOUNT`/`ZGCOUNT` become the image's own keywords, and `ZHECKSUM`/`ZDATASUM` its checksums;
  - the binary table's structure, checksums and compression keywords, and `EXTNAME = 'COMPRESSED_IMAGE'`, are dropped;
  - every other card is kept in order.

  An image compressed from a primary HDU gets a primary header and one from an extension an `IMAGE` extension header. One with neither `ZSIMPLE` nor `ZTENSION` becomes a primary image, as `funpack` writes it. Every tile-compressed image in fits-test-cases gets the same header as from cfitsio, card for card. rustafits and the cool-japan/scirs port each did this translation themselves.
- **`header::hierarch` and `header::find_hierarch`: native reads of `HIERARCH` keywords.** (#200) `parse_card` reads ESO's `HIERARCH ESO TEL TEMP = 1.5 / degC` as a commentary card: keyword `HIERARCH`, no value, the rest in the comment. Only compat's `read_key` read such cards as cfitsio does.
  - `hierarch(&card)` gives a `HIERARCH` card's name, value and comment.
  - `find_hierarch(&cards, name)` looks a name up as cfitsio does (ignoring case, with or without `HIERARCH `) and joins a long string continued on `CONTINUE` cards.

  Compat's `read_key` now uses the same code. `parse_card` is unchanged.

### Fixed

- **`read_binary_column_vla` reads a table whose heap follows a gap from its data unit alone.** (#199) When `THEAP` puts the heap after a gap, `PCOUNT` already counts the gap, but the bounds check added it again. A table's data unit on its own, as compat's disk reads pass it, then failed with `UnexpectedEof`, though the whole file read fine. The check now ends the data unit at `NAXIS1 × NAXIS2 + PCOUNT`. Found while porting cool-japan/scirs's FITS module.
- **Tile-compressed images whose heap follows a gap decode correctly.** (#204) The decoder took the heap to start right after the table's rows and ignored `THEAP`. With a gap, it read every tile from the wrong bytes: a decompression error, or wrong pixels without one. It now starts the heap at `THEAP`. cfitsio and `fpack` never write such a gap, but the FITS standard allows one.
- **A heap that runs into its data unit's padding reads through compat from disk and through `FitsReader`.** FITS 4.0 counts a gap before the heap in `PCOUNT`, but astropy and fitsverify read `PCOUNT` as the heap's size from `THEAP`. A file written their way has its heap end past the data unit the standard computes, in the block padding. Reading a whole file in memory always handled this. A tile-compressed image read through compat from disk, or through the streaming `FitsReader`, now also reads the data unit's padding, as far as the file has it, instead of failing with end of file.

## 0.25.1

A patch release fixing two silent tile-decompression bugs, found by @eg013ra1n while reviewing rustafits' compressed-image support. Both read cfitsio-written files wrongly without returning an error.

- **cargo-semver-checks against 0.25.0** (`--all-features`): 202 checks, 202 pass. No API change.
- **Fixtures:** six files written by the reference `fpack` from CFITSIO 4.6.4 are now in fits-test-cases (lossy HCOMPRESS `u16`/`i16`/`u8`, `u16` PLIO, and RICE and `i16` PLIO controls). fitsio-pure decodes every pixel as cfitsio does.
- **Checks against this release:** FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged. rustafits passes but for its existing timing test.

### Fixed

- **Lossy HCOMPRESS no longer wraps out-of-range 8- and 16-bit values.** (#193) Near saturated stars, a lossy HCOMPRESS image (`fpack -h -s N`) decodes slightly past its type's range: 65542 for a 65535 `u16` pixel, say. The decoder now clips such values to the range, as cfitsio does. Before, it wrapped them, so saturated cores came back near-black (65542 became 6) without any error. RICE is unaffected. Found, measured and patched by @eg013ra1n.
- **PLIO_1 unsigned 16-bit images decode correctly.** (#194) PLIO can't code negative values, so cfitsio stores unsigned 16-bit images (`ZBITPIX = 16`, `BZERO = 32768`) offset by +32768 and takes the offset off when decoding. fitsio-pure now does the same. Before, every pixel came back 32768 too high (mod 65536), without any error. Signed 16-bit and 8-bit PLIO were and are correct. fitsio-pure doesn't write PLIO. Reported, analysed and first patched by @eg013ra1n; fixed by @dannyward630 (#196).

## 0.25.0

A minor release from the MWA chain's switch to fitsio-pure. Compat now writes the files `fitsio` writes byte for byte, and reads and appends far faster with far fewer syscalls. Nothing in the API is removed or changed. `GroupsWriter::with_header` and `value::cfitsio_rounded` are new. Written bytes change, so read the output changes.

- **cargo-semver-checks against 0.24.0** (`--all-features`): 202 checks, 202 pass. It can't see the output changes.
- **Checks against this release:**
  - The MWA comparison (mwalib, Birli and hyperdrive with each backend) finds 79 of 80 outputs byte-identical before #188, which fixes the last.
  - Birli runs in 2.8 s against cfitsio's 2.9 s (18 s with 0.24.0).
  - FastFitsCutter, soar-video, Transit-Detector, serialimage, refimage and AstroBurst pass against it unchanged. rustafits passes but for its existing timing test.
  - FastFitsCutter writes WCS floats through compat `write_key::<f64>`, so its cutouts' `CRVALn`/`CDELTn` are now written with 15 significant digits, as they were under `fitsio`.

### Output changes

Written headers change bytes. Values and comments read back the same, except where noted.

- **Floating-point card values are laid out as cfitsio writes them.** (#178) This is C's `%G` form, as cfitsio's `ffpkyd` writes it, in place of `1.000000000000000E0`-style E notation:

  | value | before | now |
  |---|---|---|
  | `1.0` | `1.000000000000000E0` | `1.` |
  | `0.0` | `0.0` | `0.` |
  | `229760000.0` | `2.297600000000000E8` | `229760000.` |
  | `2458089.5` | `2.458089500000000E6` | `2458089.5` |
  | `1e-20` | `1.000000000000000E-20` | `1.0E-20` |

  - **Compat `write_key::<f64>`** rounds to cfitsio's 15 significant digits, as `fitsio` does, so its cards are byte-identical to `fitsio`'s: over 2013 values, every card matched. The 16th digit now differs from what compat wrote before (`-2559454.0788030702` is written `-2559454.07880307`), as in a `fitsio`/cfitsio file.
  - **The native API (`Value::Float`, `header::Card`) loses no precision.** It uses 15 digits when they read back as the value, which matches cfitsio byte for byte, and otherwise the 16 or 17 that do (`-2559454.0788030704`). Before, it always wrote 16, which didn't always read back exactly.
  - **To write cfitsio's text through the native API,** for example random-groups `PZEROn` cards, write `Value::Float(value::cfitsio_rounded(v))`.
  - A value longer than the 20-column field (`-1.2345678901234567E-100`) now starts at column 11 instead of being cut off. A comment after it follows it, rather than overwriting it.
  - Headers that compat rewrites, such as on any `write_key`, now keep a cfitsio-written float card's text as cfitsio wrote it.
- **Compat `FitsFile::create` and `create_table` write cfitsio's headers.** (#180) Files made through them, data included, are byte-identical to `fitsio`'s from the same calls.
  - **Primary HDU:** `create()`'s primary (and `with_custom_primary`'s) is the one cfitsio's `ffphpr` writes. It uses cfitsio's comments (`file does conform to FITS standard`, `number of bits per data pixel`, `length of data axis n`), then `EXTEND = T` and the two `COMMENT` cards citing the FITS definition. Before, it had no `EXTEND` or `COMMENT` cards and used different comments.
  - **Unsigned and signed-byte images** (primary and `create_image`): `BZERO`/`BSCALE` carry cfitsio's comments (`offset data range to that of unsigned short`, `default scaling factor`).
  - **Tables:** `create_table` lays the header out as `ffphbn` does:
    - its comments (`binary table extension`, `width of table in bytes`, `label for field   1`, `name of this binary table extension`, …);
    - `TTYPEn` before `TFORMn`, with a `TFORMn` comment naming the stored type (`BIT`, `4-byte INTEGER`, `ASCII Character`, …);
    - for unsigned and signed-byte columns, `TZEROn` with its comment, then `TSCALn = 1`.

    Before, there were no comments and `TFORMn` came first.
  - The native builders (`primary::build_primary_header`, `bintable::build_binary_table_cards`) are unchanged.
  - **One remaining difference:** the `u64` offset (`2^63`, for `UnsignedLongLong` columns and images) is written `9.223372036854775808E+18`, where cfitsio writes the integer `9223372036854775808`. A header value can't hold that integer.
- **Compat `create_image` writes cfitsio's image extension header.** (#188) `XTENSION`, `BITPIX`, `NAXIS`, `NAXISn`, `PCOUNT` and `GCOUNT` carry the comments cfitsio's `ffphext` writes (`IMAGE extension`, `length of data axis n`, `required keyword; must = 0`, …). Before, they had none. Images it adds, data included, are now byte-identical to `fitsio`'s, for every image type but `u64`, whose `BZERO` is the float noted above. For hyperdrive this was the last difference: its solutions file.
- **`GroupsWriter::with_header` writes a random-groups header in the caller's order.** (#179) `GroupsWriter::new` always writes the `PTYPEn`/`PSCALn`/`PZEROn` cards before the caller's, so Marlu's UVFITS order, `BSCALE` before the parameters, couldn't be reproduced. `with_header` takes the whole header, from `SIMPLE` on, writes it as given, and takes the shape of the data from it. Built from `groups_header` with `BSCALE` inserted before `PTYPE1`, a UVFITS header is now byte-identical to Marlu's cfitsio-written one. `new` writes what it did before.

### Performance

- **Appending table rows one at a time is about 10× faster.** (#184) Writing a row past the end of a table with compat `write_col_bit`, `write_col` or `write_col_range` used to reparse the whole file and the table's columns for every row. Now:
  - growing the table updates the file's parse in place instead of discarding it;
  - writes to data no longer discard the parse at all;
  - each table's column layout is parsed once, until its header changes;
  - bit writes go a byte at a time.

  Writing 396,288 rows of a `768X` column (Birli's mwaf flags) one row at a time took 6.8 s and now takes 0.63 s. Writing single `J` cells went from 16 µs to 2.1 µs each. The bytes written are unchanged.
- **Files opened with compat `FitsFile::open` are read with far fewer, larger requests.** (#185) This matters on network filesystems such as Lustre.
  - **Positional reads:** `pread` on Unix, `seek_read` on Windows, instead of a seek and a read under a lock. That halves the syscalls, and threads reading one file no longer wait for each other.
  - **Small reads come from a cache:** a read under 64 KiB, such as a table cell, a group's parameters or a header, is served from the 64 KiB block it falls in. The last 16 blocks read (1 MiB) are kept.
  - **Image reads into a buffer** (`read_image_into_buffer`, `read_section_into_buffer`) read up to 1 MiB at a time rather than 16 KiB.
  - **Column reads** also use the cached column layout. Reading a 256-row, 15-column table a cell at a time took 116 ms and now takes 2.3 ms.
  - **Group parameters of long groups are read on their own.** (#189) Where fewer than 8 random groups fit in a block, as with MWA's 36,884-byte groups, `read_group_params` reads just the parameters, unless their block is already kept. Otherwise a scan of every group's parameters would read the whole file through the cache. A metadata scan of 4,000 such groups, then a pass over parameters and data, read 2.0× the file and now reads 1.0× (6,316 reads, up from 4,541).

  Reads and seeks, on synthetic versions of the MWA workloads:

  | workload | before | now |
  |---|---|---|
  | every cell of a 256 × 15 table, one at a time | 7,688 | 3 |
  | params then data of each of 2,000 UVFITS groups (74 MB) | 16,004 | 1,128 |
  | 24 × 1 MiB images, read into a buffer | 3,124 | 52 |

## 0.24.0

A minor release with two changes to compat, found while adding an opt-in fitsio-pure backend across the MWA chain. Both make compat behave as `fitsio` 0.21 does. One changes behaviour silently, so read the first section.

- **cargo-semver-checks against 0.23.0** (`--all-features`): 202 checks, 200 pass, 2 fail, both the expected `read_col_range` signature change (`FitsHdu::read_col_range` and `ReadsColRange::read_col_range`). It can't see the `read_key::<String>` behaviour change.
- **Native (non-compat) API:** no source change since 0.23.0.
- **Checks against this release:**
  - the mwalib port passes 317/317, with its original cfitsio long-string assertions (`ffgkys`) restored and its long-string reads moved to `read_key_longstr`;
  - FastFitsCutter, soar-video, Transit-Detector, serialimage and refimage pass against it unchanged.

### Silent behaviour change: `read_key::<String>` no longer merges `CONTINUE` cards

**What changed:** compat `read_key::<String>` (and `HeaderValue<String>`) now reads a string key as `fitsio` does, through cfitsio's `ffgkys`: from the key's own card only. (#174)

**Who is affected:** code still compiles, but if it reads a long string value, one continued over `CONTINUE` cards, it now gets only the first card's part, ending in `&`. Until 0.23.0, compat merged the `CONTINUE` cards, and the docs wrongly said that matched `ffgkys`.

| Key | 0.23 `read_key::<String>` | 0.24 `read_key::<String>` |
|---|---|---|
| `STR200` (200 characters over 3 `CONTINUE` cards) | all 200 characters | `"200:abc…xyz&"`, the first card's 67 characters and its `&` |
| `CHANNELS` in an MWA metafits | `"109,110,…,132"` | `"109,110,…,125&"` |
| any value that fits one card | unchanged | unchanged |

**Fix (one call):** read the whole value with the new **`FitsHdu::read_key_longstr`**, the equivalent of cfitsio's `ffgkls` (`fits_read_key_longstr`).
- `hdu.read_key::<String>(&f, "KEY")` → `hdu.read_key_longstr::<String>(&f, "KEY")`
- `hdu.read_key::<HeaderValue<String>>(…)` → `hdu.read_key_longstr::<HeaderValue<String>>(…)`, whose comment is the last one among the cards.
- A key that isn't continued reads the same either way, so switching every possibly-long key is safe.
- `HIERARCH` long strings work the same way.

Over every key of 23 MWA metafits and UVFITS files (3011 keys), `read_key::<String>` now matches `ffgkys` byte for byte, `CONTINUE` keys included. Across 690 write/read cases, `read_key_longstr` matches `ffgkls` and `read_key` matches `ffgkys`.

### Changed

- **Compat `read_col_range` takes `rows: &Range<usize>`, as in `fitsio`.** (#173) Before, it took `start_row, num_rows`, so code written for `fitsio` failed to compile with E0061. This applies to `FitsHdu::read_col_range(file, name, &range)` and `ReadsColRange::read_col_range(file, hdu, name, &range)`. Migrate `read_col_range(f, name, start, n)` to `read_col_range(f, name, &(start..start + n))`. As before, every value of each row is read, `repeat` of them for a vector column. On mwalib's metafits `TILEDATA` (`16I` `Delays`, scalar `Antenna` and `North`), the values equal `fitsio`'s for every range tried.

### Fixed

- **The published crate's tests pass.** `tests/parallel.rs` and `tests/physical_f32.rs` read HCOMPRESS/PLIO fixtures from `crates/compat-parity`, which isn't packaged, so `cargo test` on the `.crate` failed with `NotFound`. They now skip those checks when the fixtures are absent, as the corpus tests already do. The packaged crate's tests now pass with default features, with `compat`, and with all features.

## 0.23.0

This release brings compat's API in line with `fitsio` 0.21. It also adds what the MWA chain (mwalib → Marlu → Birli → mwa_hyperdrive) needed to drop cfitsio: bit columns, random groups (UVFITS) read and write, in-place and seek-based table I/O, and `COMMENT`/`HISTORY`/`HIERARCH` writers that match cfitsio. It is a minor release because compat's table and image-read types changed shape; the migration notes below list each change.

Scratch ports of the chain onto this release pass their test suites, with the small port changes the migration table describes:

| crate | tests |
|---|---|
| mwalib | 317/317 |
| Marlu | 139 + 8 |
| Birli | 120 + 7 + 9 |
| mwa_hyperdrive | 332 + 26 |

### Migrating from 0.22

Old name or shape → new, all in `fitsio_pure::compat`:

| 0.22 | 0.23 |
|---|---|
| `HduInfo::TableInfo { column_count, row_count }` | `HduInfo::TableInfo { column_descriptions, num_rows }`; `column_count` is `column_descriptions.len()` |
| `ColumnDescription { name, data_type: ColumnDataDescription }` | `ColumnDescription { name, data_type: Option<ColumnDataDescription> }`, built with `ColumnDescription::new(name).with_type(t).that_repeats(n).with_width(w)` |
| `ColumnDescription::to_concrete()` | `ColumnDescription::create()?` |
| `ConcreteColumnDescription { name, data_type: ColumnDataType, repeat, width }` | `ConcreteColumnDescription { name, data_type: ColumnDataDescription }` |
| `ColumnDataDescription { data_type, repeat, width }` | `ColumnDataDescription { repeat, width, typ }` |
| `ColumnDataDescription::new(t).with_repeat(n).with_width(w)` | `ColumnDataDescription::new(t, n, w)`, `::scalar(t)` or `::vector(t, n)` |
| `ColumnDataType` with 8 variants | 15 variants; exhaustive `match`es need the new ones (`Bit`, `SignedByte`, `UnsignedShort`, `UnsignedLong`, `LongLong`, `UnsignedLongLong`, `Text`) |
| `FitsFile::create_table(&str, &[bintable::BinaryColumnDescriptor])` | `FitsFile::create_table(impl Into<String>, &[ConcreteColumnDescription])` |
| `images::ReadImage` (per pixel type: `f32::read_image(&f, &hdu)`) | `images::ReadPixels`; the calls are unchanged once it is imported |
| `images::ReadsImage` with `image`/`section`/`rows`/`region` | `images::ReadImage` (`fitsio`'s container trait, for `Vec<T>` and `ArrayD<T>`) with `read_image`/`read_section`/`read_rows`/`read_row`/`read_region` |
| `ArrayD::<T>::read_image(…)` returning `Vec<ArrayD<T>>` (one element) | returns the `ArrayD<T>` |
| `ReadImage::read_region(…, &[Range<usize>])` on the container | `&[&Range<usize>]`, as `FitsHdu::read_region` already took |
| `FitsFile::iter() -> Result<Vec<FitsHdu>>` | `FitsFile::iter() -> FitsHduIterator`: drop the `?`, and use `.count()` for `.len()` |
| `FitsHdu::write_col(&self, file, name: &str, data) -> Result<()>` | `write_col<T, N: Into<String>>(…) -> Result<FitsHdu>`; a trailing `?;` is unaffected |
| `FitsHdu::read_cell_value`/`read_col_range` with `T: ReadsColRange` | `T: ReadsCol`, which now has `ReadsColRange` as a supertrait: generic code bounded on `ReadsColRange` that calls these bounds on `ReadsCol` |
| `WritesCol::write_col` (required) | `WritesCol::write_col_range` is required and `write_col` provided, as in `fitsio`; only custom implementations change |
| `bool` reads of a bit (`X`) column: a `Message` error | still an error; read bits with `FitsHdu::read_col_bit`, or packed bytes with `read_col::<u8>` |
| 0.22.1: reading a missing column fails with `COL_NOT_FOUND` (219) | `Error::Message("Cannot find column \"NAME\"")`, as in `fitsio` and 0.22.0; writes still give 219 |

**Bytes written change in two places** (values and comments read back the same):
- **Comment position:** a string value's comment starts at column 32 after a short value, as cfitsio writes it (#149).
- **Long strings:** a string continued over `CONTINUE` cards with a comment is laid out as cfitsio's `ffpkls` lays it out (#102).

Tools that diff FITS output byte for byte will see both.

**cargo-semver-checks** against 0.22.1 (`--all-features`): 202 checks, 192 pass, 10 fail, all expected:
- the `TableInfo` fields, `ColumnDataDescription`/`ConcreteColumnDescription` fields, `to_concrete`/`with_repeat`/`with_width` removed;
- `ColumnDataDescription::new`'s parameters;
- `create_table`'s and `write_col`'s generic parameters;
- the `ReadsImage` trait removed;
- the new `ColumnDataType` variants and their discriminants.

It doesn't see the `ReadImage`/`ReadPixels` rename, `iter()`'s return type, the `ArrayD` read results, or the `ReadsCol` and `WritesCol` trait changes listed above.

### Changed: compat table types match `fitsio` 0.21

These are breaking changes, so code written against `fitsio` compiles unchanged. (#91, #98)

- **`HduInfo::TableInfo` is `{ column_descriptions, num_rows }`,** as in `fitsio`, replacing `{ column_count, row_count }`. `column_descriptions` describes each column as `fitsio` does, from cfitsio's `ffgbcl`: the stored type whatever `TZEROn` is, the `TFORMn` repeat, and a width of 1. It matches `fitsio` on all 21 binary tables in the test corpus that `fitsio` can open. `fitsio` panics on complex and variable-length columns; here those are described as `Float`/`Double` pairs and by their element type.
- **`ColumnDescription` is `fitsio`'s builder:** `ColumnDescription::new(name).with_type(t).that_repeats(n).with_width(w).create()?` gives a `ConcreteColumnDescription`. `data_type` is now an `Option<ColumnDataDescription>`, and the old `to_concrete` is gone.
- **`ConcreteColumnDescription` is `{ name, data_type: ColumnDataDescription }`** and **`ColumnDataDescription` is `{ repeat, width, typ }`,** with `new(typ, repeat, width)`, `scalar` and `vector`. `with_repeat`/`with_width` on `ColumnDataDescription` are gone. `ColumnDataDescription` parses from a `TFORMn` (`"60A12".parse()`) and renders to one (`String::from`), as in `fitsio`. `ColumnDataType` renders to its letter.
- **`ColumnDataType` has all 15 of `fitsio`'s types,** adding `Bit`, `SignedByte`, `UnsignedShort`, `UnsignedLong`, `LongLong`, `UnsignedLongLong` and `Text`. The unsigned types and `SignedByte` are written as cfitsio writes them: the signed type with a `TZEROn` offset (`B` with -128 for `SignedByte`). `Bit` writes an `X` column.
- **`FitsFile::create_table(extname: impl Into<String>, &[ConcreteColumnDescription])`,** as in `fitsio`, replacing `(&str, &[bintable::BinaryColumnDescriptor])`. `fitsio`'s documented `create_table` example compiles unchanged. A table made from the same descriptions has the same `TFORMn`/`TZEROn` as `fitsio`'s.

### Changed: compat API shapes match `fitsio` 0.21

These are also breaking. With them, mwalib's and mwa_hyperdrive's call sites compile unchanged. (#148)

- **`images::ReadImage` is `fitsio`'s container trait,** implemented for `Vec<T>` and, with `array`, `ArrayD<T>`. Its methods are `read_image`, `read_section`, `read_rows`, `read_row` and `read_region` (which takes `&[&Range<usize>]`). Generic code such as `fn image<T: ReadImage>(…) -> Result<T> { hdu.read_image(f) }` now compiles. It replaces `ReadsImage` and its `image`/`section`/`rows`/`region` methods.
- **The per-pixel trait is now `ReadPixels`** (it was `ReadImage`): `f32::read_image(&f, &hdu)` needs `use compat::images::ReadPixels`. `ArrayD<T>` reads now return the array itself, not a one-element `Vec` of it.
- **`FitsFile::iter()` returns an iterator,** `hdu::FitsHduIterator`, of `FitsHdu`, as in `fitsio`, so `f.iter().count()` is the number of HDUs. It returned `Result<Vec<FitsHdu>>`.
- **`FitsHdu::write_col` takes the name as any `Into<String>`** and returns a fresh `FitsHdu` whose info reflects the write, as in `fitsio`. `hdu.write_col(&mut f, format!("FLUX{n}"), &data)?` now compiles.
- **`FitsHdu::read_cell_value` and `read_col_range` are bounded on `T: ReadsCol`,** as in `fitsio`. `ReadsCol` now has `ReadsColRange` as a supertrait, so generic code bounded on `ReadsCol` can read cells.
- **`FitsHdu::read_row(file, row)`,** as in `fitsio`.
- **`hdu::DescribesHdu`** is re-exported where `fitsio` has it.

### Changed

- **A string value's comment starts at column 32, as cfitsio writes it.** (#149) A short string is now padded to column 30 before ` / comment`, as numbers already were: `LONGSTRN= 'OGIP 1.0'           / The HEASARC…`. A longer string is still followed by one blank. Only the layout changes; values and comments read back the same.

### Added

- **`FitsHdu::write_comment` and `FitsHdu::write_history`** append `COMMENT`/`HISTORY` cards as cfitsio's `ffpcom`/`ffphis` do. (#149) Text over 72 bytes is split across cards, any byte that isn't printable ASCII is written as a blank, and empty text writes nothing. marlu's uvfits writer and hyperdrive's FITS writers call these through raw cfitsio.
- **`FitsHdu::write_key_longwarn`** writes `LONGSTRN = 'OGIP 1.0'` and its four standard `COMMENT` cards, as cfitsio's `ffplsw` does, unless `LONGSTRN` is already there. Long string values themselves already go through `write_key`, which continues them over `CONTINUE` cards as `ffpkls` does.

Comment, history and `LONGSTRN` cards for text of 0, 10, 72, 73 and 300 bytes, blanks, a tab and non-ASCII are byte-identical to cfitsio's.

- **Bit (`X`) columns in compat** (#150):
  - **`FitsHdu::read_col_bit` and `write_col_bit`** read and write bits as cfitsio's `ffgcx` and `ffpclx` do, from any row and bit, most significant bit first. A run longer than a row carries on through the row's padding bits into the next row, as cfitsio's does. Writing past the last row extends the table. Byte (`B`) columns work the same way.
  - **Numeric reads and writes of a bit column use its packed bytes,** `ceil(repeat / 8)` a row, as cfitsio's `ffgcv*`/`ffpcl*` do. `read_col::<u8>` gives what `ffgcvb` gives, and hyperdrive's `1X` `Flag` column reads and writes as `i32`s. These failed with "not numeric type" before.
  - Checked against cfitsio: all 10 cotter- and birli-written mwaf files in the Birli and hyperdrive test data read bit-identical, both as bits and as bytes. A birli mwaf rewritten through compat reads identically in cfitsio and astropy.
- **Writing random groups (UVFITS):** the new `groups` module. (#96, #97)
  - **`GroupsWriter`** streams a random-groups primary HDU to any `Write` sink, as cfitsio's `ffphpr` and `ffpgpe` write one, holding only one conversion buffer, so a UVFITS file of any size is written in fixed memory.
  - **The header** has the same cards and comments as `ffphpr`'s, plus each parameter's `PTYPEn`/`PSCALn`/`PZEROn` and any extra cards.
  - **Groups:** `write_group` writes the next group's parameters and then its data. Values past a group's end run on into the next group, and a group written short is zero-filled. `finish` zero-fills the groups never written, up to `GCOUNT`, pads the block, and returns the sink, so extensions such as the `AIPS AN` antenna table can follow. Values are stored as given, without `PSCALn`/`PZEROn`, as `ffpgpe` stores them.
  - **`GroupParam`** (`ptype`, optional `pscal` and `pzero`) and **`group_params(cards, pcount)`** read and write the parameter list in order. Names may repeat and the scale and zero may be absent, as for UVFITS's Julian date split over two `DATE` parameters. `GroupParam::physical`/`stored` apply or undo the scaling.
  - **Checked against cfitsio and astropy:**
    - groups written by cfitsio and by `GroupsWriter`, including short and unwritten ones, give byte-identical data units and the same header up to the parameters;
    - all 8 UVFITS fixtures in the Marlu, Birli and hyperdrive test data, including two with duplicate `DATE` pairs, round-trip through `group_params` and `GroupsWriter` with equal parameters, visibilities and antenna tables in astropy's `GroupsHDU`;
    - Marlu's own tests pass (139 + 8) with its UVFITS writer running on `GroupsWriter`.
- **Reading random groups in compat:** `FitsHdu::read_group_params` and `read_group_data`, with the `images::ReadGroups` trait, for every numeric type. (#152)
  - **`read_group_params`** reads parameters as cfitsio's `ffggpe` does: stored values, with neither `PSCALn`/`PZEROn` nor `BSCALE`/`BZERO` applied.
  - **`read_group_data`** reads the data array as `ffgpve` does, with `BSCALE`/`BZERO` applied.
  - **Ranges:** a read starts at any group and element and runs on through later groups, so all parameters can be read in one call, as hyperdrive does. Only the values asked for are read from the file. A first element past the end is `BAD_ELEM_NUM`, and a read past the last group `BAD_ROW_NUM`.
  - **Checked against cfitsio:** all 8 UVFITS fixtures in the Marlu, Birli and hyperdrive test data read bit-identical, for every parameter and visibility and for reads that span groups. They agree with astropy's `GroupsHDU` too.
- **`FitsHdu::write_col_range(file, name, data, &rows)`,** as in `fitsio`: it writes `rows.len()` values from row `rows.start` on, growing the table if they run past its end. `WritesCol` gains `write_col_range`, and `write_col` becomes its provided method. (#151)

### Fixed

- **Reading a column no table has fails with `fitsio`'s error again.** 0.22.1 (#145) made `read_col`, `read_col_range` and `read_cell_value` fail with `COL_NOT_FOUND` (219). `fitsio` reads columns with its own lookup and fails with `Error::Message("Cannot find column \"NAME\"")`, and code written for `fitsio` matches on that message to treat a column as optional. mwa_hyperdrive's solutions reader does, so 12 of its tests failed on 0.22.1. Reads return that message again. Writes still fail with `COL_NOT_FOUND`, as `fitsio`'s writes do through cfitsio's `ffgcno`. The case-insensitive and wildcard lookup from #145 is unchanged.
- **Compat table writes no longer copy the whole file.** (#151) Each `write_col`, `write_col_range` and `write_col_bit` copied and reparsed the whole file, and growing a table reserialized every header in it.
  - **Now:** writes go into the file's bytes in place. Growing a table inserts whole 2880-byte blocks at the end of its HDU, only when the rows outgrow the padding. It moves a heap down and rewrites just the `NAXIS2` and `THEAP` cards, so every other card keeps its exact bytes.
  - **Speed:** appending a row at a time is linear in the rows written. 10,000 one-row appends of 1 KiB took 23 s before and take 0.5 s now; birli appends its mwaf flags this way. 10,000 appends to a `128X` column plus 500 to a two-column table give a file byte-identical to cfitsio's `ffpclx`/`ffpcl` appends.
  - **Unchanged:** `edit()` still reads the file into memory once and saves it atomically. A disk-backed edit that doesn't load the whole file is #166.
- **Compat table reads read only the rows they return.** (#153) On a file from `open`, `read_col`, `read_col_range`, `read_cell_value` and `read_col_bit` used to read the whole file into memory first. Now they read just the requested rows' bytes from the file, as cfitsio does. Reading the 128-row `AIPS AN` table of a 2.1 GB UVFITS raised peak RSS by 2040.6 MB before and by 0.4 MB now, and the values match cfitsio.
- **Long `HIERARCH` string values read and write as cfitsio's do.** (#102)
  - **Reading:** `read_key` on a `HIERARCH` name whose string continues over `CONTINUE` cards returns the whole value and its comment, as `ffgkls` does. Before, it returned the first card's part, `&` included.
  - **Writing:** a value too long for one `HIERARCH` card is continued as `ffpkls` continues it: `HIERARCH name= '…&'`, then `CONTINUE` cards. Before, this failed with `BAD_KEYCHAR`. Rewriting such a key replaces its old `CONTINUE` cards, and an existing key keeps its comment when none is given. A name too long to leave room for any value is still `BAD_KEYCHAR`.
- **Long string values of standard keywords are laid out as cfitsio's `ffpkls` lays them out.** With a comment, the last piece of the value now carries the comment when it is 18 characters or fewer, and is followed by an empty `CONTINUE ''` card that carries it otherwise. Before, a separate `CONTINUE ''` card always carried the comment, and one boundary case panicked. This changes the bytes written for such keys.
- **A `HIERARCH` string value's comment** starts at column 32 when the value ends by column 30, and is left out when no character of it fits, as in cfitsio.

For values of 10 to 200 characters, without a comment or with a 9- or 41-character one, with and without embedded quotes, the cards compat writes are byte-identical to cfitsio's. The names cover a standard keyword, explicit and implicit `HIERARCH`, and short and long `HIERARCH` names; values that fit one card are compared with `ffpkys` and longer ones with `ffpkls`. Compat reads every one back as `ffgkls` does. The long-string and `HIERARCH` cards of the corpus's new `cfitsio-writer/cfitsio_keys_and_unsigned.fits` are byte-identical too, and its keys and unsigned and bit columns read as documented.
- **Unscaled float reads keep `-0.0`,** as cfitsio's do. Image and group-data reads computed `v * 1.0 + 0.0`, which turns `-0.0` into `0.0`. They now copy unscaled values. Two cotter UVFITS fixtures hold about 5000 `-0.0` visibilities each.

## 0.22.1

### Fixed

- **Compat `read_image_into_buffer` applies `BSCALE`/`BZERO`.** (#146) It returned stored values, so an `i16` image of 0..11 with `BSCALE = 0.5` read as 0, 1, 2, 3 instead of 0, 0.5, 1, 1.5. Legacy MWA gpubox HDUs carry `BSCALE = 0.5`, so mwalib read every visibility doubled. It now returns exactly what `read_image` returns, for uncompressed and tile-compressed images.
- **A buffer shorter than the image reads its leading pixels,** as cfitsio's `ffgpv` does with `nelements` below the image size. Before, any buffer that wasn't exactly the image size was refused. A longer one is still an error, now `BAD_ROW_NUM` (307) as in cfitsio.
- **Into-buffer reads no longer load the whole file.** An uncompressed image is read from disk 16 KiB at a time straight into the buffer, with no allocation. A tile-compressed one reads only its own data unit.
- **Compat `read_key::<String>` reads any value, as cfitsio's `ffgkys` does.** (#143) A number, logical or complex value comes back exactly as written on the card: `1.5E+08` stays `1.5E+08`, and a logical is `T` or `F`. Before, these failed with "is not a string". mwalib and mwa_hyperdrive read most metafits and uvfits keys this way. Across 23 MWA metafits and uvfits files, all 3011 non-`CONTINUE` keys now match `ffgkys` byte for byte.
- **String values keep their leading blanks,** which FITS counts as significant, as cfitsio keeps them. `HA = ' 02:00:36.46'` reads as `" 02:00:36.46"`. Trailing blanks are still dropped.
- **A comment may follow a non-string value without a blank before the `/`,** as in `NAXIS = 2/comment`, as cfitsio accepts. Before, such a card had no value.
- **Compat `read_section`, `read_rows` and `read_region` on tile-compressed images return the right pixels.** (#147) They indexed the compressed table's bytes rather than the image, so they silently returned wrong values, or failed with `END_OF_FILE` (107) near the end of the image. The image is now decompressed from its own data unit and the window taken from it. `BSCALE`/`BZERO` apply as for any image, and a window past the end is `BAD_ROW_NUM`, as for an uncompressed image. These reads match cfitsio for `RICE_1` and `GZIP_2` windows, including those crossing tiles and the partial last tiles.
- **Image reads of a table HDU fail with `NOT_IMAGE` (233),** as in cfitsio.
- **Binary-table string (`A`) cells end at the first NUL,** as cfitsio's `fits_read_col_str` and astropy end them. (#144) An `8A` cell holding `RRI` and NUL padding read as `"RRI\0\0\0\0\0"`. mwalib then failed to parse metafits `TILEDATA` lengths such as `"EL_-756.49\0…"`. Trailing blanks are still trimmed from a cell without a NUL. As in cfitsio, the text before a NUL is kept as it is. This applies to `read_col`, `read_col_range` and `read_cell_value`. All 20528 string cells in 26 MWA metafits files now match cfitsio.
- **Compat column lookups fall back to cfitsio's `ffgcno` rules.** (#145) A column with exactly the given name is still found first, as `fitsio` finds it. Any other name now picks a column as `ffgcno` with `CASEINSEN` does, which is how code calling cfitsio directly looks columns up:
  - case is ignored, so mwalib's `corrections` finds the metafits `Corrections` column;
  - `*`, `?` and `#` (a run of digits) are wildcards;
  - a column number such as `"3"` picks that column.
  
  Lookups go through `read_col`, `read_col_range`, `read_cell_value` and `write_col`. Nothing found is now `COL_NOT_FOUND` (219) rather than a message, and more than one match is `COL_NOT_UNIQUE` (237).

### Added

- **`ReadImageIntoBuffer` for every pixel type:** `u8`, `i8`, `i16`, `u16`, `i32`, `u32`, `i64` and `u64`, besides `f32` and `f64`. (#94) Integer types truncate scaled values and fail on overflow (`NUM_OVERFLOW`), as `read_image` does.
- **`ReadImageIntoBuffer::read_section_into_buffer(file, hdu, first, buf)`** fills `buf` from pixel `first` on, as `ffgpv` with `firstelem = first + 1`. A `first` past the last pixel is `BAD_ELEM_NUM` (308).

## 0.22.0

### Changed: compat saves are no longer fsynced by default

**Compat saves now match cfitsio's durability.** (#138) A save, whether `flush` or the save when a writable `FitsFile` is dropped, still replaces the file atomically: a temporary file is renamed over the target, so other readers never see a partly written file. It no longer fsyncs the file or its directory.

- **What you lose:** after a power loss or OS crash, the latest save may be lost, as it can be with cfitsio. Before, each save made two fsyncs.
- **To keep the old behaviour:** use `NewFitsFile::durable(true)` when creating a file, or `FitsFile::set_durable(true)` on any open file. A durable save fsyncs the file and its directory, as every save did before.
- **The native `io` API is unchanged:** `io::write_atomic` and `io::AtomicFile::new` stay durable.
- **Speed:** on FastFitsCutter (50 cutouts written through compat), fsync calls drop from 200 to 0 and wall time from 0.27 s to 0.03–0.04 s, the same as its cfitsio build. Output bytes are identical either way.

### Changed

- **Compat saves only files that have changed.** (#139) `flush` and the save on drop write the file only if it changed since it was opened or last saved. A file new from `create` counts as changed until its first save. Before, every drop and every `flush` rewrote the file.
  - A file opened with `edit` and dropped unchanged is no longer rewritten.
  - A drop after a `flush` writes again only if something changed after it.
  - Setting a key to the value it already has is not a change.
  - `create` still writes the file once, at its first save, and still fails at once for an existing file without `overwrite()`.

### Added

- **`io::Durability`,** with `Atomic` (rename only) and `Durable` (rename plus fsyncs), and `io::write_atomic_with` and `io::AtomicFile::with_durability` to choose one. `AtomicFile::durability()` reports it.
- **Compat `NewFitsFile::durable(bool)`, `FitsFile::set_durable(bool)` and `FitsFile::durable()`.**

## 0.21.6

### Added

- **`hdu::Hdu::from_cards(cards, header_start, data_start)`** builds an HDU from header cards a caller parsed itself, so a data unit can be decoded without `parse_fits` over the whole file. The HDU's shape and data size come from the cards, as `parse_fits` derives them. For a bare data unit, `data_start` is 0. An extension without `PCOUNT`/`GCOUNT`, as hand-built test headers often are, reads them as 0 and 1.
- **`header::Card::new(keyword, value)`** builds a card, checking the keyword.

### Fixed

Tile-compressed reads now follow these parts of the tiled-image convention, which AstroBurst's tile tests rely on:

- **Constant `ZSCALE`/`ZZERO`:** these given as header keywords, rather than per-tile columns, quantize every tile.
- **`ZQUANTIZ = 'NONE'`:** marks lossless float tiles. Before, it was ignored when `ZSCALE`/`ZZERO` columns were present, and the floats were wrongly dequantized.
- **16-bit payloads:** a quantized `GZIP_1`/`GZIP_2`/`NOCOMPRESS` tile may hold 16-bit integers.
- **Bad byte counts:** a quantized tile whose byte count fits neither 32-bit nor 16-bit integers is an error.
- **No scale:** a float image whose tiles hold integers but has no `ZSCALE`/`ZZERO` is a clear error, instead of `InvalidBitpix`.
- **Truncated Rice data:** a Rice tile that ends before its pixels do is an error ("truncated Rice data"), as in cfitsio. Before, the missing bits read as zeros.

### Tests

AstroBurst's 14 tile-decoder unit tests (`compress/tiles.rs`) are ported to fitsio-pure on `Hdu::from_cards`, in `tests/hdu_from_cards.rs`. Each builds a synthetic header from `(key, value)` strings over a bare data unit. They all pass.

## 0.21.5

### Added

- **`GZIP_2` tile-compressed writes: `TileCompression::gzip2()`.** `GZIP_2` is `GZIP_1` with each tile's bytes shuffled before compressing: all the most significant bytes of its pixels first, then the next.
  - **Types:** every integer type, quantized `f32`/`f64`, and lossless `f32`/`f64` (`gzip2().lossless()`, which AstroBurst's `write_planes_gzip2_lossless` writes).
  - **Matches cfitsio:** 8-bit pixels aren't shuffled, and a float tile that can't be quantized falls back to an unshuffled gzip tile, both as in cfitsio.
  - **Builder:** `.shuffle(bool)` turns shuffling on or off on any gzip builder. `Algorithm` doesn't gain a variant, so the change is additive.
- **Tests.**
  - **cfitsio, in CI:** the compat-parity test now compresses with `GZIP_2` through cfitsio (`fits_set_compression_type`) for u8, i16, u16, i32, f32 and f64, with row and 16×8 tiles. Every tile inflates to exactly cfitsio's bytes.
  - **Lossless, in CI:** a new test does the same for lossless `GZIP_1` and `GZIP_2` `f32`/`f64` (cfitsio's `NO_QUANTIZE`), and cfitsio reads them back exactly.
  - **astropy 8.0.1, run locally:** astropy decodes all 18 `GZIP_2` combinations of type × tiling as written.

## 0.21.4

### Added

- **`image::read_image_physical_f32` and `read_image_physical_into_f32`** read an image with BSCALE/BZERO applied, as `f32`, for plain and tile-compressed images.
  - **Values:** each is `read_image_physical`'s value cast to `f32`, bit for bit: computed in `f64` and rounded once, with BLANK pixels and NaN float pixels as NaN.
  - **Memory:** no `f64` copy of the image is made. A plain image converts straight from its bytes, and a compressed one from its decoded tiles.
  - **`parallel` feature:** the conversion runs in parallel with it, like the other pixel passes.
  - **Test:** a new test checks them against `read_image_physical` for plain images (BSCALE/BZERO, BLANK, NaN, every BITPIX), for compressed images of every type, and for the HCOMPRESS/PLIO fixtures.
  - **Benchmark:** in AstroBurst's benchmark at 64 threads with `parallel`, the compressed 26 MP files read in 28–50 ms against AstroBurst's 166–191 ms, and plain u16 in 16 ms against 18 ms.

## 0.21.3

### Added

- **`parallel` feature: decode on all cores.** It is opt-in, depends on `rayon` and `std`, and leaves default, `no_std` and `wasm32` builds as they were.
  - **Tile decode in parallel:** compressed images are split into bands, one per tile coordinate along the slowest axis, and the bands are decoded and assembled concurrently. Row tiles, 2-D tiles and cubes all parallelize, with no extra copy of the image.
  - **Big pixel passes in chunks:** big-endian decoding of plain images, `read_image_data_into_f32`/`f64`, and `read_image_physical`'s BSCALE/BZERO and BLANK→NaN. The physical read is now one fused pass, without the intermediate mask, with the feature on or off.
  - **Identical output:** a new test hashes the decoded bytes of every codec, type and tiling and of the HCOMPRESS/PLIO fixtures. It must match the same constant, which `main` also gave before this change; CI runs it with the feature on and off.
  - **Benchmark:** AstroBurst's FITS reader against fitsio-pure on 26 MP images, 64 threads, with bit-identical output:

    | file | AstroBurst | before | with `parallel` |
    |---|---|---|---|
    | RICE i16 | 176 ms | 391 ms | 140 ms |
    | RICE f32 | 168 ms | 467 ms | 143 ms |
    | GZIP_2 f32 | 183 ms | 655 ms | 156 ms |
    | GZIP_1 i32 | 188 ms | 582 ms | 154 ms |
    | plain f32 | 34 ms | 98 ms | 33 ms |

## 0.21.2

### Added

- **`HCOMPRESS_1` and `PLIO_1` tile-compressed images are read.** Before, both returned `UnsupportedCompression`.
  - **HCOMPRESS:** a port of cfitsio's `fits_hdecompress.c`, covering quadtree bit-plane decoding, the scale factor, the inverse H-transform and `SMOOTH` interpolation.
    - Like cfitsio, it computes in 32-bit integers for `ZBITPIX` 8 and 16 and in 64-bit otherwise, wrapping on overflow, so lossy images decode to cfitsio's values.
    - Quantized floats go through the existing dither path.
    - `SMOOTH` is read whether it is written as an integer (cfitsio) or a logical (astropy).
  - **PLIO:** a port of cfitsio's `pl_l2pi` line-list decoder.
  - **no_std and wasm32:** both decoders are pure Rust in the core, so they work there too. The `hcompress` crate on crates.io needs `std`, so it wasn't used.
  - **Bounds:** unlike the C, a truncated tile, or one whose dimensions don't match the tile it fills, is a `DecompressionError` rather than a read past the buffer.
- **Fixtures:** compat-parity gains 16 fixtures in `tests/fixtures/hcompress/`. Each decodes exactly as astropy 8.0.1 and cfitsio decode it:
  - astropy-written HCOMPRESS images: 8/16/32-bit, lossless and scaled, smoothed, quantized `f32`/`f64`, and odd tile sizes;
  - astropy-written PLIO images;
  - refimage 1.0.0-pre6's two HCOMPRESS outputs.

  The same test compresses images with cfitsio (`H`, `HS`, with scales and tile sizes, and `P`) and checks that fitsio-pure decodes them exactly as cfitsio does.

## 0.21.1

### Added

- **`compress::Quantize::step(f64)`** sets a fixed quantization step for every tile, exactly. A negative `level` does the same, but `level` takes an `f32`, as cfitsio's `q` does, so a step computed in `f64` was rounded, and pixels on rounding boundaries quantized one step apart. refimage's port keeps its whole-image step this way. Levels set with `level` behave as before.

## 0.21.0

### Added

- **Tile-compressed image writing: `RICE_1` and `GZIP_1`.** The new `compress` module writes an image as a `ZIMAGE` binary table extension. `compress_image_hdu` returns the bytes and `write_compressed_image` writes to any `Write` sink, so it works in memory, in `no_std` and on `wasm32`.
  - **Pixel types:** `u8`, `i8`, `i16`, `u16`, `i32`, `u32`, `f32` and `f64`. `i8`, `u16` and `u32` are stored with `BZERO`, as cfitsio stores them.
  - **Tiles:** whole rows (`tile_rows`, one row per tile by default) or explicit N-D dimensions (`tile_dims`). Edge tiles are clipped.
  - **Floats:** quantized per tile as cfitsio does. The step is the tile's noise divided by the quantization level `q`, with `SUBTRACTIVE_DITHER_1` (the default) or `NO_DITHER`. The dither seed is set by the caller or, by default, derived from the first tile, so it is deterministic. A tile that can't be quantized, such as a constant one, is gzipped losslessly into `GZIP_COMPRESSED_DATA`. NaNs are written as `ZBLANK` nulls. `GZIP_1` can also store floats losslessly (`lossless()`).
  - **Ported from cfitsio's encoders:** `ricecomp.c`, `quantize.c` (the MAD noise estimates and `quick_select`) and `imcompress.c`. On the same pixels and seed, every tile matches cfitsio's: Rice bytes, quantized values, `ZSCALE` and `ZZERO`, including the data-derived seed. A Rice-compressed integer image's whole data unit is identical to cfitsio's.
  - **Credit:** the design follows sunipkm/refimage's FITS writer (MIT OR Apache-2.0), whose encoders were the cross-check. On refimage's own test cases, the Rice tables and heaps are byte-identical to refimage 1.0.0-pre6's. Gzip tiles differ only in the gzip header's OS byte. Quantized floats differ because refimage uses one quantization step for the whole image, where cfitsio and this writer use one per tile.
- **Compat `create("file.fits[compress …]")`** tile-compresses the file's images when it is saved, as cfitsio's extended file name does.
  - `R` (the default) gives `RICE_1` and `G` gives `GZIP_1`, then optional tile dimensions, then `; q LEVEL` (or `q0 LEVEL`, without dithering).
  - The file is edited uncompressed in memory.
  - A primary image is saved as cfitsio saves it, in the first extension (marked `ZSIMPLE`) behind an empty primary HDU.
- **`gzip::compress`** writes a gzip member at a chosen DEFLATE level.

### Tests

- A compat-parity test compresses the same pixels with cfitsio (`[compress …]`) and with fitsio-pure, then compares every tile:
  - types `u8`, `i16`, `u16`, `i32`, `f32` and `f64`;
  - row tiles and 16×8 tiles, Rice and gzip;
  - compat's `[compress …]` path against cfitsio's.
- cfitsio reads every file back.
- astropy 8.0.1 decodes all 50 combinations of codec × type × tiling as written: integers exactly, quantized floats within one `ZSCALE`, and identically to fitsio-pure's own reader.

## 0.20.1

### Changed

- **Compat header writes rewrite one header in place.** Before, `write_key` re-parsed the file, re-serialized every HDU and copied every data unit into a new buffer. Now it rewrites only the changed HDU's header, a few kilobytes, over the old one. The data after it moves only when the header needs another 2880-byte block. Cards and pixels written are unchanged.
- **Compat image writes encode straight into the file.** `write_image`, `write_section` and `write_region` convert values into the data unit in one pass per `BITPIX`, without building an intermediate buffer. On an overflow error the values before it have been written, as cfitsio writes the values it can.
- **`create_image` appends without a temporary copy of the new HDU.**
- **`create().open()` writes the file when it is saved, not twice.** It creates the file, failing with `ExistingFile` or status 105 as before, but leaves it empty until the first `flush` or drop. cfitsio also writes its buffers at close. Before, the zero-filled primary image was written and fsynced at `open`, then written again when saved. With `overwrite()`, an existing file keeps its old contents until the save. Every save still replaces the file atomically.
- serialimage saving a 26 MP u8 luma image, a u16 RGB image and an f32 RGB image, each followed by about 15 keys:
  - `savefits` time went from 7.9 s to 1.1 s, against 0.57 s for cfitsio;
  - a single u16 RGB save went from 2.3 s to 0.38 s, and its peak RSS from 461 MB to 307 MB (156 MB of that is the caller's own pixels);
  - fsync is about 10 ms of each 0.38 s save.

### Added

- **Compat `FitsFile::file_path()`**, as in `fitsio`.

## 0.20.0

### Changed

- **Compat `FitsFile::open` reads only what is used.** (#38)
  - Opening a file reads its headers alone and keeps the file handle.
  - `read_key`, `hdu.info` and HDU lookups work from the parsed headers.
  - `read_image`, `read_section`, `read_rows` and `read_region` on an uncompressed image read only the pixels they return. Contiguous runs of a region are read in one go.
  - Table reads, tile-compressed images and `data()` read the whole file once and keep it, as before.
  - Cutting 50 sources from a 1 GB 16000×16000 `f32` mosaic with FastFitsCutter went from 42 s and 1 GB RSS to 0.2 s of CPU and 3.5 MB RSS. cfitsio takes 0.05 s and 11 MB. Most of the remaining wall time is the atomic, fsynced save of each cutout.
  - Gzip-compressed files are still decompressed into memory, and `edit`, `create` and the in-memory constructors still hold the file in memory.
- **Breaking:** `FitsFile::data()` returns `Result<&[u8]>`, since for a file opened from disk it reads the whole file on first use.
- **Compat `open` fails on a file that isn't FITS, as cfitsio does.** A file shorter than one block is status 108 (`READ_ERROR`), and one that doesn't start with `SIMPLE` is 252 (`UNKNOWN_REC`). Before, `open` succeeded and the first read failed.

### Added

- **`hdu::parse_fits_headers`** parses a FITS file's HDUs through a `read_at(offset, buf)` callback, asking only for header blocks. It gives the same result as `parse_fits` without reading data units.

## 0.19.0

### Changed

- **Breaking: compat `errors::Error` has `fitsio`'s variants and cfitsio's status codes.**
  - The enum has all ten of upstream's variants: `ExistingFile`, `Fits`, `Index`, `IntoString`, `Io`, `Message`, `Null`, `NullPointer`, `UnlockError` and `Utf8`. Exhaustive matches written against `fitsio` (asicam_rs, cameraunit_asi, cameraunit_fli, surge) now compile. `IndexError` and the upstream `From` impls are added too.
  - `Error::Fits` holds a `FitsError { status, message }` instead of the core `fitsio_pure::Error`. `status` is the code cfitsio returns for the same condition, so code that turns a missing key into `None` (mwalib, hyperdrive, twinkle) works:
    - a missing key is 202 (`KEY_NO_EXIST`), and a key with no value is 204 (`VALUE_UNDEFINED`);
    - an HDU name no HDU has is 301 (`BAD_HDU_NUM`), and an index past the last HDU is 107 (`END_OF_FILE`);
    - a read past the end of an image is 307 (`BAD_ROW_NUM`), and a value that doesn't fit the type asked for is 412 (`NUM_OVERFLOW`);
    - a string read as a number is 409 (408 for `f32`), and a bad keyword name is 207 (`BAD_KEYCHAR`);
    - a file that can't be opened is 104, and one that can't be created is 105;
    - errors from the core parser get the nearest cfitsio status, with the parser's description as the message. I/O errors stay `Error::Io`.
  - `create().open()` on an existing file without `overwrite()` returns `Error::ExistingFile(path)`, as upstream does.
  - Writing to a file opened read-only is an error, status 602, as in `fitsio`. Before, the change was made in memory and silently never saved. This covers `write_key`, the image writes, `create_image`, `create_table` and `write_col`.
  - `DescribesHdu::get_hdu` returns a `Result`, so the error carries the status above.
  - Messages follow upstream: `Display` matches `fitsio`'s, and a missing column is `Message("Cannot find column \"NAME\"")`.

### Added

- **`compat::sys`** holds cfitsio's status codes with the same values and types as `fitsio::sys`, so comparisons against `sys::KEY_NO_EXIST` compile unchanged.
- **`compat::errors::check_status`**, as in `fitsio`.
- A compat-parity test triggers each condition above through `fitsio` and compat and checks they return the same variant and status. It also compiles the same exhaustive ten-variant `match` against both.

## 0.18.1

### Fixed

- **Compat region reads and writes accept `0..1` ranges for axes the image doesn't have.** cfitsio reads only the first `NAXIS` ranges, so `fitsio` code can pass a `0..1` for each degenerate Stokes or frequency axis named in the header of a 2-D image. FastFitsCutter does this, and compat rejected it with `InvalidValue`. Trailing `0..1` ranges are now dropped. Any other trailing range is still an error: `fitsio` would return padding for it, or crash on an empty one. A compat-parity test checks the reads and writes against `fitsio`.
- **Compat keyword names are normalised as cfitsio normalises them.** Blanks around a name are ignored and written names are upper-cased, `HIERARCH` names included. Before, `read_key("CRVAL1  ")` failed on a name padded to 8 bytes as it sits on a card. `write_key` with that name returned `Ok` but wrote a card nothing could find, and a lower-case name wrote a lower-case keyword, which isn't valid FITS. FastFitsCutter copies keys by their padded card names, so its cutouts lost `CRVAL1`/`CRVAL2`. A compat-parity test compares the card names and values written against cfitsio.

## 0.18.0

### Added

- **Compat `FitsHdu` has `fitsio`'s fields and image methods.** (#92)
  - `hdu.info` and `hdu.number` are public fields, filled in when the handle is fetched, so `match &hdu.info { … }` and `hdu.number + 1` compile as upstream code writes them. The `info(&f)` method stays, for info that reflects later changes.
  - `hdu.read_image`, `read_section`, `read_rows` and `read_region` return `Vec<T>` or, with the `array` feature, `ArrayD<T>`, chosen by the binding, through a new `ReadsImage` trait.
  - `hdu.write_image`, `write_section` and `write_region` are added; region ranges are `NAXIS1` first.
  - `hdu.name()` returns `EXTNAME` or an empty string, and `hdu.read_cell_value()` reads one table cell.
  - A compat-parity test runs the same upstream-style `FitsHdu` code against `fitsio` and compat and gets identical results.
  - Not provided, for lack of callers: `resize`, `copy_to`, `delete`, `columns`, `row`/`read_row`, `write_col_range`, and the column add/insert/delete methods.

### Fixed

- **Compat image writes no longer corrupt the file when the data doesn't match the image.** `write_image` replaced the whole data unit with the bytes it was given. Too few pixels shrank the data unit and broke the file; too many grew it; and a type that didn't match `BITPIX` (an `f64` slice into a `Float` image) wrote the wrong bytes. Writes now go in place. More values than the image holds is an error, as in `fitsio`, and fewer leave the rest of the image unchanged. Values are converted to the stored type through `BZERO`/`BSCALE`, rounding as cfitsio does, and a value that doesn't fit, or a NaN in an integer image, is an error.

### Changed

- **Breaking:** `WriteImage` gains `write_section` and `write_region`, so implementations outside the crate must add them. `FitsHdu` now derives `PartialEq`.

## 0.17.0

### Changed

- **Breaking: compat image creation matches `fitsio`'s signatures.** (#101)
  - `ImageDescription<'a>` borrows its dimensions, `dimensions: &'a [usize]`, as upstream's does. Upstream code such as `dimensions: &[100, 100]` or `dimensions: &dims` now compiles unchanged; code written for earlier compat releases changes `vec![…]` to `&[…]`.
  - `create_image` takes any name that converts into a `String`, so `create_image("EXTNAME".to_string(), &desc)` compiles as well as `"EXTNAME"`.
  - `NewFitsFile` gains the description's lifetime, so `with_custom_primary` takes `&ImageDescription<'a>`, as in `fitsio`.
  - `fitsio`'s `create_image` and `with_custom_primary` rustdoc examples, expanded against both libraries in compat-parity, write HDUs that cfitsio reads with the same names, `BITPIX` and `NAXISn`.

## 0.16.0

### Changed

- **Compat `write_key` takes the value by value, as `fitsio` does.** `hdu.write_key(&mut f, "GAIN", 100i64)` used to be `E0308: expected &_` at 308 call sites in the graph's `fitsio` repos, including upstream's own documented example. A reference still works, so callers that passed `&value` compile unchanged. Only a `write_key::<T>` turbofish with a borrowed argument breaks. (#89)

### Added

- **Compat header key types match `fitsio`'s.** (#90)
  - `write_key` accepts every integer type from `i8` to `u64`, `f32`, `&str` and `String`, alongside `i64`, `f64` and `bool`, each on its own or paired with a comment as `(value, &str)` or `(value, String)`. `&str` alone was 61 call sites in 12 repos.
  - Narrow integers widen to the one FITS integer type. A `u64` above `i64::MAX` is an error.
  - An `f32` is written as the shortest decimal that reads back as it, so `0.1f32` is written as 0.1.
  - A comment replaces the card's comment. A write without one keeps the existing comment. A `HIERARCH` card carries the comment after its value, cut to fit the card, as cfitsio writes it.
- Compat `read_key` returns `i32` and `f32` alongside `i64`, `f64`, `bool` and `String`, or `HeaderValue<T>` of any of them to get the card's comment as well. An `i32` read of a value that doesn't fit is an error.
- The same `write_key` calls, compiled against `fitsio` and against `fitsio_pure::compat`, write files that the other library reads back with the same values and comments, in both directions (compat-parity).

## 0.15.4

### Fixed

- `ImageWriter` encodes samples about 3× faster from other crates. As with the reader in 0.15.3, the per-sample big-endian conversion wasn't inlinable across crates. Writing a 24-megapixel `f32` image to a sink went from 38 ms to 12 ms.

## 0.15.3

### Fixed

- `FitsReader::read_image` and `read_image_into_f32`/`_f64` decode about 1.3× faster from other crates. The per-pixel big-endian conversion wasn't inlinable across crates, so each pixel was a function call and the loop couldn't vectorize. A 24-megapixel `BITPIX = -32` frame loaded in 101 ms and now loads in 76 ms; a 61-megapixel `BITPIX = 16` frame went from 195 ms to 118 ms.

## 0.15.2

### Fixed

- Cards whose value indicator lacks the space after `=` (`CTYPE1  ='RA---TAN'`) are read with their value, as cfitsio reads them. They parsed as having no value, so the keyword read as missing. `edit::update_card` replaces such a card instead of inserting a duplicate.

## 0.15.1

### Fixed

- String values that start after column 11 (`OBJECT  =        'M31'`), which free-format FITS allows and seiza's writer, among others, produces, are read. `parse_value` only recognized a string whose opening quote was the first byte of the value field, so these cards parsed with no value and compat `read_key` reported the keyword missing. They now read as cfitsio and astropy read them.

## 0.15.0

### Added

- **Streaming image writer.** `image_writer::ImageWriter` writes an image HDU to any `Write` without building the data unit in memory. It writes the header, converts samples to big-endian through a fixed 1 MiB buffer as they arrive (`write_samples`, `write_iter`, or `write_physical` to apply the header's `BSCALE`/`BZERO`), and `finish()` checks the count against `NAXISn`, pads to the block boundary and returns the sink. Writing more or fewer samples than the header declares, or samples of the wrong type for `BITPIX`, is an error. `ImageWriter::image_extension` starts an `XTENSION = 'IMAGE'` HDU on the returned sink, so multi-HDU files stream too. The bytes are identical to `build_image_hdu`'s for every `BITPIX`. It also works with the crate's `io::Write` under `no_std`, where `Error` gains an `Io(io::IoError)` variant. (#109)
- **Atomic file writes.** `io::AtomicFile` writes to a temporary file next to the target and, on `commit()`, flushes, `sync_all`s, renames it over the target and fsyncs the directory, so a crash or error mid-write never leaves a partial file. Dropping it uncommitted removes the temporary file. Replacing a file keeps its permissions on Unix. `io::write_atomic(path, bytes)` does it in one call. It composes with `ImageWriter`: stream into an `AtomicFile`, then `finish()?.commit()?`. (#100)
- **Streaming reads** with `stream::FitsReader`, over any `std::io::Read`, one HDU at a time. (#38, #95)
  - `next_hdu()` reads only the next header, so an HDU's cards, `HduInfo` and image dimensions come without reading its data unit. `read_primary_header` and `read_header` do this for the primary HDU alone.
  - `skip_data()` moves past a data unit without keeping it: by seeking on a seekable reader, otherwise by reading and discarding.
  - `read_image()`, `read_image_into_f32()` and `read_image_into_f64()` decode an image in 1 MiB chunks straight into the typed output, so peak memory is the pixels plus one chunk, and the padding after the data is not read. Tile-compressed images are read whole and decompressed.
  - `FitsReader::open`, `seekable`, `with_len` and `from_slice` know the input length, so a declared data size larger than the input is an error before anything is allocated. With an unknown length, the output grows as data arrives. Truncated data is `UnexpectedEof`.
  - HDUs, cards and pixels are identical to `parse_fits` and `read_image_data` for every file in fits-test-cases.
- **In-place header updates** with `edit::update_card`, over `Read + Write + Seek`, and `edit::update_card_in_file`. The matching card is overwritten, or the new card takes `END`'s slot and `END` moves down; nothing else in the file changes. Structural keywords (`BITPIX`, `NAXISn`, `BZERO`, `TFORMn`, `CHECKSUM`, …) and values needing `CONTINUE` cards are refused, as is an insert into a full header. `edit::update_card_growing` instead grows a full header by one block and moves the rest of the file down, as cfitsio does. cfitsio reads the updated string, integer and float values, and the pixels, unchanged. (#110)

### Changed

- Compat `FitsFile` saves (`flush`, `Drop`, and `create(..).open()`) go through `io::write_atomic`, so an interrupted save leaves the previous file intact instead of a truncated one. (#100)
- **Breaking: `Value::Undefined`** represents a card with a value indicator and nothing after it (`FILTER  =    / no filter`), which FITS treats as an undefined value, distinct from the empty string `''`. `parse_card` used to return `value: None` for these, and `format_card` then wrote `FILTER  no filter`, dropping the `=` and the comment slash. Undefined cards now round-trip exactly. Exhaustive `match`es on `Value` need a new arm. Compat `read_key` on an undefined value returns an error for every type, as cfitsio does. (#108)
- Header keywords may contain any printable ASCII. A single lowercase or otherwise non-standard keyword (such as `date-obs`) used to fail the whole header with `InvalidKeyword`; it is now read as written, as cfitsio and astropy do. Only non-printable bytes are rejected. Compat `read_key` matches keywords ignoring case, as cfitsio does. (#111)

## 0.14.1

### Added

- `FitsFile::create(path).with_custom_primary(&desc)` and `FitsFile::create_in_memory_with_custom_primary(&desc)` make the primary HDU an image, as in `fitsio`, so pixels can be written through `primary_hdu()` instead of an extension. The image is named `_PRIMARY`, as rust-fitsio names it. Its dimensions are row-major, like `create_image`'s, and unsigned types get `BZERO`/`BSCALE`. NAXIS, pixels and shapes match cfitsio's for 2-D and 3-D non-square images in both directions.
- `FitsFile`, `FileOpenMode` and `HeaderValue` are re-exported at `fitsio_pure::compat`, mirroring `fitsio`'s crate root, so `use fitsio::FitsFile;` ports as `use fitsio_pure::compat::FitsFile;`.

### Fixed

- An image HDU with `NAXIS = 0` no longer gets a one-pixel data unit.

## 0.14.0

### Changed

- **Breaking: compat image dimensions use `fitsio`'s axis order.** `ImageDescription.dimensions` and the `shape` in `HduInfo::ImageInfo` are row-major, slowest axis first, as in `fitsio`: `[rows, columns]` for a 2-D image, the reverse of FITS `NAXISn` order. They were in `NAXISn` order, so code ported from `fitsio` wrote and read every non-square image at the wrong width, silently. `create_image(…, &ImageDescription { dimensions: vec![5, 7], .. })` now writes `NAXIS1 = 7`, `NAXIS2 = 5`, as cfitsio does. (#103)

  Code written against the old order must reverse its dimensions and shapes. `ndarray` reads (`ArrayD::read_image`) already returned row-major arrays and are unchanged. `read_region` ranges stay `NAXIS1` first, as in cfitsio. The core (non-compat) API keeps FITS `NAXISn` order.

## 0.13.5

### Fixed

Three writes that lost data and reported success:

- **Writing past the end of a table extends it, as in cfitsio.** Compat `write_col` on a table created by `create_table` (which starts with 0 rows) returned `Ok` and wrote nothing. Now new rows are added, zero-filled, and `NAXIS2` is updated; a heap after the rows moves down with `THEAP`. (#99)
  - Writing fewer values than the table has rows fills those rows and leaves the rest, where it used to panic.
  - Data that ends partway through a row is an error.
  - Core `bintable::write_binary_column` writes as many rows as the data fills, and returns an error rather than dropping values that don't fit. The new `bintable::column_data_rows` gives the row count.
- **String values longer than 68 characters are written in full** using `CONTINUE` cards, laid out byte-for-byte as cfitsio's `fits_write_key_longstr` writes them. They were cut at 68 characters. A comment on the last `CONTINUE` card is now read back as the keyword's comment. (#93)
- **Compat keyword names longer than 8 characters, or containing spaces, use the `HIERARCH` convention**, as cfitsio does. `write_key("ESO DET CHIP1 ID", …)` used to write the illegal card `ESO DET = …`, merging names that share 8 characters. `read_key` now finds `HIERARCH` keys by name, ignoring case, with or without the `HIERARCH ` prefix. A `HIERARCH` card too long for 80 bytes is an error. (#102)

  The core `Card` type is unchanged: a `HIERARCH` card still has the keyword `HIERARCH`, with the rest of its text in `comment`.

## 0.13.4

### Fixed

- `compat::FitsFile::hdu("name")` matches names ignoring case and falls back to `HDUNAME`, honoring only the first card of each, as cfitsio does. It previously required an exact `EXTNAME` match, so a lookup that works with `fitsio` could fail with "HDU not found" (#87).

## 0.13.3

### Added

- Gzip-compressed FITS files (`.fits.gz`, `.fit.gz`) open transparently through compat `FitsFile::open` and `FitsFile::from_bytes`, as they do in cfitsio. `FitsFile::edit` refuses them, as cfitsio does, since saving would replace the compressed file with plain bytes (#85).
- A core `gzip` module with `is_gzip` and `decompress`. Each member's CRC-32 and length are checked, and concatenated members and trailing zero padding are handled (#85).

### Fixed

- `GZIP_1` and `GZIP_2` tile data is now integrity-checked: a corrupt tile is an error instead of possibly wrong pixels (#85).

## 0.13.2

### Added

- In-memory files in the compat layer, which `fitsio` has no equivalent for (#83):
  - `FitsFile::from_bytes` opens FITS bytes you already hold, read-only, without writing a temp file;
  - `FitsFile::create_in_memory` starts a writable file with no backing path;
  - `FitsFile::into_bytes` returns the bytes, flushing a writable file opened from a path first.

  `flush` and `Drop` never touch disk for an in-memory file.

## 0.13.1

### Fixed

- Tile-compressed images read with the right pixel values in every case below; each previously returned `Ok` with wrong values (#81):
  - quantized float tiles written with `SUBTRACTIVE_DITHER_1` or `SUBTRACTIVE_DITHER_2` (the fpack and astropy default) are dithered back correctly, including the reserved zero value of `SUBTRACTIVE_DITHER_2`;
  - `GZIP_2` tiles are un-shuffled for every `BITPIX` other than 8;
  - tiles stored uncompressed in the `GZIP_COMPRESSED_DATA` or `UNCOMPRESSED_DATA` fallback column are read from that column instead of as zeros;
  - `ZBLANK` null pixels decode to NaN instead of a large negative number.
- `NOCOMPRESS` tiles decode instead of returning an error (#81).

### Changed

- Reading a `HCOMPRESS_1` or `PLIO_1` image still returns `UnsupportedCompression`, and the error now names the algorithm (#81).

## 0.13.0

### Added

- Compat `ReadsCol` for `bool`, so `read_col` works on FITS logical (`L`) columns (#72, thanks @TrystanScottLambert).
- Compat `ReadsCol`, `ReadsColRange` and `WritesCol` for `u8`, `i8`, `i16`, `u16`, `u32` and `u64`, and `ReadsColRange` for `bool`, matching upstream `fitsio`'s column types (#74).
- `ImageType::Byte` for the signed-byte storage convention (`BITPIX = 8` with `BZERO = -128`) (#76).

### Fixed

- Compat table column reads and writes now apply `TSCALn`/`TZEROn` the way cfitsio does, so scaled and unsigned columns return physical values instead of raw storage values (#74).
- Compat image reads now apply `BSCALE`/`BZERO`, which were dropped on every read (`BSCALE`) and on all but the unsigned types (`BZERO`), and `hdu.info()` reports the physical type as cfitsio's `fits_get_img_equivtype` does — a `BITPIX = 16` frame with `BZERO = 32768` is `UnsignedShort`, not `Short` (#76).
- Tile-compressed images whose tiles are narrower than the image (`ZTILE1 < ZNAXIS1`) now reassemble correctly. Decoded tiles were appended end to end instead of being placed at their position in the tile grid, so the image read back `Ok` with most pixels in the wrong place (#77).

### Changed

- Compat numeric column reads convert from any numeric column type, and writes convert to the column's storage type. A value that doesn't fit the target type is now an error instead of wrapping (#74).
- Compat image reads return an error when a physical value doesn't fit the requested element type, where they previously clamped silently (#76).
- **Breaking:** `compat::FitsFile` is now `Sync`, so one open file can be shared across threads instead of being reopened and reparsed per thread. Its parse cache is a `OnceLock`, and `FitsFile::parsed()` returns `&FitsData` instead of `std::cell::Ref<'_, FitsData>` (#78).
