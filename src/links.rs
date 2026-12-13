//! Torrent links from outside the program: a magnet link clicked in a
//! browser, a .torrent file opened from Explorer.
//!
//! Three parts. Windows is told that Vendyr opens them (a switch in the
//! settings, undone by the same switch). Started with a link, Vendyr opens
//! its window on that torrent's files. And when a window is already open,
//! the second copy hands it the link and leaves, since only one Vendyr at a
//! time runs torrents.

use std::path::{Path, PathBuf};

use crate::config;

// ---------------------------------------------------------------------------
// A link on the command line
// ---------------------------------------------------------------------------

/// The torrent this program was started to open, if that is what its
/// arguments are: one bare magnet link or .torrent file, as Windows passes
/// what was clicked, or `--open` followed by any torrent source.
pub fn link_argument(args: &[String]) -> Option<String> {
    match args {
        [flag, source] if flag == "--open" && !source.trim().is_empty() => Some(source.trim().to_string()),
        [one] if is_link(one) => Some(one.trim().to_string()),
        _ => None,
    }
}

/// A magnet link, or the path of a .torrent file that is there.
fn is_link(arg: &str) -> bool {
    let a = arg.trim();
    let lower = a.to_lowercase();
    lower.starts_with("magnet:") || (lower.ends_with(".torrent") && Path::new(a).is_file())
}

// ---------------------------------------------------------------------------
// One window, and links handed to it
// ---------------------------------------------------------------------------

fn lock_path() -> PathBuf {
    config::config_path().join("window.lock")
}

fn inbox_in(dir: &Path) -> PathBuf {
    dir.join("open-links.txt")
}

/// Held by the window that takes links for this profile, for as long as it
/// is open. None: another window already holds it.
pub fn claim_window() -> Option<std::fs::File> {
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.share_mode(0);
    }
    open.open(lock_path()).ok()
}

/// Leaves a link for the window that holds the lock, and lets it come to the
/// front: Windows only allows that with the say-so of the program the user
/// just used, which at this moment is this one.
pub fn hand_over(link: &str) -> std::io::Result<()> {
    leave_in(&config::config_path(), link)?;
    #[cfg(windows)]
    {
        extern "system" {
            fn AllowSetForegroundWindow(process: u32) -> i32;
        }
        // 0xFFFFFFFF: ASFW_ANY
        unsafe { AllowSetForegroundWindow(u32::MAX) };
    }
    Ok(())
}

fn leave_in(dir: &Path, link: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).create(true).open(inbox_in(dir))?;
    writeln!(file, "{}", link.trim())
}

/// The links handed over since this was last asked, oldest first.
pub fn take_handed_over() -> Vec<String> {
    take_in(&config::config_path())
}

fn take_in(dir: &Path) -> Vec<String> {
    let inbox = inbox_in(dir);
    if !inbox.exists() {
        return Vec::new();
    }
    // moved aside first, so a link written while this one is read is kept
    let reading = inbox.with_extension("reading");
    if std::fs::rename(&inbox, &reading).is_err() {
        return Vec::new();
    }
    let text = std::fs::read_to_string(&reading).unwrap_or_default();
    let _ = std::fs::remove_file(&reading);
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// Links left by a run that ended before reading them are not opened by
/// surprise the next time the window starts.
pub fn forget_handed_over() {
    let inbox = inbox_in(&config::config_path());
    let _ = std::fs::remove_file(inbox.with_extension("reading"));
    let _ = std::fs::remove_file(inbox);
}

// ---------------------------------------------------------------------------
// Telling Windows
// ---------------------------------------------------------------------------

/// What Windows does with a magnet link right now.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Status {
    /// The magnet link entry points at this program.
    pub ours: bool,
    /// The user has picked a program for magnet links in Windows' own
    /// settings, and it is not this one. That choice wins, and only they can
    /// change it.
    pub other_choice: bool,
}

impl Status {
    /// The line under the switch.
    pub fn note(&self) -> String {
        match (self.ours, self.other_choice) {
            (true, false) => "Windows opens magnet links and .torrent files with Vendyr.".to_string(),
            (true, true) => "Vendyr is registered, but Windows is set to open magnet links with another app. Choose Vendyr for magnet under Default apps.".to_string(),
            (false, _) => "Off: magnet links open in whatever app Windows has for them, if any.".to_string(),
        }
    }
}

/// The command Windows runs for a link: this program, then the link.
fn command_for(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

#[cfg(windows)]
mod reg {
    //! The few registry calls this needs, under HKEY_CURRENT_USER only: no
    //! administrator rights, and nothing another user of the PC sees.
    use std::ffi::c_void;

    type Hkey = *mut c_void;
    const HKCU: Hkey = 0x8000_0001_u32 as usize as Hkey;
    const KEY_READ: u32 = 0x20019;
    const KEY_WRITE: u32 = 0x20006;
    const REG_SZ: u32 = 1;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            key: Hkey,
            sub: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            access: u32,
            security: *const c_void,
            out: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(key: Hkey, sub: *const u16, options: u32, access: u32, out: *mut Hkey) -> i32;
        fn RegSetValueExW(key: Hkey, name: *const u16, reserved: u32, kind: u32, data: *const u8, bytes: u32) -> i32;
        fn RegQueryValueExW(key: Hkey, name: *const u16, reserved: *const u32, kind: *mut u32, data: *mut u8, bytes: *mut u32) -> i32;
        fn RegDeleteTreeW(key: Hkey, sub: *const u16) -> i32;
        fn RegDeleteValueW(key: Hkey, name: *const u16) -> i32;
        fn RegDeleteKeyW(key: Hkey, sub: *const u16) -> i32;
        fn RegQueryInfoKeyW(
            key: Hkey,
            class: *mut u16,
            class_len: *mut u32,
            reserved: *const u32,
            subkeys: *mut u32,
            max_subkey: *mut u32,
            max_class: *mut u32,
            values: *mut u32,
            max_value_name: *mut u32,
            max_value: *mut u32,
            security: *mut u32,
            written: *mut u64,
        ) -> i32;
        fn RegCloseKey(key: Hkey) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Sets a text value, making the key if need be. `name` "" is the key's
    /// default value.
    pub fn set(path: &str, name: &str, value: &str) -> Result<(), String> {
        let mut key: Hkey = std::ptr::null_mut();
        let made = unsafe { RegCreateKeyExW(HKCU, wide(path).as_ptr(), 0, std::ptr::null(), 0, KEY_WRITE, std::ptr::null(), &mut key, std::ptr::null_mut()) };
        if made != 0 {
            return Err(format!("the registry refused {path} (error {made})"));
        }
        let data = wide(value);
        let set = unsafe { RegSetValueExW(key, wide(name).as_ptr(), 0, REG_SZ, data.as_ptr() as *const u8, (data.len() * 2) as u32) };
        unsafe { RegCloseKey(key) };
        if set != 0 {
            return Err(format!("the registry refused a value in {path} (error {set})"));
        }
        Ok(())
    }

    /// A text value, or None when the key or the value is not there.
    pub fn get(path: &str, name: &str) -> Option<String> {
        let mut key: Hkey = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(HKCU, wide(path).as_ptr(), 0, KEY_READ, &mut key) } != 0 {
            return None;
        }
        let mut buf = vec![0u16; 2048];
        let mut bytes = (buf.len() * 2) as u32;
        let mut kind = 0u32;
        let read = unsafe { RegQueryValueExW(key, wide(name).as_ptr(), std::ptr::null(), &mut kind, buf.as_mut_ptr() as *mut u8, &mut bytes) };
        unsafe { RegCloseKey(key) };
        if read != 0 || (kind != REG_SZ && kind != 2) {
            return None;
        }
        let len = (bytes as usize / 2).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..len]);
        Some(text.trim_end_matches('\0').to_string())
    }

    pub fn delete_tree(path: &str) {
        unsafe { RegDeleteTreeW(HKCU, wide(path).as_ptr()) };
    }

    pub fn delete_value(path: &str, name: &str) {
        let mut key: Hkey = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(HKCU, wide(path).as_ptr(), 0, KEY_WRITE, &mut key) } == 0 {
            unsafe {
                RegDeleteValueW(key, wide(name).as_ptr());
                RegCloseKey(key);
            }
        }
    }

    #[cfg(test)]
    pub fn exists(path: &str) -> bool {
        let mut key: Hkey = std::ptr::null_mut();
        let found = unsafe { RegOpenKeyExW(HKCU, wide(path).as_ptr(), 0, KEY_READ, &mut key) } == 0;
        if found {
            unsafe { RegCloseKey(key) };
        }
        found
    }

    /// Removes a key that has nothing in it: no values and no keys below.
    /// One with anything in it is someone else's too, and stays.
    pub fn delete_if_empty(path: &str) {
        let mut key: Hkey = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(HKCU, wide(path).as_ptr(), 0, KEY_READ, &mut key) } != 0 {
            return;
        }
        let (mut subkeys, mut values) = (0u32, 0u32);
        let none = std::ptr::null_mut::<u32>;
        let asked = unsafe {
            RegQueryInfoKeyW(key, std::ptr::null_mut(), none(), std::ptr::null(), &mut subkeys, none(), none(), &mut values, none(), none(), none(), std::ptr::null_mut())
        };
        unsafe { RegCloseKey(key) };
        if asked == 0 && subkeys == 0 && values == 0 {
            unsafe { RegDeleteKeyW(HKCU, wide(path).as_ptr()) };
        }
    }

    /// Tells Explorer and the browsers that what opens what has changed.
    pub fn announce() {
        #[link(name = "shell32")]
        extern "system" {
            fn SHChangeNotify(event: i32, flags: u32, a: *const c_void, b: *const c_void);
        }
        // SHCNE_ASSOCCHANGED, SHCNF_IDLIST
        unsafe { SHChangeNotify(0x0800_0000, 0, std::ptr::null(), std::ptr::null()) };
    }
}

/// Where in the registry everything goes. The real one is `Software`; tests
/// use a branch of their own, so they never touch what Windows reads.
#[cfg(windows)]
pub struct Registry {
    base: String,
}

#[cfg(windows)]
impl Registry {
    pub fn real() -> Registry {
        Registry { base: "Software".to_string() }
    }

    fn at(&self, rest: &str) -> String {
        format!("{}\\{rest}", self.base)
    }

    fn magnet_command(&self) -> String {
        self.at("Classes\\magnet\\shell\\open\\command")
    }

    pub fn status(&self, exe: &Path) -> Status {
        let ours = reg::get(&self.magnet_command(), "").is_some_and(|c| c.eq_ignore_ascii_case(&command_for(exe)));
        let choice = reg::get(&self.at("Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\magnet\\UserChoice"), "ProgId");
        // "magnet" is the plain entry this program fills in; anything else
        // that is not Vendyr's own name is another program
        let other_choice = choice.is_some_and(|c| !c.eq_ignore_ascii_case("Vendyr.Magnet") && !c.eq_ignore_ascii_case("magnet"));
        Status { ours, other_choice }
    }

    /// Registers `exe` for magnet links and .torrent files: as what opens
    /// them where nothing else is chosen, and as a choice in Windows'
    /// Default apps and Open with lists where something is.
    pub fn register(&self, exe: &Path) -> Result<(), String> {
        let command = command_for(exe);
        let icon = format!("\"{}\",0", exe.display());

        // what was there before, to put back when the switch goes off
        let before = reg::get(&self.magnet_command(), "").unwrap_or_default();
        if !before.is_empty() && !before.eq_ignore_ascii_case(&command) {
            reg::set(&self.at("Vendyr"), "MagnetBefore", &before)?;
        }

        for (class, label, protocol) in [("Vendyr.Magnet", "URL:Magnet link", true), ("Vendyr.Torrent", "Torrent file", false), ("magnet", "URL:Magnet link", true)] {
            let key = self.at(&format!("Classes\\{class}"));
            reg::set(&key, "", label)?;
            if protocol {
                reg::set(&key, "URL Protocol", "")?;
            }
            if class != "magnet" {
                reg::set(&format!("{key}\\DefaultIcon"), "", &icon)?;
            }
            reg::set(&format!("{key}\\shell\\open\\command"), "", &command)?;
        }

        // .torrent: offered under Open with, and the default where there is none
        reg::set(&self.at("Classes\\.torrent\\OpenWithProgids"), "Vendyr.Torrent", "")?;
        if reg::get(&self.at("Classes\\.torrent"), "").unwrap_or_default().is_empty() {
            reg::set(&self.at("Classes\\.torrent"), "", "Vendyr.Torrent")?;
        }

        // listed under Settings > Default apps
        let caps = self.at("Vendyr\\Capabilities");
        reg::set(&caps, "ApplicationName", "Vendyr")?;
        reg::set(&caps, "ApplicationDescription", "Episode downloader and torrent client")?;
        reg::set(&format!("{caps}\\URLAssociations"), "magnet", "Vendyr.Magnet")?;
        reg::set(&format!("{caps}\\FileAssociations"), ".torrent", "Vendyr.Torrent")?;
        reg::set(&self.at("RegisteredApplications"), "Vendyr", &format!("{}\\Vendyr\\Capabilities", self.base))?;
        reg::announce();
        Ok(())
    }

    /// Takes all of that out again, and puts back the magnet program that was
    /// there before, if there was one. Entries that have since been pointed
    /// at another program are left alone.
    pub fn unregister(&self, exe: &Path) {
        let command = command_for(exe);
        if reg::get(&self.magnet_command(), "").is_some_and(|c| c.eq_ignore_ascii_case(&command)) {
            match reg::get(&self.at("Vendyr"), "MagnetBefore").filter(|b| !b.is_empty()) {
                Some(before) => {
                    let _ = reg::set(&self.magnet_command(), "", &before);
                }
                None => reg::delete_tree(&self.at("Classes\\magnet")),
            }
        }
        if reg::get(&self.at("Classes\\.torrent"), "").is_some_and(|d| d.eq_ignore_ascii_case("Vendyr.Torrent")) {
            reg::delete_value(&self.at("Classes\\.torrent"), "");
        }
        reg::delete_value(&self.at("Classes\\.torrent\\OpenWithProgids"), "Vendyr.Torrent");
        // the keys this made, where nothing else has moved in
        reg::delete_if_empty(&self.at("Classes\\.torrent\\OpenWithProgids"));
        reg::delete_if_empty(&self.at("Classes\\.torrent"));
        reg::delete_tree(&self.at("Classes\\Vendyr.Magnet"));
        reg::delete_tree(&self.at("Classes\\Vendyr.Torrent"));
        reg::delete_value(&self.at("RegisteredApplications"), "Vendyr");
        reg::delete_tree(&self.at("Vendyr"));
        reg::announce();
    }
}

fn this_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("can't tell where this program is: {e}"))
}

/// What Windows does with a magnet link right now.
#[cfg(windows)]
pub fn status() -> Status {
    this_exe().map(|exe| Registry::real().status(&exe)).unwrap_or_default()
}

/// Turns opening links with this program on or off.
#[cfg(windows)]
pub fn set_registered(on: bool) -> Result<(), String> {
    let exe = this_exe()?;
    if on {
        Registry::real().register(&exe)
    } else {
        Registry::real().unregister(&exe);
        Ok(())
    }
}

/// The switch is on but Windows points at another copy of this program (the
/// folder was moved, or renamed): point it at this one.
#[cfg(windows)]
pub fn keep_registered() {
    if let Ok(exe) = this_exe() {
        let registry = Registry::real();
        if !registry.status(&exe).ours {
            let _ = registry.register(&exe);
        }
    }
}

#[cfg(not(windows))]
pub fn status() -> Status {
    Status::default()
}

#[cfg(not(windows))]
pub fn set_registered(_on: bool) -> Result<(), String> {
    Err("opening links with Vendyr is set up by hand on this system".to_string())
}

#[cfg(not(windows))]
pub fn keep_registered() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_lone_magnet_link_is_something_to_open_and_options_are_not() {
        assert_eq!(link_argument(&args(&["magnet:?xt=urn:btih:abc&dn=Some+Name"])).as_deref(), Some("magnet:?xt=urn:btih:abc&dn=Some+Name"));
        assert_eq!(link_argument(&args(&["  MAGNET:?xt=urn:btih:abc "])).as_deref(), Some("MAGNET:?xt=urn:btih:abc"));
        assert_eq!(link_argument(&args(&["--open", "https://example.org/a.torrent"])).as_deref(), Some("https://example.org/a.torrent"));
        assert_eq!(link_argument(&args(&["--version"])), None);
        assert_eq!(link_argument(&args(&["--search", "magnet:?xt=urn:btih:abc"])), None, "another command's value is not a link to open");
        assert_eq!(link_argument(&args(&["no-such-file.torrent"])), None, "a .torrent that is not there is not opened");
        assert_eq!(link_argument(&args(&["--open", " "])), None);
        assert_eq!(link_argument(&[]), None);
    }

    #[test]
    fn a_torrent_file_that_exists_is_something_to_open() {
        let file = std::env::temp_dir().join(format!("vendyr-link-test-{}.torrent", std::process::id()));
        std::fs::write(&file, b"d4:infod4:name1:xee").unwrap();
        let path = file.to_string_lossy().into_owned();
        assert_eq!(link_argument(&args(&[&path])).as_deref(), Some(path.as_str()));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn the_command_quotes_the_program_and_the_link() {
        assert_eq!(command_for(Path::new("C:\\Program Files\\Vendyr\\vendyr.exe")), "\"C:\\Program Files\\Vendyr\\vendyr.exe\" \"%1\"");
    }

    #[test]
    fn the_note_says_who_opens_links() {
        assert!(Status { ours: true, other_choice: false }.note().contains("with Vendyr"));
        assert!(Status { ours: true, other_choice: true }.note().contains("Default apps"));
        assert!(Status::default().note().starts_with("Off"));
    }

    /// The whole round trip, in a branch of the registry that Windows does
    /// not read: nothing on the PC changes what it opens.
    #[cfg(windows)]
    #[test]
    fn registering_points_windows_here_and_unregistering_puts_back_what_was_there() {
        let base = format!("Software\\VendyrTest{}", std::process::id());
        let registry = Registry { base: base.clone() };
        let exe = Path::new("C:\\Apps\\Vendyr\\vendyr.exe");
        let other = "\"C:\\Other\\torrent.exe\" \"%1\"";

        assert_eq!(registry.status(exe), Status::default(), "nothing registered to begin with");

        // another program had magnet links first
        reg::set(&registry.magnet_command(), "", other).unwrap();
        registry.register(exe).unwrap();
        assert!(registry.status(exe).ours);
        assert_eq!(reg::get(&registry.magnet_command(), "").as_deref(), Some(command_for(exe).as_str()));
        assert_eq!(reg::get(&registry.at("Classes\\magnet"), "URL Protocol").as_deref(), Some(""));
        assert_eq!(reg::get(&registry.at("Classes\\.torrent"), "").as_deref(), Some("Vendyr.Torrent"));
        assert_eq!(reg::get(&registry.at("Vendyr\\Capabilities\\URLAssociations"), "magnet").as_deref(), Some("Vendyr.Magnet"));
        assert_eq!(reg::get(&registry.at("RegisteredApplications"), "Vendyr"), Some(format!("{base}\\Vendyr\\Capabilities")));

        // registering twice does not take itself for the program before
        registry.register(exe).unwrap();
        assert_eq!(reg::get(&registry.at("Vendyr"), "MagnetBefore").as_deref(), Some(other));

        // a copy in another folder is not "ours"
        assert!(!registry.status(Path::new("D:\\Elsewhere\\vendyr.exe")).ours);

        // the user's own pick in Windows' settings is seen, and wins
        let choice = registry.at("Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\magnet\\UserChoice");
        reg::set(&choice, "ProgId", "qBittorrent.Url.Magnet").unwrap();
        assert_eq!(registry.status(exe), Status { ours: true, other_choice: true });
        reg::set(&choice, "ProgId", "Vendyr.Magnet").unwrap();
        assert_eq!(registry.status(exe), Status { ours: true, other_choice: false });

        registry.unregister(exe);
        assert!(!registry.status(exe).ours);
        assert_eq!(reg::get(&registry.magnet_command(), "").as_deref(), Some(other), "the program that was there is back");
        assert_eq!(reg::get(&registry.at("Classes\\Vendyr.Magnet\\shell\\open\\command"), ""), None);
        assert_eq!(reg::get(&registry.at("Classes\\.torrent"), ""), None);
        assert_eq!(reg::get(&registry.at("RegisteredApplications"), "Vendyr"), None);

        // .torrent keys that another program also uses are left standing
        registry.register(exe).unwrap();
        reg::set(&registry.at("Classes\\.torrent\\OpenWithProgids"), "Other.Torrent", "").unwrap();
        registry.unregister(exe);
        assert_eq!(reg::get(&registry.at("Classes\\.torrent\\OpenWithProgids"), "Other.Torrent").as_deref(), Some(""));
        assert_eq!(reg::get(&registry.at("Classes\\.torrent\\OpenWithProgids"), "Vendyr.Torrent"), None);
        // and with nothing else in them they go, so no empty keys are left behind
        reg::delete_value(&registry.at("Classes\\.torrent\\OpenWithProgids"), "Other.Torrent");
        registry.register(exe).unwrap();
        assert!(reg::exists(&registry.at("Classes\\.torrent\\OpenWithProgids")));
        registry.unregister(exe);
        assert!(!reg::exists(&registry.at("Classes\\.torrent\\OpenWithProgids")));
        assert!(!reg::exists(&registry.at("Classes\\.torrent")));

        // with nothing there before, the entry goes altogether
        reg::delete_tree(&registry.at("Classes\\magnet"));
        registry.register(exe).unwrap();
        registry.unregister(exe);
        assert_eq!(reg::get(&registry.magnet_command(), ""), None);

        reg::delete_tree(&base);
    }

    #[test]
    fn links_handed_over_are_read_once_in_order() {
        let dir = std::env::temp_dir().join(format!("vendyr-inbox-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(take_in(&dir).is_empty(), "nothing handed over yet");
        leave_in(&dir, "magnet:?xt=urn:btih:one").unwrap();
        leave_in(&dir, "  magnet:?xt=urn:btih:two  ").unwrap();
        assert_eq!(take_in(&dir), ["magnet:?xt=urn:btih:one", "magnet:?xt=urn:btih:two"]);
        assert!(take_in(&dir).is_empty(), "each link is given out once");
        leave_in(&dir, "magnet:?xt=urn:btih:three").unwrap();
        assert_eq!(take_in(&dir), ["magnet:?xt=urn:btih:three"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
