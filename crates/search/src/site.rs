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

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use serde_json::Value;

use crate::{Fetch, Hit, MAX_FETCHES, Plugin, Raw, encode, hit};

/// One expression, or several to try in order.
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    name: Option<String>,
    url: String,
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

/// Where each field of a result is: paths (JSON) or selectors (a web page).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    #[serde(deserialize_with = "many")]
    name: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    link: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    infohash: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    size: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    seeds: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    leech: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    date: Vec<String>,
    #[serde(default, deserialize_with = "many")]
    page: Vec<String>,
}

impl Fields {
    fn all(&self) -> [&Vec<String>; 8] {
        [&self.name, &self.link, &self.infohash, &self.size, &self.seeds, &self.leech, &self.date, &self.page]
    }
}

/// "td a @href": the element a selector finds in a row (none: the row
/// itself), and its attribute to take (none: its text).
struct Pick {
    selector: Option<Selector>,
    attr: Option<String>,
}

fn pick(expr: &str) -> Result<Pick> {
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
    Ok(Pick { selector, attr })
}

fn picks(exprs: &[String]) -> Result<Vec<Pick>> {
    exprs.iter().map(|e| pick(e)).collect()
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
    if !(site.url.starts_with("https://") || site.url.starts_with("http://")) {
        bail!("`url` has to start with https:// or http://");
    }
    let mut rest = site.url.as_str();
    while let Some(a) = rest.find('{') {
        let end = rest[a..].find('}').map(|n| a + n).ok_or_else(|| anyhow!("`url` has a {{ without its }}"))?;
        let name = &rest[a + 1..end];
        if !matches!(name, "query" | "category" | "page") {
            bail!("`url` has {{{name}}}: it takes {{query}}, {{category}} and {{page}}");
        }
        rest = &rest[end + 1..];
    }
    if !site.url.contains("{query}") {
        bail!("`url` needs {{query}} where the search text goes");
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
    let name = site.name.filter(|n| !n.trim().is_empty()).unwrap_or(stem);
    Ok(Plugin { path: path.to_path_buf(), name, categories: site.categories.keys().cloned().collect() })
}

/// Searches the site a description is of.
pub(crate) fn search(plugin: &Plugin, query: &str, category: &str, fetch: Fetch) -> Result<Vec<Hit>> {
    let site = load(&plugin.path).with_context(|| format!("{} can’t be used", plugin.name))?;
    let cat = site.categories.get(category).or_else(|| site.categories.get("all")).cloned().unwrap_or_default();
    let pages = if site.url.contains("{page}") { site.pages.unwrap_or(2).clamp(1, MAX_FETCHES) } else { 1 };
    let mut hits = Vec::new();
    for page in 1..=pages {
        let url = site.url.replace("{query}", &encode(query)).replace("{category}", &cat).replace("{page}", &page.to_string());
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
fn field(item: &Value, exprs: &[String]) -> String {
    exprs.iter().map(|e| if e.contains('{') { filled(item, e) } else { text(at(item, e)) }).find(|v| !v.is_empty()).unwrap_or_default()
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
            })
        })
        .collect();
    Ok((hits, list.len()))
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
        let v = match &p.attr {
            Some(a) => el.attr(a).unwrap_or_default().trim().to_string(),
            None => text_of(el),
        };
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
            })
        })
        .collect();
    Ok((hits, seen))
}
