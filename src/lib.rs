use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use wasi::exports::http::incoming_handler::Guest;
use wasi::http::types::{
    Fields, IncomingRequest, Method, OutgoingBody, OutgoingResponse, ResponseOutparam,
};

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub const MEDIA_BASE_URL_ENV: &str = "MEDIA_BASE_URL";
pub const PODCAST_TITLE_ENV: &str = "PODCAST_TITLE";
pub const PODCAST_LINK_ENV: &str = "PODCAST_LINK";
pub const PODCAST_DESCRIPTION_ENV: &str = "PODCAST_DESCRIPTION";
pub const BASE_PATH_ENV: &str = "BASE_PATH";
pub const FILES_ROOT: &str = "/files";

const MAX_WASI_STREAM_WRITE_BYTES: usize = 4096;
const RELEASE_DATE_ANCHOR_UNIX_SECS: i64 = 1_735_689_600; // 2025-01-01T00:00:00Z

#[derive(Debug, PartialEq, Eq)]
pub enum UrlBuildError {
    EmptyBaseUrl,
    EmptyDirectory,
    EmptyFileName,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliOverrides {
    pub media_base_url: Option<String>,
    pub podcast_title: Option<String>,
    pub podcast_link: Option<String>,
    pub podcast_description: Option<String>,
    pub base_path: Option<String>,
    pub print_config: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub media_base_url: String,
    pub podcast_title: String,
    pub podcast_link: String,
    pub podcast_description: String,
    pub base_path: String,
}

impl AppConfig {
    pub fn to_pretty_string(&self) -> String {
        format!(
            "Effective configuration:\n\
             - {MEDIA_BASE_URL_ENV}={}\n\
             - {PODCAST_TITLE_ENV}={}\n\
             - {PODCAST_LINK_ENV}={}\n\
             - {PODCAST_DESCRIPTION_ENV}={}\n\
             - {BASE_PATH_ENV}={}",
            self.media_base_url,
            self.podcast_title,
            self.podcast_link,
            self.podcast_description,
            self.base_path,
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    MissingOrEmpty(&'static str),
}

impl core::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingOrEmpty(name) => {
                write!(
                    f,
                    "required configuration '{name}' is missing or empty (set env var or CLI override)"
                )
            }
        }
    }
}

fn get_required_value(
    cli_value: &Option<String>,
    env_name: &'static str,
    get_env: &impl Fn(&str) -> Option<String>,
) -> Result<String, ConfigError> {
    let candidate = cli_value
        .as_deref()
        .map(str::to_owned)
        .or_else(|| get_env(env_name));

    match candidate {
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(ConfigError::MissingOrEmpty(env_name))
            } else {
                Ok(trimmed.to_owned())
            }
        }
        None => Err(ConfigError::MissingOrEmpty(env_name)),
    }
}

pub fn normalize_base_path(raw: &str) -> String {
    let segments: Vec<&str> = raw
        .trim()
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        String::new()
    } else {
        format!("/{}", segments.join("/"))
    }
}

pub fn load_config_from_sources(
    cli: &CliOverrides,
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<AppConfig, ConfigError> {
    let raw_base_path = cli
        .base_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| get_env(BASE_PATH_ENV))
        .unwrap_or_default();

    Ok(AppConfig {
        media_base_url: get_required_value(&cli.media_base_url, MEDIA_BASE_URL_ENV, &get_env)?,
        podcast_title: get_required_value(&cli.podcast_title, PODCAST_TITLE_ENV, &get_env)?,
        podcast_link: get_required_value(&cli.podcast_link, PODCAST_LINK_ENV, &get_env)?,
        podcast_description: get_required_value(
            &cli.podcast_description,
            PODCAST_DESCRIPTION_ENV,
            &get_env,
        )?,
        base_path: normalize_base_path(&raw_base_path),
    })
}

pub fn load_config_from_env(cli: &CliOverrides) -> Result<AppConfig, ConfigError> {
    load_config_from_sources(cli, |name| std::env::var(name).ok())
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

fn should_include_directory_name(name: &str) -> bool {
    !name.is_empty() && !is_hidden_name(name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioFile {
    name: String,
    size_bytes: u64,
}

fn audio_mime_type(name: &str) -> Option<&'static str> {
    if is_hidden_name(name) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".mp3") {
        Some("audio/mpeg")
    } else if lower.ends_with(".m4a") || lower.ends_with(".m4b") {
        Some("audio/mp4")
    } else if lower.ends_with(".aac") {
        Some("audio/aac")
    } else if lower.ends_with(".ogg") {
        Some("audio/ogg")
    } else if lower.ends_with(".opus") {
        Some("audio/opus")
    } else if lower.ends_with(".flac") {
        Some("audio/flac")
    } else {
        None
    }
}

fn is_audio_file(name: &str) -> bool {
    audio_mime_type(name).is_some()
}

fn natural_cmp(a: &str, b: &str) -> core::cmp::Ordering {
    let mut a_bytes = a.as_bytes();
    let mut b_bytes = b.as_bytes();

    while !a_bytes.is_empty() && !b_bytes.is_empty() {
        if a_bytes[0].is_ascii_digit() && b_bytes[0].is_ascii_digit() {
            let a_end = a_bytes
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(a_bytes.len());
            let b_end = b_bytes
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(b_bytes.len());

            let a_num = &a_bytes[..a_end];
            let b_num = &b_bytes[..b_end];

            let a_sig = a_num
                .iter()
                .position(|&c| c != b'0')
                .map_or(&b""[..], |i| &a_num[i..]);
            let b_sig = b_num
                .iter()
                .position(|&c| c != b'0')
                .map_or(&b""[..], |i| &b_num[i..]);

            let cmp = a_sig
                .len()
                .cmp(&b_sig.len())
                .then_with(|| a_sig.cmp(b_sig))
                .then_with(|| a_num.len().cmp(&b_num.len()));
            if cmp != core::cmp::Ordering::Equal {
                return cmp;
            }

            a_bytes = &a_bytes[a_end..];
            b_bytes = &b_bytes[b_end..];
        } else {
            match a_bytes[0].cmp(&b_bytes[0]) {
                core::cmp::Ordering::Equal => {
                    a_bytes = &a_bytes[1..];
                    b_bytes = &b_bytes[1..];
                }
                non_eq => return non_eq,
            }
        }
    }

    a_bytes.len().cmp(&b_bytes.len())
}

fn list_subdirectories() -> std::io::Result<Vec<String>> {
    let mut dirs: Vec<String> = fs::read_dir(FILES_ROOT)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if !should_include_directory_name(&name) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_dir() {
                return None;
            }
            Some(name)
        })
        .collect();
    dirs.sort_by(|a, b| natural_cmp(a, b));
    Ok(dirs)
}

fn list_audio_files_for_dir(dir: &str) -> std::io::Result<Vec<AudioFile>> {
    let path = PathBuf::from(FILES_ROOT).join(dir);
    let mut files: Vec<AudioFile> = fs::read_dir(path)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if !is_audio_file(&name) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some(AudioFile {
                name,
                size_bytes: meta.len(),
            })
        })
        .collect();
    files.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    Ok(files)
}

fn classify_dir_read_error(kind: std::io::ErrorKind) -> (u16, &'static [u8]) {
    match kind {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            (404, b"Directory not found")
        }
        _ => (500, b"Failed to read directory"),
    }
}

fn first_header_value(headers: &Fields, name: &str) -> Option<String> {
    headers
        .get(name)
        .into_iter()
        .find_map(|v| String::from_utf8(v).ok())
        .and_then(|v| {
            let first = v.split(',').next().unwrap_or("").trim();
            if first.is_empty() {
                None
            } else {
                Some(first.to_owned())
            }
        })
}

fn resolve_base_path(configured_base_path: &str, forwarded_prefix: Option<&str>) -> String {
    let configured = normalize_base_path(configured_base_path);
    if !configured.is_empty() {
        configured
    } else {
        forwarded_prefix
            .map(normalize_base_path)
            .unwrap_or_default()
    }
}

fn request_scheme(headers: &Fields) -> String {
    if let Some(proto) = first_header_value(headers, "x-forwarded-proto") {
        let lower = proto.to_ascii_lowercase();
        if lower == "http" || lower == "https" {
            return lower;
        }
    }
    String::from("https")
}

fn request_host(request: &IncomingRequest, headers: &Fields) -> String {
    first_header_value(headers, "x-forwarded-host")
        .or_else(|| first_header_value(headers, "host"))
        .or_else(|| {
            request
                .authority()
                .map(|a| a.trim().to_owned())
                .filter(|a| !a.is_empty())
        })
        .unwrap_or_default()
}

fn build_self_url(scheme: &str, host: &str, base_path: &str, dir: &str) -> String {
    let normalized_base = normalize_base_path(base_path);
    let path = format!("{normalized_base}/{}", encode_path_segment(dir));
    if host.is_empty() {
        path
    } else {
        format!("{scheme}://{host}{path}")
    }
}

fn extract_request_path(path_with_query: Option<&str>) -> String {
    let raw = path_with_query.unwrap_or("/");
    let without_query = raw.split('?').next().unwrap_or("/");
    if let Some(after_scheme) = without_query
        .strip_prefix("https://")
        .or_else(|| without_query.strip_prefix("http://"))
    {
        after_scheme
            .find('/')
            .map(|i| &after_scheme[i..])
            .unwrap_or("/")
            .to_owned()
    } else if without_query.is_empty() {
        "/".to_owned()
    } else {
        without_query.to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowedMethod {
    Get,
    Head,
}

fn parse_allowed_method(method: &Method) -> Option<AllowedMethod> {
    match method {
        Method::Get => Some(AllowedMethod::Get),
        Method::Head => Some(AllowedMethod::Head),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Index,
    Directory(String),
    InvalidDirectory,
    NotFound,
}

fn parse_route(request_path: &str, base_path: &str, prefix_already_stripped: bool) -> Route {
    if request_path.trim_matches('/').is_empty() {
        return Route::Index;
    }

    let effective_path = if !base_path.is_empty() && !prefix_already_stripped {
        let prefix_with_slash = format!("{base_path}/");
        if let Some(rest) = request_path.strip_prefix(&prefix_with_slash) {
            if rest.trim_matches('/').is_empty() {
                return Route::Index;
            }
            format!("/{rest}")
        } else if request_path == base_path {
            return Route::Index;
        } else {
            request_path.to_owned()
        }
    } else {
        request_path.to_owned()
    };

    let Some(raw_segment) = effective_path
        .strip_prefix('/')
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    else {
        return Route::NotFound;
    };

    if raw_segment.contains('/') {
        return Route::InvalidDirectory;
    }

    let Ok(decoded_cow) = percent_decode_str(raw_segment).decode_utf8() else {
        return Route::InvalidDirectory;
    };
    let decoded = decoded_cow.into_owned();

    if decoded.is_empty()
        || decoded == "."
        || decoded == ".."
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.contains('\0')
    {
        return Route::InvalidDirectory;
    }

    if is_hidden_name(&decoded) {
        return Route::NotFound;
    }

    Route::Directory(decoded)
}

fn build_feed_xml(config: &AppConfig, dir: &str, files: &[AudioFile], self_url: &str) -> String {
    let start_date = start_release_datetime_for_directory(dir);
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<rss version=\"2.0\" xmlns:atom=\"http://www.w3.org/2005/Atom\">\n<channel>\n");
    out.push_str(&format!(
        "<atom:link href=\"{}\" rel=\"self\" type=\"application/rss+xml\"/>\n\
         <title>{}</title>\n<link>{}</link>\n<description>{}</description>\n",
        xml_escape(self_url),
        xml_escape(&format!("{} - {}", config.podcast_title, dir)),
        xml_escape(&config.podcast_link),
        xml_escape(&config.podcast_description)
    ));

    for (index, file) in files.iter().enumerate() {
        if let Ok(url) = build_media_url(&config.media_base_url, dir, &file.name) {
            let pub_date = release_datetime_for_index(start_date, index);
            let mime_type = audio_mime_type(&file.name).unwrap_or("audio/mpeg");
            out.push_str("<item>\n");
            out.push_str(&format!("<title>{}</title>\n", xml_escape(&file.name)));
            out.push_str(&format!("<guid>{}</guid>\n", xml_escape(&url)));
            out.push_str(&format!("<pubDate>{}</pubDate>\n", pub_date));
            out.push_str(&format!(
                "<enclosure url=\"{}\" length=\"{}\" type=\"{}\" />\n",
                xml_escape(&url),
                file.size_bytes,
                mime_type
            ));
            out.push_str("</item>\n");
        }
    }

    out.push_str("</channel>\n</rss>\n");
    out
}

fn release_datetime_for_index(start: DateTime<Utc>, index: usize) -> String {
    (start + Duration::minutes(index as i64)).to_rfc2822()
}

fn start_release_datetime_for_directory(dir: &str) -> DateTime<Utc> {
    // Anchor to a fixed past timestamp so <pubDate> values stay constant across requests.
    let anchor = DateTime::from_timestamp(RELEASE_DATE_ANCHOR_UNIX_SECS, 0)
        .expect("valid release date anchor");
    let days_back = 365_i64 + (stable_directory_hash(dir) % 3650) as i64;
    anchor - Duration::days(days_back)
}

fn stable_directory_hash(value: &str) -> u64 {
    // FNV-1a 64-bit for stable deterministic hashing.
    // Algo taken right off of wikipedia.
    let mut hash = 0xcbf29ce484222325_u64;
    for b in value.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn html_index_page(dirs: &[String], base_path: &str) -> String {
    let normalized_base = normalize_base_path(base_path);
    let mut out = String::from(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Audio Book Server</title></head><body><h1>Available feeds</h1><ul>",
    );
    for dir in dirs {
        let href = format!("{normalized_base}/{}", encode_path_segment(dir));
        let label = format!("{normalized_base}/{dir}");
        out.push_str(&format!(
            "<li><a href=\"{}\">{}</a></li>",
            xml_escape(&href),
            xml_escape(&label)
        ));
    }
    out.push_str("</ul></body></html>");
    out
}

fn write_body_in_chunks<F, E>(body: &[u8], chunk_size: usize, mut write_chunk: F) -> Result<(), E>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let size = chunk_size.max(1);
    for chunk in body.chunks(size) {
        write_chunk(chunk)?;
    }
    Ok(())
}

fn send_response_full(
    status: u16,
    content_type: &str,
    extra_headers: &[(&str, &[u8])],
    body: &[u8],
    omit_body: bool,
    response_out: ResponseOutparam,
) {
    let headers = Fields::new();
    headers.append("content-type", content_type.as_bytes()).ok();
    for (name, value) in extra_headers {
        headers.append(name, value).ok();
    }
    let response = OutgoingResponse::new(headers);
    response.set_status_code(status).ok();
    let response_body = response.body().expect("response body handle");
    ResponseOutparam::set(response_out, Ok(response));
    if !omit_body {
        let stream = response_body.write().expect("response stream");
        let _ = write_body_in_chunks(body, MAX_WASI_STREAM_WRITE_BYTES, |chunk| {
            stream.blocking_write_and_flush(chunk)
        });
        drop(stream);
    }
    OutgoingBody::finish(response_body, None).ok();
}

fn send_response(
    status: u16,
    content_type: &str,
    body: &[u8],
    is_head: bool,
    response_out: ResponseOutparam,
) {
    send_response_full(status, content_type, &[], body, is_head, response_out);
}

fn send_method_not_allowed(response_out: ResponseOutparam) {
    send_response_full(
        405,
        "text/plain; charset=utf-8",
        &[("allow", b"GET, HEAD")],
        b"Method not allowed",
        false,
        response_out,
    );
}

fn encode_path_segment(value: &str) -> String {
    utf8_percent_encode(value, PATH_SEGMENT_ENCODE_SET).to_string()
}

/// Builds a media URL in the form: {base_url}/{dir}/{file}
///
/// Examples:
/// - https://media.example.com/A/chapter-01.mp3
/// - https://media.example.com/A/chapter%2001.mp3
pub fn build_media_url(
    base_url: &str,
    directory: &str,
    file_name: &str,
) -> Result<String, UrlBuildError> {
    let trimmed_base = base_url.trim().trim_end_matches('/');
    if trimmed_base.is_empty() {
        return Err(UrlBuildError::EmptyBaseUrl);
    }

    let trimmed_directory = directory.trim_matches('/');
    if trimmed_directory.is_empty() {
        return Err(UrlBuildError::EmptyDirectory);
    }

    let trimmed_file_name = file_name.trim_matches('/');
    if trimmed_file_name.is_empty() {
        return Err(UrlBuildError::EmptyFileName);
    }

    let encoded_directory = encode_path_segment(trimmed_directory);
    let encoded_file_name = encode_path_segment(trimmed_file_name);

    Ok(format!(
        "{trimmed_base}/{encoded_directory}/{encoded_file_name}"
    ))
}

/// Returns file names sorted in ascending lexical order.
///
/// The first element in the returned list should be treated as the oldest
/// release for RSS ordering semantics, and the last element as the newest.
pub fn sort_files_lexical(files: &[String]) -> Vec<String> {
    let mut sorted = files.to_vec();
    sorted.sort();
    sorted
}

/// Returns file names sorted in ascending natural (numeric-aware) order.
///
/// Unpadded chapter numbers such as `Chapter 2.mp3` sort before `Chapter 10.mp3`,
/// while zero-padded names preserve their standard order.
pub fn sort_files_natural(files: &[String]) -> Vec<String> {
    let mut sorted = files.to_vec();
    sorted.sort_by(|a, b| natural_cmp(a, b));
    sorted
}

struct Component;

impl Guest for Component {
    fn handle(request: IncomingRequest, response_out: ResponseOutparam) {
        let Some(allowed_method) = parse_allowed_method(&request.method()) else {
            send_method_not_allowed(response_out);
            return;
        };
        let is_head = allowed_method == AllowedMethod::Head;

        let cli = CliOverrides::default();
        let config = match load_config_from_env(&cli) {
            Ok(cfg) => cfg,
            Err(err) => {
                send_response(
                    500,
                    "text/plain; charset=utf-8",
                    format!("Configuration error: {err}").as_bytes(),
                    is_head,
                    response_out,
                );
                return;
            }
        };

        let headers = request.headers();
        let forwarded_prefix = first_header_value(&headers, "x-forwarded-prefix");
        let prefix_already_stripped = forwarded_prefix
            .as_deref()
            .map(normalize_base_path)
            .is_some_and(|p| !p.is_empty());
        let base_path = resolve_base_path(&config.base_path, forwarded_prefix.as_deref());
        let raw_path_with_query = request.path_with_query();
        let request_path = extract_request_path(raw_path_with_query.as_deref());

        match parse_route(&request_path, &base_path, prefix_already_stripped) {
            Route::Index => match list_subdirectories() {
                Ok(dirs) => send_response(
                    200,
                    "text/html; charset=utf-8",
                    html_index_page(&dirs, &base_path).as_bytes(),
                    is_head,
                    response_out,
                ),
                Err(_) => send_response(
                    500,
                    "text/plain; charset=utf-8",
                    b"Failed to read files root",
                    is_head,
                    response_out,
                ),
            },
            Route::Directory(dir) => match list_audio_files_for_dir(&dir) {
                Ok(files) => {
                    let scheme = request_scheme(&headers);
                    let host = request_host(&request, &headers);
                    let self_url = build_self_url(&scheme, &host, &base_path, &dir);
                    let rss = build_feed_xml(&config, &dir, &files, &self_url);
                    send_response(
                        200,
                        "application/rss+xml; charset=utf-8",
                        rss.as_bytes(),
                        is_head,
                        response_out,
                    )
                }
                Err(err) => {
                    let (status, msg) = classify_dir_read_error(err.kind());
                    send_response(
                        status,
                        "text/plain; charset=utf-8",
                        msg,
                        is_head,
                        response_out,
                    )
                }
            },
            Route::InvalidDirectory => send_response(
                400,
                "text/plain; charset=utf-8",
                b"Invalid directory path",
                is_head,
                response_out,
            ),
            Route::NotFound => send_response(
                404,
                "text/plain; charset=utf-8",
                b"Not found",
                is_head,
                response_out,
            ),
        }
    }
}

wasi::http::proxy::export!(Component);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_media_url_from_prefix_directory_and_filename() {
        let url = build_media_url("https://media.example.com", "A", "chapter-01.mp3")
            .expect("valid URL parts");
        assert_eq!(url, "https://media.example.com/A/chapter-01.mp3");
    }

    #[test]
    fn trims_extra_slashes_and_whitespace() {
        let url = build_media_url(" https://media.example.com/ ", "/A/", "/chapter-01.mp3/")
            .expect("valid URL parts");
        assert_eq!(url, "https://media.example.com/A/chapter-01.mp3");
    }

    #[test]
    fn encodes_directory_and_filename() {
        let url = build_media_url("https://media.example.com", "Book A", "chapter 01.mp3")
            .expect("valid URL parts");
        assert_eq!(url, "https://media.example.com/Book%20A/chapter%2001.mp3");
    }

    #[test]
    fn rejects_empty_base_url() {
        let err = build_media_url("   ", "A", "chapter-01.mp3").expect_err("empty base URL");
        assert_eq!(err, UrlBuildError::EmptyBaseUrl);
    }

    #[test]
    fn rejects_empty_directory() {
        let err = build_media_url("https://media.example.com", "///", "chapter-01.mp3")
            .expect_err("empty directory");
        assert_eq!(err, UrlBuildError::EmptyDirectory);
        let err = build_media_url("https://media.example.com", "", "chapter-01.mp3")
            .expect_err("empty directory");
        assert_eq!(err, UrlBuildError::EmptyDirectory);
    }

    #[test]
    fn rejects_empty_filename() {
        let err =
            build_media_url("https://media.example.com", "A", "///").expect_err("empty filename");
        assert_eq!(err, UrlBuildError::EmptyFileName);
        let err =
            build_media_url("https://media.example.com", "A", "").expect_err("empty filename");
        assert_eq!(err, UrlBuildError::EmptyFileName);
    }

    #[test]
    fn preserves_leading_and_trailing_spaces_in_directory_and_filename() {
        let url = build_media_url(
            "https://media.example.com",
            " Book A ",
            " 01 - Intro.mp3 ",
        )
        .expect("valid URL parts");
        assert_eq!(
            url,
            "https://media.example.com/%20Book%20A%20/%2001%20-%20Intro.mp3%20"
        );
    }

    #[test]
    fn sorts_lexical_for_release_order() {
        let files = vec![
            String::from("B.mp3"),
            String::from("A.mp3"),
            String::from("C.mp3"),
        ];
        let sorted = sort_files_lexical(&files);
        assert_eq!(
            sorted,
            vec![
                String::from("A.mp3"),
                String::from("B.mp3"),
                String::from("C.mp3"),
            ]
        );
    }

    #[test]
    fn loads_config_from_env_when_cli_not_set() {
        let cli = CliOverrides::default();
        let cfg = load_config_from_sources(&cli, |name| match name {
            MEDIA_BASE_URL_ENV => Some(String::from("https://media.example.com")),
            PODCAST_TITLE_ENV => Some(String::from("My Audio Book")),
            PODCAST_LINK_ENV => Some(String::from("https://example.com")),
            PODCAST_DESCRIPTION_ENV => Some(String::from("An audio feed")),
            _ => None,
        })
        .expect("config should load from env");

        assert_eq!(cfg.media_base_url, "https://media.example.com");
        assert_eq!(cfg.podcast_title, "My Audio Book");
    }

    #[test]
    fn cli_overrides_env_values() {
        let cli = CliOverrides {
            media_base_url: Some(String::from("https://override.example.com")),
            podcast_title: Some(String::from("Override Title")),
            podcast_link: Some(String::from("https://override-site.example.com")),
            podcast_description: Some(String::from("Override description")),
            base_path: Some(String::from("/audiobooks/")),
            print_config: false,
        };
        let cfg = load_config_from_sources(&cli, |_| Some(String::from("ignored")))
            .expect("config should load from cli");

        assert_eq!(cfg.media_base_url, "https://override.example.com");
        assert_eq!(cfg.podcast_title, "Override Title");
        assert_eq!(cfg.base_path, "/audiobooks");
    }

    #[test]
    fn missing_or_empty_config_errors() {
        let cli = CliOverrides {
            media_base_url: Some(String::from(" ")),
            ..CliOverrides::default()
        };
        let err = load_config_from_sources(&cli, |_| None).expect_err("empty must fail");
        assert_eq!(err, ConfigError::MissingOrEmpty(MEDIA_BASE_URL_ENV));
    }

    #[test]
    fn release_datetimes_increase_by_one_minute() {
        let start = DateTime::parse_from_rfc2822("Wed, 01 Jan 2020 00:00:00 +0000")
            .expect("valid date")
            .with_timezone(&Utc);
        let first = release_datetime_for_index(start, 0);
        let second = release_datetime_for_index(start, 1);
        let first_dt = DateTime::parse_from_rfc2822(&first)
            .expect("valid first pubDate")
            .with_timezone(&Utc);
        let second_dt = DateTime::parse_from_rfc2822(&second)
            .expect("valid second pubDate")
            .with_timezone(&Utc);
        assert_eq!(first_dt, start);
        assert_eq!(second_dt - first_dt, Duration::minutes(1));
    }

    #[test]
    fn directory_start_date_is_deterministic_and_in_past() {
        let now = Utc::now();
        let anchor = DateTime::from_timestamp(RELEASE_DATE_ANCHOR_UNIX_SECS, 0)
            .expect("valid anchor date");
        let d1 = start_release_datetime_for_directory("A");
        let d2 = start_release_datetime_for_directory("A");
        let other = start_release_datetime_for_directory("B");
        assert!(d1 < anchor);
        assert!(d1 <= now);
        assert_eq!(d1, d2);
        assert_ne!(d1, other);

        let files = vec![AudioFile {
            name: String::from("01.mp3"),
            size_bytes: 1024,
        }];
        let rss1 = build_feed_xml(&sample_config(), "A", &files, "https://babilonia/A");
        let rss2 = build_feed_xml(&sample_config(), "A", &files, "https://babilonia/A");
        assert_eq!(rss1, rss2);
    }

    fn sample_config() -> AppConfig {
        AppConfig {
            media_base_url: String::from("https://media.example.com"),
            podcast_title: String::from("My Audio Book"),
            podcast_link: String::from("https://example.com"),
            podcast_description: String::from("An audio feed"),
            base_path: String::new(),
        }
    }

    #[test]
    fn writes_large_feed_in_wasi_sized_chunks() {
        let files: Vec<AudioFile> = (1..=45)
            .map(|i| AudioFile {
                name: format!("chapter-{i:02}.mp3"),
                size_bytes: 1_048_576,
            })
            .collect();
        let rss = build_feed_xml(
            &sample_config(),
            "Long Book",
            &files,
            "https://babilonia/audiobooks/Long%20Book",
        );
        assert!(rss.len() > MAX_WASI_STREAM_WRITE_BYTES);

        let mut written = Vec::new();
        let mut chunk_count = 0usize;
        write_body_in_chunks(rss.as_bytes(), MAX_WASI_STREAM_WRITE_BYTES, |chunk| {
            if chunk.len() > MAX_WASI_STREAM_WRITE_BYTES {
                return Err("chunk exceeds WASI 4096-byte limit");
            }
            chunk_count += 1;
            written.extend_from_slice(chunk);
            Ok(())
        })
        .expect("chunked write should succeed");

        assert!(chunk_count > 1);
        assert_eq!(written, rss.as_bytes());
    }

    #[test]
    fn writes_empty_and_exact_boundary_bodies() {
        let mut calls = 0usize;
        write_body_in_chunks(b"", MAX_WASI_STREAM_WRITE_BYTES, |_| -> Result<(), ()> {
            calls += 1;
            Ok(())
        })
        .expect("empty body should succeed");
        assert_eq!(calls, 0);

        let exact = vec![b'x'; MAX_WASI_STREAM_WRITE_BYTES * 2];
        let mut sizes = Vec::new();
        write_body_in_chunks(&exact, MAX_WASI_STREAM_WRITE_BYTES, |chunk| -> Result<(), ()> {
            sizes.push(chunk.len());
            Ok(())
        })
        .expect("boundary body should succeed");
        assert_eq!(
            sizes,
            vec![MAX_WASI_STREAM_WRITE_BYTES, MAX_WASI_STREAM_WRITE_BYTES]
        );
    }

    #[test]
    fn parses_percent_encoded_directory_names_with_spaces_and_special_chars() {
        assert_eq!(
            parse_route("/Book%20A", "", false),
            Route::Directory(String::from("Book A"))
        );
        assert_eq!(
            parse_route("/Harry%20Potter%20%26%20Stone", "/audiobooks", true),
            Route::Directory(String::from("Harry Potter & Stone"))
        );
        let path_with_encoded_q = extract_request_path(Some("/Book%20%231%3F%20%28100%25%29?utm=1"));
        assert_eq!(
            parse_route(&path_with_encoded_q, "/audiobooks", true),
            Route::Directory(String::from("Book #1? (100%)"))
        );
        assert_eq!(
            parse_route("/Caf%C3%A9%20%2B%20Tea", "", false),
            Route::Directory(String::from("Café + Tea"))
        );
        assert_eq!(
            parse_route("/C++", "", false),
            Route::Directory(String::from("C++"))
        );
    }

    #[test]
    fn rejects_traversal_and_encoded_slashes_in_directory_route() {
        assert_eq!(parse_route("/A/B", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/A%2FB", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/..", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/%2e%2e", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/.", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/A%5CB", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/A%00B", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/%FF", "", false), Route::InvalidDirectory);
    }

    #[test]
    fn index_page_encodes_href_and_escapes_html_with_base_path() {
        let html = html_index_page(
            &[String::from("Book 1 & 2"), String::from("What #1?")],
            "/audiobooks",
        );
        assert!(html.contains(
            "<li><a href=\"/audiobooks/Book%201%20%26%202\">/audiobooks/Book 1 &amp; 2</a></li>"
        ));
        assert!(html.contains(
            "<li><a href=\"/audiobooks/What%20%231%3F\">/audiobooks/What #1?</a></li>"
        ));

        let root_html = html_index_page(&[String::from("A")], "");
        assert!(root_html.contains("<li><a href=\"/A\">/A</a></li>"));
    }

    #[test]
    fn normalizes_and_resolves_base_path() {
        assert_eq!(normalize_base_path(""), "");
        assert_eq!(normalize_base_path("/"), "");
        assert_eq!(normalize_base_path("/audiobooks"), "/audiobooks");
        assert_eq!(normalize_base_path("/audiobooks/"), "/audiobooks");
        assert_eq!(normalize_base_path("audiobooks"), "/audiobooks");

        assert_eq!(resolve_base_path("", Some("/audiobooks/")), "/audiobooks");
        assert_eq!(
            resolve_base_path("/custom", Some("/audiobooks")),
            "/custom"
        );
        assert_eq!(resolve_base_path("", None), "");
    }

    #[test]
    fn routes_subpath_for_both_stripping_and_passthrough_proxies() {
        // Stripping nginx (e.g. proxy_pass http://127.0.0.1:3214/; + X-Forwarded-Prefix: /audiobooks)
        assert_eq!(parse_route("/", "/audiobooks", true), Route::Index);
        assert_eq!(parse_route("//", "", false), Route::Index);
        assert_eq!(parse_route("//", "/audiobooks", true), Route::Index);
        assert_eq!(
            parse_route("/Book%20A", "/audiobooks", true),
            Route::Directory(String::from("Book A"))
        );
        assert_eq!(
            parse_route("/audiobooks", "/audiobooks", true),
            Route::Directory(String::from("audiobooks"))
        );
        assert_eq!(
            parse_route("/audiobooks/", "/audiobooks", true),
            Route::Directory(String::from("audiobooks"))
        );

        // Passthrough proxy (full URI forwarded with BASE_PATH=/audiobooks)
        assert_eq!(parse_route("/audiobooks", "/audiobooks", false), Route::Index);
        assert_eq!(
            parse_route("/audiobooks/", "/audiobooks", false),
            Route::Index
        );
        assert_eq!(
            parse_route("/audiobooks/Book%20A", "/audiobooks", false),
            Route::Directory(String::from("Book A"))
        );
        assert_eq!(
            parse_route("/audiobooks/audiobooks/", "/audiobooks", false),
            Route::Directory(String::from("audiobooks"))
        );
    }

    #[test]
    fn builds_self_url_with_forwarded_proto_host_and_subpath() {
        assert_eq!(
            build_self_url("https", "babilonia", "/audiobooks", "Book 1 & 2"),
            "https://babilonia/audiobooks/Book%201%20%26%202"
        );
        assert_eq!(
            build_self_url("http", "babilonia", "/audiobooks", "A"),
            "http://babilonia/audiobooks/A"
        );
        assert_eq!(
            build_self_url("https", "feed.example.com", "", "A"),
            "https://feed.example.com/A"
        );

        let self_url = build_self_url("https", "babilonia", "/audiobooks", "Book A");
        let rss = build_feed_xml(
            &sample_config(),
            "Book A",
            &[AudioFile {
                name: String::from("01.mp3"),
                size_bytes: 524_288,
            }],
            &self_url,
        );
        assert!(rss.contains(
            "<atom:link href=\"https://babilonia/audiobooks/Book%20A\" rel=\"self\" type=\"application/rss+xml\"/>"
        ));
    }

    #[test]
    fn recognizes_all_supported_audio_extensions_including_m4b_and_opus() {
        assert_eq!(audio_mime_type("chapter.mp3"), Some("audio/mpeg"));
        assert_eq!(audio_mime_type("chapter.m4a"), Some("audio/mp4"));
        assert_eq!(audio_mime_type("book.m4b"), Some("audio/mp4"));
        assert_eq!(audio_mime_type("BOOK.M4B"), Some("audio/mp4"));
        assert_eq!(audio_mime_type("track.aac"), Some("audio/aac"));
        assert_eq!(audio_mime_type("track.ogg"), Some("audio/ogg"));
        assert_eq!(audio_mime_type("track.opus"), Some("audio/opus"));
        assert_eq!(audio_mime_type("TRACK.OPUS"), Some("audio/opus"));
        assert_eq!(audio_mime_type("track.flac"), Some("audio/flac"));
        assert_eq!(audio_mime_type("cover.jpg"), None);
        assert_eq!(audio_mime_type("notes.txt"), None);

        assert!(is_audio_file("book.m4b"));
        assert!(is_audio_file("track.opus"));
        assert!(!is_audio_file("cover.jpg"));
    }

    #[test]
    fn feed_xml_sets_enclosure_length_and_matching_mime_types() {
        let files = vec![
            AudioFile {
                name: String::from("01.m4b"),
                size_bytes: 98_765_432,
            },
            AudioFile {
                name: String::from("02.opus"),
                size_bytes: 12_345,
            },
            AudioFile {
                name: String::from("03.mp3"),
                size_bytes: 0,
            },
        ];
        let rss = build_feed_xml(
            &sample_config(),
            "Mixed",
            &files,
            "https://babilonia/audiobooks/Mixed",
        );
        assert!(rss.contains(
            "<enclosure url=\"https://media.example.com/Mixed/01.m4b\" length=\"98765432\" type=\"audio/mp4\" />"
        ));
        assert!(rss.contains(
            "<enclosure url=\"https://media.example.com/Mixed/02.opus\" length=\"12345\" type=\"audio/opus\" />"
        ));
        assert!(rss.contains(
            "<enclosure url=\"https://media.example.com/Mixed/03.mp3\" length=\"0\" type=\"audio/mpeg\" />"
        ));
    }

    #[test]
    fn skips_hidden_directories_and_macos_sidecar_audio_files() {
        assert!(!should_include_directory_name(".git"));
        assert!(!should_include_directory_name(".stfolder"));
        assert!(!should_include_directory_name(".DS_Store"));
        assert!(!should_include_directory_name(""));
        assert!(should_include_directory_name("Book A"));

        assert!(!is_audio_file("._01.mp3"));
        assert!(!is_audio_file("._book.m4b"));
        assert!(!is_audio_file(".hidden.opus"));
        assert!(!is_audio_file(".mp3"));
        assert_eq!(audio_mime_type("._01.mp3"), None);

        assert_eq!(parse_route("/.git", "", false), Route::NotFound);
        assert_eq!(
            parse_route("/.stfolder", "/audiobooks", true),
            Route::NotFound
        );
        assert_eq!(parse_route("/%2Egit", "/audiobooks", true), Route::NotFound);
        assert_eq!(parse_route("/.", "", false), Route::InvalidDirectory);
        assert_eq!(parse_route("/..", "", false), Route::InvalidDirectory);
    }

    #[test]
    fn allows_only_get_and_head_http_methods() {
        assert_eq!(parse_allowed_method(&Method::Get), Some(AllowedMethod::Get));
        assert_eq!(
            parse_allowed_method(&Method::Head),
            Some(AllowedMethod::Head)
        );
        assert_eq!(parse_allowed_method(&Method::Post), None);
        assert_eq!(parse_allowed_method(&Method::Put), None);
        assert_eq!(parse_allowed_method(&Method::Delete), None);
        assert_eq!(parse_allowed_method(&Method::Patch), None);
        assert_eq!(parse_allowed_method(&Method::Options), None);
        assert_eq!(parse_allowed_method(&Method::Connect), None);
        assert_eq!(parse_allowed_method(&Method::Trace), None);
        assert_eq!(
            parse_allowed_method(&Method::Other(String::from("PURGE"))),
            None
        );
    }

    #[test]
    fn sorts_naturally_for_unpadded_and_padded_chapter_numbers() {
        let unpadded = vec![
            String::from("Chapter 10.mp3"),
            String::from("Chapter 2.mp3"),
            String::from("Chapter 1.mp3"),
            String::from("Chapter 20.mp3"),
        ];
        assert_eq!(
            sort_files_natural(&unpadded),
            vec![
                String::from("Chapter 1.mp3"),
                String::from("Chapter 2.mp3"),
                String::from("Chapter 10.mp3"),
                String::from("Chapter 20.mp3"),
            ]
        );

        let padded = vec![
            String::from("02.mp3"),
            String::from("10.mp3"),
            String::from("01.mp3"),
        ];
        assert_eq!(
            sort_files_natural(&padded),
            vec![
                String::from("01.mp3"),
                String::from("02.mp3"),
                String::from("10.mp3"),
            ]
        );

        let huge = vec![
            String::from("track-999999999999999999999999999999.mp3"),
            String::from("track-100000000000000000000000000000.mp3"),
            String::from("track-99999999999999999999999999999.mp3"),
        ];
        assert_eq!(
            sort_files_natural(&huge),
            vec![
                String::from("track-99999999999999999999999999999.mp3"),
                String::from("track-100000000000000000000000000000.mp3"),
                String::from("track-999999999999999999999999999999.mp3"),
            ]
        );
    }

    #[test]
    fn classifies_directory_read_errors_into_404_and_500() {
        assert_eq!(
            classify_dir_read_error(std::io::ErrorKind::NotFound),
            (404, &b"Directory not found"[..])
        );
        assert_eq!(
            classify_dir_read_error(std::io::ErrorKind::NotADirectory),
            (404, &b"Directory not found"[..])
        );
        assert_eq!(
            classify_dir_read_error(std::io::ErrorKind::PermissionDenied),
            (500, &b"Failed to read directory"[..])
        );
    }
}
