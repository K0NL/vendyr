//! Watch while downloading: a small HTTP server on 127.0.0.1 that serves a
//! torrent's files to Veyra's network player. Reads go through rqbit's file
//! streams, which wait for missing pieces and move them to the front of the
//! download queue (32 MB ahead of each reader).
//!
//! Only this PC can connect (127.0.0.1), every path starts with a random
//! token, and a Host header that isn't this server is refused, so a web page
//! can't reach it through DNS tricks either.

use std::io::SeekFrom;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use librqbit::Session;
use librqbit::api::TorrentIdOrHash;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub(crate) struct Server {
    pub addr: SocketAddr,
    pub token: String,
}

impl Server {
    pub(crate) fn start(rt: &tokio::runtime::Runtime, session: Weak<Session>) -> Result<Server> {
        let listener = rt
            .block_on(TcpListener::bind(("127.0.0.1", 0)))
            .context("start the local stream server")?;
        let addr = listener.local_addr()?;
        let token: String = rand::random::<[u8; 16]>().iter().map(|b| format!("{b:02x}")).collect();
        let shared = Arc::new(Shared { session, token: token.clone(), port: addr.port() });
        rt.spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { continue };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _ = sock.set_nodelay(true);
                    let _ = serve(sock, shared).await;
                });
            }
        });
        Ok(Server { addr, token })
    }

    pub(crate) fn url(&self, id: usize, file: usize, name: &str) -> String {
        format!("http://{}/{}/{id}/{file}/{}", self.addr, self.token, encode(name))
    }
}

struct Shared {
    session: Weak<Session>,
    token: String,
    port: u16,
}

struct Request {
    method: String,
    path: String,
    host: Option<String>,
    range: Option<String>,
    close: bool,
}

/// One connection: requests one after another (FFmpeg keeps connections open).
async fn serve(sock: TcpStream, shared: Arc<Shared>) -> std::io::Result<()> {
    let (rd, mut wr) = sock.into_split();
    let mut rd = BufReader::new(rd);
    loop {
        let Some(req) = read_request(&mut rd).await? else { return Ok(()) };
        let keep = !req.close;
        match respond(&req, &shared, &mut wr).await {
            Ok(()) if keep => continue,
            _ => return Ok(()),
        }
    }
}

/// Reads one request head; None when the client closed the connection.
async fn read_request<R: tokio::io::AsyncBufRead + Unpin>(rd: &mut R) -> std::io::Result<Option<Request>> {
    let mut head = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = rd.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        if line == "\r\n" || line == "\n" {
            if head.is_empty() {
                continue; // stray blank line between requests
            }
            break;
        }
        head.push(line.trim_end().to_owned());
        if head.len() > 100 {
            return Err(std::io::Error::other("request head too long"));
        }
    }
    let mut first = head[0].split_whitespace();
    let method = first.next().unwrap_or("").to_owned();
    let path = first.next().unwrap_or("").to_owned();
    let version = first.next().unwrap_or("HTTP/1.0").to_owned();
    let mut req = Request { method, path, host: None, range: None, close: version == "HTTP/1.0" };
    for h in &head[1..] {
        let Some((k, v)) = h.split_once(':') else { continue };
        let v = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "host" => req.host = Some(v.to_ascii_lowercase()),
            "range" => req.range = Some(v.to_owned()),
            "connection" => {
                let v = v.to_ascii_lowercase();
                if v.contains("close") {
                    req.close = true;
                } else if v.contains("keep-alive") {
                    req.close = false;
                }
            }
            _ => {}
        }
    }
    Ok(Some(req))
}

async fn status(wr: &mut tokio::net::tcp::OwnedWriteHalf, code: &str, extra: &str) -> std::io::Result<()> {
    let msg = format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\n{extra}Connection: close\r\n\r\n");
    wr.write_all(msg.as_bytes()).await?;
    Err(std::io::Error::other(code.to_owned())) // ends the connection
}

async fn respond(req: &Request, shared: &Shared, wr: &mut tokio::net::tcp::OwnedWriteHalf) -> std::io::Result<()> {
    let port = shared.port;
    let host_ok = req.host.as_deref().is_some_and(|h| {
        [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].iter().any(|ok| ok == h)
    });
    if !host_ok {
        return status(wr, "403 Forbidden", "").await;
    }
    if req.method != "GET" && req.method != "HEAD" {
        return status(wr, "405 Method Not Allowed", "Allow: GET, HEAD\r\n").await;
    }
    let Some((id, file)) = route(&req.path, &shared.token) else {
        return status(wr, "404 Not Found", "").await;
    };
    let Some(session) = shared.session.upgrade() else {
        return status(wr, "503 Service Unavailable", "").await;
    };
    let Some(handle) = session.get(TorrentIdOrHash::Id(id)) else {
        return status(wr, "404 Not Found", "").await;
    };
    let Ok(Some((len, name))) = handle.with_metadata(|m| {
        m.file_infos.get(file).map(|f| (f.len, f.relative_filename.to_string_lossy().into_owned()))
    }) else {
        return status(wr, "404 Not Found", "").await;
    };

    let (start, end) = match parse_range(req.range.as_deref(), len) {
        Ok(r) => r,
        Err(()) => return status(wr, "416 Range Not Satisfiable", &format!("Content-Range: bytes */{len}\r\n")).await,
    };
    let partial = req.range.is_some();
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n",
        if partial { "206 Partial Content" } else { "200 OK" },
        mime(&name),
        end - start
    );
    if partial {
        head += &format!("Content-Range: bytes {start}-{}/{len}\r\n", end.saturating_sub(1));
    }
    head += if req.close { "Connection: close\r\n\r\n" } else { "Connection: keep-alive\r\n\r\n" };

    if req.method == "HEAD" || end == start {
        wr.write_all(head.as_bytes()).await?;
        return Ok(());
    }
    // Open the stream before the head goes out, so a torrent that can't stream
    // (removed, broken) gets an error status, not a cut-off body.
    let mut stream = match handle.clone().stream(file).await {
        Ok(s) => s,
        Err(_) => return status(wr, "503 Service Unavailable", "").await,
    };
    if start > 0 {
        stream.seek(SeekFrom::Start(start)).await?;
    }
    wr.write_all(head.as_bytes()).await?;
    let mut left = end - start;
    let mut buf = vec![0u8; 256 * 1024];
    while left > 0 {
        let want = buf.len().min(left as usize);
        let n = stream.read(&mut buf[..want]).await?;
        if n == 0 {
            return Err(std::io::Error::other("stream ended early"));
        }
        wr.write_all(&buf[..n]).await?;
        left -= n as u64;
    }
    Ok(())
}

/// "/<token>/<id>/<file>/<name>" -> (id, file).
fn route(path: &str, token: &str) -> Option<(usize, usize)> {
    let mut parts = path.trim_start_matches('/').split('/');
    if parts.next()? != token {
        return None;
    }
    let id = parts.next()?.parse().ok()?;
    let file = parts.next()?.parse().ok()?;
    Some((id, file))
}

/// The byte range to send, end exclusive. Err: unsatisfiable.
fn parse_range(range: Option<&str>, len: u64) -> Result<(u64, u64), ()> {
    let Some(r) = range else { return Ok((0, len)) };
    let spec = r.trim().strip_prefix("bytes=").ok_or(())?;
    let first = spec.split(',').next().ok_or(())?.trim();
    let (a, b) = first.split_once('-').ok_or(())?;
    let (start, end) = if a.is_empty() {
        // "-N": the last N bytes
        let n: u64 = b.parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        (len.saturating_sub(n), len)
    } else {
        let start: u64 = a.parse().map_err(|_| ())?;
        let end = if b.is_empty() { len } else { b.parse::<u64>().map_err(|_| ())?.saturating_add(1).min(len) };
        (start, end)
    };
    if start >= len || end <= start {
        return Err(());
    }
    Ok((start, end))
}

fn mime(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mkv" | "mka" | "mks" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "ts" | "m2ts" => "video/mp2t",
        "mov" => "video/quicktime",
        "ass" | "ssa" => "text/x-ssa",
        "srt" => "application/x-subrip",
        _ => "application/octet-stream",
    }
}

/// Percent-encodes a file name for the end of the URL (FFmpeg logs it and
/// guesses formats from its extension). Backslashes in torrent paths become '_'.
fn encode(name: &str) -> String {
    let name = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range(None, 100), Ok((0, 100)));
        assert_eq!(parse_range(Some("bytes=0-"), 100), Ok((0, 100)));
        assert_eq!(parse_range(Some("bytes=10-19"), 100), Ok((10, 20)));
        assert_eq!(parse_range(Some("bytes=90-200"), 100), Ok((90, 100)));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Ok((90, 100)));
        assert_eq!(parse_range(Some("bytes=0-9, 20-29"), 100), Ok((0, 10)));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=20-10"), 100), Err(()));
        assert_eq!(parse_range(Some("items=0-1"), 100), Err(()));
        assert_eq!(parse_range(Some("bytes=-0"), 100), Err(()));
    }

    #[test]
    fn routes() {
        assert_eq!(route("/abc/3/1/x.mkv", "abc"), Some((3, 1)));
        assert_eq!(route("/abd/3/1/x.mkv", "abc"), None);
        assert_eq!(route("/abc/x/1/x.mkv", "abc"), None);
    }

    #[test]
    fn names() {
        assert_eq!(encode("Show S1\\[Grp] Show - 01 (1080p).mkv"), "%5BGrp%5D%20Show%20-%2001%20%281080p%29.mkv");
        assert_eq!(mime("a.MKV"), "video/x-matroska");
    }
}
