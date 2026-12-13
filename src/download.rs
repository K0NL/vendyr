//! Parallel fMP4 segment downloader with retries and bounded concurrency.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::progress;

/// Download `urls` into `dir`, keeping each file's last URL path component.
pub async fn download_segments(
    urls: &[String],
    dir: &Path,
    concurrency: usize,
    bearer: Option<&str>,
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;

    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;

    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let done = Arc::new(AtomicUsize::new(0));
    let total = urls.len();

    let mut tasks = Vec::with_capacity(total);
    for (i, url) in urls.iter().enumerate() {
        let url = url.clone();
        let sem = sem.clone();
        let done = done.clone();
        let client = client.clone();
        let dir = dir.to_path_buf();
        let bearer = bearer.map(|s| s.to_string());
        tasks.push(tokio::spawn(async move {
            let _permit = sem.acquire().await.unwrap();
            if progress::cancelled() {
                return;
            }
            if fetch_segment(&client, &url, &dir, bearer.as_deref(), i).await.is_ok() {
                let n = done.fetch_add(1, Ordering::SeqCst) + 1;
                progress::emit(progress::GuiEvent::Segment { done: n, total });
                progress::stage_progress(n as f32 / total.max(1) as f32);
                if n == total || n * 5 >= total {
                    println!("  segments: {n}/{total}");
                }
            }
        }));
    }
    for t in tasks {
        let _ = t.await;
    }

    progress::check_cancel()?;

    let mut missing = 0usize;
    for (i, url) in urls.iter().enumerate() {
        let name = segment_name(url, i);
        if !dir.join(name).exists() {
            missing += 1;
        }
    }
    if missing > 0 {
        return Err(format!("{missing} segments failed to download"));
    }
    Ok(())
}

/// Filename for a downloaded segment: strip query/fragment and anything the
/// filesystem rejects. Signed CDN urls embed `?t=exp=...` which must not end
/// up in the name.
pub fn segment_name(url: &str, index: usize) -> String {
    let base = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .next()
        .unwrap_or("segment.bin");
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || ".-_".contains(c) { c } else { '_' })
        .collect();
    let cleaned = cleaned.trim_matches('.').to_string();
    let cleaned = if cleaned.is_empty() { format!("segment_{index}.bin") } else { cleaned };
    // keep names unique per index in case several urls share a basename
    format!("{index:05}_{cleaned}")
}

async fn fetch_segment(
    client: &reqwest::Client,
    url: &str,
    dir: &Path,
    bearer: Option<&str>,
    index: usize,
) -> Result<(), String> {
    let name = segment_name(url, index);
    let dest = dir.join(name);
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1u64 << attempt)).await;
        }
        let mut req = client.get(url);
        if let Some(b) = bearer {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {b}"));
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    match resp.bytes().await {
                        Ok(bytes) => {
                            std::fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
                            progress::add_bytes(bytes.len() as u64);
                            return Ok(());
                        }
                        Err(e) => eprintln!("  segment read error: {e}"),
                    }
                } else if status.as_u16() == 404 {
                    return Err(format!("segment 404: {url}"));
                } else {
                    let body = String::from_utf8_lossy(&resp.bytes().await.unwrap_or_default())
                        .chars()
                        .take(200)
                        .collect::<String>();
                    eprintln!("  segment HTTP {}: {url} — {body}", status.as_u16());
                }
            }
            Err(e) => eprintln!("  segment error: {e} — {}", &url.chars().take(160).collect::<String>()),
        }
    }
    Err(format!("failed to download {url}"))
}

/// Concatenate files in order into one output file (streaming copy).
pub fn concat_files(files: &[std::path::PathBuf], out: &Path) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut dst = std::io::BufWriter::new(std::fs::File::create(out).map_err(|e| e.to_string())?);
    let mut buf = vec![0u8; 1 << 20];
    for f in files {
        let mut src = std::fs::File::open(f).map_err(|e| e.to_string())?;
        loop {
            let n = src.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        }
    }
    dst.flush().map_err(|e| e.to_string())?;
    Ok(())
}
