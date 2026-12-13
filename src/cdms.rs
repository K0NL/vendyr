//! The 11 real device CDMS collected from the VideoHelp
//! "Real Device CDMS" thread, embedded into the binary at compile time and
//! unpacked next to the executable on first run.

use std::path::PathBuf;

/// (display name, embedded bytes) for every bundled CDM.
pub const BUNDLED: &[(&str, &[u8])] = &[

    ("Samsung sm-a025g 929e205b", include_bytes!("../cdms/samsung_sm-a025g_929e205b.wvd")),
    ("Samsung sm-a037g 2568972c", include_bytes!("../cdms/samsung_sm-a037g_2568972c.wvd")),
    ("Samsung sm-a037g 412e38a5", include_bytes!("../cdms/samsung_sm-a037g_412e38a5.wvd")),
    ("Samsung sm-a125f e09f2dca", include_bytes!("../cdms/samsung_sm-a125f_e09f2dca.wvd")),
    ("Samsung sm-a137f 259267fb", include_bytes!("../cdms/samsung_sm-a137f_259267fb.wvd")),
    ("Samsung sm-a137f 5fbb546b", include_bytes!("../cdms/samsung_sm-a137f_5fbb546b.wvd")),
    ("Samsung sm-a137f 6653cefd", include_bytes!("../cdms/samsung_sm-a137f_6653cefd.wvd")),
    ("Samsung sm-a137f 8d9ce720", include_bytes!("../cdms/samsung_sm-a137f_8d9ce720.wvd")),
    ("Samsung sm-a137f bd7474b1", include_bytes!("../cdms/samsung_sm-a137f_bd7474b1.wvd")),
    ("Samsung sm-a145r 3da8a20e", include_bytes!("../cdms/samsung_sm-a145r_3da8a20e.wvd")),
    ("Samsung sm-a145r 9eea0715", include_bytes!("../cdms/samsung_sm-a145r_9eea0715.wvd")),
];

/// Directory where bundled CDMs are unpacked: `cdms` inside the app's own
/// folder, which is beside the executable wherever that can be written to.
pub fn bundled_dir() -> Option<PathBuf> {
    Some(crate::config::config_path().join("cdms"))
}

/// Make sure every bundled CDM exists on disk; write any that are missing.
/// Returns the number of CDMs available in [`bundled_dir`].
pub fn ensure_bundled() -> usize {
    let Some(dir) = bundled_dir() else { return 0 };
    let _ = std::fs::create_dir_all(&dir);
    for (name, bytes) in BUNDLED {
        let safe: String = name
            .chars()
            .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '(' || c == ')' || c == '.' { c } else { '_' })
            .collect();
        let path = dir.join(format!("{safe}.wvd"));
        if !path.exists() {
            let _ = std::fs::write(&path, bytes);
        }
    }
    count_available()
}

/// List the CDM files currently unpacked in [`bundled_dir`], as
/// (display name, absolute path) pairs sorted by name.
pub fn list_bundled() -> Vec<(String, PathBuf)> {
    let Some(dir) = bundled_dir() else { return Vec::new() };
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut items: Vec<(String, PathBuf)> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map(|x| x == "wvd").unwrap_or(false))
            .map(|e| {
                let name = e
                    .file_name()
                    .to_string_lossy()
                    .trim_end_matches(".wvd")
                    .replace('_', " ");
                (name, e.path())
            })
            .collect();
        items.sort();
        out.append(&mut items);
    }
    out
}

fn count_available() -> usize {
    list_bundled().len()
}
