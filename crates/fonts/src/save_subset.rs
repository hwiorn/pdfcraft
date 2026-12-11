//! Subsetting, for the file a save writes, of the complete programs [`crate::embedding`] embeds
//! for edits. An edit embeds the whole installed font, so that later edits in the session can
//! add any glyph it has; a CJK face is megabytes, though, and the file only needs the glyphs its
//! content shows. On a copy of the document about to be written, each complete program this
//! session embedded is replaced by a subset of the glyphs the document's content shows in its
//! fonts (and `.notdef`), and those fonts' glyph maps, widths and `/ToUnicode` CMaps are cut to the
//! codes shown and renumbered to the subset's glyphs. Content streams keep their codes. The new
//! program is a PDF subset (`ABCDEF+Name`) that reads back without any installed font. Source
//! programs (subsets that came with the PDF) are never touched.
//!
//! Every code the content may show stays: text a content stream shows in a font it did not
//! select (a form drawn from a page that selected it) counts for every font, and a font the
//! file can draw from text no content stream holds (an AcroForm default resource) or through
//! an `ExtGState` keeps its complete program. Anything this cannot read with certainty (an
//! object or content stream it cannot read, a mapping it did not write) leaves the program
//! complete: the file is larger, never wrong.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use craft_pdf::cos::content;
use craft_pdf::fonts::wire::{CidMapping, build_cid_encoding_cmap, build_to_unicode_cmap};
use pdfcraft_cos::{Dict, Document, ObjRef, Object, Stream};

/// The marker `font_program_stream` puts on a complete program.
const COMPLETE: &[u8] = b"PCFullFont";

/// The largest CMap or glyph map read back.
const MAX_MAP_BYTES: usize = 16 << 20;

/// The largest program read back: the installed-font limit.
const MAX_PROGRAM_BYTES: usize = crate::embedding::MAX_INSTALLED_BYTES;

/// Nesting followed inside one object while looking for references.
const MAX_DEPTH: usize = 64;

/// Whether `doc` holds a complete program this session embedded: [`subset`] has work to do.
/// Reads only the objects changed since the document was opened or last saved.
pub fn needed(doc: &Document) -> bool {
    !complete_programs(doc).is_empty()
}

/// Replace every complete program this session embedded in `doc` by the subset its content
/// shows, as the module documentation describes. Returns the number of programs subset; a
/// program that cannot be subset with certainty stays complete.
pub fn subset(doc: &mut Document) -> usize {
    let programs = complete_programs(doc);
    if programs.is_empty() {
        return 0;
    }
    let fonts = written_fonts(doc, &programs);
    if fonts.is_empty() {
        return 0;
    }
    let Some(usage) = Usage::read(doc, &fonts) else { return 0 };
    let mut groups: BTreeMap<ObjRef, Vec<&Written>> = BTreeMap::new();
    for font in fonts.values() {
        groups.entry(font.program).or_default().push(font);
    }
    groups.into_iter().filter(|(program, written)| subset_program(doc, *program, written, &usage).is_some()).count()
}

/// The complete programs among the objects changed since the document was opened or saved.
fn complete_programs(doc: &Document) -> HashSet<ObjRef> {
    doc.modified_objects()
        .into_iter()
        .map(|num| ObjRef::new(num, doc.generation(num)))
        .filter(|r| matches!(doc.get(*r).as_ref(), Object::Stream(s) if s.dict.contains(COMPLETE)))
        .collect()
}

/// A Type0 font `embedding::embed_mapping` wrote around a complete program.
struct Written {
    top: ObjRef,
    cid: ObjRef,
    descriptor: ObjRef,
    program: ObjRef,
    cff: bool,
    to_unicode: ObjRef,
    /// CFF: the `/Encoding` CMap; TrueType: the `/CIDToGIDMap`.
    glyph_map: ObjRef,
}

/// The fonts around `programs`, by their top dictionary. Only fonts this session wrote are
/// changed objects, so only those are read.
fn written_fonts(doc: &Document, programs: &HashSet<ObjRef>) -> HashMap<ObjRef, Written> {
    let reference = |d: &Dict, key: &[u8]| d.get(key).and_then(Object::as_ref);
    let mut fonts = HashMap::new();
    for num in doc.modified_objects() {
        let top = ObjRef::new(num, doc.generation(num));
        let object = doc.get(top);
        let Object::Dict(d) = object.as_ref() else { continue };
        if d.name(b"Subtype") != Some(b"Type0") {
            continue;
        }
        let Some(cid) = d.get(b"DescendantFonts").and_then(|a| doc.resolve(a).as_array().and_then(|a| a.first()).and_then(Object::as_ref)) else {
            continue;
        };
        let Some(cid_dict) = doc.dict(&Object::Ref(cid)) else { continue };
        let Some(descriptor) = reference(&cid_dict, b"FontDescriptor") else { continue };
        let Some(descriptor_dict) = doc.dict(&Object::Ref(descriptor)) else { continue };
        let cff = cid_dict.name(b"Subtype") == Some(b"CIDFontType0");
        let Some(program) = reference(&descriptor_dict, if cff { b"FontFile3" } else { b"FontFile2" }).filter(|p| programs.contains(p)) else {
            continue;
        };
        let glyph_map = if cff {
            reference(d, b"Encoding")
        } else {
            (d.name(b"Encoding") == Some(b"Identity-H")).then(|| reference(&cid_dict, b"CIDToGIDMap")).flatten()
        };
        let (Some(glyph_map), Some(to_unicode)) = (glyph_map, reference(d, b"ToUnicode")) else { continue };
        fonts.insert(top, Written { top, cid, descriptor, program, cff, to_unicode, glyph_map });
    }
    fonts
}

/// The codes the document's content shows, by the font resource name selecting them.
struct Usage {
    /// Codes shown under each resource name.
    by_name: HashMap<Vec<u8>, BTreeSet<u16>>,
    /// Codes shown with no font selected in the same stream: they may be in any font.
    unselected: BTreeSet<u16>,
    /// The resource names each written font goes by, anywhere in the document.
    names: HashMap<ObjRef, HashSet<Vec<u8>>>,
    /// Written fonts the file can draw from text no content stream holds.
    pinned: HashSet<ObjRef>,
    /// References to each program, from anywhere in the document.
    program_refs: HashMap<ObjRef, usize>,
}

impl Usage {
    /// `None` when an object or content stream cannot be read: the usage is then not certain.
    fn read(doc: &Document, fonts: &HashMap<ObjRef, Written>) -> Option<Self> {
        let programs: HashSet<ObjRef> = fonts.values().map(|f| f.program).collect();
        let mut usage = Usage {
            by_name: HashMap::new(),
            unselected: BTreeSet::new(),
            names: HashMap::new(),
            pinned: HashSet::new(),
            program_refs: HashMap::new(),
        };
        let mut contents: Vec<Vec<ObjRef>> = Vec::new();
        for (r, object) in doc.scan_objects_checked() {
            let object = object.ok()?;
            let mut walk = Walk { doc, fonts, programs: &programs, usage: &mut usage, contents: &mut contents };
            match object.as_ref() {
                Object::Stream(s) => {
                    if s.dict.name(b"Subtype") == Some(b"Form") || s.dict.contains(b"BBox") || s.dict.contains(b"PatternType") {
                        walk.contents.push(vec![r]);
                    }
                    walk.dict(&s.dict, 0);
                }
                other => walk.object(other, 0),
            }
        }
        usage.pin_default_resources(doc, fonts);
        for refs in contents {
            let mut data = Vec::new();
            for r in refs {
                let Object::Stream(s) = doc.get(r).as_ref().clone() else { return None };
                data.extend(s.decoded().ok()?);
                data.push(b'\n');
            }
            usage.read_content(&data)?;
        }
        Some(usage)
    }

    /// Fonts in the AcroForm default resources: field appearances can be drawn from their values.
    fn pin_default_resources(&mut self, doc: &Document, fonts: &HashMap<ObjRef, Written>) {
        let dr = doc
            .root()
            .and_then(|r| doc.dict(&Object::Ref(r)))
            .and_then(|c| c.get(b"AcroForm").and_then(|a| doc.dict(a)))
            .and_then(|a| a.get(b"DR").and_then(|d| doc.dict(d)))
            .and_then(|d| d.get(b"Font").and_then(|f| doc.dict(f)));
        for (_, value) in dr.iter().flat_map(Dict::iter) {
            if let Some(r) = value.as_ref().filter(|r| fonts.contains_key(r)) {
                self.pinned.insert(r);
            }
        }
    }

    /// Record the codes one content stream shows. `None` when an inline image makes the operators
    /// after it uncertain; bytes that read as no operator are skipped, as the renderer skips them.
    fn read_content(&mut self, data: &[u8]) -> Option<()> {
        let mut font: Option<Vec<u8>> = None;
        let mut saved = Vec::new();
        let mut ops = content::ops(data);
        for op in ops.by_ref() {
            let shown: Vec<&[u8]> = match op.op.as_slice() {
                b"q" => {
                    saved.push(font.clone());
                    continue;
                }
                b"Q" => {
                    if let Some(f) = saved.pop() {
                        font = f;
                    }
                    continue;
                }
                b"Tf" => {
                    font = op.name_back(1).map(<[u8]>::to_vec);
                    continue;
                }
                b"Tj" | b"'" | b"\"" => op.back(0).and_then(Object::as_string).map(|s| vec![s.bytes.as_slice()]).unwrap_or_default(),
                b"TJ" => op
                    .back(0)
                    .and_then(Object::as_array)
                    .map(|a| a.iter().filter_map(Object::as_string).map(|s| s.bytes.as_slice()).collect())
                    .unwrap_or_default(),
                _ => continue,
            };
            let codes = match &font {
                Some(name) => self.by_name.entry(name.clone()).or_default(),
                None => &mut self.unselected,
            };
            for s in shown {
                codes.extend(s.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)));
            }
        }
        (ops.ambiguous_images() == 0).then_some(())
    }

    /// The codes `font` may show.
    fn codes(&self, font: ObjRef) -> BTreeSet<u16> {
        let mut codes = self.unselected.clone();
        for name in self.names.get(&font).into_iter().flatten() {
            codes.extend(self.by_name.get(name).into_iter().flatten());
        }
        codes
    }
}

/// One pass over an object for [`Usage::read`].
struct Walk<'a> {
    doc: &'a Document,
    fonts: &'a HashMap<ObjRef, Written>,
    programs: &'a HashSet<ObjRef>,
    usage: &'a mut Usage,
    contents: &'a mut Vec<Vec<ObjRef>>,
}

impl Walk<'_> {
    fn object(&mut self, object: &Object, depth: usize) {
        match object {
            Object::Dict(d) => self.dict(d, depth),
            Object::Array(a) if depth < MAX_DEPTH => a.iter().for_each(|o| self.object(o, depth + 1)),
            Object::Ref(r) => self.reference(*r),
            _ => {}
        }
    }

    fn reference(&mut self, r: ObjRef) {
        if self.programs.contains(&r) {
            *self.usage.program_refs.entry(r).or_default() += 1;
        }
    }

    fn dict(&mut self, d: &Dict, depth: usize) {
        if depth >= MAX_DEPTH {
            return;
        }
        for (key, value) in d.iter() {
            if let Some(r) = value.as_ref().filter(|r| self.fonts.contains_key(r)) {
                self.usage.names.entry(r).or_default().insert(key.to_vec());
            }
            match key.as_slice() {
                b"Contents" => self.contents(value),
                b"CharProcs" => {
                    for (_, proc) in self.doc.dict(value).iter().flat_map(Dict::iter) {
                        if let Some(r) = proc.as_ref() {
                            self.contents.push(vec![r]);
                        }
                    }
                }
                // An ExtGState's font: shown by `gs`, under no resource name.
                b"Font" if matches!(value, Object::Array(_)) => {
                    let fonts = self.fonts;
                    for r in value.as_array().into_iter().flatten().filter_map(Object::as_ref).filter(|r| fonts.contains_key(r)) {
                        self.usage.pinned.insert(r);
                    }
                }
                _ => {}
            }
            self.object(value, depth + 1);
        }
    }

    /// A page's `/Contents`: one stream, or an array of streams read as one.
    fn contents(&mut self, value: &Object) {
        let is_stream = |r: &ObjRef| matches!(self.doc.get(*r).as_ref(), Object::Stream(_));
        match value {
            Object::Ref(r) if is_stream(r) => self.contents.push(vec![*r]),
            Object::Ref(r) => {
                if let Some(a) = self.doc.resolve(&Object::Ref(*r)).as_array() {
                    self.contents.push(a.iter().filter_map(Object::as_ref).filter(is_stream).collect());
                }
            }
            Object::Array(a) => self.contents.push(a.iter().filter_map(Object::as_ref).filter(is_stream).collect()),
            _ => {}
        }
    }
}

/// One code of a written font.
struct Code {
    glyph: u16,
    width: f64,
    unicode: String,
}

/// The codes of `font`, read back from the maps `embed_mapping` wrote. `None` when a map is not
/// one it wrote.
fn read_codes(doc: &Document, font: &Written) -> Option<BTreeMap<u16, Code>> {
    let unicode = read_bfchars(&stream_text(doc, font.to_unicode)?, "/CMapName /PCUnicode")?;
    let cid_dict = doc.dict(&Object::Ref(font.cid))?;
    let widths = read_widths(doc, cid_dict.get(b"W")?)?;
    let glyphs: BTreeMap<u16, u16> = if font.cff {
        read_cidchars(&stream_text(doc, font.glyph_map)?)?
    } else {
        let map = stream_bytes(doc, font.glyph_map)?;
        unicode
            .keys()
            .map(|&code| Some((code, map.get(usize::from(code) * 2..usize::from(code) * 2 + 2).map(|g| u16::from_be_bytes([g[0], g[1]]))?)))
            .collect::<Option<_>>()?
    };
    unicode
        .into_iter()
        .map(|(code, text)| {
            let glyph = *glyphs.get(&code)?;
            // CFF widths are keyed by glyph (CID = glyph), TrueType widths by code.
            let width = *widths.get(if font.cff { &glyph } else { &code })?;
            Some((code, Code { glyph, width, unicode: text }))
        })
        .collect()
}

fn stream_bytes(doc: &Document, r: ObjRef) -> Option<Vec<u8>> {
    match doc.get(r).as_ref() {
        Object::Stream(s) => s.decoded_within(MAX_MAP_BYTES).ok(),
        _ => None,
    }
}

fn stream_text(doc: &Document, r: ObjRef) -> Option<String> {
    String::from_utf8(stream_bytes(doc, r)?).ok()
}

/// `<code>` tokens and what follows each, from the `begin{section}` … `end{section}` lines.
fn entries<'a>(cmap: &'a str, section: &str) -> impl Iterator<Item = (Option<u16>, Option<&'a str>)> + 'a {
    let (begin, end) = (format!("begin{section}"), format!("end{section}"));
    let mut inside = false;
    cmap.lines().filter_map(move |line| {
        if line.ends_with(&begin) {
            inside = true;
            return None;
        }
        if line == end {
            inside = false;
            return None;
        }
        if !inside {
            return None;
        }
        let mut tokens = line.split_whitespace();
        let code = tokens.next().and_then(|t| t.strip_prefix('<')?.strip_suffix('>')).and_then(|h| u16::from_str_radix(h, 16).ok());
        Some((code, tokens.next()))
    })
}

/// The `/ToUnicode` CMap `build_to_unicode_cmap` wrote, as code → text.
fn read_bfchars(cmap: &str, name: &str) -> Option<BTreeMap<u16, String>> {
    if !cmap.contains(name) {
        return None;
    }
    entries(cmap, "bfchar")
        .map(|(code, hex)| {
            let hex = hex?.strip_prefix('<')?.strip_suffix('>')?;
            let units: Vec<u16> =
                (0..hex.len()).step_by(4).map(|i| hex.get(i..i + 4).and_then(|u| u16::from_str_radix(u, 16).ok())).collect::<Option<_>>()?;
            Some((code?, String::from_utf16(&units).ok()?))
        })
        .collect()
}

/// The `/Encoding` CMap `build_cid_encoding_cmap` wrote, as code → glyph.
fn read_cidchars(cmap: &str) -> Option<BTreeMap<u16, u16>> {
    if !cmap.contains("/CMapName /PCGlyphs") {
        return None;
    }
    entries(cmap, "cidchar").map(|(code, glyph)| Some((code?, glyph?.parse().ok()?))).collect()
}

/// A `/W` array as CID → width: `c [w1 w2 …]` and `c_first c_last w` entries.
fn read_widths(doc: &Document, w: &Object) -> Option<BTreeMap<u16, f64>> {
    let w = doc.resolve(w);
    let items = w.as_array()?;
    let mut widths = BTreeMap::new();
    let mut i = 0;
    while i < items.len() {
        let first = u16::try_from(items[i].as_int()?).ok()?;
        match items.get(i + 1).map(|o| doc.resolve(o)) {
            Some(list) if list.as_array().is_some() => {
                for (k, v) in list.as_array()?.iter().enumerate() {
                    widths.insert(first.checked_add(u16::try_from(k).ok()?)?, v.as_f64()?);
                }
                i += 2;
            }
            Some(last) => {
                let last = u16::try_from(last.as_int()?).ok()?;
                let width = items.get(i + 2)?.as_f64()?;
                for cid in first..=last {
                    widths.insert(cid, width);
                }
                i += 3;
            }
            None => return None,
        }
    }
    Some(widths)
}

/// Six capital letters naming the subset, from the glyphs it keeps (ISO 32000-2 §9.9.2).
fn subset_tag(glyphs: &[u16], program: &[u8]) -> String {
    // FNV-1a over the glyph list and the program's length.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in glyphs.iter().flat_map(|g| g.to_be_bytes()).chain(program.len().to_be_bytes()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    (0..6).map(|i| char::from(b'A' + ((hash >> (i * 8)) % 26) as u8)).collect()
}

/// Subset `program` to what `fonts` show and rewrite their maps. `None` leaves everything as it
/// was: a font or program this cannot subset with certainty.
fn subset_program(doc: &mut Document, program: ObjRef, fonts: &[&Written], usage: &Usage) -> Option<()> {
    let descriptors: HashSet<ObjRef> = fonts.iter().map(|f| f.descriptor).collect();
    // Every reference to the program comes from these fonts' descriptors, and no font is drawn
    // from text outside the content.
    if usage.program_refs.get(&program).copied().unwrap_or(0) != descriptors.len() || fonts.iter().any(|f| usage.pinned.contains(&f.top)) {
        return None;
    }
    let mut shown = Vec::with_capacity(fonts.len());
    for font in fonts {
        let codes = read_codes(doc, font)?;
        let used = usage.codes(font.top);
        shown.push(codes.into_iter().filter(|(code, _)| used.contains(code)).collect::<Vec<_>>());
    }
    let glyphs: Vec<u16> = shown.iter().flatten().map(|(_, c)| c.glyph).collect::<BTreeSet<_>>().into_iter().collect();
    let remapper = subsetter::GlyphRemapper::new_from_glyphs_sorted(&glyphs);
    let Object::Stream(full) = doc.get(program).as_ref().clone() else { return None };
    let bytes = full.decoded_within(MAX_PROGRAM_BYTES).ok()?;
    let subset = subsetter::subset(&bytes, 0, &remapper).ok()?;
    let tag = subset_tag(&glyphs, &bytes);
    let cff = fonts[0].cff;
    if fonts.iter().any(|f| f.cff != cff) {
        return None;
    }
    let mut updates: Vec<(ObjRef, Object)> = Vec::new();
    for (font, codes) in fonts.iter().zip(&shown) {
        let mappings: Vec<CidMapping> = codes
            .iter()
            .map(|(code, c)| Some(CidMapping { cid: *code, glyph: remapper.get(c.glyph)?, width: c.width, unicode: &c.unicode }))
            .collect::<Option<_>>()?;
        let mut top = doc.dict(&Object::Ref(font.top))?;
        let mut cid = doc.dict(&Object::Ref(font.cid))?;
        let mut descriptor = doc.dict(&Object::Ref(font.descriptor))?;
        let name = format!("{tag}+{}", String::from_utf8_lossy(top.name(b"BaseFont")?));
        let widths: Vec<Object> = if cff {
            let by_glyph: BTreeMap<u16, f64> = mappings.iter().map(|m| (m.glyph, m.width)).collect();
            by_glyph.into_iter().flat_map(|(g, w)| [Object::Int(i64::from(g)), Object::Array(vec![Object::Real(w)])]).collect()
        } else {
            mappings.iter().flat_map(|m| [Object::Int(i64::from(m.cid)), Object::Array(vec![Object::Real(m.width)])]).collect()
        };
        let glyph_map = if cff {
            build_cid_encoding_cmap(&mappings).into_bytes()
        } else {
            let mut map = vec![0; 2 * (mappings.iter().map(|m| usize::from(m.cid)).max().unwrap_or(0) + 1)];
            for m in &mappings {
                map[2 * usize::from(m.cid)..2 * usize::from(m.cid) + 2].copy_from_slice(&m.glyph.to_be_bytes());
            }
            map
        };
        top.set(b"BaseFont".to_vec(), Object::name(&name));
        cid.set(b"BaseFont".to_vec(), Object::name(&name));
        cid.set(b"W".to_vec(), Object::Array(widths));
        descriptor.set(b"FontName".to_vec(), Object::name(&name));
        updates.push((font.top, Object::Dict(top)));
        updates.push((font.cid, Object::Dict(cid)));
        updates.push((font.descriptor, Object::Dict(descriptor)));
        updates.push((font.to_unicode, Object::Stream(Stream::flate(Dict::new(), build_to_unicode_cmap(&mappings).as_bytes()))));
        updates.push((font.glyph_map, Object::Stream(Stream::flate(Dict::new(), &glyph_map))));
    }
    let mut d = Dict::new();
    d.set(b"Length1".to_vec(), Object::Int(i64::try_from(subset.len()).ok()?));
    if cff {
        d.set(b"Subtype".to_vec(), Object::name("OpenType"));
    }
    updates.push((program, Object::Stream(Stream::flate(d, &subset))));
    for (r, object) in updates {
        doc.set(r, object);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::Metrics;
    use skrifa::{FontRef, MetadataProvider, outline::DrawSettings, prelude::Size, raw::TableProvider};

    const INTER: &[u8] = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");

    /// A document with one page whose resources hold Inter, embedded complete as an edit does
    /// under `PCFull0`, and whose content is `content` with `{}` replaced by the codes of `shown`.
    fn page_with(shown: &str, content: &str) -> (Document, ObjRef, ObjRef) {
        let mut doc = Document::new_empty();
        let mut fonts = Dict::new();
        let name = crate::embedding::embed(&mut doc, &mut fonts, INTER, "Inter").unwrap();
        assert_eq!(name, "PCFull0");
        let top = fonts.get(b"PCFull0").and_then(Object::as_ref).unwrap();
        let codes = Metrics::from_dict(&doc, &doc.dict(&Object::Ref(top)).unwrap()).encode(shown).unwrap();
        let hex: String = codes.iter().map(|b| format!("{b:02X}")).collect();
        let stream = doc.add(Object::Stream(Stream::from_raw(Dict::new(), content.replace("{}", &format!("<{hex}>")).into_bytes())));
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        let mut page = Dict::new();
        page.set(b"Type".to_vec(), Object::name("Page"));
        page.set(b"Contents".to_vec(), Object::Ref(stream));
        page.set(b"Resources".to_vec(), Object::Dict(resources));
        let page = doc.add(Object::Dict(page));
        (doc, top, page)
    }

    fn program(doc: &Document, top: ObjRef) -> Stream {
        let top = doc.dict(&Object::Ref(top)).unwrap();
        let cid = doc.dict(&doc.resolve(top.get(b"DescendantFonts").unwrap()).as_array().unwrap()[0]).unwrap();
        let descriptor = doc.dict(cid.get(b"FontDescriptor").unwrap()).unwrap();
        match doc.resolve(descriptor.get(b"FontFile2").unwrap()).as_ref() {
            Object::Stream(s) => s.clone(),
            _ => panic!("no program"),
        }
    }

    fn is_complete(doc: &Document, top: ObjRef) -> bool {
        program(doc, top).dict.contains(COMPLETE)
    }

    #[test]
    fn a_complete_glyf_program_is_cut_to_the_glyphs_the_content_shows() {
        let (mut doc, top, _) = page_with("Hi", "BT /PCFull0 12 Tf 10 10 Td {} Tj ET");
        assert!(needed(&doc));
        assert_eq!(subset(&mut doc), 1);
        let stream = program(&doc, top);
        assert!(!stream.dict.contains(COMPLETE), "a subset is no longer the complete program");
        let bytes = stream.decoded().unwrap();
        assert_eq!(stream.dict.int(b"Length1"), i64::try_from(bytes.len()).ok());
        assert!(bytes.len() * 20 < INTER.len(), "{} of {} bytes", bytes.len(), INTER.len());
        let face = FontRef::new(&bytes).unwrap();
        // .notdef, H and i, with the components of the composite i.
        assert!(face.maxp().unwrap().num_glyphs() <= 5, "{}", face.maxp().unwrap().num_glyphs());

        let font = doc.dict(&Object::Ref(top)).unwrap();
        let name = String::from_utf8(font.name(b"BaseFont").unwrap().to_vec()).unwrap();
        let (tag, rest) = name.split_once('+').unwrap();
        assert!(tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_uppercase()) && rest == "Inter", "{name}");

        // The codes the content holds still read back and measure as the complete font did.
        let full = INTER;
        let (before, _, _) = page_with("Hi", "");
        let complete = Metrics::from_dict(&before, &before.dict(&Object::Ref(top)).unwrap());
        let codes = complete.encode("Hi").unwrap();
        let metrics = Metrics::from_dict(&doc, &font);
        assert_eq!(metrics.decode(&codes), "Hi");
        for (code, _) in metrics.codes(&codes) {
            assert!((metrics.width(code) - complete.width(code)).abs() < 1e-9);
        }
        assert_eq!(metrics.encode("x"), None, "codes the content doesn't show are gone");

        // Each code's glyph in the subset is the complete program's outline.
        let sfnt = crate::pdf::embedded_sfnt(&doc, &font).unwrap();
        let (sub, whole) = (FontRef::new(&sfnt).unwrap(), FontRef::new(full).unwrap());
        for c in ['H', 'i'] {
            let outline = |f: &FontRef, c| {
                let mut pen = skrifa::outline::pen::SvgPen::default();
                f.outline_glyphs()
                    .get(f.charmap().map(c).unwrap())
                    .unwrap()
                    .draw(DrawSettings::unhinted(Size::unscaled(), skrifa::instance::LocationRef::default()), &mut pen)
                    .unwrap();
                pen.to_string()
            };
            let drawn = outline(&sub, c);
            assert!(!drawn.is_empty(), "{c} has an outline");
            assert_eq!(drawn, outline(&whole, c), "{c}");
        }
        assert!(!needed(&doc) || subset(&mut doc) == 0, "nothing is left to subset");
    }

    #[test]
    fn text_shown_without_a_font_counts_for_every_font_and_q_restores_the_font() {
        // `i` is shown after Q has restored no font (as a form drawn with its caller's font).
        let (mut doc, top, _) = page_with("i", "q BT /PCFull0 12 Tf <0000> Tj ET Q BT {} Tj ET");
        assert_eq!(subset(&mut doc), 1);
        let font = doc.dict(&Object::Ref(top)).unwrap();
        let metrics = Metrics::from_dict(&doc, &font);
        assert!(metrics.encode("i").is_some(), "text with no font selected keeps its glyphs");
    }

    #[test]
    fn fonts_drawn_from_text_outside_the_content_stay_complete() {
        // An AcroForm default resource: appearances are drawn from field values.
        let (mut doc, top, _) = page_with("Hi", "BT /PCFull0 12 Tf {} Tj ET");
        let mut dr_fonts = Dict::new();
        dr_fonts.set(b"PCFull0".to_vec(), Object::Ref(top));
        let mut dr = Dict::new();
        dr.set(b"Font".to_vec(), Object::Dict(dr_fonts));
        let mut acro = Dict::new();
        acro.set(b"DR".to_vec(), Object::Dict(dr));
        let mut catalog = Dict::new();
        catalog.set(b"Type".to_vec(), Object::name("Catalog"));
        catalog.set(b"AcroForm".to_vec(), Object::Dict(acro));
        let root = doc.add(Object::Dict(catalog));
        doc.trailer_mut().set(b"Root".to_vec(), Object::Ref(root));
        assert_eq!(subset(&mut doc), 0);
        assert!(is_complete(&doc, top));

        // An ExtGState's font, selected by `gs`.
        let (mut doc, top, _) = page_with("Hi", "BT /PCFull0 12 Tf {} Tj ET");
        let mut gs = Dict::new();
        gs.set(b"Font".to_vec(), Object::Array(vec![Object::Ref(top), Object::Int(12)]));
        doc.add(Object::Dict(gs));
        assert_eq!(subset(&mut doc), 0);
        assert!(is_complete(&doc, top));
    }

    #[test]
    fn content_that_cannot_be_read_leaves_the_program_complete() {
        let (mut doc, top, page) = page_with("Hi", "BT /PCFull0 12 Tf {} Tj ET");
        let mut broken = Dict::new();
        // A filter nothing decodes: what the stream shows is unknown.
        broken.set(b"Filter".to_vec(), Object::name("NoSuchDecode"));
        let stream = doc.add(Object::Stream(Stream::from_raw(broken, b"BT (x) Tj ET".to_vec())));
        doc.update_dict(page, |d| d.set(b"Contents".to_vec(), Object::Array(vec![Object::Ref(stream)]))).unwrap();
        assert_eq!(subset(&mut doc), 0);
        assert!(is_complete(&doc, top));
    }

    #[test]
    fn a_program_another_font_also_uses_stays_complete() {
        let (mut doc, top, _) = page_with("Hi", "BT /PCFull0 12 Tf {} Tj ET");
        let program = program(&doc, top);
        let reference = doc.scan_objects().find_map(|(r, o)| matches!(o.as_ref(), Object::Stream(s) if *s == program).then_some(r)).unwrap();
        let mut descriptor = Dict::new();
        descriptor.set(b"FontFile2".to_vec(), Object::Ref(reference));
        doc.add(Object::Dict(descriptor));
        assert_eq!(subset(&mut doc), 0);
        assert!(is_complete(&doc, top));
    }

    #[test]
    fn source_programs_are_not_touched() {
        let (doc, _, _) = page_with("Hi", "BT /PCFull0 12 Tf {} Tj ET");
        let saved = pdfcraft_cos::write_full(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let mut reopened = Document::open(std::sync::Arc::new(saved)).unwrap();
        assert!(!needed(&reopened), "only programs embedded since the file was opened");
        assert_eq!(subset(&mut reopened), 0);
        assert!(!reopened.is_modified());
    }

    #[test]
    fn widths_read_both_w_forms() {
        let doc = Document::new_empty();
        let w = Object::Array(vec![
            Object::Int(1),
            Object::Array(vec![Object::Real(500.0), Object::Int(600)]),
            Object::Int(10),
            Object::Int(12),
            Object::Real(250.0),
        ]);
        let widths = read_widths(&doc, &w).unwrap();
        assert_eq!(widths.into_iter().collect::<Vec<_>>(), [(1, 500.0), (2, 600.0), (10, 250.0), (11, 250.0), (12, 250.0)]);
        assert!(read_widths(&doc, &Object::Array(vec![Object::Int(1)])).is_none());
    }
}
