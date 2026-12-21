//! The only networking code: ureq agent with timeout, User-Agent, gzip.
//! gzip is a default ureq feature: Accept-Encoding is sent and responses are
//! decompressed automatically.

use std::fmt;
use std::time::Duration;

const USER_AGENT: &str = concat!(
    "SvarogTracer/",
    env!("CARGO_PKG_VERSION"),
    " (Rust desktop app)"
);

/// Network outcome: an HTTP status the caller can back off on, or a
/// transport failure. `Display` stays user-facing: never channel wording.
#[derive(Debug)]
pub enum FetchError {
    /// The server answered with this status code.
    Http { code: u16, url: String },
    /// Connection, DNS, TLS, timeout or read failure.
    Net(String),
}

impl FetchError {
    /// 429/403: the caller must back off, never retry immediately.
    pub fn is_block(&self) -> bool {
        matches!(self, Self::Http { code: 429 | 403, .. })
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { code, url } => write!(f, "the server answered HTTP {code} ({url})"),
            Self::Net(msg) => write!(f, "network problem: {msg}"),
        }
    }
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .user_agent(USER_AGENT)
        .timeout_global(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(15)))
        .build();
    ureq::Agent::new_with_config(config)
}

fn map_err(url: &str, err: ureq::Error) -> FetchError {
    match err {
        ureq::Error::StatusCode(code) => FetchError::Http {
            code,
            url: url.to_string(),
        },
        other => FetchError::Net(other.to_string()),
    }
}

pub fn get(url: &str) -> Result<String, FetchError> {
    let response = agent().get(url).call().map_err(|err| map_err(url, err))?;
    let mut body = response.into_body();
    body.read_to_string()
        .map_err(|err| FetchError::Net(format!("failed to read response from {url}: {err}")))
}

/// Raw bytes plus the content type the server reported, for the verification
/// step that runs before a URL is stored. `referer` sends the source site's
/// own origin so hotlink protection does not block the request.
pub fn get_image(url: &str, referer: Option<&str>) -> Result<ImageBody, FetchError> {
    let mut request = agent().get(url);
    if let Some(referer) = referer {
        request = request.header("Referer", referer);
    }
    let response = request.call().map_err(|err| map_err(url, err))?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mut body = response.into_body();
    let bytes = body
        .read_to_vec()
        .map_err(|err| FetchError::Net(format!("failed to read image from {url}: {err}")))?;
    Ok(ImageBody { bytes, content_type })
}

/// One image response: bytes and the reported content type.
pub struct ImageBody {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// Raw bytes with a hard size cap (release zips): reads in 64 KiB chunks,
/// calls `on_progress(done, total)` where `total` is the Content-Length hint
/// (0 when the server sends none), and fails as soon as the cap is exceeded.
pub fn get_bytes_capped(
    url: &str,
    max_bytes: u64,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<Vec<u8>, FetchError> {
    use std::io::Read;
    let response = agent().get(url).call().map_err(|err| map_err(url, err))?;
    let total = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let mut body = response.into_body();
    let mut reader = body.as_reader();
    let mut bytes =
        Vec::with_capacity(usize::try_from(total.min(max_bytes)).unwrap_or(0));
    let mut chunk = [0u8; 65_536];
    let mut done = 0u64;
    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|err| FetchError::Net(format!("failed to read {url}: {err}")))?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > max_bytes {
            return Err(FetchError::Net(format!(
                "{url} exceeds the {max_bytes} byte limit"
            )));
        }
        bytes.extend_from_slice(&chunk[..n]);
        on_progress(done, total);
    }
    Ok(bytes)
}