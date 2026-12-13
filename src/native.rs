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

/// The Win32 pieces behind [`notify`] and [`window_in_front`].
#[cfg(windows)]
mod shell {
    use std::ffi::c_void;

    pub type Hwnd = *mut c_void;

    #[repr(C)]
    pub struct Guid(pub u32, pub u16, pub u16, pub [u8; 8]);

    /// NOTIFYICONDATAW, in full: the shell checks its size.
    #[repr(C)]
    pub struct NotifyIconData {
        pub size: u32,
        pub hwnd: Hwnd,
        pub id: u32,
        pub flags: u32,
        pub callback_message: u32,
        pub icon: *mut c_void,
        pub tip: [u16; 128],
        pub state: u32,
        pub state_mask: u32,
        pub info: [u16; 256],
        pub timeout_or_version: u32,
        pub info_title: [u16; 64],
        pub info_flags: u32,
        pub guid: Guid,
        pub balloon_icon: *mut c_void,
    }

    #[repr(C)]
    pub struct FlashInfo {
        pub size: u32,
        pub hwnd: Hwnd,
        pub flags: u32,
        pub count: u32,
        pub timeout: u32,
    }

    pub const NIM_ADD: u32 = 0;
    pub const NIM_MODIFY: u32 = 1;
    pub const NIM_DELETE: u32 = 2;
    pub const NIF_ICON: u32 = 0x2;
    pub const NIF_TIP: u32 = 0x4;
    pub const NIF_INFO: u32 = 0x10;
    pub const NIIF_USER: u32 = 0x4;
    pub const NIIF_LARGE_ICON: u32 = 0x20;
    pub const GW_OWNER: u32 = 4;
    pub const FLASHW_TRAY: u32 = 0x2;
    pub const FLASHW_TIMERNOFG: u32 = 0xC;
    /// Which tray icon is ours, among any this program might add.
    pub const ICON_ID: u32 = 0x5645_4E44;

    #[link(name = "shell32")]
    extern "system" {
        pub fn Shell_NotifyIconW(message: u32, data: *const NotifyIconData) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn EnumWindows(each: extern "system" fn(Hwnd, isize) -> i32, param: isize) -> i32;
        pub fn GetWindowThreadProcessId(hwnd: Hwnd, process: *mut u32) -> u32;
        pub fn IsWindowVisible(hwnd: Hwnd) -> i32;
        pub fn GetWindow(hwnd: Hwnd, which: u32) -> Hwnd;
        pub fn GetForegroundWindow() -> Hwnd;
        pub fn LoadIconW(instance: *mut c_void, name: *const u16) -> *mut c_void;
        pub fn FlashWindowEx(info: *const FlashInfo) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetCurrentProcessId() -> u32;
        pub fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    extern "system" fn pick_ours(hwnd: Hwnd, found: isize) -> i32 {
        unsafe {
            let mut process = 0u32;
            GetWindowThreadProcessId(hwnd, &mut process);
            let ours = process == GetCurrentProcessId();
            if ours && IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER).is_null() {
                *(found as *mut Hwnd) = hwnd;
                return 0; // stop looking
            }
        }
        1
    }

    /// This program's own main window: visible, top-level, with no owner.
    pub fn main_window() -> Option<Hwnd> {
        let mut found: Hwnd = std::ptr::null_mut();
        unsafe {
            EnumWindows(pick_ours, &mut found as *mut Hwnd as isize);
        }
        (!found.is_null()).then_some(found)
    }

    pub fn blank(hwnd: Hwnd) -> NotifyIconData {
        NotifyIconData {
            size: std::mem::size_of::<NotifyIconData>() as u32,
            hwnd,
            id: ICON_ID,
            flags: 0,
            callback_message: 0,
            icon: std::ptr::null_mut(),
            tip: [0; 128],
            state: 0,
            state_mask: 0,
            info: [0; 256],
            timeout_or_version: 0,
            info_title: [0; 64],
            info_flags: 0,
            guid: Guid(0, 0, 0, [0; 8]),
            balloon_icon: std::ptr::null_mut(),
        }
    }

    /// Copy text into a fixed field, cut to fit and always ended.
    pub fn fill(field: &mut [u16], text: &str) {
        let room = field.len() - 1;
        for (slot, unit) in field.iter_mut().zip(text.encode_utf16().take(room)) {
            *slot = unit;
        }
    }
}

/// Whether a window put at this spot would have its title bar on a monitor
/// that is connected now. A second monitor can sit to the left of or above
/// the main one, where coordinates are negative, so the numbers alone cannot
/// say; Windows is asked instead.
#[cfg(windows)]
pub fn on_a_screen(x: i32, y: i32, width: i32) -> bool {
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn MonitorFromRect(rect: *const Rect, flags: u32) -> *mut std::ffi::c_void;
    }
    // the strip a title bar occupies: enough of it showing to drag the window by
    let strip = Rect { left: x + 80, top: y, right: x + width.max(160) - 80, bottom: y + 30 };
    // flag 0: no monitor is an answer, rather than the nearest one
    unsafe { !MonitorFromRect(&strip, 0).is_null() }
}

#[cfg(not(windows))]
pub fn on_a_screen(_x: i32, _y: i32, _width: i32) -> bool {
    true
}

/// The main monitor's usable area, taskbar excluded, as (x, y, width, height).
#[cfg(windows)]
pub fn work_area() -> Option<(i32, i32, i32, i32)> {
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(action: u32, param: u32, out: *mut Rect, flags: u32) -> i32;
    }
    let mut area = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    // 0x30: SPI_GETWORKAREA
    let ok = unsafe { SystemParametersInfoW(0x30, 0, &mut area, 0) } != 0;
    (ok && area.right > area.left && area.bottom > area.top)
        .then(|| (area.left, area.top, area.right - area.left, area.bottom - area.top))
}

#[cfg(not(windows))]
pub fn work_area() -> Option<(i32, i32, i32, i32)> {
    None
}

/// The window that has the user's attention right now, as a number to hand
/// back to [`step_back`]. 0: none.
#[cfg(windows)]
pub fn foreground_window() -> usize {
    unsafe { shell::GetForegroundWindow() as usize }
}

#[cfg(not(windows))]
pub fn foreground_window() -> usize {
    0
}

/// For test runs: put this program's window behind every other one and give
/// the keyboard back to `previous`, the window that had it before this
/// program opened, so a window opened to be looked at by a test does not
/// land on top of what the user is doing. False until the window exists.
#[cfg(windows)]
pub fn step_back(previous: usize) -> bool {
    extern "system" {
        fn SetWindowPos(hwnd: shell::Hwnd, after: shell::Hwnd, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        fn SetForegroundWindow(hwnd: shell::Hwnd) -> i32;
    }
    let Some(ours) = shell::main_window() else { return false };
    unsafe {
        // after HWND_BOTTOM (1); SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE
        SetWindowPos(ours, 1 as shell::Hwnd, 0, 0, 0, 0, 0x0001 | 0x0002 | 0x0010);
        if previous != 0 && previous != ours as usize {
            SetForegroundWindow(previous as shell::Hwnd);
        }
    }
    true
}

#[cfg(not(windows))]
pub fn step_back(_previous: usize) -> bool {
    true
}

/// Brings this program's window to the front, restoring it if it is
/// minimised. Windows may refuse to switch windows on the user; then the
/// taskbar button is lit instead.
#[cfg(windows)]
pub fn come_forward() {
    extern "system" {
        fn IsIconic(hwnd: shell::Hwnd) -> i32;
        fn ShowWindow(hwnd: shell::Hwnd, how: i32) -> i32;
        fn SetForegroundWindow(hwnd: shell::Hwnd) -> i32;
    }
    let Some(ours) = shell::main_window() else { return };
    unsafe {
        if IsIconic(ours) != 0 {
            ShowWindow(ours, 9); // SW_RESTORE
        }
        if SetForegroundWindow(ours) == 0 || shell::GetForegroundWindow() != ours {
            let info = shell::FlashInfo {
                size: std::mem::size_of::<shell::FlashInfo>() as u32,
                hwnd: ours,
                flags: 0x2 | 0xC, // the taskbar button, until the window is brought forward
                count: 0,
                timeout: 0,
            };
            shell::FlashWindowEx(&info);
        }
    }
}

#[cfg(not(windows))]
pub fn come_forward() {}

/// Whether this program's window is the one the user is looking at.
#[cfg(windows)]
pub fn window_in_front() -> bool {
    match shell::main_window() {
        Some(ours) => unsafe { shell::GetForegroundWindow() == ours },
        None => false,
    }
}

#[cfg(not(windows))]
pub fn window_in_front() -> bool {
    true
}

/// Tell Windows that something finished: a notification from the tray, and
/// the taskbar button lit until the window is next brought forward. Returns
/// whether Windows took the notification.
#[cfg(windows)]
pub fn notify(title: &str, body: &str) -> bool {
    use shell::*;
    let Some(hwnd) = main_window() else { return false };
    unsafe {
        // the program's own icon, which the build embeds as resource 1
        let mut icon = LoadIconW(GetModuleHandleW(std::ptr::null()), 1 as *const u16);
        if icon.is_null() {
            icon = LoadIconW(std::ptr::null_mut(), 32512 as *const u16); // the stock application icon
        }
        let mut data = blank(hwnd);
        data.flags = NIF_ICON | NIF_TIP | NIF_INFO;
        data.icon = icon;
        data.balloon_icon = icon;
        data.info_flags = NIIF_USER | NIIF_LARGE_ICON;
        fill(&mut data.tip, "Vendyr");
        fill(&mut data.info_title, title);
        fill(&mut data.info, body);
        let shown = Shell_NotifyIconW(NIM_ADD, &data) != 0 || Shell_NotifyIconW(NIM_MODIFY, &data) != 0;

        let flash = FlashInfo {
            size: std::mem::size_of::<FlashInfo>() as u32,
            hwnd,
            flags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            count: 3,
            timeout: 0,
        };
        FlashWindowEx(&flash);

        // The tray icon only exists to carry the notification, so it goes
        // once that has had time to be read.
        let window = hwnd as usize;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(15));
            let gone = blank(window as Hwnd);
            Shell_NotifyIconW(NIM_DELETE, &gone);
        });
        shown
    }
}

#[cfg(not(windows))]
pub fn notify(_title: &str, _body: &str) -> bool {
    false
}

#[cfg(all(test, windows, target_pointer_width = "64"))]
mod shell_tests {
    use super::shell::*;

    #[test]
    fn the_notification_record_is_the_size_windows_expects() {
        // the shell rejects a record whose size it does not recognise
        assert_eq!(std::mem::size_of::<NotifyIconData>(), 976);
        assert_eq!(std::mem::size_of::<FlashInfo>(), 32);
    }

    #[test]
    fn the_main_monitor_has_room_to_work_in() {
        let (_, _, width, height) = super::work_area().expect("a desktop has a work area");
        assert!(width >= 640 && height >= 400, "{width}x{height}");
    }

    #[test]
    fn a_spot_on_the_main_monitor_is_on_a_screen_and_one_far_away_is_not() {
        // the main monitor always has its corner at 0,0, whatever else is attached
        assert!(super::on_a_screen(26, 26, 1280));
        assert!(!super::on_a_screen(900_000, 900_000, 1280));
        assert!(!super::on_a_screen(-900_000, 26, 1280));
    }

    #[test]
    fn text_is_cut_to_fit_its_field_and_always_ended() {
        let mut field = [0xFFFFu16; 8];
        fill(&mut field, "a very long title indeed");
        assert_eq!(&field[..7], &"a very ".encode_utf16().collect::<Vec<_>>()[..]);
        let mut short = [0u16; 8];
        fill(&mut short, "ok");
        assert_eq!(short, [b'o' as u16, b'k' as u16, 0, 0, 0, 0, 0, 0]);
    }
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
