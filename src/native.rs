//! Tiny native Win32 dialogs: a folder picker and a file picker, with zero
//! extra dependencies (raw FFI to shell32 / comdlg32).

/// Show a "browse for folder" dialog. Returns the chosen path, or None when
/// the user cancels or the platform is not Windows.
#[cfg(windows)]
pub fn pick_folder(title: &str) -> Option<String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
    const BIF_NEWDIALOGSTYLE: u32 = 0x0000_0040;
    const BIF_EDITBOX: u32 = 0x0000_0010;

    #[repr(C)]
    #[allow(dead_code)]
    struct BrowseInfoW {
        hwnd_owner: *mut c_void,
        pidl_root: *mut c_void,
        psz_display_name: *mut u16,
        lpsz_title: *const u16,
        ul_flags: u32,
        lp_image: *mut c_void,
        lpfn: extern "system" fn(*mut c_void, u32, isize, isize) -> isize,
        param: *mut c_void,
    }

    extern "system" {
        fn SHBrowseForFolderW(lpbi: *const BrowseInfoW) -> *mut c_void;
        fn SHGetPathFromIDListW(pidl: *mut c_void, path: *mut u16) -> i32;
        fn CoTaskMemFree(pv: *const c_void);
    }

    extern "system" fn callback(_hwnd: *mut c_void, _msg: u32, _p1: isize, _p2: isize) -> isize {
        // BFFM_INITIALIZED / BFFM_SELCHANGING: always allow selection.
        1
    }

    let title_w: Vec<u16> = std::ffi::OsStr::new(title)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut bi = BrowseInfoW {
        hwnd_owner: std::ptr::null_mut(),
        pidl_root: std::ptr::null_mut(),
        psz_display_name: std::ptr::null_mut(),
        lpsz_title: title_w.as_ptr(),
        ul_flags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
        lp_image: std::ptr::null_mut(),
        lpfn: callback,
        param: std::ptr::null_mut(),
    };

    let pidl = unsafe { SHBrowseForFolderW(&bi) };
    if pidl.is_null() {
        return None;
    }
    let mut path = [0u16; 512];
    let ok = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
    unsafe { CoTaskMemFree(pidl) };
    if ok == 0 {
        return None;
    }
    let s = std::ffi::OsString::from_wide(
        path.iter()
            .copied()
            .take_while(|&c| c != 0)
            .collect::<Vec<_>>()
            .as_slice(),
    )
    .into_string()
    .ok()?;
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Show an "open file" dialog limited to the given wildcard filter.
#[cfg(windows)]
pub fn pick_file(title: &str, filter: &str) -> Option<String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    const OFN_EXPLORER: u32 = 0x0008_0000;
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_HIDEREADONLY: u32 = 0x0000_0004;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: *mut c_void,
        h_instance: *mut c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *const u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *const u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        cust_data: *mut c_void,
        lpfn_hook: *const c_void,
        lp_template_name: *const u16,
    }

    extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
    }

    fn wide_with_double_null(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    // Filter format: "Display\0pattern\0Display\0pattern\0\0"
    let mut filter_w: Vec<u16> = std::ffi::OsStr::new(filter)
        .encode_wide()
        .collect::<Vec<_>>();
    if filter_w.last() != Some(&0) {
        filter_w.push(0);
    }
    filter_w.push(0);

    let title_w = wide_with_double_null(title);
    let mut file_buf = vec![0u16; 1024];

    let mut ofn = OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: std::ptr::null_mut(),
        h_instance: std::ptr::null_mut(),
        lpstr_filter: filter_w.as_ptr(),
        lpstr_custom_filter: std::ptr::null(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: std::ptr::null(),
        n_max_file_title: 0,
        lpstr_initial_dir: std::ptr::null(),
        lpstr_title: title_w.as_ptr(),
        flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: std::ptr::null(),
        cust_data: std::ptr::null_mut(),
        lpfn_hook: std::ptr::null(),
        lp_template_name: std::ptr::null(),
    };

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = file_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(file_buf.len());
    let s = String::from_utf16_lossy(&file_buf[..end]);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// File patterns out of a Windows-style filter such as `*.png;*.jpg`.
/// A filter that matches everything yields none, meaning "do not filter".
#[cfg_attr(windows, allow(dead_code))]
fn filter_patterns(filter: &str) -> Vec<String> {
    filter
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "*" && *p != "*.*")
        .map(str::to_string)
        .collect()
}

/// What to pass a file dialog to offer only programs. Windows knows them by
/// their extension; elsewhere any file may be one.
pub const PROGRAM_FILTER: &str = if cfg!(windows) { "*.exe" } else { "*" };

/// Show a folder in the desktop's own file manager. The error says which
/// program was missing, since on Linux that is something the user can fix.
pub fn open_folder(dir: &str) -> Result<(), String> {
    let program = desktop_opener();
    std::process::Command::new(program)
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|_| format!("Could not open the folder: {program} is not available."))
}

/// Open a web page in the default browser. Only `https` addresses are
/// passed on: the same programs that open a page will run a file.
pub fn open_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") || url.contains(char::is_whitespace) {
        return Err("Not opening that: it is not a web address.".to_string());
    }
    let program = desktop_opener();
    std::process::Command::new(program)
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|_| format!("Could not open the page: {program} is not available. It is at {url}"))
}

/// The desktop's own "open this" program.
fn desktop_opener() -> &'static str {
    if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    }
}

/// Why Browse cannot work right now, if it cannot. Windows always has its
/// own dialog; elsewhere one of two small helper programs is needed.
#[cfg(windows)]
pub fn picker_hint() -> Option<&'static str> {
    None
}

#[cfg(not(windows))]
pub fn picker_hint() -> Option<&'static str> {
    if dialog_tool().is_some() {
        None
    } else {
        Some("Browse needs zenity or kdialog. Install one of them and try again.")
    }
}

/// The helper program that draws file dialogs here: GNOME's, or KDE's.
#[cfg(not(windows))]
fn dialog_tool() -> Option<&'static str> {
    ["zenity", "kdialog"].into_iter().find(|tool| {
        std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).any(|dir| dir.join(tool).is_file()))
            .unwrap_or(false)
    })
}

/// Run a dialog and take the path it prints. A cancelled dialog exits
/// non-zero and prints nothing.
#[cfg(not(windows))]
fn run_dialog(cmd: &mut std::process::Command) -> Option<String> {
    let out = cmd.stderr(std::process::Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    (!path.is_empty()).then_some(path)
}

#[cfg(not(windows))]
fn start_dir() -> String {
    std::env::var("HOME").unwrap_or_else(|_| ".".to_string())
}

/// Show a "choose a folder" dialog.
#[cfg(not(windows))]
pub fn pick_folder(title: &str) -> Option<String> {
    use std::process::Command;
    match dialog_tool()? {
        // Start in the home folder. Left to itself the dialog opens on
        // "Recent", where nothing is selected and OK is greyed out.
        "zenity" => run_dialog(Command::new("zenity").args([
            "--file-selection",
            "--directory",
            &format!("--title={title}"),
            &format!("--filename={}/", start_dir()),
        ])),
        _ => run_dialog(Command::new("kdialog").args([
            "--title",
            title,
            "--getexistingdirectory",
            &start_dir(),
        ])),
    }
}

/// Show an "open file" dialog limited to the given wildcard filter.
#[cfg(not(windows))]
pub fn pick_file(title: &str, filter: &str) -> Option<String> {
    use std::process::Command;
    let patterns = filter_patterns(filter).join(" ");
    match dialog_tool()? {
        "zenity" => {
            let mut cmd = Command::new("zenity");
            cmd.args([
                "--file-selection",
                &format!("--title={title}"),
                &format!("--filename={}/", start_dir()),
            ]);
            if !patterns.is_empty() {
                cmd.arg(format!("--file-filter={patterns}"));
            }
            run_dialog(&mut cmd)
        }
        _ => {
            let mut cmd = Command::new("kdialog");
            cmd.args(["--title", title, "--getopenfilename", &start_dir()]);
            if !patterns.is_empty() {
                cmd.arg(patterns);
            }
            run_dialog(&mut cmd)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::filter_patterns;

    #[test]
    fn a_windows_style_filter_is_split_into_its_patterns() {
        assert_eq!(
            filter_patterns("*.png;*.jpg; *.jpeg ;*.webp"),
            ["*.png", "*.jpg", "*.jpeg", "*.webp"]
        );
        assert_eq!(filter_patterns("*.wvd"), ["*.wvd"]);
    }

    #[test]
    fn a_filter_that_matches_everything_means_no_filter() {
        assert!(filter_patterns("*").is_empty());
        assert!(filter_patterns("*.*").is_empty());
        assert!(filter_patterns("").is_empty());
        assert!(filter_patterns(super::PROGRAM_FILTER).len() <= 1);
    }
}
