use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{w, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

#[derive(Clone, Debug, PartialEq)]
pub enum Source { Pexels, Pixabay }

#[derive(Clone, Debug)]
pub struct Hit {
    pub source: Source, pub id: String, pub thumb: String, pub video: String,
    pub w: u32, pub h: u32, pub secs: u32, pub author: String, pub page: String,
}

struct Handle(*mut core::ffi::c_void);
impl Drop for Handle {
    fn drop(&mut self) { if !self.0.is_null() { unsafe { let _ = WinHttpCloseHandle(self.0); } } }
}

struct HttpConn { req: Handle, _connect: Handle, _session: Handle, content_len: u64 }

fn open_connection(url: &str, extra_header: Option<&str>) -> Result<HttpConn, String> {
    let (host, port, path) = parse_url(url)?;
    let mut s_ptr = unsafe { WinHttpOpen(w!("Vire/1.0"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0) };
    if s_ptr.is_null() {
        s_ptr = unsafe { WinHttpOpen(w!("Vire/1.0"), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, PCWSTR::null(), PCWSTR::null(), 0) };
    }
    let session = Handle(s_ptr);
    if session.0.is_null() { return Err("Không thể mở WinHTTP session".into()); }

    unsafe { WinHttpSetTimeouts(session.0, 10000, 10000, 15000, 30000) }.map_err(|e| format!("WinHttpSetTimeouts: {e}"))?;
    let host_w: Vec<u16> = host.encode_utf16().chain(std::iter::once(0)).collect();
    let connect = Handle(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0) });
    if connect.0.is_null() { return Err(format!("Không thể kết nối đến host: {host}")); }

    let path_w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let req = Handle(unsafe {
        WinHttpOpenRequest(connect.0, w!("GET"), PCWSTR(path_w.as_ptr()), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE)
    });
    if req.0.is_null() { return Err("WinHttpOpenRequest thất bại".into()); }

    let headers_w: Option<Vec<u16>> = extra_header.map(|h| h.encode_utf16().collect());
    unsafe { WinHttpSendRequest(req.0, headers_w.as_deref(), None, 0, 0, 0) }.map_err(|e| format!("WinHttpSendRequest: {e}"))?;
    unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.map_err(|e| format!("WinHttpReceiveResponse: {e}"))?;

    let (mut status, mut slen) = (0u32, std::mem::size_of::<u32>() as u32);
    unsafe {
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(),
            Some(&mut status as *mut u32 as _), &mut slen, std::ptr::null_mut())
    }.map_err(|e| format!("WinHttpQueryHeaders status: {e}"))?;
    if status >= 400 { return Err(format!("HTTP {status}: Máy chủ từ chối yêu cầu")); }

    let (mut cl, mut clen) = (0u32, std::mem::size_of::<u32>() as u32);
    let content_len = if unsafe {
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(),
            Some(&mut cl as *mut u32 as _), &mut clen, std::ptr::null_mut())
    }.is_ok() { cl as u64 } else { 0 };

    Ok(HttpConn { req, _connect: connect, _session: session, content_len })
}

fn get_bytes_with_header(url: &str, header: Option<&str>) -> Result<Vec<u8>, String> {
    let conn = open_connection(url, header)?;
    let (mut out, mut buf) = (Vec::new(), [0u8; 8192]);
    loop {
        let mut read = 0u32;
        unsafe { WinHttpReadData(conn.req.0, buf.as_mut_ptr() as _, buf.len() as u32, &mut read) }
            .map_err(|e| format!("WinHttpReadData: {e}"))?;
        if read == 0 { break; }
        out.extend_from_slice(&buf[..read as usize]);
    }
    Ok(out)
}

pub fn get_bytes(url: &str) -> Result<Vec<u8>, String> { get_bytes_with_header(url, None) }

pub fn download(url: &str, dest: &Path, progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<(), String> {
    let conn = open_connection(url, None)?;
    let mut part = dest.as_os_str().to_os_string();
    part.push(".part");
    let part_path = Path::new(&part);
    let mut file = std::fs::File::create(part_path).map_err(|e| format!("Tạo file tạm {:?}: {e}", part_path))?;
    let (mut done, mut buf) = (0u64, [0u8; 64 * 1024]);
    progress(0, conn.content_len);

    let res = (|| -> Result<(), String> {
        loop {
            if cancel.load(Ordering::Relaxed) { return Err("Đã hủy tải xuống".into()); }
            let mut read = 0u32;
            unsafe { WinHttpReadData(conn.req.0, buf.as_mut_ptr() as _, buf.len() as u32, &mut read) }
                .map_err(|e| format!("WinHttpReadData: {e}"))?;
            if read == 0 { break; }
            use std::io::Write;
            file.write_all(&buf[..read as usize]).map_err(|e| format!("Ghi file: {e}"))?;
            done += read as u64;
            progress(done, conn.content_len);
        }
        use std::io::Write;
        file.flush().map_err(|e| format!("Flush file: {e}"))
    })();

    drop(file);
    if let Err(e) = res { let _ = std::fs::remove_file(part_path); return Err(e); }
    let _ = std::fs::remove_file(dest);
    std::fs::rename(part_path, dest).map_err(|e| format!("Đổi tên file về {:?}: {e}", dest))
}

fn parse_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url.strip_prefix("https://").ok_or_else(|| format!("Chỉ hỗ trợ HTTPS: {url}"))?;
    let (auth, path) = match rest.find('/') { Some(i) => (&rest[..i], &rest[i..]), None => (rest, "/") };
    let (host, port) = match auth.find(':') {
        Some(i) => (&auth[..i], auth[i + 1..].parse::<u16>().unwrap_or(443)),
        None => (auth, 443),
    };
    if host.is_empty() { return Err(format!("Host không hợp lệ: {url}")); }
    Ok((host.to_string(), port, path.to_string()))
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => { use std::fmt::Write; let _ = write!(out, "%{:02X}", b); }
        }
    }
    out
}

fn jstr(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn search(source: &Source, key: &str, query: &str, page: u32) -> Result<Vec<Hit>, String> {
    let q = url_encode(query);
    match source {
        Source::Pexels => {
            let url = format!("https://api.pexels.com/videos/search?query={q}&per_page=24&page={page}&orientation=landscape");
            let val: serde_json::Value = serde_json::from_slice(&get_bytes_with_header(&url, Some(&format!("Authorization: {key}")))?)
                .map_err(|e| format!("Lỗi JSON Pexels: {e}"))?;
            Ok(parse_pexels(&val))
        }
        Source::Pixabay => {
            let url = format!("https://pixabay.com/api/videos/?key={}&q={q}&per_page=24&page={page}&safesearch=true", url_encode(key));
            let val: serde_json::Value = serde_json::from_slice(&get_bytes_with_header(&url, None)?)
                .map_err(|e| format!("Lỗi JSON Pixabay: {e}"))?;
            Ok(parse_pixabay(&val))
        }
    }
}

pub fn parse_pexels(json: &serde_json::Value) -> Vec<Hit> {
    let mut hits = Vec::new();
    let videos = match json.get("videos").and_then(|v| v.as_array()) { Some(v) => v, None => return hits };
    for v in videos {
        let (id, thumb) = (jstr(v.get("id")), v.get("image").and_then(|s| s.as_str()).unwrap_or("").to_string());
        let (page, secs) = (v.get("url").and_then(|s| s.as_str()).unwrap_or("").to_string(), v.get("duration").and_then(|n| n.as_u64()).unwrap_or(0) as u32);
        let author = v.get("user").and_then(|u| u.get("name")).and_then(|s| s.as_str()).unwrap_or("").to_string();
        let files = match v.get("video_files").and_then(|f| f.as_array()) { Some(f) => f, None => continue };

        struct Cand<'a> { link: &'a str, w: u32, h: u32, mp4: bool }
        let mut cands = Vec::new();
        for f in files {
            let link = f.get("link").and_then(|s| s.as_str()).unwrap_or("");
            if link.is_empty() { continue; }
            let ft = f.get("file_type").and_then(|s| s.as_str()).unwrap_or("");
            let (w, h) = (f.get("width").and_then(|n| n.as_u64()).unwrap_or(0) as u32, f.get("height").and_then(|n| n.as_u64()).unwrap_or(0) as u32);
            cands.push(Cand { link, w, h, mp4: ft == "video/mp4" || link.contains(".mp4") });
        }
        if cands.is_empty() { continue; }

        let mp4s: Vec<&Cand> = cands.iter().filter(|c| c.mp4).collect();
        let pool = if !mp4s.is_empty() { mp4s } else { cands.iter().collect() };
        let chosen = pool.iter().filter(|c| c.w <= 1920 && c.w > 0).max_by_key(|c| c.w).or_else(|| pool.iter().min_by_key(|c| c.w));

        if let Some(c) = chosen {
            hits.push(Hit { source: Source::Pexels, id, thumb, video: c.link.to_string(), w: c.w, h: c.h, secs, author, page });
        }
    }
    hits
}

pub fn parse_pixabay(json: &serde_json::Value) -> Vec<Hit> {
    let mut hits = Vec::new();
    let items = match json.get("hits").and_then(|h| h.as_array()) { Some(h) => h, None => return hits };
    for item in items {
        let (id, page) = (jstr(item.get("id")), item.get("pageURL").and_then(|s| s.as_str()).unwrap_or("").to_string());
        let (secs, author) = (item.get("duration").and_then(|n| n.as_u64()).unwrap_or(0) as u32, item.get("user").and_then(|s| s.as_str()).unwrap_or("").to_string());
        let vids = match item.get("videos") { Some(v) => v, None => continue };

        let thumb = vids.get("medium").and_then(|m| m.get("thumbnail"))
            .or_else(|| vids.get("small").and_then(|s| s.get("thumbnail")))
            .or_else(|| vids.get("tiny").and_then(|t| t.get("thumbnail")))
            .and_then(|s| s.as_str()).unwrap_or("").to_string();

        let (l_url, l_w, l_h) = (vids.get("large").and_then(|l| l.get("url")).and_then(|s| s.as_str()).unwrap_or(""),
            vids.get("large").and_then(|l| l.get("width")).and_then(|n| n.as_u64()).unwrap_or(0) as u32,
            vids.get("large").and_then(|l| l.get("height")).and_then(|n| n.as_u64()).unwrap_or(0) as u32);
        let (m_url, m_w, m_h) = (vids.get("medium").and_then(|m| m.get("url")).and_then(|s| s.as_str()).unwrap_or(""),
            vids.get("medium").and_then(|m| m.get("width")).and_then(|n| n.as_u64()).unwrap_or(0) as u32,
            vids.get("medium").and_then(|m| m.get("height")).and_then(|n| n.as_u64()).unwrap_or(0) as u32);

        let (video, w, h) = if !l_url.is_empty() && l_w <= 1920 && l_w > 0 { (l_url.to_string(), l_w, l_h) }
            else if !m_url.is_empty() { (m_url.to_string(), m_w, m_h) }
            else if !l_url.is_empty() { (l_url.to_string(), l_w, l_h) }
            else { continue; };

        hits.push(Hit { source: Source::Pixabay, id, thumb, video, w, h, secs, author, page });
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pexels() {
        let raw = r#"{"videos":[{"id":101,"duration":15,"url":"https://pexels.com/v/101","image":"https://img/101.jpg","user":{"name":"Alice"},"video_files":[{"link":"https://cdn/4k.mp4","width":3840,"height":2160,"file_type":"video/mp4"},{"link":"https://cdn/1080p.mp4","width":1920,"height":1080,"file_type":"video/mp4"},{"link":"https://cdn/720p.mp4","width":1280,"height":720,"file_type":"video/mp4"}]}]}"#;
        let hits = parse_pexels(&serde_json::from_str(raw).unwrap());
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!(h.source, Source::Pexels);
        assert_eq!(h.id, "101");
        assert_eq!(h.video, "https://cdn/1080p.mp4");
        assert_eq!(h.w, 1920);
        assert_eq!(h.author, "Alice");
        assert_eq!(h.secs, 15);
    }

    #[test]
    fn test_parse_pixabay() {
        let raw = r#"{"hits":[{"id":202,"pageURL":"https://pixabay.com/v/202","duration":25,"user":"Bob","videos":{"large":{"url":"https://cdn/l.mp4","width":1920,"height":1080,"thumbnail":"https://img/l.jpg"},"medium":{"url":"https://cdn/m.mp4","width":1280,"height":720,"thumbnail":"https://img/m.jpg"}}}]}"#;
        let hits = parse_pixabay(&serde_json::from_str(raw).unwrap());
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!(h.source, Source::Pixabay);
        assert_eq!(h.id, "202");
        assert_eq!(h.video, "https://cdn/l.mp4");
        assert_eq!(h.thumb, "https://img/m.jpg");
        assert_eq!(h.w, 1920);
        assert_eq!(h.author, "Bob");
    }
}

#[cfg(test)]
mod live_tests {
    /// Needs internet: `cargo test --release live_ -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_search_without_key_is_refused() {
        let r = super::search(&super::Source::Pexels, "invalid-key", "rain", 1);
        println!("pexels with a bad key -> {:?}", r.as_ref().map(|v| v.len()));
        assert!(r.is_err());
        let b = super::get_bytes("https://images.pexels.com/videos/856973/free-video-856973.jpg?auto=compress&cs=tinysrgb&fit=crop&h=200&w=300");
        println!("public thumbnail -> {:?}", b.as_ref().map(|v| v.len()));
    }
}
