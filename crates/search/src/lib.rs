//! Search plugins: files you add to VRV's plugins folder. VRV ships none
//! (see the README); a plugin searches a site and returns torrents.
//!
//! There are two kinds. A site description (.toml) has no code: it says
//! where the site's search is and where each result's name, link, size and
//! seeders are in its answer, and VRV does the work in Rust (see site.rs for
//! the format). A script (.lua) is for a site that needs more than that. A
//! description stands in for a script of the same name.
//!
//! A script is a Lua module that returns a table `M` with
//!   M.search(what, category) -> list of results
//! where `what` is the search text, already URL-encoded (spaces as %20, as
//! qBittorrent's search plugins get it) and `category` one of the keys of
//! M.supported_categories (or "all"). A result is a table with
//!   name, link (magnet or .torrent URL; or infohash, and VRV makes the
//!   magnet), size ("1.4 GiB" or bytes), seeds, leech, pub_date (Unix time,
//!   seconds or milliseconds), desc_link (the result's page)
//! Optional: M.name (shown in VRV), M.supported_categories.
//!
//! VRV's side: plugins run in Lua 5.4 without the io, os and package
//! libraries (no files, no programs, no native modules) and with limits on
//! memory and time. Web pages come only through `vrv.fetch(url)`, which VRV
//! sends over the torrents' network (the VPN when one is chosen). Before a
//! search VRV sets M.fetch to it, M.pretty_printer to nothing and
//! M.max_pages to 2 where the plugin has them, so qBittorrent-style plugins
//! ported to Lua run unchanged.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mlua::{Function, HookTriggers, Lua, LuaOptions, StdLib, Table, Value, VmState};

mod site;

/// Pages one search may fetch, and the most it may read of each.
pub const MAX_FETCHES: u32 = 20;
pub const MAX_PAGE: usize = 4 << 20;
const MEMORY: usize = 64 << 20;
const TIME: Duration = Duration::from_secs(60);

/// The fetch VRV gives plugins: GET a URL, return the body as text.
pub type Fetch = Arc<dyn Fn(&str) -> Result<String> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plugin {
    pub path: PathBuf,
    /// M.name, else the file name.
    pub name: String,
    /// The keys of M.supported_categories ("anime", "all", ...), sorted;
    /// empty when the plugin doesn't say.
    pub categories: Vec<String>,
    /// A site description that finds a film or an episode by its IMDb id
    /// (`url` with {imdb}, or an `episode_url`): searched best with
    /// "tt0903747 S01E01" rather than a name.
    pub by_imdb: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub name: String,
    pub link: String,
    /// As the site shows it ("1.4 GiB").
    pub size: String,
    pub bytes: u64,
    pub seeds: i64,
    pub leech: i64,
    /// Unix time, or -1.
    pub date: i64,
    /// The result's page on the site.
    pub page: String,
}

/// A fresh, sandboxed Lua state with `vrv.fetch`.
fn sandbox(fetch: Option<Fetch>, deadline: Instant) -> Result<Lua> {
    let libs = StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE;
    let lua = Lua::new_with(libs, LuaOptions::default()).context("start Lua")?;
    let _ = lua.set_memory_limit(MEMORY);
    let g = lua.globals();
    // The base library's file functions.
    for name in ["dofile", "loadfile"] {
        g.set(name, Value::Nil)?;
    }
    g.set("print", lua.create_function(|_, _: mlua::MultiValue| Ok(()))?)?;
    let vrv = lua.create_table()?;
    let fetches = Arc::new(AtomicU32::new(0));
    let fetch_fn = lua.create_function(move |_, url: String| {
        let Some(fetch) = &fetch else {
            return Err(mlua::Error::runtime("vrv.fetch is only available during a search"));
        };
        if fetches.fetch_add(1, Ordering::Relaxed) >= MAX_FETCHES {
            return Err(mlua::Error::runtime(format!("a search may fetch at most {MAX_FETCHES} pages")));
        }
        fetch(&url).map_err(|e| mlua::Error::runtime(format!("{e:#}")))
    })?;
    vrv.set("fetch", fetch_fn)?;
    vrv.set("version", env!("CARGO_PKG_VERSION"))?;
    g.set("vrv", vrv)?;
    lua.set_hook(HookTriggers::new().every_nth_instruction(10_000), move |_, _| {
        if Instant::now() >= deadline { Err(mlua::Error::runtime("the plugin took too long")) } else { Ok(VmState::Continue) }
    })?;
    Ok(lua)
}

/// Runs a plugin file and returns its module table.
fn load(lua: &Lua, path: &Path) -> Result<Table> {
    let source = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    lua.load(source.as_str()).set_name(format!("@{name}")).eval::<Table>().map_err(|e| {
        // qBittorrent's own plugins are Python ("#VERSION: 1.0" on top, then
        // imports): another language, whatever the file is called.
        let python = source.trim_start().starts_with('#') && source.lines().any(|l| l.starts_with("import ") || l.starts_with("from "));
        if python {
            anyhow::anyhow!("{name} is a Python plugin (the kind qBittorrent runs), which VRV can’t run: it takes a site description (.toml) or a Lua script")
        } else {
            anyhow::Error::from(e).context(format!("{name} didn't load"))
        }
    })
}

fn is(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|x| x.eq_ignore_ascii_case(extension))
}

/// The plugins in `dir`: site descriptions (*.toml) and scripts (*.lua).
/// One that can't be used is skipped, with why. A description stands in
/// for a script of the same name (demo.toml for demo.lua), so a site that
/// VRV can read by itself doesn't show twice.
pub fn plugins(dir: &Path) -> (Vec<Plugin>, Vec<String>) {
    let (mut out, mut errors) = (Vec::new(), Vec::new());
    let Ok(entries) = std::fs::read_dir(dir) else { return (out, errors) };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| is(p, "toml") || is(p, "lua")).collect();
    files.sort();
    let stem = |p: &Path| p.file_stem().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut described: Vec<String> = Vec::new();
    for path in files.iter().filter(|p| is(p, "toml")) {
        match describe(path) {
            Ok(p) => {
                described.push(stem(path));
                out.push(p);
            }
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    for path in files.iter().filter(|p| is(p, "lua") && !described.contains(&stem(p))) {
        match describe(path) {
            Ok(p) => out.push(p),
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    (out, errors)
}

fn describe(path: &Path) -> Result<Plugin> {
    if is(path, "toml") {
        return site::describe(path);
    }
    let lua = sandbox(None, Instant::now() + Duration::from_secs(5))?;
    let m = load(&lua, path)?;
    if !matches!(m.get::<Value>("search")?, Value::Function(_)) {
        bail!("{} has no search function", path.display());
    }
    let file = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match m.get::<Value>("name")? {
        Value::String(s) => s.to_str()?.to_string(),
        _ => file,
    };
    let mut categories = Vec::new();
    if let Value::Table(t) = m.get::<Value>("supported_categories")? {
        for pair in t.pairs::<String, Value>() {
            categories.push(pair?.0);
        }
    }
    categories.sort();
    Ok(Plugin { path: path.to_path_buf(), name, categories, by_imdb: false })
}

/// Searches with a plugin. `query` is plain text (VRV encodes it).
pub fn search(plugin: &Plugin, query: &str, category: &str, fetch: Fetch) -> Result<Vec<Hit>> {
    if is(&plugin.path, "toml") {
        return site::search(plugin, query, category, fetch);
    }
    search_within(plugin, query, category, fetch, TIME)
}

/// One result as a plugin gives it, every field as text.
#[derive(Default)]
pub(crate) struct Raw {
    pub name: String,
    pub link: String,
    pub infohash: String,
    pub size: String,
    pub seeds: String,
    pub leech: String,
    pub date: String,
    pub page: String,
    /// Trackers for a magnet made from the info hash.
    pub trackers: Vec<String>,
}

/// A result VRV can use: it has a name and a link (a magnet, a .torrent
/// address, or an info hash VRV makes the magnet from). Numbers may come as
/// text ("38"), and a date in milliseconds is taken as one.
pub(crate) fn hit(r: Raw) -> Option<Hit> {
    let name = r.name.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let link = r.link.trim();
    let link = if link.starts_with("magnet:") || link.starts_with("http://") || link.starts_with("https://") {
        link.to_string()
    } else {
        // BitTorrent's info hash: 40 hex digits, or 32 letters and digits (base32).
        let h = r.infohash.trim();
        let hex = h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit());
        let base32 = h.len() == 32 && h.bytes().all(|b| b.is_ascii_alphanumeric());
        if !(hex || base32) {
            return None;
        }
        let mut m = format!("magnet:?xt=urn:btih:{h}&dn={}", encode(&name));
        for t in r.trackers.iter().take(40) {
            m.push_str("&tr=");
            m.push_str(&encode(t));
        }
        m
    };
    let number = |s: &str| -> i64 {
        let s = s.trim();
        s.parse::<i64>().ok().or_else(|| s.parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f as i64)).unwrap_or(-1)
    };
    // Unix time in seconds is ten digits until the year 2286; more is milliseconds.
    let date = match number(&r.date) {
        ms if ms > 100_000_000_000 => ms / 1000,
        s => s,
    };
    let size = r.size.trim().to_string();
    // The result's page is opened in your browser, so it has to be a web
    // address: a site's answer could name a program or a file on this PC.
    let page = Some(r.page.trim()).filter(|p| web_address(p)).unwrap_or_default().to_string();
    Some(Hit { bytes: size_bytes(&size), name, link, size, seeds: number(&r.seeds), leech: number(&r.leech), date, page })
}

/// An http or https address (what VRV hands to the browser).
pub fn web_address(s: &str) -> bool {
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://"));
    rest.is_some_and(|r| !r.is_empty() && !r.starts_with('/') && !s.contains(char::is_whitespace) && !s.contains(|c: char| c.is_control()))
}

fn search_within(plugin: &Plugin, query: &str, category: &str, fetch: Fetch, time: Duration) -> Result<Vec<Hit>> {
    let lua = sandbox(Some(fetch), Instant::now() + time)?;
    let m = load(&lua, &plugin.path)?;
    let vrv: Table = lua.globals().get("vrv")?;
    m.set("fetch", vrv.get::<Function>("fetch")?)?;
    m.set("pretty_printer", lua.create_function(|_, _: mlua::MultiValue| Ok(()))?)?;
    if !matches!(m.get::<Value>("max_pages")?, Value::Nil) {
        m.set("max_pages", 2)?;
    }
    let search: Function = m.get("search").context("the plugin has no search function")?;
    let results: Value = search.call((encode(query), category.to_string())).map_err(|e| anyhow::anyhow!("{} failed: {e}", plugin.name))?;
    let Value::Table(list) = results else { bail!("{} returned no list of results", plugin.name) };
    let mut hits = Vec::new();
    for v in list.sequence_values::<Value>() {
        let Value::Table(t) = v? else { continue };
        let text = |k: &str| -> String {
            match t.get::<Value>(k) {
                Ok(Value::String(s)) => s.to_str().map(|s| s.to_string()).unwrap_or_default(),
                Ok(Value::Integer(i)) => i.to_string(),
                Ok(Value::Number(n)) => format!("{n:.0}"),
                _ => String::new(),
            }
        };
        let raw = Raw {
            name: text("name"),
            link: text("link"),
            infohash: text("infohash"),
            size: text("size"),
            seeds: text("seeds"),
            leech: text("leech"),
            date: text("pub_date"),
            page: text("desc_link"),
            trackers: Vec::new(),
        };
        hits.extend(hit(raw));
    }
    Ok(hits)
}

/// Percent-encodes search text; spaces become %20.
pub fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.trim().bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

/// "1.4 GiB", "700 MB", "1234" -> bytes (0 when unknown).
pub fn size_bytes(s: &str) -> u64 {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ',')).unwrap_or(s.len());
    let Ok(n) = s[..split].replace(',', "").parse::<f64>() else { return 0 };
    let unit = s[split..].trim().chars().next().map(|c| c.to_ascii_uppercase());
    let exp = match unit {
        Some('K') => 10,
        Some('M') => 20,
        Some('G') => 30,
        Some('T') => 40,
        _ => 0,
    };
    (n * 2f64.powi(exp)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, src: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, src).unwrap();
        p
    }

    fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("vrv-search-{tag}-{}", std::process::id()))
    }

    const DEMO: &str = r#"
        local M = { name = "Demo", supported_categories = { all = "0", anime = "1" } }
        function M.fetch(url) error("not replaced") end
        function M.pretty_printer(hit) io.write("no io here") end
        function M.search(what, cat)
            local body = M.fetch("https://demo.example/?q=" .. what .. "&c=" .. cat)
            M.pretty_printer({})
            return {
                { name = "Show - 01", link = "magnet:?xt=urn:btih:aa", size = "1.4 GiB", seeds = 12, leech = 3, pub_date = 1700000000, desc_link = body },
                { name = "no link", link = "" },
            }
        end
        return M
    "#;

    #[test]
    fn runs_a_plugin_with_vrvs_fetch() {
        let dir = tmp("demo");
        let p = write(&dir, "demo.lua", DEMO);
        let (list, errors) = plugins(&dir);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(list, vec![Plugin { path: p, name: "Demo".into(), categories: vec!["all".into(), "anime".into()], by_imdb: false }]);
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let fetch: Fetch = Arc::new(move |url: &str| {
            seen.lock().unwrap().push(url.to_string());
            Ok("https://demo.example/view/1".to_string())
        });
        let hits = search(&list[0], "sousou no frieren", "anime", fetch).unwrap();
        assert_eq!(asked.lock().unwrap().as_slice(), ["https://demo.example/?q=sousou%20no%20frieren&c=anime"]);
        assert_eq!(hits.len(), 1, "the result without a link is dropped");
        let h = &hits[0];
        assert_eq!((h.name.as_str(), h.seeds, h.leech, h.date, h.page.as_str()), ("Show - 01", 12, 3, 1700000000, "https://demo.example/view/1"));
        assert_eq!(h.bytes, (1.4 * (1u64 << 30) as f64) as u64);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plugins_cannot_touch_files_or_programs() {
        let dir = tmp("sandbox");
        for (name, body) in [
            ("io.lua", "io.open('x', 'w')"),
            ("os.lua", "os.execute('calc')"),
            ("require.lua", "require('ssl.https')"),
            ("dofile.lua", "dofile('C:/Windows/win.ini')"),
        ] {
            write(&dir, name, &format!("local M = {{}} function M.search() {body} return {{}} end return M"));
        }
        let (list, _) = plugins(&dir);
        assert_eq!(list.len(), 4);
        let fetch: Fetch = Arc::new(|_: &str| Ok(String::new()));
        for p in &list {
            let e = search(p, "x", "all", fetch.clone()).expect_err(&p.name);
            println!("{}: {e:#}", p.name);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_runaway_plugin_is_stopped() {
        let dir = tmp("loop");
        write(&dir, "loop.lua", "local M = {} function M.search() local t = {} while true do t[#t + 1] = string.rep('x', 1024) end end return M");
        let (list, _) = plugins(&dir);
        let fetch: Fetch = Arc::new(|_: &str| Ok(String::new()));
        let start = Instant::now();
        let e = search(&list[0], "x", "all", fetch).expect_err("must stop");
        println!("{e:#} after {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(70));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_busy_loop_is_stopped_on_time() {
        let dir = tmp("spin");
        write(&dir, "spin.lua", "local M = {} function M.search() local n = 0 while true do n = n + 1 end end return M");
        let (list, _) = plugins(&dir);
        let fetch: Fetch = Arc::new(|_: &str| Ok(String::new()));
        let start = Instant::now();
        let e = search_within(&list[0], "x", "all", fetch, Duration::from_secs(1)).expect_err("must stop");
        println!("{e:#} after {:?}", start.elapsed());
        assert!(format!("{e:#}").contains("took too long"));
        assert!(start.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn encodes_and_sizes() {
        assert_eq!(encode(" One Piece: 1080p "), "One%20Piece%3A%201080p");
        assert_eq!(size_bytes("1.5 MiB"), 1_572_864);
        assert_eq!(size_bytes("700 MB"), 734_003_200);
        assert_eq!(size_bytes("1234"), 1234);
        assert_eq!(size_bytes("?"), 0);
    }

    #[test]
    fn a_plugin_that_does_not_load_says_why() {
        let dir = tmp("broken");
        // A qBittorrent plugin (Python) saved as .lua, and a script with a slip.
        write(&dir, "python.lua", "# VERSION: 1.0\n# AUTHORS: someone\n\nimport json\nfrom novaprinter import prettyPrinter\n\nclass demo(object):\n    url = 'https://demo.example/'\n");
        write(&dir, "slip.lua", "local M = {}\nfunction M.search() return {} end\nreturn M +\n");
        let (list, errors) = plugins(&dir);
        assert!(list.is_empty(), "{list:?}");
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[0], "python.lua is a Python plugin (the kind qBittorrent runs), which VRV can’t run: it takes a site description (.toml) or a Lua script");
        assert!(errors[1].starts_with("slip.lua didn't load: syntax error: slip.lua:"), "{}", errors[1]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_results_page_is_a_web_address_or_nothing() {
        // What a site's answer gives as a result's page goes to the browser:
        // never a program, a file or a network share on this PC.
        for bad in [
            "file:///C:/Windows/System32/calc.exe",
            "C:\\Windows\\System32\\cmd.exe",
            "\\\\server\\share\\run.exe",
            "ms-settings:display",
            "javascript:alert(1)",
            "https:///no-host",
            "https://demo.example/x y",
            "calc",
        ] {
            let h = hit(Raw { name: "Show".into(), link: "magnet:?xt=urn:btih:aa".into(), page: bad.into(), ..Raw::default() }).unwrap();
            assert_eq!(h.page, "", "{bad}");
        }
        let h = hit(Raw { name: "Show".into(), link: "magnet:?xt=urn:btih:aa".into(), page: " https://demo.example/view/12 ".into(), ..Raw::default() }).unwrap();
        assert_eq!(h.page, "https://demo.example/view/12");
        assert!(web_address("http://demo.example") && !web_address("") && !web_address("https://"));
        // A web page that links a result to a file on this PC: no page for it.
        let dir = tmp("page-links");
        write(&dir, "links.toml", "url = 'https://demo.example/?q={query}'\nrows = 'li'\n[result]\nname = 'a'\nlink = 'a.get @href'\npage = 'a.page @href'\n");
        let (list, errors) = plugins(&dir);
        assert!(errors.is_empty(), "{errors:?}");
        let body = r#"<ul><li><a class="page" href="file:///C:/Windows/System32/calc.exe">One</a><a class="get" href="magnet:?xt=urn:btih:aa">get</a></li>
<li><a class="page" href="/view/2">Two</a><a class="get" href="file:///C:/x.torrent">get</a></li></ul>"#;
        let fetch: Fetch = Arc::new(move |_: &str| Ok(body.to_string()));
        let hits = search(&list[0], "x", "all", fetch).unwrap();
        // The second has no link VRV would fetch, so it is no result at all.
        assert_eq!(hits.len(), 1, "{hits:#?}");
        assert_eq!((hits[0].name.as_str(), hits[0].page.as_str()), ("One", ""));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_script_may_give_an_info_hash_and_milliseconds() {
        let dir = tmp("raw");
        write(
            &dir,
            "raw.lua",
            r#"local M = {} function M.search() return {
                { name = "By hash", infohash = "0123456789ABCDEF0123456789abcdef01234567", size = 734003200, seeds = "5", pub_date = 1700000000000 },
                { name = "No way to get it", infohash = "not a hash" },
                { name = "A link wins", link = "magnet:?xt=urn:btih:aa", infohash = "0123456789abcdef0123456789abcdef01234567", pub_date = 1700000000 },
            } end return M"#,
        );
        let (list, _) = plugins(&dir);
        let fetch: Fetch = Arc::new(|_: &str| Ok(String::new()));
        let hits = search(&list[0], "x", "all", fetch).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].link, "magnet:?xt=urn:btih:0123456789ABCDEF0123456789abcdef01234567&dn=By%20hash");
        assert_eq!((hits[0].bytes, hits[0].seeds, hits[0].leech, hits[0].date), (734_003_200, 5, -1, 1_700_000_000));
        assert_eq!((hits[1].link.as_str(), hits[1].date), ("magnet:?xt=urn:btih:aa", 1_700_000_000));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A site that answers in JSON, described without code.
    const JSON_SITE: &str = r#"
        name = "Demo API"
        url = "https://demo.example/api/v1/search?query={query}"
        results = ["data.torrents", "data.results"]
        failed = "error"
        message = "message"

        [result]
        name = ["title", "auto_title"]
        link = "magnet"
        infohash = "infohash"
        size = "filesize"
        seeds = "seeders"
        leech = "leechers"
        date = "uploaded_at"
        page = "https://demo.example/torrents/{id}"
    "#;

    #[test]
    fn a_description_reads_a_json_answer() {
        let dir = tmp("json-site");
        let p = write(&dir, "demo.toml", JSON_SITE);
        let (list, errors) = plugins(&dir);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(list, vec![Plugin { path: p, name: "Demo API".into(), categories: vec![], by_imdb: false }]);
        // Numbers as text, a date in milliseconds, a null link with an info
        // hash, an empty title with another to use, a long description with
        // escapes in it, and a result with nothing to get it by.
        let long = "| Ep | Notes \\u00e9 \\ud83d\\ude00 |\\n|---|---|\\n".repeat(400);
        let answer = format!(
            r#"{{"error":false,"data":{{"more":true,"search":{{"query":"frieren","limit":50}},"results":[
{{"id":"13161015825677","uploaded_at":1787099818069,"title":"[Group] Show: The Journey - S02 (BD 1080p) | Alt Name",
"infohash":"07a748304e430ed0367e293cab7c3f0d8d89175e","magnet":"magnet:?xt=urn:btih:07a748304e430ed0367e293cab7c3f0d8d89175e&dn=Show&tr=udp%3A%2F%2Ftracker.example%3A1337",
"description":"{long}","filesize":"6107202578","category":1,"deleted":null,"uploader":{{"id":"7","display_name":"Group"}},"seeders":"38","leechers":"2"}},
{{"id":42,"uploaded_at":1700000000,"title":"","auto_title":"[Group] Show - 01 (1080p)","infohash":"0123456789abcdef0123456789abcdef01234567","magnet":null,"filesize":734003200,"seeders":5,"leechers":0}},
{{"id":"43","title":"Nothing to get it by","magnet":null,"infohash":null}}
]}}}}"#
        );
        let fetch: Fetch = Arc::new(move |url: &str| {
            assert_eq!(url, "https://demo.example/api/v1/search?query=sousou%20no%20frieren");
            Ok(answer.clone())
        });
        let hits = search(&list[0], "sousou no frieren", "all", fetch).unwrap();
        assert_eq!(hits.len(), 2, "{hits:#?}");
        let h = &hits[0];
        assert_eq!(h.name, "[Group] Show: The Journey - S02 (BD 1080p) | Alt Name");
        assert!(h.link.starts_with("magnet:?xt=urn:btih:07a748") && h.link.contains("&tr=udp%3A"), "{}", h.link);
        assert_eq!((h.size.as_str(), h.bytes, h.seeds, h.leech, h.date), ("6107202578", 6_107_202_578, 38, 2, 1_787_099_818));
        assert_eq!(h.page, "https://demo.example/torrents/13161015825677");
        let h = &hits[1];
        assert_eq!(h.name, "[Group] Show - 01 (1080p)", "the second name when the first is empty");
        assert_eq!(h.link, "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=%5BGroup%5D%20Show%20-%2001%20%281080p%29");
        assert_eq!((h.bytes, h.seeds, h.leech, h.date, h.page.as_str()), (734_003_200, 5, 0, 1_700_000_000, "https://demo.example/torrents/42"));
        // The site's own "it failed", an answer that isn't JSON, no list at all.
        let say = |body: &'static str| {
            let fetch: Fetch = Arc::new(move |_: &str| Ok(body.to_string()));
            search(&list[0], "x", "all", fetch)
        };
        let e = format!("{:#}", say(r#"{"error":true,"message":"Too many requests"}"#).unwrap_err());
        assert_eq!(e, "Demo API: Too many requests");
        let e = format!("{:#}", say("<html><title>Just a moment...</title></html>").unwrap_err());
        assert!(e.starts_with("Demo API didn’t send JSON") && e.contains("it starts “<html><title>Just a moment"), "{e}");
        assert!(say(r#"{"error":false,"data":{}}"#).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A site that answers with a web page: a table of results, in pages.
    const PAGE_SITE: &str = r#"
        url = "https://demo.example/browse/?c={category}&q={query}&p={page}"
        pages = 3
        per_page = 2
        rows = "table.torrent-list tbody tr"

        [categories]
        all = "0_0"
        anime = "1_0"

        [result]
        name = "td:nth-child(2) a:not(.comments) @title"
        page = "td:nth-child(2) a:not(.comments) @href"
        link = ["a[href^='magnet:'] @href", "a[href$='.torrent'] @href"]
        size = "td:nth-child(4)"
        date = "td:nth-child(5) @data-timestamp"
        seeds = "td:nth-child(6)"
        leech = "td:nth-child(7)"
    "#;

    fn row(id: u32, name: &str, links: &str, seeds: u32) -> String {
        format!(
            r#"<tr class="default">
<td><a href="/?c=1_2" title="Anime - English-translated"><img src="/static/1_2.png" alt="Anime"></a></td>
<td colspan="2"><a href="/view/{id}#comments" class="comments" title="2 comments"><i class="fa"></i>2</a>
<a href="/view/{id}" title="{name}">{name}</a></td>
<td class="text-center">{links}</td>
<td class="text-center">1.4 GiB</td>
<td class="text-center" data-timestamp="1732900000">2024-11-29 17:06</td>
<td class="text-center">{seeds}</td>
<td class="text-center">56</td>
<td class="text-center">7890</td>
</tr>"#
        )
    }

    #[test]
    fn a_description_reads_a_web_page() {
        let dir = tmp("page-site");
        let p = write(&dir, "pages.toml", PAGE_SITE);
        let (list, errors) = plugins(&dir);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(list, vec![Plugin { path: p, name: "pages".into(), categories: vec!["all".into(), "anime".into()], by_imdb: false }]);
        let magnet = r#"<a href="/download/1001.torrent"><i class="fa"></i></a> <a href="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=Show&amp;tr=http%3A%2F%2Ftracker.example%3A7777%2Fannounce"><i class="fa"></i></a>"#;
        let torrent = r#"<a href="/download/1002.torrent"><i class="fa"></i></a>"#;
        let table = |rows: String| format!(r#"<html><body><table class="table torrent-list"><thead><tr><th>Category</th><th>Name</th></tr></thead><tbody>{rows}</tbody></table></body></html>"#);
        let first = table(row(1001, "[Group] Show &amp; Co - 01 (1080p) [ABCD1234].mkv", magnet, 1234) + &row(1002, "Show - 02", torrent, 7));
        let second = table(row(1003, "Show - 03", "no link here", 1));
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let fetch: Fetch = Arc::new(move |url: &str| {
            seen.lock().unwrap().push(url.to_string());
            Ok(if url.ends_with("&p=1") { first.clone() } else { second.clone() })
        });
        let hits = search(&list[0], "show & co", "anime", fetch).unwrap();
        // A full first page brings the second; that one has fewer rows than
        // a page, so it is the last. Its one row has no link: not a result.
        assert_eq!(asked.lock().unwrap().as_slice(), ["https://demo.example/browse/?c=1_0&q=show%20%26%20co&p=1", "https://demo.example/browse/?c=1_0&q=show%20%26%20co&p=2"]);
        assert_eq!(hits.len(), 2, "{hits:#?}");
        let h = &hits[0];
        assert_eq!(h.name, "[Group] Show & Co - 01 (1080p) [ABCD1234].mkv");
        assert!(h.link.starts_with("magnet:?xt=urn:btih:0123456789abcdef") && h.link.contains("&dn=Show&tr="), "{}", h.link);
        assert_eq!((h.size.as_str(), h.bytes, h.seeds, h.leech, h.date), ("1.4 GiB", (1.4 * (1u64 << 30) as f64) as u64, 1234, 56, 1_732_900_000));
        assert_eq!(h.page, "https://demo.example/view/1001");
        // Without a magnet, the .torrent file's address, made whole.
        assert_eq!((hits[1].name.as_str(), hits[1].link.as_str(), hits[1].seeds), ("Show - 02", "https://demo.example/download/1002.torrent", 7));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_description_with_a_mistake_says_which() {
        let dir = tmp("bad-sites");
        const RESULT: &str = "[result]\nname = 'title'\nlink = 'magnet'\n";
        let cases = [
            ("typo.toml", format!("url = 'https://x.example/?q={{query}}'\nresults = 'data'\n{RESULT}seed = 's'\n"), "typo.toml isn’t a site description VRV can use: line 6: unknown field `seed`"),
            ("noquery.toml", format!("url = 'https://x.example/'\nresults = 'data'\n{RESULT}"), "`url` needs {query}"),
            ("place.toml", format!("url = 'https://x.example/?q={{query}}&k={{key}}'\nresults = 'data'\n{RESULT}"), "`url` has {key}"),
            ("file.toml", format!("url = 'file:///C:/x?q={{query}}'\nresults = 'data'\n{RESULT}"), "has to start with https:// or http://"),
            ("both.toml", format!("url = 'https://x.example/?q={{query}}'\nresults = 'data'\nrows = 'tr'\n{RESULT}"), "it takes one"),
            ("neither.toml", format!("url = 'https://x.example/?q={{query}}'\n{RESULT}"), "it needs `rows` (for a web page) or `results` (for JSON)"),
            ("nolink.toml", "url = 'https://x.example/?q={query}'\nresults = 'data'\n[result]\nname = 'title'\n".to_string(), "[result] needs `link` or `infohash`"),
            ("css.toml", "url = 'https://x.example/?q={query}'\nrows = 'tr'\n[result]\nname = 'td['\nlink = 'a @href'\n".to_string(), "“td[” isn’t a CSS selector"),
            ("python.toml", "#VERSION: 1.0\nimport json\n".to_string(), "python.toml isn’t a site description VRV can use: line 2:"),
            ("epnoid.toml", format!("url = 'https://x.example/m/{{imdb}}'\nepisode_url = 'https://x.example/s/{{season}}'\nresults = 'data'\n{RESULT}"), "`episode_url` needs {imdb}"),
            ("pattern.toml", "url = 'https://x.example/?q={query}'\nresults = 'data'\n[result]\nname = { from = 'title', find = '(' }\nlink = 'magnet'\n".to_string(), "isn’t a pattern VRV can use"),
            ("lookup.toml", format!("url = 'https://x.example/?q={{query}}'\nresults = 'data'\n[lookup]\nurl = 'https://c.example/?q={{query}}'\nresults = 'metas'\nid = 'id'\n{RESULT}"), "[lookup] is for a site whose `url` has {imdb}"),
        ];
        for (name, text, why) in cases {
            write(&dir, name, &text);
            let (list, errors) = plugins(&dir);
            assert!(list.is_empty() && errors.len() == 1 && errors[0].contains(why), "{name}: {errors:?}");
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A site that finds torrents by IMDb id, with a catalog for titles.
    const ID_SITE: &str = r#"
        name = "Demo ids"
        url = "https://demo.example/stream/movie/{imdb}.json"
        episode_url = "https://demo.example/stream/series/{imdb}:{season}:{episode}.json"
        results = "streams"
        trackers = "sources"

        [lookup]
        url = "https://catalog.example/{kind}/search={query}.json"
        results = "metas"
        id = ["imdb_id", "id"]
        name = "name"

        [result]
        name = [{ from = "title", find = '^([^\n]+)' }, "behaviorHints.filename"]
        infohash = "infoHash"
        size = ["behaviorHints.videoSize", { from = "title", find = '💾 ([\d.,]+ ?[KMGT]?i?B)' }]
        seeds = { from = "title", find = '👤 (\d+)' }
    "#;

    #[test]
    fn a_description_finds_by_imdb_id() {
        let dir = tmp("id-site");
        write(&dir, "ids.toml", ID_SITE);
        let (list, errors) = plugins(&dir);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(list[0].by_imdb, "a site with {{imdb}} in its address finds by IMDb id");
        let streams = r#"{"streams":[
{"name":"Demo\n4k","title":"Show S01 2160p WEB-DL\nShow  S01E05  Name.mkv\n👤 85 💾 9.53 GB ⚙ Site","infoHash":"a584351126afcf50d32be068f3c9a62550d41ecc","fileIdx":4,
 "behaviorHints":{"bingeGroup":"x","filename":"Show  S01E05  Name.mkv"},
 "sources":["tracker:udp://tracker.example:1337/announce","dht:a584351126afcf50d32be068f3c9a62550d41ecc","tracker:http://t.example/ann?magnet"]},
{"name":"Demo","description":"📄 Show.S01E05.1080p.mkv\n💾 1.2 GB","infoHash":"0123456789abcdef0123456789abcdef01234567","title":"",
 "behaviorHints":{"filename":"Show.S01E05.1080p.mkv","videoSize":1288490188}},
{"name":"Debrid only","title":"No hash\n👤 3","url":"https://cdn.example/x.mkv"}
]}"#;
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let fetch: Fetch = Arc::new(move |url: &str| {
            seen.lock().unwrap().push(url.to_string());
            Ok(match url {
                u if u.starts_with("https://catalog.example/series/search=Sousou%20no%20Frieren") => r#"{"metas":[{"id":"tt22248376","imdb_id":"tt22248376","type":"series","name":"Frieren: Beyond Journey's End"}]}"#.into(),
                u if u.starts_with("https://catalog.example/movie/search=Toy%20Story%203") => r#"{"metas":[{"id":"tt0435761","imdb_id":"tt0435761","type":"movie","name":"Toy Story 3"}]}"#.into(),
                u if u.starts_with("https://catalog.example/movie/search=Dune") => r#"{"metas":[{"imdb_id":"tt1160419","name":"Dune"}]}"#.into(),
                u if u.starts_with("https://catalog.example/") => r#"{"metas":[]}"#.into(),
                _ => streams.to_string(),
            })
        });
        let take = || std::mem::take(&mut *asked.lock().unwrap());

        // An episode by title: the catalog's show, then its episode.
        let hits = search(&list[0], "Sousou no Frieren 05", "all", fetch.clone()).unwrap();
        assert_eq!(take(), [
            "https://catalog.example/movie/search=Sousou%20no%20Frieren%2005.json",
            "https://catalog.example/series/search=Sousou%20no%20Frieren.json",
            "https://demo.example/stream/series/tt22248376:1:5.json",
        ]);
        assert_eq!(hits.len(), 2, "the stream without an info hash is left out: {hits:#?}");
        let h = &hits[0];
        assert_eq!((h.name.as_str(), h.seeds, h.size.as_str()), ("Show S01 2160p WEB-DL", 85, "9.53 GB"));
        assert_eq!(
            h.link,
            "magnet:?xt=urn:btih:a584351126afcf50d32be068f3c9a62550d41ecc&dn=Show%20S01%202160p%20WEB-DL&tr=udp%3A%2F%2Ftracker.example%3A1337%2Fannounce&tr=http%3A%2F%2Ft.example%2Fann%3Fmagnet"
        );
        let h = &hits[1];
        assert_eq!((h.name.as_str(), h.seeds, h.bytes), ("Show.S01E05.1080p.mkv", -1, 1_288_490_188), "an empty title: the file's name");

        // A film called exactly that, a title alone, ids in the search.
        search(&list[0], "Toy Story 3", "all", fetch.clone()).unwrap();
        assert_eq!(take().last().unwrap(), "https://demo.example/stream/movie/tt0435761.json");
        search(&list[0], "Dune", "all", fetch.clone()).unwrap();
        assert_eq!(take(), ["https://catalog.example/movie/search=Dune.json", "https://demo.example/stream/movie/tt1160419.json"]);
        search(&list[0], "tt0903747 S02E03", "all", fetch.clone()).unwrap();
        assert_eq!(take(), ["https://demo.example/stream/series/tt0903747:2:3.json"]);
        search(&list[0], "tt33764258", "all", fetch.clone()).unwrap();
        assert_eq!(take(), ["https://demo.example/stream/movie/tt33764258.json"]);

        // Said plainly when it can't work.
        let e = format!("{:#}", search(&list[0], "Nothing Like It", "all", fetch.clone()).unwrap_err());
        assert_eq!(e, "Demo ids: no film or show called “Nothing Like It” was found");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_description_stands_in_for_a_script_of_its_name() {
        let dir = tmp("both-kinds");
        write(&dir, "demo.lua", DEMO);
        write(&dir, "other.lua", "local M = { name = 'Other' } function M.search() return {} end return M");
        let names = |dir: &Path| plugins(dir).0.into_iter().map(|p| p.name).collect::<Vec<_>>();
        assert_eq!(names(&dir), ["Demo", "Other"]);
        // With a description of the same name, the description is the plugin...
        let toml = write(&dir, "Demo.toml", JSON_SITE);
        assert_eq!(names(&dir), ["Demo API", "Other"]);
        // ...unless it can't be used: then the script still is, and VRV says why.
        std::fs::write(&toml, "url = 5").unwrap();
        let (list, errors) = plugins(&dir);
        assert_eq!(list.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Demo", "Other"]);
        assert!(errors.len() == 1 && errors[0].starts_with("Demo.toml isn’t a site description VRV can use"), "{errors:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Any plugin file of yours on an answer you saved from its site (no
    /// site is asked). Run:
    ///   VRV_TEST_PLUGIN=<the .toml or .lua> VRV_TEST_ANSWER=<the saved page or JSON>
    ///   [VRV_TEST_QUERY=<text>] [VRV_TEST_CATEGORY=<category>]
    ///   cargo test -p search a_plugin_file_on_a_saved_answer -- --ignored --nocapture
    #[test]
    #[ignore]
    fn a_plugin_file_on_a_saved_answer() {
        let path = PathBuf::from(std::env::var("VRV_TEST_PLUGIN").expect("VRV_TEST_PLUGIN"));
        let answer = std::fs::read_to_string(std::env::var("VRV_TEST_ANSWER").expect("VRV_TEST_ANSWER")).expect("the saved answer");
        let query = std::env::var("VRV_TEST_QUERY").unwrap_or_else(|_| "show".into());
        let category = std::env::var("VRV_TEST_CATEGORY").unwrap_or_else(|_| "all".into());
        let p = describe(&path).unwrap();
        println!("{p:?}");
        let fetch: Fetch = Arc::new(move |url: &str| {
            println!("asked: {url}");
            Ok(answer.clone())
        });
        let hits = search(&p, &query, &category, fetch).unwrap();
        println!("{} result(s)", hits.len());
        for h in &hits {
            println!("{h:#?}");
        }
        assert!(!hits.is_empty());
    }
}
