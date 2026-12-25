use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use tauri::http::{header, Method, Request, Response, StatusCode};

const MAX_CHUNK: u64 = 2 * 1024 * 1024; // 2 MB cap per open-ended Range response

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next()? == key {
            let val = it.next().unwrap_or("");
            return urlencoding::decode(val).ok().map(|s| s.into_owned());
        }
    }
    None
}

fn parse_range(header_val: &str, file_size: u64) -> Option<(u64, u64)> {
    let val = header_val.strip_prefix("bytes=")?.trim();
    let (start_s, end_s) = val.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        let start = file_size.saturating_sub(suffix);
        return Some((start, file_size.saturating_sub(1)));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= file_size {
        return None;
    }
    let end = if end_s.is_empty() {
        (start + MAX_CHUNK - 1).min(file_size - 1)
    } else {
        end_s.parse::<u64>().ok()?.min(file_size - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn cors_response(status: StatusCode, body: Vec<u8>) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, OPTIONS")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "Range, Content-Type")
        .header(header::ACCEPT_RANGES, "bytes")
        .body(body)
        .unwrap()
}

fn is_allowed_media(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("mp4") | Some("m4v") | Some("png") | Some("jpg") | Some("jpeg") | Some("webp")
    )
}

pub fn handle_request(req: Request<Vec<u8>>) -> Response<Vec<u8>> {
    if req.method() == Method::OPTIONS {
        return cors_response(StatusCode::NO_CONTENT, Vec::new());
    }

    let query = req.uri().query().unwrap_or("");
    let Some(raw_path) = query_param(query, "p") else {
        return cors_response(StatusCode::BAD_REQUEST, b"missing path".to_vec());
    };
    let path = Path::new(&raw_path);
    if !is_allowed_media(path) {
        return cors_response(StatusCode::FORBIDDEN, b"forbidden file type".to_vec());
    }
    let Ok(mut file) = File::open(path) else {
        return cors_response(StatusCode::NOT_FOUND, b"not found".to_vec());
    };
    let Ok(meta) = file.metadata() else {
        return cors_response(StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
    };
    let file_size = meta.len();
    let mime = mime_for(path);

    if let Some(range_val) = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some((start, end)) = parse_range(range_val, file_size) {
            let len = end - start + 1;
            let mut buf = vec![0u8; len as usize];
            if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut buf).is_err() {
                return cors_response(StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
            }
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, mime)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", start, end, file_size),
                )
                .header(header::CONTENT_LENGTH, len.to_string())
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .header(header::ACCESS_CONTROL_EXPOSE_HEADERS, "Content-Range, Accept-Ranges, Content-Length")
                .body(buf)
                .unwrap();
        }
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{}", file_size))
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(Vec::new())
            .unwrap();
    }

    // No Range header: return full file if small (e.g. thumb.png), or first chunk for huge videos.
    let mut buf = Vec::with_capacity(file_size.min(MAX_CHUNK) as usize);
    if file_size <= 8 * 1024 * 1024 || mime.starts_with("image/") {
        if file.read_to_end(&mut buf).is_err() {
            return cors_response(StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, buf.len().to_string())
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(buf)
            .unwrap();
    }

    let end = (MAX_CHUNK - 1).min(file_size - 1);
    buf.resize((end + 1) as usize, 0);
    if file.read_exact(&mut buf).is_err() {
        return cors_response(StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
    }
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_RANGE, format!("bytes 0-{}/{}", end, file_size))
        .header(header::CONTENT_LENGTH, buf.len().to_string())
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(buf)
        .unwrap()
}

pub fn media_url(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let encoded = urlencoding::encode(&raw);
    #[cfg(target_os = "windows")]
    {
        format!("http://teslacam.localhost/?p={}", encoded)
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("teslacam://localhost/?p={}", encoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_range() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=900-5000", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=0-", 1000), Some((0, 999)));
        assert_eq!(
            parse_range("bytes=100-", 10 * 1024 * 1024),
            Some((100, 100 + MAX_CHUNK - 1))
        );
        assert_eq!(parse_range("bytes=-200", 1000), Some((800, 999)));
        assert_eq!(parse_range("bytes=-5000", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-1001", 1000), None);
        assert_eq!(parse_range("bytes=500-100", 1000), None);
        assert_eq!(parse_range("items=0-10", 1000), None);
    }

    #[test]
    fn test_query_param_and_allowed_media() {
        assert_eq!(
            query_param("foo=1&p=D%3A%5CTeslaCam%5Cclip.mp4&bar=2", "p"),
            Some("D:\\TeslaCam\\clip.mp4".to_string())
        );
        assert_eq!(query_param("foo=1", "p"), None);

        assert!(is_allowed_media(Path::new("clip.MP4")));
        assert!(is_allowed_media(Path::new("thumb.png")));
        assert!(!is_allowed_media(Path::new("event.json")));
        assert!(!is_allowed_media(Path::new("notes.txt")));
    }
}
