//! Site descriptions: a search plugin without code. A small .toml file says
//! where a site's search is and where, in its answer, each result's name,
//! link, size, seeders and date are. VRV does the rest here, in Rust: the
//! request, reading the JSON or the web page, sizes, dates, magnet links.
//!
//! A site whose search answers in JSON:
//!
//! ```toml
//! name = "Demo"                           # shown in VRV (else the file's name)
//! url = "https://demo.example/api/search?q={query}"
//! results = "data.results"                # where the list of results is
//! failed = "error"                        # optional: true when the search failed...
//! message = "message"                     # ...and the site's reason
//!
//! [result]                                # the fields of one result
//! name = ["title", "auto_title"]          # several: the first that has text
//! link = "magnet"                         # a magnet link or a .torrent address
//! infohash = "infohash"                   # without a link, a magnet is made from it
//! size = "filesize"                       # bytes, or text like "1.4 GiB"
//! seeds = "seeders"
//! leech = "leechers"
//! date = "uploaded_at"                    # Unix time, in seconds or milliseconds
//! page = "https://demo.example/t/{id}"    # text with {fields} of the result in it
//! ```
//!
//! A field is a path into the result ("uploader.name", "files.0.size").
//!
//! A site whose search answers with a web page:
//!
//! ```toml
//! name = "Demo"
//! url = "https://demo.example/?c={category}&q={query}&p={page}"
//! pages = 2                               # with {page}: how many pages to ask for
//! per_page = 75                           # a page with fewer results is the last
//! rows = "table.results tbody tr"         # CSS selector: one element per result
//!
//! [categories]                            # what {category} becomes
//! all = "0"
//! anime = "1"
//!
//! [result]                                # CSS selectors inside a row
//! name = "td:nth-child(2) a @title"       # "@title": that attribute, else the text
//! link = ["a[href^='magnet:'] @href", "a[href$='.torrent'] @href"]
//! size = "td:nth-child(4)"
//! date = "td:nth-child(5) @data-timestamp"
//! seeds = "td:nth-child(6)"
//! leech = "td:nth-child(7)"
//! page = "td:nth-child(2) a @href"        # links are made whole from the site's address
//! ```
//!
//! In `url`, {query} is the search text (URL-encoded), {category} the value
//! of the chosen category and {page} the page number, from 1. Every request
//! goes through VRV's fetch, over the torrents' network.
//!
//! A value inside a longer text: a field can be `{ from = <path or
//! selector>, find = <pattern> }`; the pattern's first ( ) group is the
//! value ("👤 1630 💾 28.65 GB" with find = "👤 (\\d+)" gives 1630).
//!
//! A site that finds torrents by IMDb id (tt0903747) instead of by text:
//!
//! ```toml
//! url = "https://demo.example/stream/movie/{imdb}.json"            # a film
//! episode_url = "https://demo.example/stream/series/{imdb}:{season}:{episode}.json"
//! results = "streams"
//! trackers = "sources"                    # optional: a list of trackers for the magnet
//!
//! [lookup]                                # how a title becomes an IMDb id
//! url = "https://catalog.example/{kind}/search={query}.json"   # {kind}: movie or series
//! results = "metas"
//! id = ["imdb_id", "id"]
//! name = "name"
//! ```
//!
//! The search text may name the id itself ("tt0903747 S01E01"). Otherwise
//! VRV looks the title up: "Breaking Bad S01E01", "Show 2x05" and "Show
//! Season 2 05" are episodes, "Show 05" is episode 5 of season 1 unless a
//! film is called exactly that ("Toy Story 3"), and a title alone is a film.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use serde::de::Error as _;
use serde_json::Value;

use crate::{Fetch, Hit, MAX_FETCHES, Plugin, Raw, encode, hit};

/// One path or several to try in order.
fn many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

/// Where one field is: a path or selector, and maybe a pattern that takes
/// the value out of the text found there.
#[derive(Debug, Clone)]
struct Expr {
    at: String,
    find: Option<Regex>,
}

impl Expr {
    /// The value in `text`: all of it, or the pattern's first group.
    fn take(&self, text: String) -> String {
        let Some(re) = &self.find else { return text };
        re.captures(&text).and_then(|c| c.get(1).or_else(|| c.get(0))).map(|m| m.as_str().trim().to_string()).unwrap_or_default()
    }
}

/// One expression or several: "path", or { from = "path", find = "pattern" }.
fn exprs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Expr>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Found {
        from: String,
        find: String,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum One {
        Plain(String),
        Found(Found),
    }
    // A list first: serde would also fill `Found` from a list of two.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<One>),
        One(One),
    }
    let list = match OneOrMany::deserialize(d)? {
        OneOrMany::One(o) => vec![o],
        OneOrMany::Many(v) => v,
    };
    list.into_iter()
        .map(|o| match o {
            One::Plain(at) => Ok(Expr { at, find: None }),
            One::Found(f) => match Regex::new(&f.find) {
                Ok(re) => Ok(Expr { at: f.from, find: Some(re) }),
                Err(e) => Err(D::Error::custom(format!("“{}” isn’t a pattern VRV can use ({e})", f.find))),
            },
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    name: Option<String>,
    url: String,
    /// A site that finds by IMDb id: the address for one episode of a show.
    episode_url: Option<String>,
    /// How a title becomes an IMDb id.
    lookup: Option<Lookup>,
    /// JSON: where a result's list of trackers is ("tracker:udp://..." or
    /// addresses), added to a magnet VRV makes from an info hash.
    #[serde(default, deserialize_with = "many")]
    trackers: Vec<String>,
    pages: Option<u32>,
    per_page: Option<usize>,
    #[serde(default)]
    categories: BTreeMap<String, String>,
    /// JSON: where the list of results is.
    #[serde(default, deserialize_with = "many")]
    results: Vec<String>,
    failed: Option<String>,
    message: Option<String>,
    /// A web page: the selector of one result.
    rows: Option<String>,
    result: Fields,
}

/// A catalog search that turns a title into an IMDb id (JSON).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    /// With {query} and {kind} ("movie" or "series").
    url: String,
    #[serde(deserialize_with = "many")]
    results: Vec<String>,
    #[serde(deserialize_with = "many")]
    id: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    name: Vec<String>,
}

/// Where each field of a result is: paths (JSON) or selectors (a web page).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    #[serde(deserialize_with = "exprs")]
    name: Vec<Expr>,
    #[serde(default, deserialize_with = "exprs")]
    link: Vec<Expr>,
    #[serde(default, deserialize_with = "exprs")]
    infohash: Vec<Expr>,
    #[serde(default, deserialize_with = "exprs")]
    size: Vec<Expr>,
    #[serde(default, deserialize_with = "exprs")]
    seeds: Vec<Expr>,
    #[serde(default, deserialize_with = "exprs")]
    leech: Vec<Expr>,
    #[serde(default, deserialize_with = "exprs")]
    date: Vec<Expr>,
    #[serde(default, deserialize_with = "exprs")]
    page: Vec<Expr>,
}

impl Fields {
    fn all(&self) -> [&Vec<Expr>; 8] {
        [&self.name, &self.link, &self.infohash, &self.size, &self.seeds, &self.leech, &self.date, &self.page]
    }
}

/// "td a @href": the element a selector finds in a row (none: the row
/// itself), its attribute to take (none: its text), and a pattern.
struct Pick {
    selector: Option<Selector>,
    attr: Option<String>,
    expr: Expr,
}

fn pick(e: &Expr) -> Result<Pick> {
    let expr = e.at.as_str();
    // CSS has no "@" of its own outside quotes, where no space comes before it.
    let (css, attr) = match expr.rsplit_once('@') {
        Some((css, attr)) if css.is_empty() || css.ends_with(char::is_whitespace) => (css.trim(), Some(attr.trim().to_string())),
        _ => (expr.trim(), None),
    };
    if attr.as_deref() == Some("") {
        bail!("“{expr}” names no attribute after the @");
    }
    let selector = match css {
        "" => None,
        css => Some(Selector::parse(css).map_err(|e| anyhow!("“{css}” isn’t a CSS selector ({e})"))?),
    };
    Ok(Pick { selector, attr, expr: e.clone() })
}

fn picks(exprs: &[Expr]) -> Result<Vec<Pick>> {
    exprs.iter().map(pick).collect()
}

/// The {names} an address uses, checked against the ones it may.
fn places(what: &str, url: &str, allowed: &[&str]) -> Result<Vec<String>> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("`{what}` has to start with https:// or http://");
    }
    let mut found = Vec::new();
    let mut rest = url;
    while let Some(a) = rest.find('{') {
        let end = rest[a..].find('}').map(|n| a + n).ok_or_else(|| anyhow!("`{what}` has a {{ without its }}"))?;
        let name = &rest[a + 1..end];
        if !allowed.contains(&name) {
            let list = allowed.iter().map(|n| format!("{{{n}}}")).collect::<Vec<_>>().join(", ");
            bail!("`{what}` has {{{name}}}: it takes {list}");
        }
        found.push(name.to_string());
        rest = &rest[end + 1..];
    }
    Ok(found)
}

/// Reads a description and checks it, so a mistake is said when VRV lists
/// the plugins, not at the first search.
fn load(path: &Path) -> Result<Site> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let site: Site = toml::from_str(&text).map_err(|e| {
        let line = e.span().map(|s| text.get(..s.start).unwrap_or(&text).matches('\n').count() + 1);
        match line {
            Some(n) => anyhow!("line {n}: {}", e.message()),
            None => anyhow!("{}", e.message()),
        }
    })?;
    let found = places("url", &site.url, &["query", "category", "page", "imdb"])?;
    let by_id = found.iter().any(|n| n == "imdb");
    if !found.iter().any(|n| n == "query") && !by_id {
        bail!("`url` needs {{query}} where the search text goes (or {{imdb}} for a site that finds by IMDb id)");
    }
    if let Some(ep) = &site.episode_url {
        let found = places("episode_url", ep, &["imdb", "season", "episode", "category"])?;
        if !found.iter().any(|n| n == "imdb") {
            bail!("`episode_url` needs {{imdb}}");
        }
    }
    if let Some(l) = &site.lookup {
        let found = places("[lookup] url", &l.url, &["query", "kind"])?;
        if !found.iter().any(|n| n == "query") {
            bail!("[lookup] `url` needs {{query}}");
        }
        if !by_id && site.episode_url.is_none() {
            bail!("[lookup] is for a site whose `url` has {{imdb}}");
        }
    }
    if !site.trackers.is_empty() && site.rows.is_some() {
        bail!("`trackers` is for a site that answers in JSON");
    }
    match (&site.rows, site.results.is_empty()) {
        (Some(_), false) => bail!("it has both `rows` (for a web page) and `results` (for JSON): it takes one"),
        (None, true) => bail!("it needs `rows` (for a web page) or `results` (for JSON)"),
        _ => {}
    }
    if site.result.link.is_empty() && site.result.infohash.is_empty() {
        bail!("[result] needs `link` or `infohash`");
    }
    if let Some(rows) = &site.rows {
        Selector::parse(rows).map_err(|e| anyhow!("`rows`: “{rows}” isn’t a CSS selector ({e})"))?;
        for exprs in site.result.all() {
            picks(exprs)?;
        }
    }
    Ok(site)
}

/// A description as VRV lists it.
pub(crate) fn describe(path: &Path) -> Result<Plugin> {
    let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let site = load(path).with_context(|| format!("{file} isn’t a site description VRV can use"))?;
    let stem = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let by_imdb = site.url.contains("{imdb}") || site.episode_url.is_some();
    let name = site.name.filter(|n| !n.trim().is_empty()).unwrap_or(stem);
    Ok(Plugin { path: path.to_path_buf(), name, categories: site.categories.keys().cloned().collect(), by_imdb })
}

/// Searches the site a description is of.
pub(crate) fn search(plugin: &Plugin, query: &str, category: &str, fetch: Fetch) -> Result<Vec<Hit>> {
    let site = load(&plugin.path).with_context(|| format!("{} can’t be used", plugin.name))?;
    let cat = site.categories.get(category).or_else(|| site.categories.get("all")).cloned().unwrap_or_default();
    // A site that finds by IMDb id: the address for the film or the episode.
    let address = if site.url.contains("{imdb}") || site.episode_url.is_some() {
        by_id(&site, &plugin.name, query, &fetch)?
    } else {
        site.url.clone()
    };
    let pages = if address.contains("{page}") { site.pages.unwrap_or(2).clamp(1, MAX_FETCHES - 2) } else { 1 };
    let mut hits = Vec::new();
    for page in 1..=pages {
        let url = address.replace("{query}", &encode(query)).replace("{category}", &cat).replace("{page}", &page.to_string());
        let body = fetch(&url).with_context(|| format!("{} didn’t answer", plugin.name))?;
        let (found, seen) = match &site.rows {
            Some(rows) => from_page(&site, rows, &url, &body)?,
            None => from_json(&site, &plugin.name, &body)?,
        };
        hits.extend(found);
        // Nothing on this page, or fewer than a full one: the last.
        if seen == 0 || site.per_page.is_some_and(|n| seen < n) {
            break;
        }
    }
    Ok(hits)
}

// ------------------------------------------------------------------ JSON

/// The value at a path: "data.results", "files.0.size". "" is the value itself.
fn at<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for key in path.split('.').map(str::trim).filter(|k| !k.is_empty()) {
        cur = match cur {
            Value::Object(m) => m.get(key)?,
            Value::Array(a) => a.get(key.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// A JSON value as text: strings as they are, whole numbers without ".0".
fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) if f.fract() == 0.0 && f.abs() < 9e15 => format!("{f:.0}"),
            (_, _, Some(f)) => f.to_string(),
            _ => String::new(),
        },
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// Text with {paths} of the result put in. One that is missing makes it
/// nothing (a page address without its id isn't an address).
fn filled(item: &Value, template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(a) = rest.find('{') {
        let Some(len) = rest[a..].find('}') else { break };
        let v = text(at(item, &rest[a + 1..a + len]));
        if v.is_empty() {
            return String::new();
        }
        out.push_str(&rest[..a]);
        out.push_str(&v);
        rest = &rest[a + len + 1..];
    }
    out + rest
}

/// A field of one result: the first of its expressions that has text.
fn field(item: &Value, exprs: &[Expr]) -> String {
    exprs
        .iter()
        .map(|e| e.take(if e.at.contains('{') { filled(item, &e.at) } else { text(at(item, &e.at)) }))
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// A result's trackers: "tracker:udp://..." items or plain addresses; the
/// rest ("dht:<hash>") is left out.
fn trackers(item: &Value, paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in paths {
        let Some(Value::Array(list)) = at(item, p) else { continue };
        for v in list {
            let Value::String(s) = v else { continue };
            let t = s.trim().strip_prefix("tracker:").unwrap_or(s.trim());
            let ok = ["udp://", "http://", "https://", "wss://"].iter().any(|s| t.starts_with(s));
            if ok && !out.iter().any(|o| o == t) {
                out.push(t.to_string());
            }
        }
    }
    out
}

/// The results in a JSON answer, and how many the answer listed.
fn from_json(site: &Site, name: &str, body: &str) -> Result<(Vec<Hit>, usize)> {
    let data: Value = serde_json::from_str(body).map_err(|e| {
        let start: String = body.trim_start().chars().take(60).collect();
        anyhow!("{name} didn’t send JSON ({e}); it starts “{start}”")
    })?;
    if let Some(failed) = &site.failed {
        let yes = match at(&data, failed) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => !s.trim().is_empty() && s != "false",
            _ => false,
        };
        if yes {
            let why = site.message.as_ref().map(|m| text(at(&data, m))).filter(|m| !m.is_empty());
            bail!("{name}: {}", why.unwrap_or_else(|| "the search failed".into()));
        }
    }
    let list = site.results.iter().find_map(|p| at(&data, p).and_then(Value::as_array));
    let Some(list) = list else { return Ok((Vec::new(), 0)) };
    let f = &site.result;
    let hits = list
        .iter()
        .filter_map(|item| {
            hit(Raw {
                name: field(item, &f.name),
                link: field(item, &f.link),
                infohash: field(item, &f.infohash),
                size: field(item, &f.size),
                seeds: field(item, &f.seeds),
                leech: field(item, &f.leech),
                date: field(item, &f.date),
                page: field(item, &f.page),
                trackers: trackers(item, &site.trackers),
            })
        })
        .collect();
    Ok((hits, list.len()))
}

// --------------------------------------------------------------- IMDb ids

/// What a search asks for when a site finds by IMDb id.
#[derive(Debug, Default, PartialEq)]
struct Wanted {
    /// "tt0903747", when the search names it.
    imdb: Option<String>,
    /// The title without the id and the episode words.
    title: String,
    season: Option<u32>,
    episode: Option<u32>,
    /// The episode was a bare number at the end ("Show 05"), which may
    /// also be part of a film's name ("Toy Story 3").
    bare: bool,
}

fn re(p: &str) -> Regex {
    Regex::new(p).expect("a pattern of VRV's own")
}

/// "Breaking Bad S01E01", "tt0903747 1x01", "Show Season 2 05", "Show 05".
fn wanted(query: &str) -> Wanted {
    /// Takes what the pattern finds out of `rest`; its groups as numbers.
    fn cut(rest: &mut String, pattern: &str) -> Option<Vec<Option<u32>>> {
        let r = re(pattern);
        let c = r.captures(rest)?;
        let nums = (1..c.len()).map(|i| c.get(i).and_then(|m| m.as_str().parse().ok())).collect();
        let span = c.get(0)?.range();
        rest.replace_range(span, " ");
        Some(nums)
    }
    let mut w = Wanted::default();
    let mut rest = format!(" {} ", query.trim());
    if let Some(m) = re(r"(?i)\btt\d{5,10}\b").find(&rest) {
        w.imdb = Some(m.as_str().to_lowercase());
        rest.replace_range(m.range(), " ");
    }
    if let Some(n) = cut(&mut rest, r"(?i)\bS(\d{1,2})\s*E(\d{1,4})\b").or_else(|| cut(&mut rest, r"(?i)\b(\d{1,2})x(\d{1,4})\b")) {
        (w.season, w.episode) = (n[0], n[1]);
    } else {
        // "2nd Season 05" before "Season 05".
        w.season = cut(&mut rest, r"(?i)\bS(\d{1,2})\b")
            .or_else(|| cut(&mut rest, r"(?i)\b(\d{1,2})(?:st|nd|rd|th)\s+season\b"))
            .or_else(|| cut(&mut rest, r"(?i)\bseason\s*(\d{1,2})\b"))
            .and_then(|n| n[0]);
        w.episode = cut(&mut rest, r"(?i)\b(?:episode|ep|e)\s*(\d{1,4})\b").and_then(|n| n[0]);
        if w.episode.is_none() {
            w.episode = cut(&mut rest, r"\s(\d{1,3})\s*$").and_then(|n| n[0]);
            w.bare = w.episode.is_some();
        }
    }
    w.title = rest.split_whitespace().collect::<Vec<_>>().join(" ").trim_matches(|c: char| c == '-' || c == ':' || c.is_whitespace()).to_string();
    w
}

/// Letters and digits only, lower case: names compared loosely.
fn loose(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// The first result of a catalog search for `title` among films ("movie")
/// or shows ("series"): its IMDb id and its name.
fn look_up(l: &Lookup, site: &str, kind: &str, title: &str, fetch: &Fetch) -> Result<Option<(String, String)>> {
    let url = l.url.replace("{query}", &encode(title)).replace("{kind}", kind);
    let body = fetch(&url).with_context(|| format!("{site}: the title lookup didn’t answer"))?;
    let data: Value = serde_json::from_str(&body).map_err(|e| anyhow!("{site}: the title lookup didn’t send JSON ({e})"))?;
    let Some(list) = l.results.iter().find_map(|p| at(&data, p).and_then(Value::as_array)) else { return Ok(None) };
    let id_re = re(r"^tt\d{5,10}$");
    for item in list {
        let id = l.id.iter().map(|p| text(at(item, p))).find(|v| id_re.is_match(v));
        if let Some(id) = id {
            let name = l.name.iter().map(|p| text(at(item, p))).find(|v| !v.is_empty()).unwrap_or_default();
            return Ok(Some((id, name)));
        }
    }
    Ok(None)
}

/// The address to ask, with the IMDb id (and season and episode) in it.
fn by_id(site: &Site, name: &str, query: &str, fetch: &Fetch) -> Result<String> {
    let w = wanted(query);
    let film = site.url.contains("{imdb}").then_some(site.url.as_str());
    let episode = site.episode_url.as_deref();
    let (imdb, series) = match &w.imdb {
        // The id is in the search: an episode when one is named.
        Some(id) => (id.clone(), w.episode.is_some()),
        None => {
            let Some(l) = &site.lookup else {
                bail!("{name} finds torrents by IMDb id: search for one, like “tt0903747 S01E01”");
            };
            if w.title.is_empty() {
                bail!("{name}: search for a title, or an IMDb id like tt0903747");
            }
            let found = if w.episode.is_some() && !w.bare {
                look_up(l, name, "series", &w.title, fetch)?.map(|(id, _)| (id, true))
            } else if w.bare {
                // "Toy Story 3" is a film; "Frieren 05" is episode 5.
                let whole = query.trim();
                match look_up(l, name, "movie", whole, fetch)? {
                    Some((id, n)) if loose(&n) == loose(whole) => Some((id, false)),
                    _ => look_up(l, name, "series", &w.title, fetch)?.map(|(id, _)| (id, true)),
                }
            } else {
                // A title alone: a film, unless only a show is called that.
                let movie = look_up(l, name, "movie", &w.title, fetch)?;
                match &movie {
                    Some((id, n)) if loose(n) == loose(&w.title) => Some((id.clone(), false)),
                    _ => match look_up(l, name, "series", &w.title, fetch)? {
                        Some((id, n)) if loose(&n) == loose(&w.title) => Some((id, true)),
                        _ => movie.map(|(id, _)| (id, false)),
                    },
                }
            };
            found.ok_or_else(|| anyhow!("{name}: no film or show called “{}” was found", w.title))?
        }
    };
    if series {
        let Some(ep) = episode else { bail!("{name} has no address for episodes (`episode_url`)") };
        let Some(e) = w.episode else {
            bail!("{name} finds a show’s torrents by episode: add one, like “{} S01E01”", if w.title.is_empty() { imdb.as_str() } else { w.title.as_str() })
        };
        Ok(ep.replace("{imdb}", &imdb).replace("{season}", &w.season.unwrap_or(1).to_string()).replace("{episode}", &e.to_string()))
    } else {
        let Some(url) = film else { bail!("{name} only finds episodes: add one, like “S01E01”") };
        Ok(url.replace("{imdb}", &imdb))
    }
}

// -------------------------------------------------------------- web page

/// An element's text, its runs of white space as single spaces.
fn text_of(el: ElementRef) -> String {
    el.text().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A field of one row: the first of its picks that has text.
fn cell(row: ElementRef, picks: &[Pick]) -> String {
    for p in picks {
        let el = match &p.selector {
            Some(s) => row.select(s).next(),
            None => Some(row),
        };
        let Some(el) = el else { continue };
        let v = p.expr.take(match &p.attr {
            Some(a) => el.attr(a).unwrap_or_default().trim().to_string(),
            None => text_of(el),
        });
        if !v.is_empty() {
            return v;
        }
    }
    String::new()
}

/// A link from a page, made whole: "/view/12" on https://site.example/?q=x
/// is https://site.example/view/12. Magnets and whole addresses stay.
fn absolute(page: &str, href: &str) -> String {
    if href.is_empty() || href.starts_with("magnet:") || href.contains("://") {
        return href.to_string();
    }
    let (scheme, rest) = page.split_once("://").unwrap_or(("https", page));
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some(other) = href.strip_prefix("//") {
        return format!("{scheme}://{other}");
    }
    if href.starts_with('/') {
        return format!("{scheme}://{host}{href}");
    }
    // Beside the page it is on.
    let path = rest[host.len()..].split(['?', '#']).next().unwrap_or_default();
    let dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or_default();
    format!("{scheme}://{host}{dir}/{href}")
}

/// The results in a web page, and how many rows it had.
fn from_page(site: &Site, rows: &str, url: &str, body: &str) -> Result<(Vec<Hit>, usize)> {
    let rows = Selector::parse(rows).map_err(|e| anyhow!("`rows` isn’t a CSS selector ({e})"))?;
    let f = &site.result;
    let (name, link, infohash, size) = (picks(&f.name)?, picks(&f.link)?, picks(&f.infohash)?, picks(&f.size)?);
    let (seeds, leech, date, page) = (picks(&f.seeds)?, picks(&f.leech)?, picks(&f.date)?, picks(&f.page)?);
    let doc = Html::parse_document(body);
    let mut seen = 0;
    let hits = doc
        .select(&rows)
        .filter_map(|row| {
            seen += 1;
            hit(Raw {
                name: cell(row, &name),
                link: absolute(url, &cell(row, &link)),
                infohash: cell(row, &infohash),
                size: cell(row, &size),
                seeds: cell(row, &seeds),
                leech: cell(row, &leech),
                date: cell(row, &date),
                page: absolute(url, &cell(row, &page)),
                trackers: Vec::new(),
            })
        })
        .collect();
    Ok((hits, seen))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(q: &str) -> (Option<String>, String, Option<u32>, Option<u32>, bool) {
        let x = wanted(q);
        (x.imdb, x.title, x.season, x.episode, x.bare)
    }

    #[test]
    fn search_words_for_an_imdb_site() {
        assert_eq!(w("Breaking Bad S01E01"), (None, "Breaking Bad".into(), Some(1), Some(1), false));
        assert_eq!(w("breaking bad s2e10"), (None, "breaking bad".into(), Some(2), Some(10), false));
        assert_eq!(w("tt0903747 S01E01"), (Some("tt0903747".into()), "".into(), Some(1), Some(1), false));
        assert_eq!(w("TT33764258"), (Some("tt33764258".into()), "".into(), None, None, false));
        assert_eq!(w("Show 2x05"), (None, "Show".into(), Some(2), Some(5), false));
        assert_eq!(w("Sousou no Frieren 05"), (None, "Sousou no Frieren".into(), None, Some(5), true));
        assert_eq!(w("Sousou no Frieren Season 2 05"), (None, "Sousou no Frieren".into(), Some(2), Some(5), true));
        assert_eq!(w("Sousou no Frieren 2nd Season 05"), (None, "Sousou no Frieren".into(), Some(2), Some(5), true));
        assert_eq!(w("Show S2 Episode 7"), (None, "Show".into(), Some(2), Some(7), false));
        assert_eq!(w("Toy Story 3"), (None, "Toy Story".into(), None, Some(3), true));
        assert_eq!(w("Blade Runner 2049"), (None, "Blade Runner 2049".into(), None, None, false));
        assert_eq!(w("Dune"), (None, "Dune".into(), None, None, false));
        assert_eq!(w("1920x1080 Show"), (None, "1920x1080 Show".into(), None, None, false));
    }

    #[test]
    fn a_pattern_takes_its_first_group() {
        let e = Expr { at: "title".into(), find: Some(Regex::new(r"👤 (\d+)").unwrap()) };
        assert_eq!(e.take("Name\n👤 1630 💾 28.65 GB ⚙ EXT".into()), "1630");
        assert_eq!(e.take("no seeders here".into()), "");
        let whole = Expr { at: "x".into(), find: Some(Regex::new(r"\d+ GB").unwrap()) };
        assert_eq!(whole.take("💾 91 GB".into()), "91 GB");
    }
}
