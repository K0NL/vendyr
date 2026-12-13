//! What a finished file is called and which folder it lands in.
//!
//! Both services go through here, so one template names every file and the
//! window can tell which episodes are already on disk by building the same
//! name the pipeline would.

use std::path::PathBuf;

use crate::mux::sanitize_filename;

/// The template used when none is set, or when the one set has no tokens.
pub const DEFAULT_TEMPLATE: &str = "{series} - S{season}E{episode} - {title}";

/// (what the dropdown shows, the template) for the ready-made choices.
pub const PRESETS: [(&str, &str); 3] = [
    ("Series - S01E01 - Title", "{series} - S{season}E{episode} - {title}"),
    ("S01E01 - Title", "S{season}E{episode} - {title}"),
    ("Series - E01 - Title", "{series} - E{episode} - {title}"),
];

/// (what the dropdown shows, the stored value) for the folder choices.
pub const FOLDERS: [(&str, &str); 3] = [
    ("No subfolders", "none"),
    ("One folder per series", "series"),
    ("Series, then season", "season"),
];

/// The facts a name is built from. A blank series or title is simply left out.
#[derive(Debug, Clone, Copy)]
pub struct Episode<'a> {
    pub series: &'a str,
    pub season: i64,
    pub episode: i64,
    pub title: &'a str,
}

/// A value made safe to sit inside a file or folder name. Windows also
/// refuses a name that ends in a dot or a space.
fn clean(value: &str) -> String {
    sanitize_filename(value.trim()).trim_end_matches(['.', ' ']).trim().to_string()
}

/// The file name without its extension, from a template with the tokens
/// `{series}`, `{season}`, `{episode}` and `{title}`.
///
/// The pieces of a template are joined with " - ". When a value is blank its
/// piece is dropped along with the joiner, so a download with no known series
/// is named "S01E01 - Title" instead of " - S01E01 - Title".
pub fn stem(template: &str, e: &Episode) -> String {
    let template = if template.contains('{') { template.trim() } else { DEFAULT_TEMPLATE };
    let filled = template
        .replace("{series}", &clean(e.series))
        .replace("{season}", &format!("{:02}", e.season.max(0)))
        .replace("{episode}", &format!("{:02}", e.episode.max(0)))
        .replace("{title}", &clean(e.title));
    let pieces: Vec<&str> = filled.split(" - ").map(str::trim).filter(|p| !p.is_empty()).collect();
    let joined = pieces.join(" - ");
    let joined = clean(&joined);
    if joined.is_empty() {
        format!("S{:02}E{:02}", e.season.max(0), e.episode.max(0))
    } else {
        joined
    }
}

/// The subfolder of the output folder a file belongs in: none, the series,
/// or the series and then "Season 01". Empty when the series is not known.
pub fn folder(choice: &str, e: &Episode) -> PathBuf {
    let series = clean(e.series);
    let mut path = PathBuf::new();
    if series.is_empty() {
        return path;
    }
    match choice.trim() {
        "series" => path.push(series),
        "season" => {
            path.push(series);
            path.push(format!("Season {:02}", e.season.max(0)));
        }
        _ => {}
    }
    path
}

/// HIDIVE titles its episodes "E3 - After the Curtain Falls". This takes the
/// number off the front, giving the number and the title on its own.
pub fn split_numbered_title(title: &str) -> (Option<i64>, &str) {
    let t = title.trim();
    let Some(rest) = t.strip_prefix(['E', 'e']) else { return (None, t) };
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return (None, t);
    }
    let Ok(number) = rest[..digits].parse::<i64>() else { return (None, t) };
    let after = rest[digits..].trim_start();
    match after.strip_prefix('-').or_else(|| after.strip_prefix(':')) {
        Some(name) if !name.trim().is_empty() => (Some(number), name.trim()),
        _ if after.is_empty() => (Some(number), ""),
        _ => (None, t),
    }
}

/// Index of a template among the presets, or None for one typed by hand.
pub fn preset_index(template: &str) -> Option<usize> {
    PRESETS.iter().position(|(_, t)| *t == template.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep<'a>(series: &'a str, season: i64, episode: i64, title: &'a str) -> Episode<'a> {
        Episode { series, season, episode, title }
    }

    #[test]
    fn the_default_names_series_season_episode_and_title() {
        let e = ep("Nia Liston: The Merciless Maiden", 1, 3, "After the Curtain Falls");
        assert_eq!(stem(DEFAULT_TEMPLATE, &e), "Nia Liston_ The Merciless Maiden - S01E03 - After the Curtain Falls");
    }

    #[test]
    fn a_blank_value_takes_its_joiner_with_it() {
        assert_eq!(stem(DEFAULT_TEMPLATE, &ep("", 1, 1, "Rising")), "S01E01 - Rising");
        assert_eq!(stem(DEFAULT_TEMPLATE, &ep("Show", 2, 10, "")), "Show - S02E10");
        assert_eq!(stem(DEFAULT_TEMPLATE, &ep("", 1, 4, "")), "S01E04");
    }

    #[test]
    fn a_title_that_contains_the_joiner_is_left_whole() {
        assert_eq!(stem(PRESETS[1].1, &ep("x", 1, 2, "Part 1 - The Start")), "S01E02 - Part 1 - The Start");
    }

    #[test]
    fn every_preset_gives_the_name_its_label_promises() {
        let e = ep("Series", 1, 1, "Title");
        for (label, template) in PRESETS {
            assert_eq!(stem(template, &e), label);
        }
    }

    #[test]
    fn a_template_with_no_tokens_falls_back_to_the_default() {
        let e = ep("Show", 1, 1, "Pilot");
        assert_eq!(stem("", &e), "Show - S01E01 - Pilot");
        assert_eq!(stem("my files", &e), "Show - S01E01 - Pilot");
    }

    #[test]
    fn names_never_end_in_a_dot_or_carry_characters_windows_refuses() {
        let e = ep("What?", 1, 1, "Who are you...");
        let name = stem(DEFAULT_TEMPLATE, &e);
        assert_eq!(name, "What_ - S01E01 - Who are you");
        assert!(!name.contains(['?', ':', '"', '<', '>', '|', '*', '/', '\\']));
    }

    #[test]
    fn folders_follow_the_choice_and_need_a_series() {
        let e = ep("Frieren: Beyond Journey's End", 2, 1, "x");
        assert_eq!(folder("none", &e), PathBuf::new());
        assert_eq!(folder("series", &e), PathBuf::from("Frieren_ Beyond Journey's End"));
        assert_eq!(folder("season", &e), PathBuf::from("Frieren_ Beyond Journey's End").join("Season 02"));
        assert_eq!(folder("season", &ep("", 2, 1, "x")), PathBuf::new());
        assert_eq!(folder("something else", &e), PathBuf::new());
    }

    #[test]
    fn a_hidive_title_gives_up_its_number() {
        assert_eq!(split_numbered_title("E3 - After the Curtain Falls"), (Some(3), "After the Curtain Falls"));
        assert_eq!(split_numbered_title("E12 - Coming 12/22/26 12:55 UTC"), (Some(12), "Coming 12/22/26 12:55 UTC"));
        assert_eq!(split_numbered_title("e7: Like a Fairy Tale"), (Some(7), "Like a Fairy Tale"));
        assert_eq!(split_numbered_title("E5"), (Some(5), ""));
    }

    #[test]
    fn a_title_that_only_looks_numbered_is_left_alone() {
        assert_eq!(split_numbered_title("Episode One"), (None, "Episode One"));
        assert_eq!(split_numbered_title("E.T. Comes Home"), (None, "E.T. Comes Home"));
        assert_eq!(split_numbered_title("E3 Expo Special"), (None, "E3 Expo Special"));
        assert_eq!(split_numbered_title("  The Journey's End "), (None, "The Journey's End"));
    }

    #[test]
    fn presets_are_recognised_and_a_typed_template_is_not() {
        assert_eq!(preset_index(DEFAULT_TEMPLATE), Some(0));
        assert_eq!(preset_index("S{season}E{episode} - {title}"), Some(1));
        assert_eq!(preset_index("{title} ({series})"), None);
    }
}
