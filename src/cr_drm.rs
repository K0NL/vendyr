//! Widevine CDM integration: PSSH -> license challenge -> content keys.

use crate::cr_auth::AuthClient;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use widevine::{Cdm, Device, LicenseType, Pssh};

/// Locate a .wvd device file: --wvd flag, vendyr.json, exe dir, or cwd.
pub fn find_wvd(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        let path = PathBuf::from(p);
        if path.exists() {
            return Ok(path);
        }
        return Err(format!("wvd file not found: {p}"));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
            // where the bundled devices are unpacked
            candidates.push(dir.join("cdms"));
        }
    }
    // the app's own folder, when that is not beside the executable
    let own = crate::config::config_path();
    candidates.push(own.join("cdms"));
    candidates.push(own);
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.clone());
        candidates.push(cwd.join("cdms"));
    }
    for dir in candidates {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("wvd")) == Some(true) {
                    return Ok(path);
                }
            }
        }
    }
    Err("no .wvd device file found (place one next to the program or pass --wvd)".into())
}

/// Fetch decrypted content keys for an episode.
///
/// Returns (kid, key) pairs for every content key in the license.
pub async fn get_content_keys(
    auth: &AuthClient,
    pssh_b64: &str,
    content_id: &str,
    video_token: &str,
    license_url: &str,
    wvd_path: &Path,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
    let wvd = wvd_path.to_path_buf();
    let pssh_str = pssh_b64.to_string();
    let token = auth.token().await?;
    let (challenge, request) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, widevine::CdmLicenseRequest), String> {
        let file = File::open(&wvd).map_err(|e| format!("cannot open {}: {e}", wvd.display()))?;
        let device = Device::read_wvd(BufReader::new(file)).map_err(|e| format!("bad wvd file: {e}"))?;
        let cdm = Cdm::new(device);
        let pssh = Pssh::from_b64(&pssh_str).map_err(|e| format!("bad pssh: {e}"))?;
        let request = cdm
            .open()
            .get_license_request(pssh, LicenseType::STREAMING)
            .map_err(|e| format!("license request failed: {e}"))?;
        let challenge = request.challenge().map_err(|e| format!("challenge failed: {e}"))?;
        Ok((challenge, request))
    })
    .await
    .map_err(|e| format!("wvd task panicked: {e}"))??;

    // Send the license request with Crunchyroll's required headers.
    // The endpoint comes from the playback response (drm.drmUrl); the old
    // cenc.widevine.com host no longer exists.
    let endpoint = if license_url.trim().is_empty() {
        "https://www.crunchyroll.com/license/v1/license/widevine?specconform=true"
    } else {
        license_url.trim()
    };
    let resp = auth
        .http()
        .post(endpoint)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("Content-Type", "application/octet-stream")
        .header("X-Cr-Content-Id", content_id)
        .header("X-Cr-Video-Token", video_token)
        .header("Origin", "https://static.crunchyroll.com")
        .body(challenge)
        .send()
        .await
        .map_err(|e| format!("license request send failed: {e}"))?;

    let status = resp.status();
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&bytes).to_string();
        return Err(format!("license request failed: HTTP {0}: {1}", status.as_u16(), truncate(&text)));
    }

    // CR's license endpoint returns the raw WVD license protobuf. Some
    // setups wrap it in JSON ({"license": "<base64>"}) — support both.
    use base64::Engine;
    let license: Vec<u8> = if bytes.first() == Some(&b'{') {
        #[derive(serde::Deserialize)]
        struct LicenseResponse {
            #[serde(default)]
            license: String,
        }
        let text = String::from_utf8_lossy(&bytes).to_string();
        let parsed: LicenseResponse = serde_json::from_str(&text)
            .map_err(|e| format!("bad license response: {0}\n{1}", e, truncate(&text)))?;
        base64::engine::general_purpose::STANDARD
            .decode(parsed.license.trim())
            .map_err(|e| format!("license blob not valid base64: {e}"))?
    } else {
        bytes.to_vec()
    };

    // Decrypt keys with the CDM. `request` was moved out of the blocking task
    // closure result above, so rebuild via the returned pieces:
    let keys = decrypt_license(&request, &license)?;
    Ok(keys)
}

fn decrypt_license(
    request: &widevine::CdmLicenseRequest,
    license: &[u8],
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
    let keyset = request
        .get_keys(license)
        .map_err(|e| format!("key decryption failed: {e}"))?;
    let mut out = Vec::new();
    for key in keyset.of_type(widevine::KeyType::CONTENT) {
        out.push((key.kid.to_vec(), key.key.clone()));
    }

    if out.is_empty() { return Err("license contained no usable keys".into()); }
    Ok(out)
}

fn truncate(s: &str) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(300).collect();
    if chars.next().is_some() { head + "..." } else { head }
}
