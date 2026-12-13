//! The fonts an episode's subtitles ask for, found on this computer so they
//! can be embedded in the finished file.
//!
//! Crunchyroll's subtitles are styled: each style names a font, and signs
//! and songs often switch to others mid-line. A player that does not have a
//! named font substitutes one of its own, and text sized and placed for the
//! original comes out the wrong width. A Matroska file can carry the fonts
//! with it, and players use those before anything else.
//!
//! The fonts themselves are ordinary ones (Trebuchet MS, Arial, Times New
//! Roman and the like), so they are taken from the system's own font folders.
//! A font this computer does not have is reported, not replaced with a
//! lookalike: embedding a different font under the same name would only hide
//! the problem.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// A font file larger than this is left out. The ordinary fonts are well
/// under a megabyte each; the exceptions are pan-Unicode collections of tens
/// of megabytes, which would be added to every episode.
pub const MAX_FONT_BYTES: u64 = 16 * 1024 * 1024;

/// Every font family the script names, in the order first seen.
///
/// Fonts are named in two places: the `Fontname` column of each style, and
/// `\fn` overrides inside a line's `{...}` blocks. A leading `@` asks for the
/// vertical form of the same font and is dropped.
pub fn fonts_named(script: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |raw: &str| {
        let name = raw.trim().trim_start_matches('@').trim();
        if !name.is_empty() && !out.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            out.push(name.to_string());
        }
    };

    let mut in_styles = false;
    let mut font_column = 1; // where the column sits when no Format line says
    for line in script.lines() {
        let line = line.trim_start_matches('\u{feff}').trim();
        if line.starts_with('[') {
            in_styles = line.to_ascii_lowercase().contains("styles");
            continue;
        }
        if in_styles {
            if let Some(rest) = line.strip_prefix("Format:") {
                if let Some(i) = rest.split(',').position(|c| c.trim().eq_ignore_ascii_case("Fontname")) {
                    font_column = i;
                }
            } else if let Some(rest) = line.strip_prefix("Style:") {
                if let Some(name) = rest.split(',').nth(font_column) {
                    add(name);
                }
            }
        } else if line.starts_with("Dialogue:") {
            for name in overrides(line) {
                add(name);
            }
        }
    }
    out
}

/// The font names given by `\fn` inside the `{...}` blocks of one line.
fn overrides(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(open) = rest.find('{') {
        let Some(len) = rest[open..].find('}') else { break };
        let block = &rest[open + 1..open + len];
        let mut tags = block;
        while let Some(at) = tags.find("\\fn") {
            let after = &tags[at + 3..];
            let end = after.find('\\').unwrap_or(after.len());
            // a bare \fn switches back to the style's own font
            if !after[..end].trim().is_empty() {
                out.push(&after[..end]);
            }
            tags = &after[end..];
        }
        rest = &rest[open + len + 1..];
    }
    out
}

/// One face of an installed font.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Face {
    pub families: Vec<String>,
    pub path: PathBuf,
    /// 400 is regular, 700 bold.
    pub weight: u16,
    pub italic: bool,
    /// 5 is normal width; lower is condensed, higher expanded.
    pub width: u16,
}

/// The fonts available to embed.
#[derive(Debug, Default)]
pub struct Library {
    faces: Vec<Face>,
}

impl Library {
    pub fn from_faces(faces: Vec<Face>) -> Self {
        Library { faces }
    }

    /// The fonts installed on this computer. Read once: scanning the font
    /// folders takes a moment, and they do not change during a run.
    pub fn system() -> &'static Library {
        static SYSTEM: OnceLock<Library> = OnceLock::new();
        SYSTEM.get_or_init(|| {
            let mut db = fontdb::Database::new();
            db.load_system_fonts();
            let faces = db
                .faces()
                .filter_map(|f| {
                    let path = match &f.source {
                        fontdb::Source::File(p) => p.clone(),
                        fontdb::Source::SharedFile(p, _) => p.clone(),
                        fontdb::Source::Binary(_) => return None,
                    };
                    Some(Face {
                        families: f.families.iter().map(|(name, _)| name.clone()).collect(),
                        path,
                        weight: f.weight.0,
                        italic: !matches!(f.style, fontdb::Style::Normal),
                        width: f.stretch.to_number(),
                    })
                })
                .collect();
            Library { faces }
        })
    }

    /// The files to embed for a font name: its regular, bold, italic and
    /// bold-italic faces, as many of those as are installed. Empty when the
    /// font is not installed.
    ///
    /// All four go in because a script switches weight and slant mid-line
    /// (`\b1`, `\i1`) without naming the font again, and a player given only
    /// the regular face has to fake the others.
    pub fn files_for(&self, name: &str) -> Vec<PathBuf> {
        let mut family = self.family(name);
        if family.is_empty() {
            // some scripts name a single face, "Arial Bold", not the family
            if let Some(base) = without_style_words(name) {
                family = self.family(base);
            }
        }

        // Width first: a family's condensed faces carry the same name and
        // weight as its ordinary ones, and are not what a script means.
        let pick = |italic: bool, bold: bool| {
            let target: i32 = if bold { 700 } else { 400 };
            family
                .iter()
                .copied()
                .filter(|f| f.italic == italic && (!bold || f.weight >= 600))
                .min_by_key(|f| ((f.width as i32 - 5).abs(), (f.weight as i32 - target).abs()))
        };

        let mut out: Vec<PathBuf> = Vec::new();
        for (italic, bold) in [(false, false), (false, true), (true, false), (true, true)] {
            if let Some(face) = pick(italic, bold) {
                if !out.contains(&face.path) {
                    out.push(face.path.clone());
                }
            }
        }
        out
    }

    fn family(&self, name: &str) -> Vec<&Face> {
        let wanted = name.trim().to_lowercase();
        self.faces
            .iter()
            .filter(|f| f.families.iter().any(|n| n.to_lowercase() == wanted))
            .collect()
    }
}

/// "Arial Bold Italic" without its trailing style words, if it has any.
fn without_style_words(name: &str) -> Option<&str> {
    let mut base = name.trim();
    let mut stripped = false;
    loop {
        let lower = base.to_ascii_lowercase();
        let Some(word) = ["bold", "italic", "oblique", "regular"]
            .iter()
            .find(|w| lower.ends_with(&format!(" {w}")))
        else {
            break;
        };
        base = base[..base.len() - word.len()].trim_end();
        stripped = true;
    }
    (stripped && !base.is_empty()).then_some(base)
}

/// What became of the fonts a set of subtitles asked for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Resolved {
    /// The files to embed, each once.
    pub files: Vec<PathBuf>,
    /// The names that were found.
    pub found: Vec<String>,
    /// The names this computer has no font for, or only an oversized one.
    pub missing: Vec<String>,
}

/// Find a file for every named font. `usable` decides whether a file may be
/// embedded; the real one is [`fits`].
pub fn resolve(names: &[String], library: &Library, usable: impl Fn(&Path) -> bool) -> Resolved {
    let mut r = Resolved::default();
    for name in names {
        let files: Vec<PathBuf> = library.files_for(name).into_iter().filter(|p| usable(p)).collect();
        if files.is_empty() {
            r.missing.push(name.clone());
            continue;
        }
        r.found.push(name.clone());
        for f in files {
            // two folders can hold a file of the same name; a container
            // lists attachments by name, so only the first is kept
            let same_name = |p: &PathBuf| {
                p.file_name().map(|n| n.to_ascii_lowercase()) == f.file_name().map(|n| n.to_ascii_lowercase())
            };
            if !r.files.iter().any(same_name) {
                r.files.push(f);
            }
        }
    }
    r
}

/// Whether a font file is one a container can carry and small enough to.
pub fn fits(path: &Path) -> bool {
    mime_type(path).is_some()
        && std::fs::metadata(path).map(|m| m.len() > 0 && m.len() <= MAX_FONT_BYTES).unwrap_or(false)
}

/// The attachment type players look for, by file extension. These are the
/// long-standing names; newer ones such as `font/ttf` are not recognised by
/// older players.
pub fn mime_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "ttf" | "ttc" => Some("application/x-truetype-font"),
        "otf" | "otc" => Some("application/vnd.ms-opentype"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Cut down from a real script: the styles, and lines that switch font.
    const SCRIPT: &str = "\u{feff}[Script Info]\n\
        Title: English (US)\n\
        \n\
        [V4+ Styles]\n\
        Format: Name, Fontname, Fontsize, PrimaryColour, Bold, Italic\n\
        Style: Main,Trebuchet MS,24,&H00FFFFFF,0,0\n\
        Style: Italics,Trebuchet MS,24,&H00FFFFFF,0,-1\n\
        Style: Sign_Basic,Arial,20,&H00FFFFFF,-1,0\n\
        Style: Vertical,@Times New Roman,20,&H00FFFFFF,-1,0\n\
        \n\
        [Events]\n\
        Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Dialogue: 0,0:00:01.00,0:00:02.00,Main,,0,0,0,,Plain line, with a comma\n\
        Dialogue: 0,0:00:03.00,0:00:04.00,Sign_Basic,,0,0,0,,{\\an8\\fnImpact\\fs30}SHOP{\\fn}back\n\
        Dialogue: 0,0:00:05.00,0:00:06.00,Sign_Basic,,0,0,0,,{\\pos(1,2)}a {\\b1\\fnComic Sans MS}b{\\fnarial}c\n";

    fn face(family: &str, file: &str, weight: u16, italic: bool) -> Face {
        Face { families: vec![family.to_string()], path: PathBuf::from(file), weight, italic, width: 5 }
    }

    fn library() -> Library {
        Library::from_faces(vec![
            face("Arial", "fonts/arial.ttf", 400, false),
            face("Arial", "fonts/arialbd.ttf", 700, false),
            face("Arial", "fonts/ariali.ttf", 400, true),
            face("Arial", "fonts/arialbi.ttf", 700, true),
            face("Arial Black", "fonts/ariblk.ttf", 900, false),
            face("Impact", "fonts/impact.ttf", 400, false),
            face("Many Weights", "fonts/mw-thin.ttf", 100, false),
            face("Many Weights", "fonts/mw-light.ttf", 300, false),
            face("Many Weights", "fonts/mw-regular.ttf", 400, false),
            face("Many Weights", "fonts/mw-semibold.ttf", 600, false),
            face("Many Weights", "fonts/mw-bold.ttf", 700, false),
            face("Many Weights", "fonts/mw-black.ttf", 900, false),
        ])
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn fonts_are_read_from_the_styles_and_from_overrides_in_the_lines() {
        assert_eq!(
            fonts_named(SCRIPT),
            ["Trebuchet MS", "Arial", "Times New Roman", "Impact", "Comic Sans MS"]
        );
    }

    #[test]
    fn the_font_column_is_found_from_the_format_line() {
        let script = "[V4+ Styles]\nFormat: Name, Fontsize, Fontname\nStyle: Main,24,Georgia\n";
        assert_eq!(fonts_named(script), ["Georgia"]);
        // and with no Format line at all, the usual position is assumed
        assert_eq!(fonts_named("[V4+ Styles]\nStyle: Main,Verdana,24\n"), ["Verdana"]);
    }

    #[test]
    fn text_that_only_looks_like_a_style_or_an_override_is_ignored() {
        let script = "[Events]\n\
            Dialogue: 0,0:00:01.00,0:00:02.00,Main,,0,0,0,,Style: nothing, here\n\
            Dialogue: 0,0:00:01.00,0:00:02.00,Main,,0,0,0,,a \\fnNotATag outside braces {unclosed \\fnAlsoNot\n\
            Comment: 0,0:00:01.00,0:00:02.00,Main,,0,0,0,,{\\fnCommentedOut}x\n";
        assert!(fonts_named(script).is_empty());
    }

    #[test]
    fn a_family_brings_its_four_faces() {
        assert_eq!(
            names(&library().files_for("arial")),
            ["arial.ttf", "arialbd.ttf", "ariali.ttf", "arialbi.ttf"]
        );
    }

    #[test]
    fn a_family_with_one_face_brings_just_that_and_does_not_borrow_from_a_neighbour() {
        assert_eq!(names(&library().files_for("Impact")), ["impact.ttf"]);
        assert_eq!(names(&library().files_for("Arial Black")), ["ariblk.ttf"]);
    }

    #[test]
    fn a_family_with_many_weights_brings_the_regular_and_the_bold_only() {
        assert_eq!(names(&library().files_for("Many Weights")), ["mw-regular.ttf", "mw-bold.ttf"]);
    }

    #[test]
    fn the_ordinary_width_is_preferred_over_condensed_faces_of_the_same_name() {
        // as DejaVu Sans is installed on Linux: the condensed faces share
        // the family name and happen to be listed first
        let narrow = |file: &str, weight, italic| Face { width: 3, ..face("DejaVu Sans", file, weight, italic) };
        let lib = Library::from_faces(vec![
            narrow("fonts/DejaVuSansCondensed.ttf", 400, false),
            narrow("fonts/DejaVuSansCondensed-Bold.ttf", 700, false),
            narrow("fonts/DejaVuSansCondensed-Oblique.ttf", 400, true),
            face("DejaVu Sans", "fonts/DejaVuSans-ExtraLight.ttf", 200, false),
            face("DejaVu Sans", "fonts/DejaVuSans.ttf", 400, false),
            face("DejaVu Sans", "fonts/DejaVuSans-Bold.ttf", 700, false),
            face("DejaVu Sans", "fonts/DejaVuSans-Oblique.ttf", 400, true),
        ]);
        assert_eq!(
            names(&lib.files_for("DejaVu Sans")),
            ["DejaVuSans.ttf", "DejaVuSans-Bold.ttf", "DejaVuSans-Oblique.ttf"]
        );
        // a family that only exists condensed still gets its faces
        let only = Library::from_faces(vec![narrow("fonts/n.ttf", 400, false)]);
        assert_eq!(names(&only.files_for("DejaVu Sans")), ["n.ttf"]);
    }

    #[test]
    fn a_name_that_spells_out_one_face_still_finds_the_family() {
        assert_eq!(library().files_for("Arial Bold Italic").len(), 4);
        // but a real family that happens to end in a style word wins as itself
        let lib = Library::from_faces(vec![face("Odd Bold", "fonts/odd.ttf", 700, false)]);
        assert_eq!(names(&lib.files_for("Odd Bold")), ["odd.ttf"]);
    }

    #[test]
    fn a_font_that_is_not_installed_is_reported_and_nothing_stands_in_for_it() {
        let wanted = fonts_named(SCRIPT);
        let r = resolve(&wanted, &library(), |_| true);
        assert_eq!(r.found, ["Arial", "Impact"]);
        assert_eq!(r.missing, ["Trebuchet MS", "Times New Roman", "Comic Sans MS"]);
        assert_eq!(
            names(&r.files),
            ["arial.ttf", "arialbd.ttf", "ariali.ttf", "arialbi.ttf", "impact.ttf"]
        );
    }

    #[test]
    fn a_font_whose_only_file_cannot_be_used_counts_as_missing() {
        let r = resolve(&["Impact".to_string()], &library(), |_| false);
        assert!(r.files.is_empty());
        assert_eq!(r.missing, ["Impact"]);
    }

    #[test]
    fn the_same_file_is_embedded_once_however_many_names_lead_to_it() {
        let wanted = ["Arial".to_string(), "Arial Bold".to_string()];
        let r = resolve(&wanted, &library(), |_| true);
        assert_eq!(r.files.len(), 4);
        assert_eq!(r.found.len(), 2);
    }

    #[test]
    fn only_font_files_are_given_a_type() {
        assert_eq!(mime_type(Path::new("a/Trebuc.TTF")), Some("application/x-truetype-font"));
        assert_eq!(mime_type(Path::new("a/msgothic.ttc")), Some("application/x-truetype-font"));
        assert_eq!(mime_type(Path::new("a/Some.otf")), Some("application/vnd.ms-opentype"));
        assert_eq!(mime_type(Path::new("a/old.fon")), None);
        assert_eq!(mime_type(Path::new("a/noextension")), None);
    }
}
