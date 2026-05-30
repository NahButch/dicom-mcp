# Known issues

## JPEG 2000 pixel data is not decodable (metadata still works)

**Status:** open · **Impact:** high for JPEG 2000 archives

Many real PACS exports store pixel data as **JPEG 2000 lossless** (transfer
syntaxes `1.2.840.10008.1.2.4.90` and `.91`). dicom-mcp currently **cannot
decode** these frames:

- **Metadata extraction works** for JPEG 2000 files (dimensions, slice
  geometry, scanner, dates, etc. are all read from the header). So
  `scan_folder`, `list_studies`, `get_study`, and `get_image_info` work
  regardless of transfer syntax — the `transfer_syntax` field in the metadata
  tells you what a file uses.
- **Pixel operations** (`view_image`, `export_image_png`, `generate_pdf`) on a
  JPEG 2000 frame return a clean `PixelDecode` error
  (`Unsupported TransferSyntax …`). They do **not** crash.

### Why

The dicom-rs JPEG 2000 path uses the pure-Rust `openjp2` decoder (via the
`jpeg2k` crate). On real-world DICOM J2K codestreams it hits a **non-unwinding
panic** (an allocation-size overflow in `openjp2 0.6.1`'s tile decoder,
`tcd.rs`). A non-unwinding panic **aborts the whole process** and cannot be
caught with `catch_unwind`. Rather than let a single bad frame kill the MCP
server, the `openjp2` feature is intentionally **left disabled**, so JPEG 2000
frames fail cleanly instead.

### What does decode today

The bundled `native` decoders handle: uncompressed (Explicit/Implicit VR Little
Endian, `1.2.840.10008.1.2[.1]`), RLE, and baseline/extended JPEG. Studies in
those transfer syntaxes view/export/PDF fully.

### Options to enable JPEG 2000 (not yet wired)

1. **GDCM backend** (`gdcm` feature) — robust, battle-tested C++ decoder, but
   requires a system GDCM install + C++ toolchain. Heaviest, most reliable.
2. **Subprocess isolation** — keep `openjp2` but run each decode in a child
   process so an abort can't take down the server. Safe, but `openjp2` still
   fails on the streams that currently abort, so it mostly converts crashes
   into clean errors rather than adding coverage.
3. **Upstream fix** — a future `openjp2` / `jpeg2k` release that fixes the
   overflow would let us re-enable the pure-Rust path with no C dependency.

## Performance notes

- Lossless 16-bit PNG export at maximum compression (`Compression::High`) on
  large projection-radiography images (e.g. 2010×2446) is CPU-heavy. Build with
  `--release` (LTO + `opt-level=3`) for production use; debug builds are many
  times slower for the pixel-conversion and zlib paths.
- A `grid` PDF over a very large series decodes and embeds every image at full
  resolution; prefer a `from..to` range for big series.
