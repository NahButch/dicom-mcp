//! Report extraction: render DICOM Structured Reports (SR) to readable text,
//! and pull encapsulated documents (PDFs) out of DICOM files.
//!
//! Reports are the radiologist's actual findings — the thing a patient most
//! wants to bring to their doctor. SR is a tree of content items
//! (ContentSequence, 0040,A730); we walk it depth-first and render each item as
//! an indented `Concept: value` line. Encapsulated PDFs are returned as raw
//! bytes (written to the output folder by the caller).
//!
//! This is the user's OWN report, so its text is returned as-is — it may name
//! the patient. All access is read-only.

use std::path::Path;

use dicom::dictionary_std::tags;
use dicom::object::InMemDicomObject;

use crate::dcm::{float_of, str_of};
use crate::error::{Error, Result};

/// A loaded report, ready to hand back to the caller.
pub enum LoadedReport {
    /// Rendered SR text (with a short header of flags/title).
    Text(String),
    /// An encapsulated document (typically a PDF) and its MIME type.
    Document { bytes: Vec<u8>, mime: String },
}

/// Load and render a report file. Chooses SR-vs-encapsulated by inspecting the
/// object: an `EncapsulatedDocument` element ⇒ document; a `ContentSequence`
/// ⇒ SR. Falls back to a small attribute summary if neither is present.
pub fn load(path: &Path) -> Result<LoadedReport> {
    let obj = crate::dcm::open_lenient(path, None).map_err(|reason| Error::ImageOpen {
        path: path.to_path_buf(),
        reason,
    })?;

    if let Some(elem) = obj.get(tags::ENCAPSULATED_DOCUMENT) {
        let bytes = elem
            .value()
            .to_bytes()
            .map_err(|e| Error::PixelDecode {
                path: path.to_path_buf(),
                reason: format!("encapsulated document: {e}"),
            })?
            .into_owned();
        // Encapsulated streams are padded to an even length with a trailing
        // NUL; trim one if present so the PDF ends cleanly.
        let bytes = match bytes.last() {
            Some(0) => bytes[..bytes.len() - 1].to_vec(),
            _ => bytes,
        };
        let mime = str_of(&obj, tags::MIME_TYPE_OF_ENCAPSULATED_DOCUMENT)
            .unwrap_or_else(|| "application/pdf".to_string());
        return Ok(LoadedReport::Document { bytes, mime });
    }

    if obj.get(tags::CONTENT_SEQUENCE).is_some() {
        return Ok(LoadedReport::Text(render_sr(&obj)));
    }

    // Not an SR or encapsulated doc — surface whatever title/flags exist.
    let mut s = String::new();
    if let Some(t) = sr_title(&obj) {
        s.push_str(&t);
        s.push('\n');
    }
    if s.is_empty() {
        return Err(Error::NoPixelData { path: path.to_path_buf() });
    }
    Ok(LoadedReport::Text(s))
}

/// The document title, from DocumentTitle or the root ConceptNameCodeSequence.
fn sr_title(obj: &InMemDicomObject) -> Option<String> {
    str_of(obj, tags::DOCUMENT_TITLE).or_else(|| code_meaning(obj, tags::CONCEPT_NAME_CODE_SEQUENCE))
}

/// Render a full SR object to indented text.
fn render_sr(obj: &InMemDicomObject) -> String {
    let mut out = String::new();
    if let Some(title) = sr_title(obj) {
        out.push_str(&format!("# {title}\n"));
    }
    if let Some(d) = str_of(obj, tags::CONTENT_DATE).and_then(|d| crate::study::normalize_da(&d)) {
        out.push_str(&format!("Date: {d}\n"));
    }
    if let Some(c) = str_of(obj, tags::COMPLETION_FLAG) {
        out.push_str(&format!("Completion: {c}\n"));
    }
    if let Some(v) = str_of(obj, tags::VERIFICATION_FLAG) {
        out.push_str(&format!("Verification: {v}\n"));
    }
    out.push('\n');

    if let Some(items) = obj
        .get(tags::CONTENT_SEQUENCE)
        .and_then(|e| e.value().items())
    {
        for item in items {
            render_content_item(item, 0, &mut out);
        }
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        "(empty structured report)".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Render one SR content item (and its children) at the given indent depth.
fn render_content_item(item: &InMemDicomObject, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    let value_type = str_of(item, tags::VALUE_TYPE).unwrap_or_default().to_ascii_uppercase();
    let concept = code_meaning(item, tags::CONCEPT_NAME_CODE_SEQUENCE);

    let line: Option<String> = match value_type.as_str() {
        "CONTAINER" => {
            // Section heading; children follow indented.
            concept.map(|c| format!("{indent}## {c}"))
        }
        "TEXT" => {
            let v = str_of(item, tags::TEXT_VALUE).unwrap_or_default();
            Some(match concept {
                Some(c) => format!("{indent}{c}: {v}"),
                None => format!("{indent}{v}"),
            })
        }
        "CODE" => {
            let v = code_meaning(item, tags::CONCEPT_CODE_SEQUENCE).unwrap_or_default();
            Some(match concept {
                Some(c) => format!("{indent}{c}: {v}"),
                None => format!("{indent}{v}"),
            })
        }
        "NUM" => {
            let v = numeric_value(item).unwrap_or_default();
            Some(match concept {
                Some(c) => format!("{indent}{c}: {v}"),
                None => format!("{indent}{v}"),
            })
        }
        "DATE" | "TIME" | "DATETIME" | "UIDREF" | "PNAME" => {
            // PNAME (person name) included verbatim — it's the user's own report.
            let v = str_of(item, tags::TEXT_VALUE)
                .or_else(|| str_of(item, tags::NUMERIC_VALUE))
                .unwrap_or_default();
            concept.map(|c| format!("{indent}{c}: {v}"))
        }
        // IMAGE / WAVEFORM / SCOORD references etc.: show the concept only.
        _ => concept.map(|c| format!("{indent}{c}")),
    };

    if let Some(l) = line {
        if !l.trim().is_empty() {
            out.push_str(&l);
            out.push('\n');
        }
    }

    // Recurse into nested content.
    if let Some(children) = item
        .get(tags::CONTENT_SEQUENCE)
        .and_then(|e| e.value().items())
    {
        for child in children {
            render_content_item(child, depth + 1, out);
        }
    }
}

/// `CodeMeaning` (0008,0104) of the first item of a code sequence.
fn code_meaning(obj: &InMemDicomObject, seq_tag: dicom::core::Tag) -> Option<String> {
    let seq = obj.get(seq_tag)?;
    let items = seq.value().items()?;
    let first = items.first()?;
    str_of(first, tags::CODE_MEANING)
}

/// Render a NUM content item as `value unit` (units from the measurement-units
/// code sequence's CodeMeaning).
fn numeric_value(item: &InMemDicomObject) -> Option<String> {
    let mvs = item.get(tags::MEASURED_VALUE_SEQUENCE)?;
    let mv = mvs.value().items()?.first()?;
    let num = str_of(mv, tags::NUMERIC_VALUE)
        .or_else(|| float_of(mv, tags::NUMERIC_VALUE).map(|f| f.to_string()))?;
    match code_meaning(mv, tags::MEASUREMENT_UNITS_CODE_SEQUENCE) {
        Some(u) => Some(format!("{num} {u}")),
        None => Some(num),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom::core::{DataElement, PrimitiveValue, VR};
    use dicom::dictionary_std::uids;
    use dicom::object::FileMetaTableBuilder;
    use std::path::PathBuf;

    const ENCAPSULATED_PDF_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.104.1";

    /// Assemble a tiny but structurally valid single-page PDF (correct xref
    /// offsets), so the generated fixture actually opens in a viewer.
    fn minimal_pdf() -> Vec<u8> {
        let stream = "BT /F1 18 Tf 20 100 Td (dicom-mcp encapsulated PDF sample) Tj ET";
        let objs: Vec<String> = vec![
            "<</Type/Catalog/Pages 2 0 R>>".into(),
            "<</Type/Pages/Kids[3 0 R]/Count 1>>".into(),
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 144]/Resources<</Font<</F1 4 0 R>>>>/Contents 5 0 R>>".into(),
            "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".into(),
            format!("<</Length {}>>stream\n{stream}\nendstream", stream.len()),
        ];
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objs.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref_off = pdf.len();
        let n = objs.len() + 1;
        pdf.extend_from_slice(format!("xref\n0 {n}\n").as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for off in &offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<</Size {n}/Root 1 0 R>>\nstartxref\n{xref_off}\n%%EOF\n").as_bytes(),
        );
        pdf
    }

    /// Build an Encapsulated PDF Storage DICOM object around `pdf` and write it
    /// to `path`. The OB stream is padded to even length with a trailing NUL, as
    /// the standard requires (and as `load` trims back off).
    fn write_encapsulated_pdf(path: &Path, pdf: &[u8]) {
        let mut data = pdf.to_vec();
        if data.len() % 2 == 1 {
            data.push(0);
        }
        let obj = InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, ENCAPSULATED_PDF_STORAGE),
            DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, "2.25.300000000000000000000000001"),
            DataElement::new(tags::STUDY_INSTANCE_UID, VR::UI, "2.25.300000000000000000000000010"),
            DataElement::new(tags::SERIES_INSTANCE_UID, VR::UI, "2.25.300000000000000000000000020"),
            DataElement::new(tags::MODALITY, VR::CS, "DOC"),
            DataElement::new(tags::STUDY_DESCRIPTION, VR::LO, "Encapsulated PDF sample"),
            DataElement::new(tags::SERIES_DESCRIPTION, VR::LO, "Radiology report"),
            DataElement::new(tags::DOCUMENT_TITLE, VR::ST, "Radiology Report (sample)"),
            DataElement::new(
                tags::MIME_TYPE_OF_ENCAPSULATED_DOCUMENT,
                VR::LO,
                "application/pdf",
            ),
            DataElement::new(
                tags::ENCAPSULATED_DOCUMENT,
                VR::OB,
                PrimitiveValue::U8(data.into()),
            ),
        ]);
        let file_obj = obj
            .with_meta(FileMetaTableBuilder::new().transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN))
            .expect("build meta");
        file_obj.write_to_file(path).expect("write dcm");
    }

    #[test]
    fn extracts_encapsulated_pdf_and_trims_padding() {
        let pdf = minimal_pdf();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.dcm");
        write_encapsulated_pdf(&path, &pdf);

        match load(&path).expect("load encapsulated pdf") {
            LoadedReport::Document { bytes, mime } => {
                assert_eq!(mime, "application/pdf");
                assert!(bytes.starts_with(b"%PDF"), "should be raw PDF bytes");
                assert!(bytes.ends_with(b"%%EOF\n"), "padding NUL must be trimmed");
                assert_eq!(bytes, pdf, "extracted bytes must equal the embedded PDF");
            }
            LoadedReport::Text(_) => panic!("expected a Document, got Text"),
        }
    }

    /// Generate the encapsulated-PDF test fixture on disk. Set
    /// `DICOM_MCP_FIXTURE_OUT` to the target `.dcm` path to write it:
    ///   DICOM_MCP_FIXTURE_OUT=/path/encapsulated_pdf.dcm \
    ///     cargo test write_pdf_fixture -- --ignored --nocapture
    #[test]
    #[ignore = "fixture generator; set DICOM_MCP_FIXTURE_OUT to write the file"]
    fn write_pdf_fixture() {
        let Ok(out) = std::env::var("DICOM_MCP_FIXTURE_OUT") else { return };
        let out = PathBuf::from(out);
        write_encapsulated_pdf(&out, &minimal_pdf());
        eprintln!("wrote encapsulated-PDF fixture to {}", out.display());
        // Sanity: it must round-trip through the loader.
        assert!(matches!(load(&out), Ok(LoadedReport::Document { .. })));
    }

    /// End-to-end real-data check: set DICOM_MCP_TEST_DIR to a folder of DICOM
    /// studies and run `cargo test -- --ignored`. Scans, prints per-study
    /// series/report counts, and renders/extracts the first report of any study
    /// that has one. Skipped by default (no hardcoded paths committed).
    #[test]
    #[ignore = "requires DICOM_MCP_TEST_DIR pointing at real DICOM data"]
    fn scan_and_reports_on_real_data() {
        let Ok(dir) = std::env::var("DICOM_MCP_TEST_DIR") else {
            eprintln!("DICOM_MCP_TEST_DIR not set; skipping");
            return;
        };
        let report = crate::scan::scan(std::path::Path::new(&dir)).expect("scan");
        let mut total_reports = 0;
        for s in &report.studies {
            println!(
                "[{}] {} — {} series, {} images, {} reports",
                s.id,
                s.date.as_deref().unwrap_or("?"),
                s.series_count(),
                s.image_count(),
                s.reports.len()
            );
            total_reports += s.reports.len();
            if let Some(r) = s.reports.first() {
                match load(&r.path) {
                    Ok(LoadedReport::Text(t)) => {
                        let snippet: String = t.lines().take(8).collect::<Vec<_>>().join("\n");
                        println!("  REPORT [{}] {} ({}):\n{snippet}\n", r.id, r.title, r.kind.label());
                    }
                    Ok(LoadedReport::Document { bytes, mime }) => {
                        println!("  REPORT [{}] {} doc: {} bytes, {mime}", r.id, r.title, bytes.len());
                    }
                    Err(e) => println!("  REPORT [{}] load failed: {e}", r.id),
                }
            }
        }
        println!("\nTotal: {} studies, {total_reports} reports", report.studies.len());
    }
}
