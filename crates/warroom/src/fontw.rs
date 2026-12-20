//! Text widths from the bundled font's own advances (IBM Plex Sans Hebrew, the three weights the UI uses).
//!
//! Slint cannot report a text's width before it lays out, but the card's place list and the row's matched names must
//! know where a line ends to place the "+N" tail. Summing the font's horizontal advances (`hmtx`) is exact for Hebrew
//! and for unkerned Latin, and an upper bound for kerned Latin (kerning only ever tightens a pair here), so a fit
//! decision made on it is never too generous. The faces are parsed once and kept.
use std::sync::OnceLock;
use ttf_parser::Face;

const REGULAR: &[u8] = include_bytes!("../ui/fonts/IBMPlexSansHebrew-Regular.ttf");
const MEDIUM: &[u8] = include_bytes!("../ui/fonts/IBMPlexSansHebrew-Medium.ttf");
const SEMIBOLD: &[u8] = include_bytes!("../ui/fonts/IBMPlexSansHebrew-SemiBold.ttf");

fn faces() -> &'static [Option<Face<'static>>; 3] {
    static FACES: OnceLock<[Option<Face<'static>>; 3]> = OnceLock::new();
    FACES.get_or_init(|| [Face::parse(REGULAR, 0).ok(), Face::parse(MEDIUM, 0).ok(), Face::parse(SEMIBOLD, 0).ok()])
}

/// Zero-width controls: bidi isolates and marks (the "+N" is wrapped in them).
fn invisible(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200d}')
}

/// Width in px of `s` at `size` in the face closest to `weight` (400 regular, 500 medium, 600 and up semibold).
pub fn width(s: &str, size: f32, weight: u16) -> f32 {
    let face = match faces()[if weight >= 600 { 2 } else if weight >= 500 { 1 } else { 0 }].as_ref() {
        Some(f) => f,
        None => return s.chars().count() as f32 * size * 0.6, // font failed to parse: never happens with the bundled files
    };
    let upem = f32::from(face.units_per_em().max(1));
    let units: f32 = s
        .chars()
        .filter(|c| !invisible(*c))
        .map(|c| {
            let g = face.glyph_index(c).unwrap_or(ttf_parser::GlyphId(0));
            f32::from(face.glyph_hor_advance(g).unwrap_or(0))
        })
        .sum();
    units / upem * size
}
