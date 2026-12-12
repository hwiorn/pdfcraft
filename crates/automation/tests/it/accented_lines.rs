//! `text_lines` and `text_edit` on pages from headless Chrome and macOS `cupsfilter`: a line in
//! a script with accents or joining forms is one line, however many fonts drew it.

use std::path::PathBuf;

use pdfcraft_automation::{Automation, Content};
use serde_json::{Value, json};

fn workdir(name: &str, fixture: &[u8]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pdfcraft-accented-lines-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("p.pdf"), fixture).unwrap();
    dir
}

fn ok(a: &mut Automation, tool: &str, args: Value) -> Value {
    match a.call(tool, &args) {
        Ok(mut c) => match c.remove(0) {
            Content::Json(v) => v,
            other => panic!("{tool}: expected JSON, got {other:?}"),
        },
        Err(e) => panic!("{tool} {args}: {e}"),
    }
}

fn open(name: &str, fixture: &[u8]) -> (Automation, u64, PathBuf) {
    let dir = workdir(name, fixture);
    let mut a = Automation::new().with_root(&dir).unwrap().with_clock(|| 1_700_000_000);
    let doc = ok(&mut a, "doc_open", json!({"path":"p.pdf"}))["doc"].as_u64().unwrap();
    (a, doc, dir)
}

fn line_texts(a: &mut Automation, doc: u64) -> Vec<String> {
    let lines = ok(a, "text_lines", json!({"doc":doc,"page":1}));
    lines["lines"].as_array().unwrap().iter().map(|l| l["text"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn a_greek_line_drawn_in_several_fonts_is_one_line() {
    let (mut a, doc, _) = open("el", include_bytes!("../fixtures/el-chrome.pdf"));
    assert_eq!(line_texts(&mut a, doc), ["Αθήνα πρωτεύουσα Ελλάδας", "Second line 123"]);
}

#[test]
fn a_vietnamese_line_drawn_in_several_fonts_is_one_line() {
    let (mut a, doc, _) = open("vi", include_bytes!("../fixtures/vi-chrome.pdf"));
    assert_eq!(line_texts(&mut a, doc), ["Hà Nội là thủ đô", "Second line 123"]);
}

#[test]
fn an_arabic_line_reads_as_its_letters_not_presentation_forms() {
    let (mut a, doc, _) = open("ar", include_bytes!("../fixtures/ar-cups.pdf"));
    let lines = line_texts(&mut a, doc);
    let arabic = lines.first().unwrap();
    assert!(arabic.chars().all(|c| !matches!(c, '\u{FB50}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFF}')), "{arabic}");
    assert!(arabic.contains("عاصمة") && arabic.contains("مصر"), "{arabic}");
}

/// Find reads the page as Edit text does: by the letters, not the shaped forms the file draws.
#[test]
fn an_arabic_word_is_found_by_its_letters() {
    let (mut a, doc, _) = open("ar-find", include_bytes!("../fixtures/ar-cups.pdf"));
    for word in ["عاصمة", "مصر"] {
        let found = ok(&mut a, "text_find", json!({"doc":doc,"query":word}));
        assert_eq!(found["count"], 1, "{word}: {found}");
    }
}

/// Replacing a line the page drew in several fonts replaces all of it, and the new text survives
/// a save and a reopen as the one line.
fn edit_first_line(name: &str, fixture: &[u8], text: &str, second: &str) {
    let (mut a, doc, dir) = open(name, fixture);
    let edited = ok(&mut a, "text_edit", json!({"doc":doc,"page":1,"line":1,"text":text}));
    assert_eq!(edited["line"]["text"], text);
    assert_eq!(line_texts(&mut a, doc), [text, second]);
    ok(&mut a, "doc_save", json!({"doc":doc,"path":"edited.pdf"}));
    let mut b = Automation::new().with_root(&dir).unwrap();
    let doc = ok(&mut b, "doc_open", json!({"path":"edited.pdf"}))["doc"].as_u64().unwrap();
    assert_eq!(line_texts(&mut b, doc), [text, second]);
}

#[test]
fn a_greek_line_drawn_in_several_fonts_is_replaced_whole() {
    edit_first_line("el-edit", include_bytes!("../fixtures/el-chrome.pdf"), "Αθήνα πόλη", "Second line 123");
}

#[test]
fn a_vietnamese_line_drawn_in_several_fonts_is_replaced_whole() {
    edit_first_line("vi-edit", include_bytes!("../fixtures/vi-chrome.pdf"), "Hà Nội đẹp", "Second line 123");
}
