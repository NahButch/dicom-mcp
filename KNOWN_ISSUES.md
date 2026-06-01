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
JPEG-LS additionally compiles the bundled C++ **CharLS** library via `cmake`, so
a **C++ compiler** and **cmake** are needed too. Both codecs live behind the
**`native-codecs`** Cargo feature (on by default). Build with
**`cargo build --no-default-features`** for a pure-Rust binary that needs zero
C/C++ toolchain — it cross-compiles anywhere; JPEG 2000 / JPEG-LS frames then
return a clean `PixelDecode` error instead of decoding (metadata still works for
them), and `build_info` reports `native_codecs: false`. This one feature is the
sole gate on the MSVC/CMake build requirement.

### Transfer-syntax coverage

| Transfer syntax | Status |
|---|---|
| Uncompressed (Explicit/Implicit VR LE) | ✅ native |
| RLE Lossless | ✅ native |
| JPEG Baseline / Extended | ✅ native |
| JPEG 2000 Lossless / Lossy (`.4.90/.91`) | ✅ C OpenJPEG |
| JPEG-LS Lossless / Near-lossless (`.4.80/.81`) | ✅ C++ CharLS |
| JPEG XL | ❌ not enabled |

The `transfer_syntax` field in `get_image_info` reports what a given image uses,
so an undecodable frame is easy to diagnose.

## Loose-file ingestion & de-identified data

When a folder has no DICOMDIR, the scanner reconstructs studies by reading loose
DICOM file headers. Research/competition exports (e.g. RSNA / Kaggle CT) are
often aggressively de-identified, which surfaces three real-world quirks that
the loose path now tolerates:

- **Missing File Meta Group Length (0002,0000).** dicom-rs's strict parser
  rejects the whole meta group if this element is absent. We retry with a
  lenient open that walks the explicit-VR-LE meta group, splices a synthesized
  group-length element in after `DICM`, and re-reads. (Used everywhere a file is
  opened, so decode/metadata/report paths get it too.)
- **Missing Modality (0008,0060).** Falls back to deriving the modality from the
  SOP Class UID (CT/MR/XR image Storage classes).
- **Missing BOTH Modality and SOP Class UID.** Last resort: infer **CT** only,
  from a diagnostic pixel signature (16-bit MONOCHROME2 that is signed, or
  carries a Hounsfield-unit rescale intercept ≤ −200). Such series are flagged
  `modality_inferred: true`. MR/XR are never guessed from pixels.

Note: the lenient open reads the whole file (then stops parsing at Pixel Data),
so scanning a large all-non-conformant tree is I/O-heavier than the strict path.

## Untrusted-input hardening

The DICOM parser/decoder consumes arbitrary binary input, so a malformed or
hostile file must not be able to crash or hang the long-running server. Layers:

- **Panic isolation.** The release profile uses `panic = "unwind"` (not `abort`),
  and the parse boundary (`dcm::open_lenient`) and every pixel-decode step
  (`imaging::guarded_pix`) run inside `catch_unwind`. A panic from the parser or
  a decompressor (RLE / JPEG / JPEG 2000 / JPEG-LS) on bad input becomes a clean
  error instead of taking the process down. (This is safe because JPEG 2000 goes
  through C OpenJPEG; the only known *non-unwinding* panic was in the unused
  pure-Rust openjp2 decoder — see the JPEG 2000 note above.)
- **Allocation guard.** Before decoding, `imaging::check_frame_size` rejects a
  frame whose header-declared dimensions imply an implausibly large allocation
  (> 512 MiB), so a header claiming 60000×60000 can't trigger an OOM.
- **Overflow-safe size math.** Stored-size computation uses checked arithmetic so
  attacker-controlled dimensions can't overflow into a bogus value.
- **Mutation testing.** `imaging::tests::fuzz_parser_never_panics` runs in the
  normal suite: it feeds hundreds of corrupted variants of a valid file
  (truncations, bit flips, hostile length fields, random and `DICM`-prefixed
  garbage) through the whole open/metadata/decode/report pipeline and asserts no
  panic escapes the guards.

Note: a true coverage-guided fuzzer (`cargo-fuzz`/libFuzzer) needs a library
target and a nightly toolchain, neither of which this binary-only crate
currently has; the in-repo mutation test is the CI-runnable substitute. A
segfault *inside* the C OpenJPEG library (as opposed to a Rust panic) would not
be caught by `catch_unwind` — process-level isolation would be needed for that,
which is out of scope for a local single-user tool.

## Performance notes

- The slowest operation is **lossless 16-bit PNG export at maximum compression**
  (`compression: "high"` → `Compression::High`) on large projection radiographs
  (e.g. 2010×2446). `export_image_png` now defaults to `Compression::Balanced`,
  which is much faster for a small size penalty and still fully lossless; pass
  `compression: "high"` when you want the smallest file. Build with `--release`
  (LTO + `opt-level=3`) for production; debug builds are many times slower for
  the pixel-conversion and zlib/JPEG2000 paths.
- A `grid` PDF over a very large series decodes and embeds every image at full
  resolution; prefer a `from..to` range for big series. Embedded images use
  **lossless Flate** compression (no resampling, no quality loss), which keeps
  PDFs roughly 2× smaller than storing raw while remaining bit-exact.
