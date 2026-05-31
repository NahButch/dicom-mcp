# Known issues & notes

## JPEG 2000 — supported via C OpenJPEG (not the pure-Rust decoder)

JPEG 2000 (transfer syntaxes `1.2.840.10008.1.2.4.90` / `.91`) is common in real
PACS exports and **is decoded**, but via the mature **C OpenJPEG** library
(`openjpeg-sys`), deliberately *not* the pure-Rust `openjp2` port.

**Why not pure Rust:** the pure-Rust `openjp2 0.6.1` decoder (via the `jpeg2k`
adapter) hits a **non-unwinding panic** (an allocation-size overflow in its
tile decoder, `tcd.rs`) on real DICOM J2K codestreams. A non-unwinding panic
**aborts the whole process** and cannot be caught with `catch_unwind`, so it is
unsafe for a long-running server. The C OpenJPEG library decodes the same
streams correctly.

**Build implication:** because of this, building requires a **C compiler**
(`cc`/MSVC) — `openjpeg-sys` compiles a bundled copy of OpenJPEG at build time.
There is no separate system install or `cmake` package needed; it built cleanly
with the MSVC toolchain. If you must build with zero C dependencies, drop the
`dicom-pixeldata`/`openjpeg-sys` line in `Cargo.toml` — JPEG 2000 frames will
then return a clean `PixelDecode` error instead of decoding (metadata still
works for them).

### Transfer-syntax coverage

| Transfer syntax | Status |
|---|---|
| Uncompressed (Explicit/Implicit VR LE) | ✅ native |
| RLE Lossless | ✅ native |
| JPEG Baseline / Extended | ✅ native |
| JPEG 2000 Lossless / Lossy (`.4.90/.91`) | ✅ C OpenJPEG |
| JPEG-LS (`.4.80/.81`) | ❌ would need the `charls` feature (C++ lib) |
| JPEG XL | ❌ not enabled |

The `transfer_syntax` field in `get_image_info` reports what a given image uses,
so an undecodable frame is easy to diagnose.

## Performance notes

- The slowest operation is **lossless 16-bit PNG export at maximum compression**
  (`Compression::High`) on large projection radiographs (e.g. 2010×2446). Build
  with `--release` (LTO + `opt-level=3`) for production; debug builds are many
  times slower for the pixel-conversion and zlib/JPEG2000 paths.
- A `grid` PDF over a very large series decodes and embeds every image at full
  resolution; prefer a `from..to` range for big series. Embedded images use
  **lossless Flate** compression (no resampling, no quality loss), which keeps
  PDFs roughly 2× smaller than storing raw while remaining bit-exact.
