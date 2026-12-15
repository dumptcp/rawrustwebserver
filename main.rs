const FIVE_MINUTES: &str = "public, max-age=300, stale-while-revalidate=60, stale-if-error=86400";
const ONE_MINUTE: &str = "public, max-age=60";
const EVERY_VISIT: &str = "no-cache, must-revalidate";
const NEVER: &str = "no-store, no-cache, must-revalidate, max-age=0";
const ONE_HOUR: &str = "public, max-age=3600";
const ONE_YEAR: &str = "public, max-age=31536000, immutable";

const MODES: [(&str, &str, bool); 8] = [
    ("cache-all", FIVE_MINUTES, true),
    ("cache-1-minute", ONE_MINUTE, true),
    ("cache-assets-only", EVERY_VISIT, true),
    ("no-cache+compression", NEVER, true),
    ("cache-all-no-compression", FIVE_MINUTES, false),
    ("cache-1-minute-no-compression", ONE_MINUTE, false),
    ("cache-assets-only-no-compression", EVERY_VISIT, false),
    ("no-cache", NEVER, false),
];

struct Mode {
    compression: bool,
    etags: bool,
    page_cc: String,
    asset_cc: String,
    immutable_cc: String,
    redirect_cc: String,
    error_cc: String,
}

impl Mode {
    fn named(name: &str) -> Option<Mode> {
        let &(_, pages, compression) = MODES.iter().find(|m| m.0 == name)?;
        let (assets, kept, redirects, errors) = if pages == NEVER {
            (NEVER, NEVER, NEVER, NEVER)
        } else {
            (ONE_HOUR, ONE_YEAR, ONE_HOUR, "no-store")
        };
        let suffix = if compression { ", no-transform" } else { "" };
        Some(Mode {
            compression,
            etags: pages != NEVER,
            page_cc: format!("{pages}{suffix}"),
            asset_cc: format!("{assets}{suffix}"),
            immutable_cc: format!("{kept}{suffix}"),
            redirect_cc: format!("{redirects}{suffix}"),
            error_cc: if pages == NEVER {
                format!("{errors}{suffix}")
            } else {
                errors.to_owned()
            },
        })
    }
}

static MODE: OnceLock<Mode> = OnceLock::new();

fn mode() -> &'static Mode {
    MODE.get().expect("MODE is set before the server starts")
}

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io::{self, IoSlice, Read, Write},
    mem::MaybeUninit,
    net::{IpAddr, SocketAddr},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        Arc, LazyLock, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use arc_swap::ArcSwap;
use bytes::Bytes;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{io::AsyncReadExt, net::TcpStream, sync::watch, time::timeout};

const REQUEST_HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_IN_MEMORY: usize = 2 * 1024 * 1024;
const MAX_HEAD: usize = 128 * 1024;
const MAX_HEADERS: usize = 96;
const CONN_BUF_KEEP: usize = 8 * 1024;
const SPARE_BUFFERS: usize = 16;
#[cfg(target_os = "linux")]
const NOTSENT_LOWAT: u32 = 16 * 1024;
const FLUSH_AT: usize = 8 * 1024;
const MAX_KEEPALIVE_REQUESTS: usize = 100_000;
const DEFAULT_KEEP_ALIVE: u64 = 120;
const DEFAULT_PER_IP: usize = 0;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const RETURN_MEMORY_EVERY: usize = 16 * 1024 * 1024;

const TICK: Duration = Duration::from_millis(500);
const HEAD_TICKS: u32 = (REQUEST_HEAD_TIMEOUT.as_millis() / TICK.as_millis()) as u32;
static TICKS: AtomicU32 = AtomicU32::new(1);
static KEEP_ALIVE_TICKS: AtomicU32 = AtomicU32::new((DEFAULT_KEEP_ALIVE * 1000 / 500) as u32);
static PER_IP_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_PER_IP);
static PER_IP: LazyLock<Mutex<HashMap<IpAddr, usize>>> = LazyLock::new(Default::default);

fn now_tick() -> u32 {
    TICKS.load(Ordering::Relaxed)
}

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static OPEN_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
static PEAK_SINCE_TRIM: AtomicUsize = AtomicUsize::new(0);
static HEAD_BYTES: AtomicUsize = AtomicUsize::new(0);
static HEAD_BUDGET: AtomicUsize = AtomicUsize::new(usize::MAX);

fn usable_memory() -> usize {
    match (physical_memory(), cgroup_memory_limit()) {
        (0, 0) => 1 << 30,
        (total, 0) => total,
        (0, limit) => limit,
        (total, limit) => total.min(limit),
    }
}

fn physical_memory() -> usize {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<usize>().ok())
        .map_or(0, |kb| kb.saturating_mul(1024))
}

fn cgroup_memory_limit() -> usize {
    let text = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let mut limit = 0;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (root, file) = if id == "0" {
            ("/sys/fs/cgroup", "memory.max")
        } else if controllers.split(',').any(|c| c == "memory") {
            ("/sys/fs/cgroup/memory", "memory.limit_in_bytes")
        } else {
            continue;
        };
        let mut dir = PathBuf::from(root);
        dir.extend(path.split('/').filter(|part| !part.is_empty()));
        loop {
            let n = std::fs::read_to_string(dir.join(file))
                .ok()
                .and_then(|t| t.trim().parse::<u64>().ok())
                .filter(|&n| n > 0 && n < 1 << 62)
                .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX));
            if n > 0 && (limit == 0 || n < limit) {
                limit = n;
            }
            if dir == Path::new(root) || !dir.pop() {
                break;
            }
        }
    }
    limit
}

struct HeadCharge(usize);
impl HeadCharge {
    fn set(&mut self, want: usize) -> bool {
        if want > self.0 {
            let extra = want - self.0;
            let now = HEAD_BYTES.fetch_add(extra, Ordering::Relaxed) + extra;
            if now > HEAD_BUDGET.load(Ordering::Relaxed) {
                HEAD_BYTES.fetch_sub(extra, Ordering::Relaxed);
                return false;
            }
        } else {
            HEAD_BYTES.fetch_sub(self.0 - want, Ordering::Relaxed);
        }
        self.0 = want;
        true
    }
}
impl Drop for HeadCharge {
    fn drop(&mut self) {
        HEAD_BYTES.fetch_sub(self.0, Ordering::Relaxed);
    }
}

struct Counted(Option<IpAddr>);
impl Counted {
    fn try_new(max: Option<usize>, peer: Option<IpAddr>) -> Option<Self> {
        loop {
            let n = OPEN_CONNECTIONS.load(Ordering::SeqCst);
            if max.is_some_and(|max| n >= max) {
                return None;
            }
            let next = n.checked_add(1)?;
            if OPEN_CONNECTIONS
                .compare_exchange(n, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                PEAK_SINCE_TRIM.fetch_max(next, Ordering::Relaxed);
                let limit = PER_IP_LIMIT.load(Ordering::Relaxed);
                let Some(ip) = peer.filter(|ip| limit > 0 && !ip.is_loopback()) else {
                    return Some(Counted(None));
                };
                let mut open = PER_IP.lock().unwrap_or_else(|e| e.into_inner());
                let count = open.entry(ip).or_insert(0);
                if *count >= limit {
                    drop(open);
                    OPEN_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
                    return None;
                }
                *count += 1;
                return Some(Counted(Some(ip)));
            }
        }
    }
}
impl Drop for Counted {
    fn drop(&mut self) {
        OPEN_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
        if let Some(ip) = self.0 {
            let mut open = PER_IP.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(count) = open.get_mut(&ip) {
                *count -= 1;
                if *count == 0 {
                    open.remove(&ip);
                }
            }
        }
    }
}

const SECURITY: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("x-frame-options", "SAMEORIGIN"),
    ("strict-transport-security", "max-age=31536000"),
    ("content-security-policy", CONTENT_SECURITY_POLICY_VALUE),
    ("permissions-policy", PERMISSIONS_POLICY_VALUE),
    ("cross-origin-opener-policy", "same-origin-allow-popups"),
    ("cross-origin-resource-policy", "cross-origin"),
];

const BROTLI_FAST: u32 = 6;
const BROTLI_BEST: u32 = 11;
const BROTLI_MIN_WINDOW: u32 = 16;
const BROTLI_MAX_WINDOW: u32 = 22;
const GZIP_FAST: u32 = 6;
const GZIP_BEST: u32 = 9;
const ACCEPT_IDENTITY: usize = 0;
const ACCEPT_GZIP: usize = 1;
const ACCEPT_BR: usize = 2;
const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; \
    base-uri 'self'; \
    form-action 'self' https:; \
    frame-ancestors 'self'; \
    frame-src https:; \
    img-src 'self' https: data: blob:; \
    media-src 'self' https: data: blob:; \
    style-src 'self' 'unsafe-inline' https:; \
    script-src 'self' 'unsafe-inline' https:; \
    worker-src 'self' blob:; \
    font-src 'self' https: data:; \
    connect-src 'self' https:; \
    object-src 'none'";
const PERMISSIONS_POLICY_VALUE: &str = "interest-cohort=(), browsing-topics=()";
const REDIRECT_KEEP: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b',')
    .remove(b':')
    .remove(b';')
    .remove(b'=')
    .remove(b'@');

enum ByteRange {
    Ignore,
    Part(usize, usize),
    Unsatisfiable,
}

fn fnv1a(data: &[u8]) -> u64 {
    fnv1a_acc(0xcbf2_9ce4_8422_2325, data)
}

fn fnv1a_acc(mut h: u64, data: &[u8]) -> u64 {
    for b in data {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn fnv1a_file(path: &Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut hash = fnv1a(b"");
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Some(hash),
            Ok(n) => hash = fnv1a_acc(hash, &buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

fn smaller(compressed: Option<Vec<u8>>, than: usize) -> Option<Bytes> {
    compressed
        .filter(|c| !c.is_empty() && c.len() < than)
        .map(|c| Bytes::from(c.into_boxed_slice()))
}

fn content_type(rel: &str) -> String {
    let ext = Path::new(rel)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let fixed = match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "webmanifest" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        "yaml" | "yml" => "text/x-yaml; charset=utf-8",
        "toml" => "text/x-toml; charset=utf-8",
        "ini" | "conf" | "cfg" | "log" => "text/plain; charset=utf-8",
        "xslt" | "dtd" => "text/xml; charset=utf-8",
        "vcf" => "text/x-vcard; charset=utf-8",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "tgz" => "application/x-compressed",
        "rar" => "application/x-rar-compressed",

        "ico" => "image/x-icon",
        "png" => "image/png",
        "apng" => "image/apng",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "jxl" => "image/jxl",
        "heic" => "image/heic",

        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",

        "mp4" => "video/mp4",
        "m4v" => "video/x-m4v",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "3gp" => "video/3gpp",
        "ts" => "video/mp2t",
        "m3u8" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",

        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "weba" => "audio/webm",
        "mid" | "midi" => "audio/mid",
        "aif" | "aiff" => "audio/aiff",
        _ => "",
    };
    if !fixed.is_empty() {
        return fixed.to_owned();
    }

    match mime_guess::from_ext(&ext).first_raw() {
        Some(m) if m.starts_with("text/") => format!("{m}; charset=utf-8"),
        Some(m) => m.to_owned(),
        None => "application/octet-stream".to_owned(),
    }
}

fn compressible(ctype: &str) -> bool {
    ctype.starts_with("text/")
        || [
            "javascript",
            "json",
            "svg",
            "xml",
            "x-icon",
            "font/ttf",
            "font/otf",
            "application/wasm",
        ]
        .iter()
        .any(|s| ctype.contains(s))
}

fn brotli_of(b: &[u8], quality: u32, window: u32) -> Option<Vec<u8>> {
    let mut w =
        brotli::CompressorWriter::new(Vec::with_capacity(b.len() / 2), 4096, quality, window);
    w.write_all(b).ok()?;
    Some(w.into_inner())
}

fn gzip_of(b: &[u8], level: u32) -> Option<Vec<u8>> {
    let mut w = flate2::write::GzEncoder::new(
        Vec::with_capacity(b.len() / 2),
        flate2::Compression::new(level),
    );
    w.write_all(b).ok()?;
    w.finish().ok()
}

fn compressed_copies(
    body: &[u8],
    ctype: &str,
    reserve: impl Fn(usize) -> bool,
) -> (Option<Bytes>, Option<Bytes>) {
    if !mode().compression || !compressible(ctype) {
        return (None, None);
    }
    let br = smaller(brotli_of(body, BROTLI_FAST, BROTLI_MAX_WINDOW), body.len())
        .filter(|c| reserve(c.len()));
    let gz = smaller(gzip_of(body, GZIP_FAST), body.len()).filter(|c| reserve(c.len()));
    (gz, br)
}

fn brotli_window(size: usize) -> u32 {
    let mut lgwin = BROTLI_MIN_WINDOW;
    while lgwin < BROTLI_MAX_WINDOW && (1usize << lgwin) - 16 < size {
        lgwin += 1;
    }
    lgwin
}

fn parse_range(header: &str, size: usize) -> ByteRange {
    const UNIT: &str = "bytes=";
    let unit_ok = header
        .get(..UNIT.len())
        .is_some_and(|u| u.eq_ignore_ascii_case(UNIT));
    if size == 0 || !unit_ok {
        return ByteRange::Ignore;
    }
    let spec = header[UNIT.len()..].trim();
    if spec.contains(',') {
        return ByteRange::Ignore;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return ByteRange::Ignore;
    };
    let (first, last) = (first.trim(), last.trim());

    if first.is_empty() {
        return match parse_pos(last) {
            None => ByteRange::Ignore,
            Some(0) => ByteRange::Unsatisfiable,
            Some(n) => ByteRange::Part(size - n.min(size), size - 1),
        };
    }

    let Some(start) = parse_pos(first) else {
        return ByteRange::Ignore;
    };
    let mut end = size - 1;
    if !last.is_empty() {
        match parse_pos(last) {
            Some(e) if e >= start => end = end.min(e),
            _ => return ByteRange::Ignore,
        }
    }
    if start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Part(start, end)
}

fn parse_pos(s: &str) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut n: usize = 0;
    for d in s.bytes() {
        if !d.is_ascii_digit() {
            return None;
        }
        n = n.saturating_mul(10).saturating_add(usize::from(d - b'0'));
    }
    Some(n)
}

fn contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn redirect_target(dir: &str) -> String {
    let encoded = utf8_percent_encode(dir, REDIRECT_KEEP).to_string();
    format!("/{}", encoded.trim_start_matches('/'))
}

fn query_suffix(q: &str) -> String {
    if q.is_empty() || !q.bytes().all(|b| b.is_ascii_graphic()) {
        return String::new();
    }
    format!("?{q}")
}

fn env_str(key: &str, fallback: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

fn env_num<T: std::str::FromStr>(key: &str, fallback: T) -> T
where
    T::Err: std::fmt::Display,
{
    match std::env::var(key) {
        Ok(v) if !v.is_empty() => v.parse().unwrap_or_else(|e| {
            eprintln!("bad {key}: {e}");
            std::process::exit(1);
        }),
        _ => fallback,
    }
}

fn env_bytes(key: &str, fallback: usize) -> usize {
    let Some(raw) = std::env::var(key).ok().filter(|v| !v.is_empty()) else {
        return fallback;
    };
    let digits = raw.trim().trim_end_matches(|c: char| !c.is_ascii_digit());
    let shift = match raw.trim()[digits.len()..]
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "" | "B" => Some(0),
        "K" | "KB" | "KIB" => Some(10),
        "M" | "MB" | "MIB" => Some(20),
        "G" | "GB" | "GIB" => Some(30),
        "T" | "TB" | "TIB" => Some(40),
        _ => None,
    };
    let bytes = shift.and_then(|shift| digits.parse::<usize>().ok()?.checked_mul(1 << shift));
    bytes.unwrap_or_else(|| {
        eprintln!("bad {key}: use a size such as 512M or 2G, got {raw}");
        std::process::exit(1);
    })
}

#[derive(Clone, Default)]
struct Variant {
    body: Bytes,
    enc: Option<&'static str>,
    head: Bytes,
    etag: String,
    not_modified: Bytes,
    head_imm: Option<Bytes>,
    not_modified_imm: Option<Bytes>,
}

impl Variant {
    fn head(&self, imm: bool) -> &Bytes {
        self.head_imm.as_ref().filter(|_| imm).unwrap_or(&self.head)
    }
    fn not_modified(&self, imm: bool) -> &Bytes {
        self.not_modified_imm
            .as_ref()
            .filter(|_| imm)
            .unwrap_or(&self.not_modified)
    }
}

fn wants_version(query: &str, etag: &str) -> bool {
    let token = etag.trim_matches('"');
    query
        .split('&')
        .any(|p| p.strip_prefix("v=") == Some(token))
}

fn fingerprinted(lower: &str) -> bool {
    let name = lower.rsplit('/').next().unwrap_or(lower);
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    let Some(at) = stem.rfind(['.', '-', '_']) else {
        return false;
    };
    let token = &stem[at + 1..];
    (8..=64).contains(&token.len())
        && token.bytes().all(|b| b.is_ascii_hexdigit())
        && token.bytes().any(|b| b.is_ascii_digit())
        && token.bytes().any(|b| matches!(b, b'a'..=b'f'))
}
type PickTable = [Variant; 3];

struct File {
    ctype: String,
    cc: String,
    imm_cc: Option<String>,
    etag: String,
    body: Bytes,
    disk_path: Option<PathBuf>,
    size: usize,
    pick: ArcSwap<PickTable>,
    ranges: bool,
    last_modified: String,
    modified: u64,
    is_404_page: bool,
    best: AtomicBool,
}

type Files = HashMap<String, Arc<File>>;

static SITE: LazyLock<ArcSwap<Files>> = LazyLock::new(Default::default);

static LOADS: AtomicUsize = AtomicUsize::new(0);

fn is_folder_key(key: &str) -> bool {
    key.is_empty() || key.ends_with('/')
}

fn push_header(h: &mut Vec<u8>, name: &str, value: &str) {
    h.extend_from_slice(name.as_bytes());
    h.extend_from_slice(b": ");
    h.extend_from_slice(value.as_bytes());
    h.extend_from_slice(b"\r\n");
}

const OK: &str = "200 OK";
const PARTIAL_CONTENT: &str = "206 Partial Content";
const MOVED_PERMANENTLY: &str = "301 Moved Permanently";
const NOT_MODIFIED: &str = "304 Not Modified";
const BAD_REQUEST: &str = "400 Bad Request";
const NOT_FOUND: &str = "404 Not Found";
const METHOD_NOT_ALLOWED: &str = "405 Method Not Allowed";
const RANGE_NOT_SATISFIABLE: &str = "416 Range Not Satisfiable";
const REQUEST_HEADER_FIELDS_TOO_LARGE: &str = "431 Request Header Fields Too Large";
const NOT_IMPLEMENTED: &str = "501 Not Implemented";

fn status_line(h: &mut Vec<u8>, status: &str) {
    h.extend_from_slice(b"HTTP/1.1 ");
    h.extend_from_slice(status.as_bytes());
    h.extend_from_slice(b"\r\n");
}

fn variant_etag(etag: &str, enc: Option<&str>) -> String {
    match enc {
        Some(enc) => format!(
            "W/{}-{}\"",
            etag.trim_end_matches('"'),
            if enc == "br" { "br" } else { "gz" }
        ),
        None => etag.to_owned(),
    }
}

fn etag_core(tag: &[u8]) -> &[u8] {
    let tag = tag.trim_ascii();
    tag.strip_prefix(b"W/").unwrap_or(tag)
}

fn etag_matches(list: &[u8], etag: &str) -> bool {
    let ours = etag_core(etag.as_bytes());
    list.split(|&b| b == b',').any(|t| {
        let t = etag_core(t);
        t == b"*" || t == ours
    })
}

fn not_modified_since(ims: &[u8], modified: u64) -> bool {
    std::str::from_utf8(ims)
        .ok()
        .and_then(|s| httpdate::parse_http_date(s.trim()).ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .is_some_and(|t| modified <= t.as_secs())
}

fn file_headers(
    h: &mut Vec<u8>,
    f: &File,
    enc: Option<&str>,
    content_range: Option<&str>,
    cc: &str,
) {
    if f.is_404_page {
        push_header(h, "cache-control", &mode().error_cc);
        if mode().compression {
            push_header(h, "vary", "Accept-Encoding");
        }
    } else {
        if f.ranges {
            push_header(h, "accept-ranges", "bytes");
        }
        if let Some(cr) = content_range {
            push_header(h, "content-range", cr);
        }
        if mode().etags {
            push_header(h, "etag", &variant_etag(&f.etag, enc));
            push_header(h, "last-modified", &f.last_modified);
        }
        push_header(h, "cache-control", cc);
        if mode().compression {
            push_header(h, "vary", "Accept-Encoding");
        }
    }
    push_header(h, "content-type", &f.ctype);
    if let Some(enc) = enc {
        push_header(h, "content-encoding", enc);
    }
}

const STRICT_CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; \
    script-src 'self'; \
    style-src 'self'; \
    img-src 'self' data:; \
    font-src 'self'; \
    connect-src 'self'; \
    media-src 'self'; \
    object-src 'none'; \
    base-uri 'none'; \
    form-action 'self'; \
    frame-ancestors 'none'";

fn parse_csp(setting: &str) -> Option<String> {
    match setting.trim() {
        "" => Some(CONTENT_SECURITY_POLICY_VALUE.to_owned()),
        "strict" => Some(STRICT_CONTENT_SECURITY_POLICY_VALUE.to_owned()),
        "off" => None,
        custom if custom.bytes().all(|b| (0x20..0x7f).contains(&b)) => Some(custom.to_owned()),
        _ => Some(CONTENT_SECURITY_POLICY_VALUE.to_owned()),
    }
}

fn csp_value() -> Option<&'static str> {
    static CSP: OnceLock<Option<String>> = OnceLock::new();
    CSP.get_or_init(|| parse_csp(&env_str("CSP", "")))
        .as_deref()
}

fn file_tail() -> &'static [u8] {
    static TAIL: OnceLock<Vec<u8>> = OnceLock::new();
    TAIL.get_or_init(|| {
        let mut h = Vec::new();
        for (n, v) in SECURITY {
            if *n == "content-security-policy" {
                if let Some(csp) = csp_value() {
                    push_header(&mut h, n, csp);
                }
            } else {
                push_header(&mut h, n, v);
            }
        }
        h.extend_from_slice(b"date: ");
        h
    })
}

fn build_variant(f: &File, body: Bytes, enc: Option<&'static str>) -> Variant {
    let etag = variant_etag(&f.etag, enc);
    let head_for = |cc: &str| {
        let mut h = Vec::with_capacity(256);
        let code = if f.is_404_page { NOT_FOUND } else { OK };
        status_line(&mut h, code);
        push_header(&mut h, "content-length", &body.len().to_string());
        file_headers(&mut h, f, enc, None, cc);
        Bytes::from(h.into_boxed_slice())
    };
    let not_modified_for = |cc: &str| {
        let mut nm = Vec::with_capacity(256);
        status_line(&mut nm, NOT_MODIFIED);
        push_header(&mut nm, "etag", &etag);
        push_header(&mut nm, "last-modified", &f.last_modified);
        push_header(&mut nm, "cache-control", cc);
        if mode().compression {
            push_header(&mut nm, "vary", "Accept-Encoding");
        }
        nm.extend_from_slice(b"date: ");
        Bytes::from(nm.into_boxed_slice())
    };
    Variant {
        head: head_for(&f.cc),
        not_modified: not_modified_for(&f.cc),
        head_imm: f.imm_cc.as_deref().map(head_for),
        not_modified_imm: f.imm_cc.as_deref().map(not_modified_for),
        body,
        enc,
        etag: etag.clone(),
    }
}

fn pick_table(f: &File, gz: Option<Bytes>, br: Option<Bytes>) -> PickTable {
    let original = build_variant(f, f.body.clone(), None);
    let gzip = match gz {
        Some(c) if c.len() < f.body.len() => build_variant(f, c, Some("gzip")),
        _ => original.clone(),
    };
    let brotli = match br {
        Some(c) if c.len() < f.body.len() => build_variant(f, c, Some("br")),
        _ => original.clone(),
    };
    [original, gzip, brotli]
}

#[derive(Default)]
struct LoadStats {
    cached_files: usize,
    cached_bytes: usize,
    disk_files: usize,
    disk_bytes: usize,
}

fn finished(mut f: File, gz: Option<Bytes>, br: Option<Bytes>) -> Arc<File> {
    f.pick = ArcSwap::from_pointee(pick_table(&f, gz, br));
    Arc::new(f)
}

fn load_file(
    rel: &str,
    path: &Path,
    meta: &std::fs::Metadata,
    max_in_memory: usize,
    cache_memory: usize,
    used: &AtomicUsize,
    old: Option<&Arc<File>>,
) -> Option<Arc<File>> {
    let ctype = content_type(rel);
    let lower = rel.to_ascii_lowercase();
    let is_page = lower.ends_with(".html") || lower.ends_with(".htm");
    let tagged = |cc: &str| {
        if !mode().compression && !compressible(&ctype) {
            format!("{cc}, no-transform")
        } else {
            cc.to_owned()
        }
    };
    let (cc, imm_cc) = if is_page {
        (tagged(&mode().page_cc), None)
    } else if mode().etags && fingerprinted(&lower) {
        (tagged(&mode().immutable_cc), None)
    } else if mode().etags {
        (tagged(&mode().asset_cc), Some(tagged(&mode().immutable_cc)))
    } else {
        (tagged(&mode().asset_cc), None)
    };
    let reserve = |n: usize| {
        if n > cache_memory {
            return false;
        }
        let fits = used.fetch_add(n, Ordering::Relaxed) <= cache_memory - n;
        if !fits {
            used.fetch_sub(n, Ordering::Relaxed);
        }
        fits
    };
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let mut in_memory = None;
    if size <= max_in_memory && reserve(size) {
        match std::fs::read(path) {
            Ok(body) if body.len() == size => in_memory = Some(Bytes::from(body)),
            _ => {
                used.fetch_sub(size, Ordering::Relaxed);
            }
        }
    }
    let (body, disk_path, etag_hash) = match in_memory {
        Some(body) => {
            let hash = fnv1a(&body);
            (body, None, hash)
        }
        None => {
            let hash = fnv1a_file(path)?;
            (Bytes::new(), Some(path.to_path_buf()), hash)
        }
    };
    let etag = format!("\"{:016x}\"", etag_hash);
    let same =
        |old: &&Arc<File>| old.etag == etag && old.disk_path.is_some() == disk_path.is_some();
    if let Some(old) = old.filter(same) {
        let table = old.pick.load();
        let copies =
            [ACCEPT_GZIP, ACCEPT_BR].map(|i| table[i].enc.map_or(0, |_| table[i].body.len()));
        if reserve(copies[0] + copies[1]) {
            return Some(Arc::clone(old));
        }
    }
    let (gz, br) = if disk_path.is_none() {
        compressed_copies(&body, &ctype, reserve)
    } else {
        (None, None)
    };
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let modified = mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let f = File {
        ctype,
        cc,
        imm_cc,
        etag,
        body,
        disk_path,
        size,
        pick: Default::default(),
        ranges: gz.is_none() && br.is_none(),
        last_modified: httpdate::fmt_http_date(mtime),
        modified,
        is_404_page: false,
        best: AtomicBool::new(false),
    };
    Some(finished(f, gz, br))
}

fn load(root: &Path, max_in_memory: usize, cache_memory: usize, old: &Files) -> (Files, LoadStats) {
    let mut found: Vec<(String, PathBuf, std::fs::Metadata)> = walkdir_files(root)
        .into_iter()
        .filter_map(|(rel, path)| {
            let meta = path.metadata().ok()?;
            Some((rel, path, meta))
        })
        .collect();
    found.sort_unstable_by(|a, b| (a.2.len(), &a.0).cmp(&(b.2.len(), &b.0)));

    let used = AtomicUsize::new(0);
    let next = AtomicUsize::new(0);
    let load_some = || {
        let mut mine = Vec::new();
        while let Some((rel, path, meta)) = found.get(next.fetch_add(1, Ordering::Relaxed)) {
            let was = old.get(rel);
            let f = load_file(rel, path, meta, max_in_memory, cache_memory, &used, was);
            mine.extend(f.map(|f| (rel.clone(), f)));
        }
        mine
    };
    let bytes: u64 = found.iter().map(|f| f.2.len()).sum();
    let threads = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(1 + (bytes >> 19) as usize);
    let loaded: Vec<(String, Arc<File>)> = thread::scope(|s| {
        let helpers: Vec<_> = (1..threads).map(|_| s.spawn(load_some)).collect();
        let mut all = load_some();
        for helper in helpers {
            all.extend(helper.join().unwrap_or_default());
        }
        all
    });

    let mut files = Files::with_capacity(loaded.len() * 2);
    let mut stats = LoadStats {
        cached_bytes: used.into_inner(),
        ..LoadStats::default()
    };
    for (rel, f) in loaded {
        if f.disk_path.is_some() {
            stats.disk_files += 1;
            stats.disk_bytes += f.size;
        } else {
            stats.cached_files += 1;
        }
        files.insert(rel, f);
    }
    if let Some(f) = files.get("404.html") {
        let page = File {
            ctype: f.ctype.clone(),
            cc: f.cc.clone(),
            imm_cc: None,
            etag: f.etag.clone(),
            body: f.body.clone(),
            disk_path: f.disk_path.clone(),
            size: f.size,
            pick: Default::default(),
            ranges: f.ranges,
            last_modified: f.last_modified.clone(),
            modified: f.modified,
            is_404_page: true,
            best: AtomicBool::new(f.best.load(Ordering::Relaxed)),
        };
        let cur = f.pick.load();
        let gz = cur[ACCEPT_GZIP].enc.map(|_| cur[ACCEPT_GZIP].body.clone());
        let br = cur[ACCEPT_BR].enc.map(|_| cur[ACCEPT_BR].body.clone());
        files.insert(NOT_FOUND_KEY.to_owned(), finished(page, gz, br));
    }
    let folders: Vec<(String, Arc<File>)> = files
        .iter()
        .filter_map(|(k, f)| {
            let dir = k.strip_suffix("index.html")?;
            (dir.is_empty() || dir.ends_with('/')).then(|| (dir.to_owned(), Arc::clone(f)))
        })
        .collect();
    files.extend(folders);
    (files, stats)
}

const NOT_FOUND_KEY: &str = "\x00404";

fn walkdir_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), true)];
    while let Some((dir, at_root)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') && !(at_root && name == ".well-known") {
                continue;
            }
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push((p, false));
            } else if ft.is_file() {
                let Ok(rel) = p.strip_prefix(root) else {
                    continue;
                };
                let rel = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, p));
            }
        }
    }
    out
}

fn recompress(files: &Files, load: usize) {
    let todo: Vec<&File> = files
        .iter()
        .filter(|(k, f)| !is_folder_key(k) && !f.ranges && !f.best.load(Ordering::Relaxed))
        .map(|(_, f)| &**f)
        .collect();
    let next = AtomicUsize::new(0);
    let workers = thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                run_when_idle();
                let mut replaced = 0;
                while let Some(f) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if LOADS.load(Ordering::Relaxed) != load {
                        return;
                    }
                    let old = f.pick.load_full();
                    let keep = |new: Option<Vec<u8>>, current: &Variant| {
                        smaller(new, current.body.len())
                            .or_else(|| current.enc.map(|_| current.body.clone()))
                    };
                    let gz = if old[ACCEPT_GZIP].enc.is_some() {
                        keep(gzip_of(&f.body, GZIP_BEST), &old[ACCEPT_GZIP])
                    } else {
                        None
                    };
                    let br = if old[ACCEPT_BR].enc.is_some() {
                        keep(
                            brotli_of(&f.body, BROTLI_BEST, brotli_window(f.body.len())),
                            &old[ACCEPT_BR],
                        )
                    } else {
                        None
                    };
                    f.pick.store(Arc::new(pick_table(f, gz, br)));
                    f.best.store(true, Ordering::Relaxed);
                    replaced += old[ACCEPT_GZIP]
                        .enc
                        .map_or(0, |_| old[ACCEPT_GZIP].body.len());
                    replaced += old[ACCEPT_BR].enc.map_or(0, |_| old[ACCEPT_BR].body.len());
                    drop(old);
                    if replaced >= RETURN_MEMORY_EVERY {
                        replaced = 0;
                        return_freed_memory_to_the_system();
                    }
                }
            });
        }
    });
    let reported = todo
        .iter()
        .filter(|f| !f.is_404_page && f.best.load(Ordering::Relaxed))
        .count();
    println!("recompressed {reported} files at the strongest levels");
}

fn run_when_idle() {
    #[cfg(target_os = "linux")]
    unsafe {
        let param = std::mem::zeroed::<libc::sched_param>();
        libc::sched_setscheduler(0, libc::SCHED_IDLE, &param);
    }
}

thread_local! {
    static DATE: Cell<(u32, [u8; 29])> = const { Cell::new((0, [0; 29])) };
}

fn push_date_end(out: &mut Vec<u8>) {
    let now = now_tick();
    let (made_at, mut text) = DATE.get();
    if made_at != now {
        text.copy_from_slice(&httpdate::fmt_http_date(SystemTime::now()).as_bytes()[..29]);
        DATE.set((now, text));
    }
    out.extend_from_slice(&text);
    out.extend_from_slice(b"\r\n\r\n");
}

#[derive(Default)]
struct Reply {
    keep_alive: bool,
    big_body: Option<Bytes>,
    disk: Option<(Arc<File>, u64, u64)>,
}

struct Req<'a> {
    method: &'a str,
    target: &'a str,
    http11: bool,
    accept_encoding: &'a [u8],
    if_none_match: Option<&'a [u8]>,
    if_modified_since: Option<&'a [u8]>,
    range: Option<&'a [u8]>,
    if_range: Option<&'a [u8]>,
    close: bool,
    has_body: bool,
    bad: bool,
}

fn read_req<'b>(r: &httparse::Request<'_, 'b>) -> Req<'b> {
    let mut q = Req {
        method: r.method.unwrap_or(""),
        target: r.path.unwrap_or(""),
        http11: r.version == Some(1),
        accept_encoding: b"",
        if_none_match: None,
        if_modified_since: None,
        range: None,
        if_range: None,
        close: false,
        has_body: false,
        bad: false,
    };
    let (mut hosts, mut lengths, mut keep_alive_token) = (0, 0, false);
    for h in r.headers.iter() {
        let n = h.name;
        if n.eq_ignore_ascii_case("host") {
            hosts += 1;
        } else if n.eq_ignore_ascii_case("accept-encoding") {
            q.accept_encoding = h.value;
        } else if n.eq_ignore_ascii_case("if-none-match") {
            q.if_none_match = Some(h.value);
        } else if n.eq_ignore_ascii_case("if-modified-since") {
            q.if_modified_since = Some(h.value);
        } else if n.eq_ignore_ascii_case("range") {
            q.range = Some(h.value);
        } else if n.eq_ignore_ascii_case("if-range") {
            q.if_range = Some(h.value);
        } else if n.eq_ignore_ascii_case("connection") {
            if contains_ignore_case(h.value, b"close") {
                q.close = true;
            }
            if contains_ignore_case(h.value, b"keep-alive") {
                keep_alive_token = true;
            }
        } else if n.eq_ignore_ascii_case("content-length") {
            lengths += 1;
            match std::str::from_utf8(h.value)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                Some(0) => {}
                Some(_) => q.has_body = true,
                None => q.bad = true,
            }
        } else if n.eq_ignore_ascii_case("transfer-encoding") {
            q.has_body = true;
        }
    }
    if (q.http11 && hosts != 1) || hosts > 1 || lengths > 1 {
        q.bad = true;
    }
    if !q.http11 && !keep_alive_token {
        q.close = true;
    }
    q
}

fn accept_mask(ae: &[u8]) -> usize {
    if !mode().compression {
        return ACCEPT_IDENTITY;
    }
    if ae == b"gzip, br" || ae == b"br, gzip" {
        return ACCEPT_BR;
    }
    accept_mask_of(std::str::from_utf8(ae).unwrap_or(""))
}

fn accept_mask_of(ae: &str) -> usize {
    let (mut br, mut gzip, mut any) = (None, None, None);
    for item in ae.split(',') {
        let mut parts = item.split(';');
        let coding = parts.next().unwrap_or("").trim();
        let refused = parts.any(|p| {
            let p = p.trim();
            p.get(..2).is_some_and(|k| k.eq_ignore_ascii_case("q="))
                && p.get(2..)
                    .and_then(|v| v.trim().parse::<f32>().ok())
                    .is_some_and(|q| q <= 0.0)
        });
        let slot = if coding.eq_ignore_ascii_case("br") {
            &mut br
        } else if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            &mut gzip
        } else if coding == "*" {
            &mut any
        } else {
            continue;
        };
        *slot = Some(!refused);
    }
    let br_ok = br.or(any).unwrap_or(false);
    let gzip_ok = gzip.or(any).unwrap_or(false);
    if br_ok {
        ACCEPT_BR
    } else if gzip_ok {
        ACCEPT_GZIP
    } else {
        ACCEPT_IDENTITY
    }
}

fn dynamic(out: &mut Vec<u8>, status: &str, headers: &[(&str, &str)], body: &[u8], head: bool) {
    status_line(out, status);
    push_header(out, "content-length", &body.len().to_string());
    for (n, v) in headers {
        push_header(out, n, v);
    }
    out.extend_from_slice(b"date: ");
    push_date_end(out);
    if !head {
        out.extend_from_slice(body);
    }
}

fn bare_error(out: &mut Vec<u8>, status: &str) {
    status_line(out, status);
    out.extend_from_slice(b"content-length: 0\r\nconnection: close\r\ndate: ");
    push_date_end(out);
}

fn finalize(out: &mut Vec<u8>, start: usize, http11: bool, keep_alive: bool) {
    if (http11 && keep_alive) || !out[start..].starts_with(b"HTTP/1.1 ") {
        return;
    }
    if !http11 {
        out[start + 5..start + 8].copy_from_slice(b"1.0");
    }
    let header: &[u8] = if !keep_alive && !http11 {
        return;
    } else if !keep_alive {
        b"connection: close\r\n"
    } else if !http11 {
        b"connection: keep-alive\r\n"
    } else {
        return;
    };
    let Some(end) = out[start..].windows(4).position(|w| w == b"\r\n\r\n") else {
        return;
    };
    let head = &out[start..start + end];
    if head
        .windows(13)
        .any(|w| w.eq_ignore_ascii_case(b"\r\nconnection:"))
    {
        return;
    }
    let at = start + end + 2;
    out.splice(at..at, header.iter().copied());
}

fn plain(out: &mut Vec<u8>, status: &str, cc: &str, extra: &[(&str, &str)], head: bool) {
    let mut h = vec![
        ("content-type", "text/plain; charset=utf-8"),
        ("cache-control", cc),
    ];
    h.extend_from_slice(extra);
    dynamic(out, status, &h, &status.as_bytes()[4..], head);
}

fn send_variant(out: &mut Vec<u8>, v: &Variant, head: bool, imm: bool) -> Option<Bytes> {
    out.extend_from_slice(v.head(imm));
    out.extend_from_slice(file_tail());
    push_date_end(out);
    if head || v.body.is_empty() {
        None
    } else {
        Some(v.body.clone())
    }
}

fn handle(files: &Files, q: &Req, out: &mut Vec<u8>) -> Reply {
    let head = q.method == "HEAD";
    let mut keep = !q.close;
    let done = |keep| Reply {
        keep_alive: keep,
        big_body: None,
        disk: None,
    };

    if q.bad {
        bare_error(out, BAD_REQUEST);
        return done(false);
    }
    if q.method != "GET" && !head {
        if q.has_body {
            keep = false;
        }
        const OTHER: [&str; 7] = [
            "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE", "CONNECT",
        ];
        if OTHER.contains(&q.method) {
            plain(
                out,
                METHOD_NOT_ALLOWED,
                &mode().error_cc,
                &[("allow", "GET, HEAD")],
                false,
            );
        } else {
            dynamic(
                out,
                NOT_IMPLEMENTED,
                &[("content-type", "text/plain; charset=utf-8")],
                b"Not Implemented",
                false,
            );
        }
        return done(keep);
    }
    let raw_target = q.target.split('#').next().unwrap_or("");
    let target = if raw_target.starts_with('/') {
        raw_target
    } else {
        match raw_target.split_once("://") {
            Some((scheme, rest))
                if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
            {
                rest.find('/').map_or("/", |i| &rest[i..])
            }
            _ => raw_target,
        }
    };
    if q.has_body || !target.starts_with('/') {
        bare_error(out, BAD_REQUEST);
        return done(false);
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let p = percent_encoding::percent_decode_str(path).decode_utf8_lossy();

    let redirect = |out: &mut Vec<u8>, location: String| {
        let location = location + &query_suffix(query);
        plain(
            out,
            MOVED_PERMANENTLY,
            &mode().redirect_cc,
            &[("location", location.as_str())],
            head,
        );
        done(keep)
    };
    if let Some(dir) = p.strip_suffix("index.html").filter(|d| d.ends_with('/')) {
        return redirect(out, redirect_target(dir));
    }

    let key = p.strip_prefix('/').unwrap_or(&p);
    let Some(f) = files.get(key) else {
        if key.eq_ignore_ascii_case("favicon.ico") && files.contains_key("favicon.png") {
            return redirect(out, "/favicon.png".to_owned());
        }
        if !p.ends_with('/') && files.contains_key(&format!("{key}/")) {
            return redirect(out, redirect_target(&format!("{p}/")));
        }
        return match files.get(NOT_FOUND_KEY) {
            Some(page) => send_file(out, page, q, head, keep, false),
            None => {
                plain(out, NOT_FOUND, &mode().error_cc, &[], head);
                done(keep)
            }
        };
    };

    let imm = f.imm_cc.is_some() && wants_version(query, &f.etag);
    if mode().etags {
        let table = f.pick.load();
        let v = &table[accept_mask(q.accept_encoding)];
        let fresh = match q.if_none_match {
            Some(inm) => etag_matches(inm, &v.etag),
            None => q
                .if_modified_since
                .is_some_and(|ims| not_modified_since(ims, f.modified)),
        };
        if fresh {
            out.extend_from_slice(v.not_modified(imm));
            push_date_end(out);
            return done(keep);
        }
    }
    send_file(out, f, q, head, keep, imm)
}

fn send_file(
    out: &mut Vec<u8>,
    f: &Arc<File>,
    q: &Req,
    head: bool,
    keep: bool,
    imm: bool,
) -> Reply {
    let table = f.pick.load();
    let v = &table[accept_mask(q.accept_encoding)];
    let mut reply = Reply {
        keep_alive: keep,
        ..Reply::default()
    };
    let size = if f.disk_path.is_some() {
        f.size
    } else {
        v.body.len()
    };
    let current = q.if_range.is_none_or(|ir| {
        ir.is_empty()
            || (mode().etags && (ir == f.etag.as_bytes() || ir == f.last_modified.as_bytes()))
    });
    let range = q
        .range
        .filter(|_| f.ranges && current && !head && !f.is_404_page)
        .and_then(|r| std::str::from_utf8(r).ok())
        .map_or(ByteRange::Ignore, |r| parse_range(r, size));
    let (start, end, status, content_range) = match range {
        ByteRange::Ignore if f.disk_path.is_none() => {
            reply.big_body = send_variant(out, v, head, imm);
            return reply;
        }
        ByteRange::Ignore if f.is_404_page => (0, size, NOT_FOUND, None),
        ByteRange::Ignore => (0, size, OK, None),
        ByteRange::Part(start, end) => (
            start,
            end + 1,
            PARTIAL_CONTENT,
            Some(format!("bytes {start}-{end}/{size}")),
        ),
        ByteRange::Unsatisfiable => {
            let content_range = format!("bytes */{size}");
            plain(
                out,
                RANGE_NOT_SATISFIABLE,
                &mode().error_cc,
                &[
                    ("accept-ranges", "bytes"),
                    ("content-range", &content_range),
                ],
                false,
            );
            return reply;
        }
    };
    status_line(out, status);
    push_header(out, "content-length", &(end - start).to_string());
    let cc = f.imm_cc.as_deref().filter(|_| imm).unwrap_or(&f.cc);
    file_headers(out, f, v.enc, content_range.as_deref(), cc);
    out.extend_from_slice(file_tail());
    push_date_end(out);
    if !head && end > start {
        match &f.disk_path {
            Some(_) => reply.disk = Some((Arc::clone(f), start as u64, (end - start) as u64)),
            None => reply.big_body = Some(v.body.slice(start..end)),
        }
    }
    reply
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
async fn stream_disk(s: &mut TcpStream, path: &Path, offset: u64, len: u64) -> bool {
    use std::os::fd::AsRawFd;
    let f = match tokio::fs::File::open(path).await {
        Ok(f) => f.into_std().await,
        Err(_) => return false,
    };
    let (sock, file) = (s.as_raw_fd(), f.as_raw_fd());
    let mut off = offset as libc::off_t;
    let end = off + len as libc::off_t;
    while off < end {
        let want = (end - off).min(1 << 20) as usize;
        let sent = s.async_io(tokio::io::Interest::WRITABLE, || {
            match unsafe { libc::sendfile(sock, file, &mut off, want) } {
                n if n < 0 => Err(io::Error::last_os_error()),
                n => Ok(n),
            }
        });
        match timeout(WRITE_TIMEOUT, sent).await {
            Ok(Ok(n)) if n > 0 => {}
            _ => return false,
        }
    }
    true
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
async fn stream_disk(s: &mut TcpStream, path: &Path, offset: u64, len: u64) -> bool {
    use tokio::io::AsyncSeekExt;
    let mut f = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return false,
    };
    if offset > 0 && f.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
        return false;
    }
    let mut left = len;
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        let n = std::cmp::min(left, buf.len() as u64) as usize;
        let n = match timeout(WRITE_TIMEOUT, f.read(&mut buf[..n])).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(n)) => n,
        };
        if write_two(s, &buf[..n], &[]).await.is_err() {
            return false;
        }
        left -= n as u64;
    }
    true
}

async fn write_two(s: &mut TcpStream, mut a: &[u8], mut b: &[u8]) -> io::Result<()> {
    while !a.is_empty() || !b.is_empty() {
        let wrote = if a.is_empty() {
            s.try_write(b)
        } else if b.is_empty() {
            s.try_write(a)
        } else {
            s.try_write_vectored(&[IoSlice::new(a), IoSlice::new(b)])
        };
        let n = match wrote {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                timeout(WRITE_TIMEOUT, s.writable())
                    .await
                    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
                continue;
            }
            Err(e) => return Err(e),
        };
        let k = n.min(a.len());
        a = &a[k..];
        b = &b[n - k..];
    }
    Ok(())
}

async fn flush(s: &mut TcpStream, out: &mut Vec<u8>, body: &[u8]) -> bool {
    let ok = write_two(s, out, body).await.is_ok();
    out.clear();
    shrink_idle(out);
    ok
}

fn shrink_idle(buf: &mut Vec<u8>) {
    let keep = if buf.len() <= CONN_BUF_KEEP {
        CONN_BUF_KEEP
    } else {
        buf.len().saturating_add(CONN_BUF_KEEP).min(MAX_HEAD)
    };
    if buf.capacity() > keep {
        buf.shrink_to(keep);
    }
}

fn prepare_read(buf: &mut Vec<u8>) {
    let room = MAX_HEAD.saturating_sub(buf.len());
    let chunk = room.min(CONN_BUF_KEEP);
    if chunk == 0 {
        return;
    }
    let spare = buf.capacity().saturating_sub(buf.len());
    if spare > chunk {
        buf.shrink_to(buf.len() + chunk);
    } else if spare < chunk {
        buf.reserve(chunk);
    }
}

thread_local! {
    static SPARE: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
    static BUSY: Cell<usize> = const { Cell::new(0) };
}

#[derive(Default)]
struct Spare(Vec<u8>);

impl Spare {
    fn take() -> Self {
        let buf = SPARE.try_with(|spare| spare.borrow_mut().pop());
        Spare(buf.ok().flatten().unwrap_or_default())
    }
}

impl Drop for Spare {
    fn drop(&mut self) {
        if self.0.capacity() == 0 || self.0.capacity() > 2 * CONN_BUF_KEEP {
            return;
        }
        let mut buf = std::mem::take(&mut self.0);
        buf.clear();
        let _ = SPARE.try_with(|spare| {
            let mut spare = spare.borrow_mut();
            if spare.len() < SPARE_BUFFERS {
                spare.push(buf);
            }
        });
    }
}

impl Deref for Spare {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.0
    }
}

impl DerefMut for Spare {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

struct Busy;

impl Busy {
    fn start() -> Self {
        BUSY.set(BUSY.get() + 1);
        Busy
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let _ = BUSY.try_with(|busy| busy.set(busy.get().saturating_sub(1)));
    }
}

enum Parsed {
    Reply(usize, Reply),
    Partial,
    Refused(&'static str),
}

fn answer(buf: &[u8], out: &mut Vec<u8>, last: bool) -> Parsed {
    let mut hs = [const { MaybeUninit::<httparse::Header>::uninit() }; MAX_HEADERS];
    let mut r = httparse::Request::new(&mut []);
    match r.parse_with_uninit_headers(buf, &mut hs) {
        Ok(httparse::Status::Complete(n)) if n > MAX_HEAD => {
            Parsed::Refused(REQUEST_HEADER_FIELDS_TOO_LARGE)
        }
        Ok(httparse::Status::Complete(n)) => {
            let q = read_req(&r);
            let start = out.len();
            let mut reply = handle(&SITE.load(), &q, out);
            if last {
                reply.keep_alive = false;
            }
            finalize(out, start, q.http11, reply.keep_alive);
            Parsed::Reply(n, reply)
        }
        Ok(httparse::Status::Partial) => Parsed::Partial,
        Err(httparse::Error::TooManyHeaders) => Parsed::Refused(REQUEST_HEADER_FIELDS_TOO_LARGE),
        Err(_) => Parsed::Refused(BAD_REQUEST),
    }
}

async fn connection(mut s: TcpStream, _counted: Counted) {
    #[cfg(not(target_os = "linux"))]
    let _ = s.set_nodelay(true);
    let mut charge = HeadCharge(0);
    let (mut buf, mut out) = (Spare::default(), Spare::default());
    let mut requests: usize = 0;
    let mut head_begun = false;
    let mut deadline = now_tick() + HEAD_TICKS;
    let mut timer_tick = deadline;
    let timer = tokio::time::sleep(REQUEST_HEAD_TIMEOUT);
    tokio::pin!(timer);
    loop {
        if deadline < timer_tick {
            timer_tick = deadline;
            let left = deadline.saturating_sub(now_tick());
            timer
                .as_mut()
                .reset(tokio::time::Instant::now() + TICK * left);
        }
        loop {
            tokio::select! {
                biased;
                ready = std::future::poll_fn(|cx| s.poll_read_ready(cx)) => match ready {
                    Ok(()) => break,
                    Err(_) => return,
                },
                _ = &mut timer => {
                    let left = deadline.saturating_sub(now_tick());
                    if left == 0 {
                        return;
                    }
                    timer_tick = deadline;
                    timer.as_mut().reset(tokio::time::Instant::now() + TICK * left);
                }
            }
        }
        if buf.capacity() == 0 {
            (buf, out) = (Spare::take(), Spare::take());
        }
        prepare_read(&mut buf);
        let want = if buf.is_empty() {
            0
        } else {
            buf.capacity().saturating_sub(2 * CONN_BUF_KEEP)
        };
        if !charge.set(want) {
            bare_error(&mut out, REQUEST_HEADER_FIELDS_TOO_LARGE);
            let _ = flush(&mut s, &mut out, &[]).await;
            return;
        }
        let read = tokio::select! {
            biased;
            read = s.read_buf(&mut *buf) => Some(read),
            _ = std::future::ready(()) => None,
        };
        match read {
            Some(Ok(n)) if n > 0 => {}
            Some(_) => return,
            None => {
                if buf.is_empty() {
                    (buf, out) = (Spare::default(), Spare::default());
                }
                continue;
            }
        }

        let _busy = Busy::start();
        let mut pos = 0;
        loop {
            let last = requests + 1 >= MAX_KEEPALIVE_REQUESTS;
            let (consumed, reply) = match answer(&buf[pos..], &mut out, last) {
                Parsed::Reply(n, reply) => (n, reply),
                Parsed::Partial => break,
                Parsed::Refused(status) => {
                    bare_error(&mut out, status);
                    let _ = flush(&mut s, &mut out, &[]).await;
                    return;
                }
            };
            requests += 1;
            pos += consumed;
            if let Some(body) = reply.big_body {
                if !flush(&mut s, &mut out, &body).await {
                    return;
                }
            } else if let Some((file, off, len)) = reply.disk {
                if !flush(&mut s, &mut out, &[]).await {
                    return;
                }
                let Some(path) = &file.disk_path else { return };
                if !stream_disk(&mut s, path, off, len).await {
                    return;
                }
            }
            if !reply.keep_alive {
                let _ = flush(&mut s, &mut out, &[]).await;
                return;
            }
            if out.len() >= FLUSH_AT && !flush(&mut s, &mut out, &[]).await {
                return;
            }
        }
        if pos > 0 {
            buf.drain(..pos);
            head_begun = false;
        }
        shrink_idle(&mut buf);
        if !out.is_empty() && !flush(&mut s, &mut out, &[]).await {
            return;
        }
        if buf.len() >= MAX_HEAD {
            bare_error(&mut out, REQUEST_HEADER_FIELDS_TOO_LARGE);
            let _ = flush(&mut s, &mut out, &[]).await;
            return;
        }
        if SHUTTING_DOWN.load(Ordering::Relaxed) {
            return;
        }
        if buf.is_empty() {
            (buf, out) = (Spare::default(), Spare::default());
            let _ = charge.set(0);
            head_begun = false;
            if requests > 0 {
                deadline = now_tick() + KEEP_ALIVE_TICKS.load(Ordering::Relaxed);
            }
        } else if !head_begun {
            head_begun = true;
            deadline = now_tick() + HEAD_TICKS;
        }
    }
}

fn listener(addr: SocketAddr) -> io::Result<std::net::TcpListener> {
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        s.set_only_v6(false)?;
    }
    s.set_reuse_address(true)?;
    s.set_tcp_nodelay(true)?;
    #[cfg(target_os = "linux")]
    {
        s.set_reuse_port(true)?;
        s.set_tcp_user_timeout(Some(WRITE_TIMEOUT))?;
        s.set_tcp_notsent_lowat(NOTSENT_LOWAT)?;
    }
    s.set_nonblocking(true)?;
    s.bind(&addr.into())?;
    s.listen(i32::MAX)?;
    Ok(s.into())
}

const OVERLOAD_RESPONSE: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\n\
Connection: close\r\n\
Retry-After: 1\r\n\
Content-Length: 0\r\n\
\r\n";

fn worker_count() -> usize {
    if cfg!(target_os = "linux") {
        thread::available_parallelism().map_or(1, |n| n.get())
    } else {
        1
    }
}

const ACCEPT_BACKOFF: Duration = Duration::from_millis(10);

struct Worker {
    handle: tokio::runtime::Handle,
    load: Arc<AtomicUsize>,
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn least_loaded<'a>(workers: &'a [Worker], turn: &mut usize) -> &'a Worker {
    let n = workers.len();
    *turn = turn.wrapping_add(1);
    (0..n)
        .map(|i| &workers[(*turn + i) % n])
        .min_by_key(|w| w.load.load(Ordering::Relaxed))
        .expect("at least one worker")
}

fn wait_for_connection(l: &std::net::TcpListener) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: l.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut fd, 1, 100) };
    }
    #[cfg(not(unix))]
    {
        let _ = l;
        thread::sleep(Duration::from_millis(5));
    }
}

fn accept(l: std::net::TcpListener, max_connections: Option<usize>, workers: Vec<Worker>) {
    let mut turn = 0;
    while !SHUTTING_DOWN.load(Ordering::Relaxed) {
        match l.accept() {
            Ok((s, peer)) => {
                let _ = s.set_nonblocking(true);
                match Counted::try_new(max_connections, Some(peer.ip().to_canonical())) {
                    Some(counted) => {
                        let w = least_loaded(&workers, &mut turn);
                        w.load.fetch_add(1, Ordering::Relaxed);
                        let slot = Slot(Arc::clone(&w.load));
                        w.handle.spawn(async move {
                            let _slot = slot;
                            if let Ok(s) = TcpStream::from_std(s) {
                                connection(s, counted).await;
                            }
                        });
                    }
                    None => {
                        let _ = (&s).write(OVERLOAD_RESPONSE);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_for_connection(&l),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => thread::sleep(ACCEPT_BACKOFF),
        }
    }
}

#[cfg_attr(
    not(all(target_os = "linux", target_env = "gnu")),
    allow(unused_variables)
)]
fn keep_freed_blocks(keep: bool) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        const M_TRIM_THRESHOLD: i32 = -1;
        const M_MMAP_THRESHOLD: i32 = -3;
        let (trim, mmap) = if keep {
            (64 << 20, 16 << 20)
        } else {
            (128 << 10, 128 << 10)
        };
        unsafe {
            mallopt(M_TRIM_THRESHOLD, trim);
            mallopt(M_MMAP_THRESHOLD, mmap);
        }
    }
}

fn return_freed_memory_to_the_system() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        unsafe {
            malloc_trim(0);
        }
    }
}

fn main() {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGUSR1, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let mode_name = env_str("MODE", "cache-all");
    let Some(m) = Mode::named(&mode_name) else {
        let names: Vec<&str> = MODES.iter().map(|m| m.0).collect();
        eprintln!("bad MODE {mode_name:?}: use one of {}", names.join(", "));
        std::process::exit(1);
    };
    let _ = MODE.set(m);
    let root = env_str("ROOT", "/root/www");
    let port: u16 = env_num("PORT", 80);
    let keep_alive = env_num("KEEP_ALIVE", DEFAULT_KEEP_ALIVE).clamp(1, 365 * 24 * 3600);
    let per_ip = env_num("MAX_CONNECTIONS_PER_IP", DEFAULT_PER_IP);
    PER_IP_LIMIT.store(per_ip, Ordering::Relaxed);
    let keep_alive_ticks = keep_alive * 1000 / TICK.as_millis() as u64;
    KEEP_ALIVE_TICKS.store(keep_alive_ticks as u32, Ordering::Relaxed);
    let max_in_memory = env_num("MAX_IN_MEMORY", DEFAULT_MAX_IN_MEMORY);
    let usable = usable_memory();
    let max_connections = match env_num("MAX_CONNECTIONS", 0) {
        0 => None,
        n => Some(n),
    };
    let max_connections_label = max_connections.map_or("unlimited".to_owned(), |n| n.to_string());
    HEAD_BUDGET.store(env_num("HEAD_MEMORY", usable / 16), Ordering::Relaxed);
    println!(
        "mode: {mode_name}, usable memory {} MiB, max connections {max_connections_label}, head budget {} MiB",
        usable >> 20,
        HEAD_BUDGET.load(Ordering::Relaxed) >> 20,
    );
    thread::spawn(|| loop {
        thread::sleep(TICK);
        let tick = TICKS.fetch_add(1, Ordering::Relaxed);
        let n = OPEN_CONNECTIONS.load(Ordering::Relaxed);
        let peak = PEAK_SINCE_TRIM.load(Ordering::Relaxed);
        if tick.is_multiple_of(20) && peak > n + 512 {
            PEAK_SINCE_TRIM.store(n, Ordering::Relaxed);
            return_freed_memory_to_the_system();
        }
    });
    let cache_memory = env_bytes("CACHE_MEMORY", usable / 4);
    raise_nofile();

    let addr: SocketAddr = if std::net::TcpListener::bind(("::", 0)).is_ok() {
        (std::net::Ipv6Addr::UNSPECIFIED, port).into()
    } else {
        (std::net::Ipv4Addr::UNSPECIFIED, port).into()
    };
    let n = worker_count();

    if let Err(e) = probe(addr) {
        die_listen(port, &e);
    }
    let listener = match listener(addr) {
        Ok(l) => l,
        Err(e) => die_listen(port, &e),
    };

    if !refresh("loaded", &root, max_in_memory, cache_memory) {
        eprintln!(
            "no files found under {root}\n\
             put your website there, or name another folder with ROOT=/path/to/site"
        );
        std::process::exit(1);
    }
    println!(
        "max in-memory file: {max_in_memory} bytes, max connections: {max_connections_label}, per address: {}, header timeout: {}s, keep-alive idle: {}s, write timeout: {}s, max requests per connection: {MAX_KEEPALIVE_REQUESTS}",
        if per_ip == 0 { "unlimited".to_owned() } else { per_ip.to_string() },
        REQUEST_HEAD_TIMEOUT.as_secs(),
        keep_alive,
        WRITE_TIMEOUT.as_secs(),
    );
    println!(
        "listening on {addr} with {n} per-core workers, new connections go to the least busy one"
    );

    let mut stop_txs = Vec::with_capacity(n);
    let mut workers = Vec::with_capacity(n);
    let mut threads = Vec::with_capacity(n + 1);
    for _ in 0..n {
        let (stop_tx, mut stop) = watch::channel(false);
        stop_txs.push(stop_tx);
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        threads.push(thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = handle_tx.send(rt.handle().clone());
            rt.block_on(async move {
                let _ = stop.changed().await;
                let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
                while BUSY.get() > 0 && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
        }));
        workers.push(Worker {
            handle: handle_rx.recv().expect("worker runtime"),
            load: Arc::new(AtomicUsize::new(0)),
        });
    }
    threads.push(thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        accept(listener, max_connections, workers);
    }));

    let (reload, reloads) = std::sync::mpsc::channel::<()>();
    thread::spawn(move || {
        while reloads.recv().is_ok() {
            while reloads.try_recv().is_ok() {}
            if !refresh("reloaded", &root, max_in_memory, cache_memory) {
                println!("reload: no files found under {root}, so the site stays as it was");
            }
        }
    });

    wait_for_shutdown_signal(|| {
        let _ = reload.send(());
    });
    println!(
        "shutting down: finishing in-flight requests (up to {} s)",
        SHUTDOWN_TIMEOUT.as_secs()
    );
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    for stop_tx in &stop_txs {
        let _ = stop_tx.send(true);
    }
    for t in threads {
        let _ = t.join();
    }
}

fn refresh(done: &str, root: &str, max_in_memory: usize, cache_memory: usize) -> bool {
    let old = SITE.load_full();
    keep_freed_blocks(true);
    let (files, stats) = load(Path::new(root), max_in_memory, cache_memory, &old);
    keep_freed_blocks(false);
    let total = stats.cached_files + stats.disk_files;
    if total == 0 {
        return false;
    }
    if !files.contains_key("") {
        println!("warning: {root} has no index.html, so the home page will be \"404 Not Found\"");
    }
    println!(
        "{done} {total} files from {root} (cache budget {cache_memory} bytes): {} cached ({} bytes), {} served from disk ({} bytes)",
        stats.cached_files, stats.cached_bytes, stats.disk_files, stats.disk_bytes,
    );
    let files = Arc::new(files);
    SITE.store(Arc::clone(&files));
    drop(old);
    let load = LOADS.fetch_add(1, Ordering::Relaxed) + 1;
    return_freed_memory_to_the_system();
    if mode().compression {
        thread::spawn(move || {
            recompress(&files, load);
            return_freed_memory_to_the_system();
        });
    }
    true
}

fn probe(addr: SocketAddr) -> io::Result<()> {
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        s.set_only_v6(false)?;
    }
    s.set_reuse_address(true)?;
    s.bind(&addr.into())?;
    s.listen(1)?;
    Ok(())
}

fn die_listen(port: u16, e: &io::Error) -> ! {
    if e.kind() == io::ErrorKind::PermissionDenied {
        let bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<binary>".to_owned());
        eprintln!(
            "listen on :{port}: permission denied\n\
             run it with sudo, or allow it once with `sudo setcap cap_net_bind_service=+ep {bin}`,\n\
             or pick a port above 1023, like PORT=8080"
        );
    } else if e.kind() == io::ErrorKind::AddrInUse {
        eprintln!("listen on :{port}: port {port} is already in use");
    } else {
        eprintln!("listen on :{port}: {e}");
    }
    std::process::exit(1);
}

fn raise_nofile() {
    #[cfg(unix)]
    unsafe {
        let mut limit = std::mem::zeroed::<libc::rlimit>();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
                println!("open file limit: {}", limit.rlim_cur);
            }
        }
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn wait_for_shutdown_signal(reload: impl Fn()) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
                let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
                let mut usr1 = signal(SignalKind::user_defined1()).expect("SIGUSR1 handler");
                let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
                loop {
                    tokio::select! {
                        _ = term.recv() => break,
                        _ = int.recv() => break,
                        _ = usr1.recv() => reload(),
                        _ = hup.recv() => reload(),
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn req<'a>(method: &'a str, target: &'a str, ae: &'a [u8]) -> Req<'a> {
        Req {
            method,
            target,
            http11: true,
            accept_encoding: ae,
            if_none_match: None,
            if_modified_since: None,
            range: None,
            if_range: None,
            close: false,
            has_body: false,
            bad: false,
        }
    }

    fn header<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
        let prefix = format!("{name}: ");
        raw.lines().find_map(|line| line.strip_prefix(&prefix))
    }

    fn decode_gzip(body: &[u8]) -> Vec<u8> {
        let mut dec = flate2::read::GzDecoder::new(body);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        out
    }

    fn decode_br(body: &[u8]) -> Vec<u8> {
        let mut dec = brotli::Decompressor::new(body, 4096);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        out
    }

    fn cache_all() -> &'static Mode {
        let _ = MODE.set(Mode::named("cache-all").unwrap());
        mode()
    }

    #[test]
    fn modes_match_the_old_folders() {
        let year = "public, max-age=31536000, immutable";
        let hour = "public, max-age=3600";
        let never = "no-store, no-cache, must-revalidate, max-age=0";
        let five = "public, max-age=300, stale-while-revalidate=60, stale-if-error=86400";
        let nt = ", no-transform";
        let expected = [
            (
                "cache-all",
                true,
                true,
                format!("{five}{nt}"),
                format!("{hour}{nt}"),
                "no-store".to_owned(),
            ),
            (
                "cache-1-minute",
                true,
                true,
                format!("public, max-age=60{nt}"),
                format!("{hour}{nt}"),
                "no-store".to_owned(),
            ),
            (
                "cache-assets-only",
                true,
                true,
                format!("no-cache, must-revalidate{nt}"),
                format!("{hour}{nt}"),
                "no-store".to_owned(),
            ),
            (
                "no-cache+compression",
                true,
                false,
                format!("{never}{nt}"),
                format!("{never}{nt}"),
                format!("{never}{nt}"),
            ),
            (
                "cache-all-no-compression",
                false,
                true,
                five.to_owned(),
                hour.to_owned(),
                "no-store".to_owned(),
            ),
            (
                "cache-1-minute-no-compression",
                false,
                true,
                "public, max-age=60".to_owned(),
                hour.to_owned(),
                "no-store".to_owned(),
            ),
            (
                "cache-assets-only-no-compression",
                false,
                true,
                "no-cache, must-revalidate".to_owned(),
                hour.to_owned(),
                "no-store".to_owned(),
            ),
            (
                "no-cache",
                false,
                false,
                never.to_owned(),
                never.to_owned(),
                never.to_owned(),
            ),
        ];
        for (name, compression, etags, page, asset, error) in expected {
            let m = Mode::named(name).unwrap();
            assert_eq!((m.compression, m.etags), (compression, etags), "{name}");
            assert_eq!(m.page_cc, page, "{name}");
            assert_eq!(m.asset_cc, asset, "{name}");
            assert_eq!(m.redirect_cc, asset, "{name}");
            let top = if name.starts_with("no-cache") {
                never
            } else {
                year
            };
            let immutable = if m.compression {
                format!("{top}{nt}")
            } else {
                top.to_owned()
            };
            assert_eq!(m.immutable_cc, immutable, "{name}");
            assert_eq!(m.error_cc, error, "{name}");
        }
        assert!(Mode::named("cache-everything").is_none());
    }

    struct Tmp(std::path::PathBuf);
    impl Tmp {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("rawstatic-{label}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Tmp(path)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_full_cache_keeps_the_small_files() {
        cache_all();
        let tmp = Tmp::new("budget");
        std::fs::write(tmp.0.join("small.bin"), [1u8; 1000]).unwrap();
        std::fs::write(tmp.0.join("large.bin"), [2u8; 5000]).unwrap();
        let (files, stats) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, 2000, &Files::default());
        assert!(files["small.bin"].disk_path.is_none());
        assert!(files["large.bin"].disk_path.is_some());
        assert_eq!((stats.cached_files, stats.cached_bytes), (1, 1000));
        assert_eq!((stats.disk_files, stats.disk_bytes), (1, 5000));

        let (files, stats) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, 500, &Files::default());
        assert!(files.values().all(|f| f.disk_path.is_some()));
        assert_eq!((stats.cached_files, stats.cached_bytes), (0, 0));
    }

    #[test]
    fn a_file_on_disk_gets_a_new_etag_when_it_changes() {
        cache_all();
        let tmp = Tmp::new("etag");
        let path = tmp.0.join("video.mp4");
        std::fs::write(&path, [0u8; 4096]).unwrap();
        let (first, _) = load(&tmp.0, 1024, usize::MAX, &Files::default());
        let (again, _) = load(&tmp.0, 1024, usize::MAX, &Files::default());
        assert!(first["video.mp4"].disk_path.is_some());
        assert_eq!(first["video.mp4"].etag, again["video.mp4"].etag);
        std::fs::write(&path, [0u8; 4097]).unwrap();
        let (changed, _) = load(&tmp.0, 1024, usize::MAX, &Files::default());
        assert_ne!(first["video.mp4"].etag, changed["video.mp4"].etag);
    }

    #[test]
    fn a_large_file_with_the_same_size_and_mtime_gets_a_new_etag() {
        cache_all();
        let tmp = Tmp::new("etag-large");
        let path = tmp.0.join("video.mp4");
        let size = DEFAULT_MAX_IN_MEMORY + 1;
        std::fs::write(&path, vec![0u8; size]).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let (first, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, usize::MAX, &Files::default());
        assert!(first["video.mp4"].disk_path.is_some());
        assert_eq!(first["video.mp4"].size, size);

        let body = vec![1u8; size];
        std::fs::write(&path, &body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.len(), size as u64);
        assert_eq!(meta.modified().unwrap(), modified);

        let (reloaded, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, usize::MAX, &first);
        assert_ne!(first["video.mp4"].etag, reloaded["video.mp4"].etag);
        assert_eq!(
            reloaded["video.mp4"].etag,
            format!("\"{:016x}\"", fnv1a(&body))
        );
    }

    #[test]
    fn a_reload_keeps_what_did_not_change() {
        cache_all();
        let tmp = Tmp::new("reload");
        let page = "<p>the same line again and again</p>\n".repeat(100);
        std::fs::write(tmp.0.join("index.html"), &page).unwrap();
        std::fs::write(tmp.0.join("old.html"), &page).unwrap();
        std::fs::write(tmp.0.join("gone.html"), &page).unwrap();
        std::fs::write(tmp.0.join("video.mp4"), [0u8; 4096]).unwrap();
        let (first, _) = load(&tmp.0, 4000, usize::MAX, &Files::default());
        recompress(&first, LOADS.load(Ordering::Relaxed));
        assert!(first["index.html"].best.load(Ordering::Relaxed));

        std::fs::write(tmp.0.join("old.html"), "<p>new words</p>").unwrap();
        std::fs::write(tmp.0.join("new.html"), "<p>hello</p>").unwrap();
        std::fs::remove_file(tmp.0.join("gone.html")).unwrap();
        let (second, stats) = load(&tmp.0, 4000, usize::MAX, &first);

        assert!(Arc::ptr_eq(&first["index.html"], &second["index.html"]));
        assert!(Arc::ptr_eq(&second["index.html"], &second[""]));
        assert!(Arc::ptr_eq(&first["video.mp4"], &second["video.mp4"]));
        assert!(second["index.html"].best.load(Ordering::Relaxed));
        assert!(!Arc::ptr_eq(&first["old.html"], &second["old.html"]));
        assert_eq!(&second["old.html"].body[..], b"<p>new words</p>");
        assert!(!second["old.html"].best.load(Ordering::Relaxed));
        assert!(second.contains_key("new.html") && !second.contains_key("gone.html"));
        let kept = second["index.html"].pick.load();
        let copies = kept[ACCEPT_GZIP].body.len() + kept[ACCEPT_BR].body.len();
        let small = "<p>new words</p>".len() + "<p>hello</p>".len();
        assert_eq!(stats.cached_bytes, page.len() + copies + small);
        assert_eq!((stats.cached_files, stats.disk_files), (3, 1));
    }

    #[test]
    fn one_connection_answers_requests_in_order() {
        cache_all();
        let tmp = Tmp::new("conn");
        std::fs::write(tmp.0.join("index.html"), b"<p>hi</p>").unwrap();
        std::fs::write(tmp.0.join("big.bin"), [7u8; 3000]).unwrap();
        let (files, _) = load(&tmp.0, 1024, 1 << 20, &Files::default());
        SITE.store(Arc::new(files));
        let l = listener("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = l.local_addr().unwrap();
        let workers: Vec<Worker> = (0..2)
            .map(|_| {
                let (tx, rx) = std::sync::mpsc::channel();
                thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    tx.send(rt.handle().clone()).unwrap();
                    rt.block_on(std::future::pending::<()>());
                });
                Worker {
                    handle: rx.recv().unwrap(),
                    load: Arc::new(AtomicUsize::new(0)),
                }
            })
            .collect();
        thread::spawn(move || accept(l, None, workers));
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.write_all(
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n\
              GET /big.bin HTTP/1.1\r\nHost: x\r\nRange: bytes=10-19\r\n\r\n\
              GET /nope HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut all = Vec::new();
        c.read_to_end(&mut all).unwrap();
        let text = String::from_utf8_lossy(&all);
        let at = |status: &str| {
            text.find(status)
                .unwrap_or_else(|| panic!("{status}\n{text}"))
        };
        let (ok, part, missing) = (at("200 OK"), at("206 Partial"), at("404 Not Found"));
        assert!(ok < part && part < missing, "{text}");
        assert!(text.contains("<p>hi</p>"), "{text}");
        assert!(text.contains("content-range: bytes 10-19/3000"), "{text}");
        assert!(all.windows(10).any(|w| w == [7u8; 10]), "{text}");
        assert!(text.contains("connection: close"), "{text}");
    }

    #[test]
    fn validators_are_per_encoding_and_parsed_as_lists() {
        cache_all();
        let tmp = Tmp::new("validators");
        let page = "<p>the same line again and again</p>\n".repeat(100);
        std::fs::write(tmp.0.join("index.html"), &page).unwrap();
        let (files, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, usize::MAX, &Files::default());
        let get = |ae: &[u8], inm: Option<&[u8]>, ims: Option<&[u8]>| {
            let mut q = req("GET", "/", ae);
            q.if_none_match = inm;
            q.if_modified_since = ims;
            let mut out = Vec::new();
            handle(&files, &q, &mut out);
            String::from_utf8_lossy(&out).into_owned()
        };
        let plain = get(b"identity", None, None);
        let gz = get(b"gzip", None, None);
        let br = get(b"br", None, None);
        let tags: Vec<String> = [&plain, &gz, &br]
            .iter()
            .map(|t| header(t, "etag").unwrap().to_owned())
            .collect();
        assert!(
            tags[0].starts_with('"') && tags[1].starts_with("W/\"") && tags[1].ends_with("-gz\""),
            "{tags:?}"
        );
        assert!(tags[2].ends_with("-br\""), "{tags:?}");
        assert!(tags[0] != tags[1] && tags[1] != tags[2] && tags[0] != tags[2]);
        let lm = header(&plain, "last-modified").unwrap().to_owned();
        assert!(lm.ends_with(" GMT"), "{lm}");

        let status = |t: &str| t.lines().next().unwrap().to_owned();
        assert!(status(&get(b"br", Some(tags[2].as_bytes()), None)).contains("304"));
        assert!(status(&get(b"br", Some(&tags[2].as_bytes()[2..]), None)).contains("304"));
        let list = format!("\"zzz\", {} ,W/\"yyy\"", tags[2]);
        assert!(status(&get(b"br", Some(list.as_bytes()), None)).contains("304"));
        assert!(status(&get(b"br", Some(b"*"), None)).contains("304"));
        assert!(status(&get(b"br", Some(tags[1].as_bytes()), None)).contains("200"));
        assert!(status(&get(b"identity", Some(tags[2].as_bytes()), None)).contains("200"));
        let substring = format!("\"x{}\"", tags[0].trim_matches('"'));
        assert!(status(&get(b"identity", Some(substring.as_bytes()), None)).contains("200"));
        assert!(status(&get(b"identity", None, Some(lm.as_bytes()))).contains("304"));
        assert!(status(&get(
            b"identity",
            None,
            Some(b"Sat, 01 Jan 2000 00:00:00 GMT")
        ))
        .contains("200"));
        assert!(status(&get(b"identity", Some(b"\"nope\""), Some(lm.as_bytes()))).contains("200"));
        let not_mod = get(b"br", Some(tags[2].as_bytes()), None);
        assert_eq!(header(&not_mod, "etag"), Some(tags[2].as_str()));
        assert_eq!(header(&not_mod, "last-modified"), Some(lm.as_str()));
    }

    #[test]
    fn immutable_only_when_the_version_matches_the_content() {
        let m = cache_all();
        let tmp = Tmp::new("immutable");
        std::fs::write(tmp.0.join("style.css"), b"body{color:red}").unwrap();
        std::fs::write(tmp.0.join("app.3f2a9c1b.js"), b"console.log(1)").unwrap();
        std::fs::write(tmp.0.join("report-20201212.txt"), b"plain").unwrap();
        std::fs::write(tmp.0.join("index.html"), b"<p>hi</p>").unwrap();
        let (files, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, usize::MAX, &Files::default());
        let cc = |target: &str, inm: Option<&[u8]>| {
            let mut q = req("GET", target, b"identity");
            q.if_none_match = inm;
            let mut out = Vec::new();
            handle(&files, &q, &mut out);
            let text = String::from_utf8_lossy(&out).into_owned();
            (
                text.lines().next().unwrap().to_owned(),
                header(&text, "cache-control").map(str::to_owned),
            )
        };
        let token = files["style.css"].etag.trim_matches('"').to_owned();
        let asset = Some(m.asset_cc.clone());
        let immutable = Some(m.immutable_cc.clone());
        assert_eq!(cc("/style.css", None).1, asset);
        assert_eq!(cc("/style.css?v=2", None).1, asset);
        assert_eq!(cc("/style.css?v=", None).1, asset);
        assert_eq!(cc(&format!("/style.css?v={}x", token), None).1, asset);
        assert_eq!(cc(&format!("/style.css?v={token}"), None).1, immutable);
        assert_eq!(cc(&format!("/style.css?a=1&v={token}"), None).1, immutable);
        let (status, cache) = cc(
            &format!("/style.css?v={token}"),
            Some(files["style.css"].etag.as_bytes()),
        );
        assert!(status.contains("304"), "{status}");
        assert_eq!(cache, immutable);
        assert_eq!(
            cc("/style.css?v=2", Some(files["style.css"].etag.as_bytes())).1,
            asset
        );
        assert_eq!(cc("/app.3f2a9c1b.js", None).1, immutable);
        assert_eq!(cc("/report-20201212.txt", None).1, asset);
        assert_eq!(cc("/", None).1, Some(m.page_cc.clone()));
        assert_eq!(cc(&format!("/?v={token}"), None).1, Some(m.page_cc.clone()));
        assert!(fingerprinted("assets/main.0a1b2c3d4e.css") && fingerprinted("a-deadbeef12.js"));
        assert!(
            !fingerprinted("a.12345678.js")
                && !fingerprinted("a-abcdefab.js")
                && !fingerprinted("index.html")
                && !fingerprinted("a.1b2c.js")
        );
    }

    #[test]
    fn one_address_cannot_hold_every_connection() {
        PER_IP_LIMIT.store(2, Ordering::Relaxed);
        let (a, b): (IpAddr, IpAddr) = ("192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap());
        let first = Counted::try_new(None, Some(a)).expect("first");
        let second = Counted::try_new(None, Some(a)).expect("second");
        assert!(
            Counted::try_new(None, Some(a)).is_none(),
            "third from one address"
        );
        assert!(
            Counted::try_new(None, Some(b)).is_some(),
            "another address is unaffected"
        );
        drop(first);
        let again = Counted::try_new(None, Some(a)).expect("a slot is free again");
        assert!(Counted::try_new(None, Some(a)).is_none());
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        let held: Vec<_> = (0..5)
            .map(|_| Counted::try_new(None, Some(local)).expect("loopback is exempt"))
            .collect();
        drop((second, again, held));
        assert!(PER_IP.lock().unwrap().get(&a).is_none());
        PER_IP_LIMIT.store(DEFAULT_PER_IP, Ordering::Relaxed);
    }

    #[test]
    fn the_content_security_policy_can_be_chosen() {
        assert_eq!(
            parse_csp("").as_deref(),
            Some(CONTENT_SECURITY_POLICY_VALUE)
        );
        assert!(!CONTENT_SECURITY_POLICY_VALUE.contains("wasm-unsafe-eval"));
        assert_eq!(
            parse_csp("strict").as_deref(),
            Some(STRICT_CONTENT_SECURITY_POLICY_VALUE)
        );
        assert!(!STRICT_CONTENT_SECURITY_POLICY_VALUE.contains("unsafe-inline"));
        assert_eq!(parse_csp("off"), None);
        assert_eq!(
            parse_csp("default-src 'self'").as_deref(),
            Some("default-src 'self'")
        );
        assert_eq!(
            parse_csp("a\r\nset-cookie: x").as_deref(),
            Some(CONTENT_SECURITY_POLICY_VALUE)
        );
        let tail = String::from_utf8_lossy(file_tail()).into_owned();
        assert!(
            tail.contains("content-security-policy: default-src 'self'; "),
            "{tail}"
        );
    }

    #[test]
    fn new_connections_go_to_the_least_busy_worker() {
        let make = |load: usize| Worker {
            handle: tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .handle()
                .clone(),
            load: Arc::new(AtomicUsize::new(load)),
        };
        let workers = vec![make(3), make(1), make(1), make(5)];
        let mut turn = 0;
        let mut seen = [0usize; 4];
        for _ in 0..8 {
            let w = least_loaded(&workers, &mut turn);
            let i = workers
                .iter()
                .position(|x| Arc::ptr_eq(&x.load, &w.load))
                .unwrap();
            seen[i] += 1;
        }
        assert_eq!(seen[0] + seen[3], 0, "busier workers are skipped: {seen:?}");
        assert!(seen[1] > 0 && seen[2] > 0, "ties are shared: {seen:?}");
    }

    #[test]
    fn accept_encoding_prefers_brotli_then_gzip() {
        assert_eq!(accept_mask_of(""), ACCEPT_IDENTITY);
        assert_eq!(accept_mask_of("identity"), ACCEPT_IDENTITY);
        assert_eq!(accept_mask_of("gzip"), ACCEPT_GZIP);
        assert_eq!(accept_mask_of("GZIP"), ACCEPT_GZIP);
        assert_eq!(accept_mask_of("x-gzip"), ACCEPT_GZIP);
        assert_eq!(accept_mask_of("br"), ACCEPT_BR);
        assert_eq!(accept_mask_of("gzip, br"), ACCEPT_BR);
        assert_eq!(accept_mask_of("br, gzip"), ACCEPT_BR);
        assert_eq!(accept_mask_of("gzip;q=1.0, br;q=0.1"), ACCEPT_BR);
        assert_eq!(accept_mask_of("br;q=0, gzip"), ACCEPT_GZIP);
        assert_eq!(accept_mask_of("gzip;q=0, br;q=0"), ACCEPT_IDENTITY);
        assert_eq!(accept_mask_of("*"), ACCEPT_BR);
        assert_eq!(accept_mask_of("br;q=0, *"), ACCEPT_GZIP);
        assert_eq!(accept_mask_of("gzip;q=0, *"), ACCEPT_BR);
        assert_eq!(accept_mask_of("br;q=0, gzip;q=0, *"), ACCEPT_IDENTITY);
        assert_eq!(accept_mask_of("deflate"), ACCEPT_IDENTITY);
        cache_all();
        assert_eq!(accept_mask(b"gzip, br"), ACCEPT_BR);
        assert_eq!(accept_mask(b"br, gzip"), ACCEPT_BR);
        assert_eq!(accept_mask(b"gzip"), ACCEPT_GZIP);
    }

    #[test]
    fn headers_favicon_and_compression() {
        let m = cache_all();
        let tmp = Tmp::new("site");
        let index = b"<html>hi</html>";
        let js = b"console.log(1)\n";
        let big = "<!-- page -->\n".repeat(400);
        std::fs::write(tmp.0.join("index.html"), index).unwrap();
        std::fs::write(tmp.0.join("app.js"), js).unwrap();
        std::fs::write(tmp.0.join("big.html"), big.as_bytes()).unwrap();

        let (files, _) = load(
            &tmp.0,
            DEFAULT_MAX_IN_MEMORY,
            64 * 1024 * 1024,
            &Files::default(),
        );
        let mut out = Vec::new();
        let reply = handle(&files, &req("GET", "/favicon.ico", b""), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 404 "), "{text}");
        assert!(header(&text, "location").is_none(), "{text}");
        assert_eq!(header(&text, "cache-control"), Some(m.error_cc.as_str()));
        assert!(reply.big_body.is_none());

        std::fs::write(tmp.0.join("favicon.png"), b"png-bytes").unwrap();
        let (files, _) = load(
            &tmp.0,
            DEFAULT_MAX_IN_MEMORY,
            64 * 1024 * 1024,
            &Files::default(),
        );
        for target in ["/favicon.ico", "/Favicon.ICO", "/favicon%2Eico"] {
            let mut out = Vec::new();
            handle(&files, &req("GET", target, b""), &mut out);
            let text = String::from_utf8(out).unwrap();
            assert!(text.starts_with("HTTP/1.1 301 "), "{target}\n{text}");
            assert_eq!(header(&text, "location"), Some("/favicon.png"), "{text}");
            assert_eq!(
                header(&text, "cache-control"),
                Some(m.redirect_cc.as_str()),
                "{text}"
            );
        }
        let mut out = Vec::new();
        handle(&files, &req("GET", "/favicon.ico?v=1", b""), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            header(&text, "location"),
            Some("/favicon.png?v=1"),
            "{text}"
        );
        let mut out = Vec::new();
        handle(&files, &req("HEAD", "/favicon.ico", b""), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 301 "), "{text}");
        assert_eq!(header(&text, "location"), Some("/favicon.png"), "{text}");

        std::fs::write(tmp.0.join("favicon.ico"), b"ico-bytes").unwrap();
        let (files, _) = load(
            &tmp.0,
            DEFAULT_MAX_IN_MEMORY,
            64 * 1024 * 1024,
            &Files::default(),
        );
        let mut out = Vec::new();
        let reply = handle(&files, &req("GET", "/favicon.ico", b"identity"), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
        assert!(header(&text, "location").is_none(), "{text}");
        assert_eq!(reply.big_body.as_deref(), Some(&b"ico-bytes"[..]));

        let mut out = Vec::new();
        let reply = handle(&files, &req("GET", "/", b"identity"), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
        assert_eq!(
            header(&text, "cache-control"),
            Some(m.page_cc.as_str()),
            "{text}"
        );
        assert!(header(&text, "content-encoding").is_none(), "{text}");
        assert_eq!(reply.big_body.as_deref(), Some(&index[..]));
        assert_eq!(header(&text, "vary"), Some("Accept-Encoding"), "{text}");

        let mut out = Vec::new();
        handle(&files, &req("GET", "/app.js", b"identity"), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            header(&text, "cache-control"),
            Some(m.asset_cc.as_str()),
            "{text}"
        );

        let mut out = Vec::new();
        let reply = handle(&files, &req("GET", "/big.html", b"gzip"), &mut out);
        let text = String::from_utf8(out).unwrap();
        let body = reply.big_body.expect("body");
        assert_eq!(header(&text, "content-encoding"), Some("gzip"), "{text}");
        assert_eq!(header(&text, "vary"), Some("Accept-Encoding"), "{text}");
        assert!(body.len() < big.len(), "gzip did not shrink");
        assert_eq!(decode_gzip(&body), big.as_bytes());
        assert_eq!(
            header(&text, "cache-control"),
            Some(m.page_cc.as_str()),
            "{text}"
        );

        let mut out = Vec::new();
        let reply = handle(&files, &req("GET", "/big.html", b"br, gzip"), &mut out);
        let text = String::from_utf8(out).unwrap();
        let body = reply.big_body.expect("body");
        assert_eq!(header(&text, "content-encoding"), Some("br"), "{text}");
        assert!(body.len() < big.len(), "brotli did not shrink");
        assert_eq!(decode_br(&body), big.as_bytes());

        let mut out = Vec::new();
        let reply = handle(&files, &req("GET", "/big.html", b"br;q=0, gzip"), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(header(&text, "content-encoding"), Some("gzip"), "{text}");
        assert_eq!(decode_gzip(&reply.big_body.expect("body")), big.as_bytes());

        let mut out = Vec::new();
        let reply = handle(&files, &req("GET", "/big.html", b"identity"), &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(header(&text, "content-encoding").is_none(), "{text}");
        assert_eq!(reply.big_body.as_deref(), Some(big.as_bytes()));
    }
}
