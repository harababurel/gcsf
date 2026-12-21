use super::{Config, ContentMetadata, DriveAttributes};
use drive3::hyper;
use drive3::hyper_rustls;
use drive3::yup_oauth2 as oauth2;
use google_drive3::hyper_rustls::HttpsConnector;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, Response, StatusCode, header};

use failure::{Error, err_msg};
use lru_time_cache::LruCache;
use mime_sniffer::MimeTypeSniffer;
use rustls::crypto::CryptoProvider;
use std::cmp;
use std::collections::{HashMap, HashSet};
use std::io;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

const PAGE_SIZE: i32 = 1000;
const DEFAULT_DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
type DriveId = String;
type DriveIdRef<'a> = &'a str;

type DriveHub =
    drive3::api::DriveHub<HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>>;

/// Returns the rustls crypto provider used for Drive and OAuth TLS connections.
///
/// Prefers the process-wide default (installed by `main()` in the `gcsf` binary),
/// falling back to `ring` without mutating global state so unit tests and external
/// library callers work without calling `CryptoProvider::install_default()`.
fn tls_crypto_provider() -> Arc<CryptoProvider> {
    CryptoProvider::get_default().cloned().unwrap_or_else(|| {
        // TODO: consider switching from `ring` to `aws-lc-rs` for post-quantum
        // algorithm support (`rustls` 0.23.48 deprecated the `ring` provider).
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        Arc::new(provider)
    })
}

/// Provides a simple high-level interface for interacting with the Google Drive API.
pub struct DriveFacade {
    /// The `drive3::DriveHub` used for interacting with the API.
    #[cfg(not(test))]
    pub hub: DriveHub,

    /// The optional Drive client used by offline unit tests.
    #[cfg(test)]
    pub hub: Option<DriveHub>,

    /// Shared Tokio runtime reused across all Drive API requests.
    runtime: Arc<Runtime>,

    /// Timeout applied to individual Drive API calls and idle download frames.
    network_timeout: Duration,

    /// Size in bytes of each HTTP Range chunk fetched for regular binary files.
    read_chunk_size: usize,

    /// Maximum total bytes kept in the chunk cache (also caps post-flush full caching).
    read_cache_max_bytes: usize,

    #[cfg(test)]
    range_base_url: Option<String>,

    /// A buffer used for temporarily caching read blocks. Storing this inside the struct makes it possible to return a reference to the data without the danger of the data outliving the struct.
    buff: Vec<u8>,

    /// Maps Drive IDs to a list of pending write operations that must be applied on them.
    pending_writes: HashMap<DriveId, Vec<PendingOperation>>,

    /// Whole-file LRU cache used for Google Docs exports, unexportable placeholders, and small
    /// files cached on flush or in tests.
    cache: LruCache<DriveId, Vec<u8>>,

    /// Fixed-size chunk LRU cache keyed by `(drive_id, generation, chunk_index)` for HTTP Range
    /// reads. Embedding the generation makes invalidation O(1) without leaking evicted indices.
    chunk_cache: LruCache<(DriveId, u64, u64), Arc<Vec<u8>>>,

    /// Monotonic version per Drive ID, incremented whenever cached content is invalidated.
    file_generations: HashMap<DriveId, u64>,

    /// Content metadata Drive reported for content this instance uploaded (on create or flush).
    /// It supersedes the content metadata in the file's listed metadata until the next change
    /// sync for the file delivers fresh metadata.
    uploaded_content: HashMap<DriveId, ContentMetadata>,

    /// Keeps track of the page token used for receiving changes from the `changes.list` API endpoint.
    changes_token: Option<String>,

    /// The root id is only stored once, effectively caching the root id.
    root_id: Option<String>,
}

/// Represents a write operation that has been performed from the user's point of view but has not
/// yet been applied to the local or remote file.
#[derive(Clone, Debug, Eq, PartialEq)]
enum PendingOperation {
    Write { offset: usize, data: Vec<u8> },
    Truncate { size: usize },
}

struct FlushFailure {
    error: Error,
    outcome_indeterminate: bool,
}

enum UpdateFileError {
    BeforeUpload(Error),
    Drive(Box<drive3::Error>),
    TimedOut(Error),
}

#[derive(Debug)]
enum RangeDownloadError {
    /// Drive indicated the remote file's size changed compared to our cached metadata.
    StaleSize {
        error: Error,
        observed_size: Option<u64>,
    },
    /// Drive reported the file no longer exists (`404 Not Found`).
    NotFound(Error),
    /// Transient transport, timeout, or protocol error.
    Transport(Error),
}

pub(crate) enum ReadOutcome {
    Data,
    StaleSize { observed_size: Option<u64> },
    Error,
}

lazy_static! {
    static ref MIME_TYPES: HashMap<&'static str, &'static str> = hashmap! {
        "application/vnd.google-apps.document" => "application/vnd.oasis.opendocument.text",
        "application/vnd.google-apps.presentation" => "application/vnd.oasis.opendocument.presentation",
        // Drive advertises ODS in exportLinks but answers export requests for it
        // with HTTP 500, so ask for xlsx instead. Keep EXTENSIONS in file.rs in
        // sync with the formats chosen here.
        "application/vnd.google-apps.spreadsheet" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "application/vnd.google-apps.drawing" => "image/png",
        "application/vnd.google-apps.site" => "text/plain",
    };
}

lazy_static! {
    static ref UNEXPORTABLE_MIME_TYPES: HashSet<&'static str> = hashset! {
        "application/vnd.google-apps.form",
        "application/vnd.google-apps.map",
    };
}

lazy_static! {
    /// The metadata GCSF needs for every file it lists, whether from `files.list` or
    /// `changes.list`.
    static ref LISTED_FILE_FIELDS: String = format!(
        "name,size,parents,trashed,modifiedTime,createdTime,viewedByMeTime,{},{}",
        DriveAttributes::DRIVE_FIELDS,
        ContentMetadata::DRIVE_FIELDS
    );
}

lazy_static! {
    /// The metadata requested for files created by GCSF.
    static ref CREATED_FILE_FIELDS: String = format!(
        "size,{},{}",
        DriveAttributes::DRIVE_FIELDS,
        ContentMetadata::DRIVE_FIELDS
    );
}

lazy_static! {
    /// Reasons Drive gives for an export it will never be able to perform. Files
    /// hitting one of these are described in place rather than failing to read.
    static ref PERMANENT_EXPORT_FAILURES: HashSet<&'static str> = hashset! {
        // The file is past the size Drive is willing to export (10MB at the time
        // of writing). Reported as HTTP 403.
        "exportSizeLimitExceeded",
        // Export only applies to Docs Editors files.
        "fileNotExportable",
        "cannotDownloadAbusiveFile",
    };
}

fn build_shared_runtime() -> Arc<Runtime> {
    Arc::new(
        RuntimeBuilder::new_multi_thread()
            .worker_threads(4)
            .thread_name("gcsf-http")
            .enable_all()
            .build()
            .expect("Could not initialize Tokio runtime"),
    )
}

/// Collects a hyper response body while enforcing an idle timeout between successive frames.
async fn collect_body_with_idle_timeout<B>(
    mut body: B,
    idle_timeout: Duration,
) -> Result<Vec<u8>, Error>
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut out = Vec::new();
    loop {
        let next = tokio::time::timeout(idle_timeout, body.frame())
            .await
            .map_err(|_| {
                err_msg(format!(
                    "Timed out after {:?} waiting for Drive response body data",
                    idle_timeout
                ))
            })?;
        match next {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    out.extend_from_slice(data);
                }
            }
            Some(Err(e)) => {
                return Err(err_msg(format!(
                    "Error reading Drive response body: {}",
                    e
                )));
            }
            None => break,
        }
    }
    Ok(out)
}

/// Collects a hyper response body while enforcing an idle timeout and an upper byte limit.
async fn collect_body_with_idle_timeout_bounded<B>(
    mut body: B,
    max_bytes: usize,
    idle_timeout: Duration,
) -> Result<Vec<u8>, Error>
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut out = Vec::with_capacity(cmp::min(max_bytes, 64 * 1024));
    loop {
        let next = tokio::time::timeout(idle_timeout, body.frame())
            .await
            .map_err(|_| {
                err_msg(format!(
                    "Timed out after {:?} waiting for Drive response body data",
                    idle_timeout
                ))
            })?;
        match next {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    if out.len().saturating_add(data.len()) > max_bytes {
                        return Err(err_msg(format!(
                            "Drive response body exceeded expected {} bytes",
                            max_bytes
                        )));
                    }
                    out.extend_from_slice(data);
                }
            }
            Some(Err(e)) => {
                return Err(err_msg(format!(
                    "Error reading Drive response body: {}",
                    e
                )));
            }
            None => break,
        }
    }
    Ok(out)
}

/// Collects up to `max_bytes` from an error response body for diagnostic logging.
async fn collect_error_preview_with_idle_timeout<B>(
    mut body: B,
    max_bytes: usize,
    idle_timeout: Duration,
) -> String
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut out = Vec::with_capacity(max_bytes);
    while out.len() < max_bytes {
        let Ok(next) = tokio::time::timeout(idle_timeout, body.frame()).await else {
            break;
        };
        match next {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    let take = cmp::min(max_bytes - out.len(), data.len());
                    out.extend_from_slice(&data[..take]);
                }
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Streams a `200 OK` response body and extracts only `[start, end_inclusive]` without buffering
/// the entire entity in memory.
async fn collect_range_from_200_body<B>(
    mut body: B,
    start: u64,
    end_inclusive: u64,
    expected_len: usize,
    idle_timeout: Duration,
) -> Result<Vec<u8>, RangeDownloadError>
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let end_exclusive = end_inclusive
        .checked_add(1)
        .ok_or_else(|| RangeDownloadError::Transport(err_msg("Range end overflow")))?;
    let mut out = Vec::with_capacity(expected_len);
    let mut offset: u64 = 0;

    while offset < end_exclusive {
        let next = tokio::time::timeout(idle_timeout, body.frame())
            .await
            .map_err(|_| {
                RangeDownloadError::Transport(err_msg(format!(
                    "Timed out after {:?} waiting for Drive response body data",
                    idle_timeout
                )))
            })?;
        match next {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    let frame_len = data.len() as u64;
                    let frame_end = offset.saturating_add(frame_len);
                    if frame_end > start && offset < end_exclusive {
                        let copy_from = start.saturating_sub(offset) as usize;
                        let copy_to = (cmp::min(frame_end, end_exclusive) - offset) as usize;
                        out.extend_from_slice(&data[copy_from..copy_to]);
                    }
                    offset = frame_end;
                }
            }
            Some(Err(e)) => {
                return Err(RangeDownloadError::Transport(err_msg(format!(
                    "Error reading Drive response body: {}",
                    e
                ))));
            }
            None => break,
        }
    }

    if out.len() != expected_len {
        return Err(RangeDownloadError::StaleSize {
            error: err_msg(format!(
                "Drive 200 OK response ended after {} bytes, expected at least {} bytes for range {}-{}",
                offset, end_exclusive, start, end_inclusive
            )),
            observed_size: Some(offset),
        });
    }

    Ok(out)
}

/// Parses an HTTP `Content-Range` header of the form `bytes <start>-<end>/<total|*>`.
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = value.trim();
    let (unit, rest) = trimmed.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = rest.trim().split_once('/')?;
    let (start_str, end_str) = range_part.trim().split_once('-')?;
    let start: u64 = start_str.trim().parse().ok()?;
    let end: u64 = end_str.trim().parse().ok()?;
    if start > end {
        return None;
    }
    let total = match total_part.trim() {
        "*" => None,
        s => {
            let total: u64 = s.parse().ok()?;
            if end >= total {
                return None;
            }
            Some(total)
        }
    };
    Some((start, end, total))
}

/// Parses an unsatisfied HTTP `Content-Range` header of the form `bytes */<total>`.
fn parse_unsatisfied_content_range(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    let (unit, rest) = trimmed.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = rest.trim().split_once('/')?;
    if range_part.trim() != "*" {
        return None;
    }
    total_part.trim().parse().ok()
}

/// Collects the `reason` fields Drive reports in an API error body. Returns an
/// empty vector for transport-level errors, which carry no such body.
fn error_reasons(error: &drive3::Error) -> Vec<String> {
    error_details(error, "reason")
}

/// Collects the human-readable `message` fields Drive reports in an API error body.
fn error_messages(error: &drive3::Error) -> Vec<String> {
    error_details(error, "message")
}

fn is_not_found(error: &drive3::Error) -> bool {
    match error {
        drive3::Error::Failure(response) => response.status() == StatusCode::NOT_FOUND,
        drive3::Error::BadRequest(body) => body["error"]["code"].as_u64() == Some(404),
        _ => false,
    }
}

fn error_details(error: &drive3::Error, field: &str) -> Vec<String> {
    let drive3::Error::BadRequest(body) = error else {
        return Vec::new();
    };

    body["error"]["errors"]
        .as_array()
        .map(|errors| {
            errors
                .iter()
                .filter_map(|e| e[field].as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

impl DriveFacade {
    /// Creates a new DriveFacade with a given config.
    pub fn new(config: &Config) -> Self {
        debug!("DriveFacade::new()");

        let ttl = config.cache_max_seconds();
        let max_count = config.cache_max_items() as usize;
        let read_chunk_size = config.read_chunk_size();
        let read_cache_max_bytes = config.read_cache_max_bytes();
        let max_chunks = (read_cache_max_bytes / read_chunk_size).max(1);
        let runtime = build_shared_runtime();
        let network_timeout = config.network_timeout();
        let hub = DriveFacade::create_drive(config, &runtime).unwrap();

        DriveFacade {
            #[cfg(not(test))]
            hub,
            #[cfg(test)]
            hub: Some(hub),
            runtime,
            network_timeout,
            read_chunk_size,
            read_cache_max_bytes,
            #[cfg(test)]
            range_base_url: None,
            buff: Vec::new(),
            pending_writes: HashMap::new(),
            cache: LruCache::<String, Vec<u8>>::with_expiry_duration_and_capacity(ttl, max_count),
            chunk_cache: LruCache::<(DriveId, u64, u64), Arc<Vec<u8>>>::with_expiry_duration_and_capacity(
                ttl,
                max_chunks,
            ),
            file_generations: HashMap::new(),
            uploaded_content: HashMap::new(),
            root_id: None,
            changes_token: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_testing() -> Self {
        Self::new_for_testing_with_chunk_size(4 * 1024 * 1024, 64 * 1024 * 1024)
    }

    #[cfg(test)]
    pub(crate) fn new_for_testing_with_chunk_size(
        read_chunk_size: usize,
        read_cache_max_bytes: usize,
    ) -> Self {
        let max_chunks = (read_cache_max_bytes / read_chunk_size.max(1)).max(1);
        Self {
            hub: None,
            runtime: build_shared_runtime(),
            network_timeout: Duration::from_secs(5),
            read_chunk_size,
            read_cache_max_bytes,
            range_base_url: None,
            buff: Vec::new(),
            pending_writes: HashMap::new(),
            cache: LruCache::with_capacity(10),
            chunk_cache: LruCache::with_capacity(max_chunks),
            file_generations: HashMap::new(),
            uploaded_content: HashMap::new(),
            changes_token: None,
            root_id: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_testing_with_local_server(
        base_url: String,
        read_chunk_size: usize,
        read_cache_max_bytes: usize,
        network_timeout: Duration,
    ) -> Self {
        let runtime = build_shared_runtime();
        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(network_timeout));
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(tls_crypto_provider())
            .unwrap()
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        let client_http =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(connector);
        let hub = google_drive3::DriveHub::new(client_http, drive3::common::NoToken);
        let max_chunks = (read_cache_max_bytes / read_chunk_size.max(1)).max(1);

        Self {
            hub: Some(hub),
            runtime,
            network_timeout,
            read_chunk_size,
            read_cache_max_bytes,
            range_base_url: Some(base_url),
            buff: Vec::new(),
            pending_writes: HashMap::new(),
            cache: LruCache::with_capacity(10),
            chunk_cache: LruCache::with_capacity(max_chunks),
            file_generations: HashMap::new(),
            uploaded_content: HashMap::new(),
            changes_token: None,
            root_id: None,
        }
    }

    fn range_base_url(&self) -> &str {
        #[cfg(test)]
        if let Some(ref base) = self.range_base_url {
            return base.as_str();
        }
        DEFAULT_DRIVE_API_BASE
    }

    fn is_special_drive_mime(mime_type: Option<&str>) -> bool {
        mime_type.is_some_and(|mime| {
            MIME_TYPES.contains_key(mime) || UNEXPORTABLE_MIME_TYPES.contains(mime)
        })
    }

    /// Invalidates all cached whole-file and chunk entries for `drive_id` and bumps its generation.
    pub(crate) fn invalidate_file_cache(&mut self, drive_id: DriveIdRef) {
        self.cache.remove(drive_id);
        let generation = self
            .file_generations
            .entry(drive_id.to_string())
            .or_insert(0);
        *generation = generation.wrapping_add(1);
    }

    fn file_generation(&self, drive_id: DriveIdRef) -> u64 {
        self.file_generations.get(drive_id).copied().unwrap_or(0)
    }

    fn insert_chunk_if_current(
        &mut self,
        drive_id: DriveIdRef,
        chunk_idx: u64,
        generation: u64,
        data: Vec<u8>,
    ) -> Arc<Vec<u8>> {
        let chunk = Arc::new(data);
        if self.file_generation(drive_id) == generation {
            self.chunk_cache.insert(
                (drive_id.to_string(), generation, chunk_idx),
                Arc::clone(&chunk),
            );
        }
        chunk
    }

    /// Downloads an inclusive byte range `[start, end_inclusive]` of a regular Drive file via
    /// an HTTP `Range` request, avoiding downloading the entire file. Validates `Content-Range`
    /// and received byte length against `expected_total_size` so stale remote metadata is never
    /// served as zero-filled or misaligned data.
    fn download_range(
        &self,
        drive_id: &str,
        start: u64,
        end_inclusive: u64,
        expected_total_size: u64,
    ) -> Result<Vec<u8>, RangeDownloadError> {
        if end_inclusive < start {
            return Ok(Vec::new());
        }
        let expected_len = usize::try_from(
            end_inclusive
                .checked_sub(start)
                .and_then(|d| d.checked_add(1))
                .ok_or_else(|| RangeDownloadError::Transport(err_msg("Invalid range bounds")))?,
        )
        .map_err(|_| RangeDownloadError::Transport(err_msg("Range length exceeds usize")))?;

        let hub = self.hub().map_err(RangeDownloadError::Transport)?;
        let url = format!(
            "{}/files/{}?alt=media",
            self.range_base_url().trim_end_matches('/'),
            urlencoding::encode(drive_id)
        );
        let range_header = format!("bytes={}-{}", start, end_inclusive);
        let timeout = self.network_timeout;

        self.runtime.block_on(async move {
            let token = tokio::time::timeout(
                timeout,
                hub.auth.get_token(&[drive3::api::Scope::Full.as_ref()]),
            )
            .await
            .map_err(|_| {
                RangeDownloadError::Transport(err_msg(format!(
                    "OAuth token fetch timed out after {:?}",
                    timeout
                )))
            })?
            .map_err(|e| {
                RangeDownloadError::Transport(err_msg(format!(
                    "Could not obtain OAuth token: {}",
                    e
                )))
            })?;

            let mut req_builder = Request::builder()
                .method("GET")
                .uri(&url)
                .header(header::RANGE, &range_header)
                .header(header::USER_AGENT, "gcsf");

            if let Some(token) = token {
                req_builder = req_builder.header(header::AUTHORIZATION, format!("Bearer {}", token));
            }

            let empty_body = Empty::<bytes::Bytes>::new()
                .map_err(|never| match never {})
                .boxed();
            let req = req_builder.body(empty_body).map_err(|e| {
                RangeDownloadError::Transport(err_msg(format!(
                    "Could not build range request: {}",
                    e
                )))
            })?;

            let response = tokio::time::timeout(timeout, hub.client.request(req))
                .await
                .map_err(|_| {
                    RangeDownloadError::Transport(err_msg(format!(
                        "Drive range request ({}) timed out after {:?}",
                        range_header, timeout
                    )))
                })?
                .map_err(|e| {
                    RangeDownloadError::Transport(err_msg(format!(
                        "Drive range request failed: {}",
                        e
                    )))
                })?;

            let status = response.status();
            if status == StatusCode::NOT_FOUND {
                return Err(RangeDownloadError::NotFound(err_msg(format!(
                    "Drive range request ({}) for {} returned HTTP 404",
                    range_header, drive_id
                ))));
            }
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                let observed_size = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_unsatisfied_content_range);
                return Err(RangeDownloadError::StaleSize {
                    error: err_msg(format!(
                        "Drive range request ({}) for {} returned HTTP 416 (observed size: {:?})",
                        range_header, drive_id, observed_size
                    )),
                    observed_size,
                });
            }

            if status == StatusCode::PARTIAL_CONTENT {
                let (cr_start, cr_end, cr_total) = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range)
                    .ok_or_else(|| {
                        RangeDownloadError::Transport(err_msg(format!(
                            "Drive 206 response for range ({}) missing or invalid Content-Range",
                            range_header
                        )))
                    })?;

                if let Some(total) = cr_total
                    && total != expected_total_size
                {
                    return Err(RangeDownloadError::StaleSize {
                        error: err_msg(format!(
                            "Drive file {} size changed remotely (expected {}, got {})",
                            drive_id, expected_total_size, total
                        )),
                        observed_size: Some(total),
                    });
                }
                if cr_start != start || cr_end != end_inclusive {
                    return Err(RangeDownloadError::StaleSize {
                        error: err_msg(format!(
                            "Drive returned Content-Range {}-{}, expected {}-{}",
                            cr_start, cr_end, start, end_inclusive
                        )),
                        observed_size: cr_total,
                    });
                }

                let body =
                    collect_body_with_idle_timeout_bounded(response.into_body(), expected_len, timeout)
                        .await
                        .map_err(RangeDownloadError::Transport)?;
                if body.len() != expected_len {
                    return Err(RangeDownloadError::Transport(err_msg(format!(
                        "Drive 206 response for range ({}) returned {} bytes, expected {}",
                        range_header,
                        body.len(),
                        expected_len
                    ))));
                }
                Ok(body)
            } else if status == StatusCode::OK {
                if start > 0 {
                    warn!(
                        "Drive ignored Range header ({}) for {} and returned 200 OK",
                        range_header, drive_id
                    );
                }
                if let Some(cl) = response
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    && cl != expected_total_size
                {
                    return Err(RangeDownloadError::StaleSize {
                        error: err_msg(format!(
                            "Drive 200 OK Content-Length {} does not match expected size {}",
                            cl, expected_total_size
                        )),
                        observed_size: Some(cl),
                    });
                }
                collect_range_from_200_body(
                    response.into_body(),
                    start,
                    end_inclusive,
                    expected_len,
                    timeout,
                )
                .await
            } else {
                let preview =
                    collect_error_preview_with_idle_timeout(response.into_body(), 256, timeout)
                        .await;
                Err(RangeDownloadError::Transport(err_msg(format!(
                    "Drive range request ({}) failed with HTTP {}: {}",
                    range_header, status, preview
                ))))
            }
        })
    }

    fn block_on_with_timeout<F, T>(&self, label: &str, fut: F) -> Result<T, Error>
    where
        F: Future<Output = T>,
    {
        let timeout = self.network_timeout;
        self.runtime
            .block_on(async move { tokio::time::timeout(timeout, fut).await })
            .map_err(|_| err_msg(format!("{} timed out after {:?}", label, timeout)))
    }

    #[cfg(not(test))]
    fn hub(&self) -> Result<&DriveHub, Error> {
        Ok(&self.hub)
    }

    #[cfg(test)]
    fn hub(&self) -> Result<&DriveHub, Error> {
        self.hub
            .as_ref()
            .ok_or_else(|| err_msg("Drive client is unavailable"))
    }

    fn build_https_connector(
        config: &Config,
    ) -> Result<HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>, Error> {
        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(config.network_timeout()));
        http.set_keepalive(Some(Duration::from_secs(30)));
        http.set_keepalive_interval(Some(Duration::from_secs(10)));
        http.set_keepalive_retries(Some(3));
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        http.set_tcp_user_timeout(Some(config.network_timeout()));

        Ok(hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(tls_crypto_provider())?
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(http))
    }

    fn build_http_client<B>(
        config: &Config,
    ) -> Result<
        hyper_util::client::legacy::Client<
            HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
            B,
        >,
        Error,
    >
    where
        B: hyper::body::Body + Send,
        B::Data: Send,
    {
        let connector = Self::build_https_connector(config)?;

        Ok(
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .timer(hyper_util::rt::TokioTimer::new())
                .pool_timer(hyper_util::rt::TokioTimer::new())
                .pool_idle_timeout(Duration::from_secs(90))
                .http2_keep_alive_interval(Duration::from_secs(30))
                .http2_keep_alive_timeout(Duration::from_secs(20))
                .http2_keep_alive_while_idle(true)
                .build(connector),
        )
    }

    /// Creates a Drive authenticator using the same timeout and keepalive settings as Drive API calls.
    fn create_drive_auth(
        config: &Config,
        runtime: &Runtime,
    ) -> Result<
        oauth2::authenticator::Authenticator<
            HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        >,
        Error,
    > {
        let secret: oauth2::ConsoleApplicationSecret =
            serde_json::from_str(config.client_secret())?;
        let secret = secret
            .installed
            .ok_or_else(|| err_msg("ConsoleApplicationSecret.installed is None"))?;

        let auth_client = oauth2::HyperClientBuilder::with_timeout(
            oauth2::HyperClientBuilder::build_hyper_client(
                oauth2::CustomHyperClientBuilder::from(Self::build_http_client(config)?),
            )?,
            config.network_timeout(),
        );
        let auth = runtime.block_on(
            oauth2::InstalledFlowAuthenticator::with_client(
                secret,
                // Always use HTTPPortRedirect - the OOB/Interactive flow is deprecated by Google
                oauth2::InstalledFlowReturnMethod::HTTPPortRedirect(config.auth_port()),
                auth_client,
            )
            .persist_tokens_to_disk(config.token_file())
            .build(),
        )?;
        Ok(auth)
    }

    /// Creates a drive hub with connect timeout, TCP keepalive, and HTTP/2 keepalive enabled so
    /// stalled or half-open connections fail promptly instead of hanging indefinitely.
    fn create_drive(config: &Config, runtime: &Runtime) -> Result<DriveHub, Error> {
        let auth = Self::create_drive_auth(config, runtime)?;
        let client = Self::build_http_client(config)?;

        Ok(google_drive3::DriveHub::new(client, auth))
    }

    /// Acquires an OAuth token without enforcing `network_timeout`, so interactive browser login
    /// (account selection, 2FA, consent) is not aborted prematurely.
    pub fn authenticate(&self) -> Result<(), Error> {
        let scopes = [drive3::api::Scope::Full.as_ref()];
        self.runtime
            .block_on(self.hub()?.auth.get_token(&scopes))
            .map(|_| ())
            .map_err(|e| err_msg(format!("Drive authentication failed: {}", e)))
    }

    /// Will still detect a file even if it is in Trash.
    fn contains(&self, id: DriveIdRef) -> Result<bool, Error> {
        let response = self.block_on_with_timeout(
            "Drive files.get(contains)",
            self.hub()?
                .files()
                .get(id)
                .add_scope(drive3::api::Scope::Full)
                .doit(),
        )?;

        match response {
            Ok((_, file)) => Ok(file.id == Some(id.to_string())),
            Err(error) if is_not_found(&error) => Ok(false),
            Err(e) => Err(err_msg(format!("{:#?}", e))),
        }
    }

    #[allow(dead_code)]
    fn get_file_size(&self, drive_id: DriveIdRef, mime_type: Option<String>) -> u64 {
        self.get_file_content(drive_id, mime_type).unwrap().len() as u64
    }

    fn get_file_metadata(&self, id: DriveIdRef) -> Result<drive3::api::File, Error> {
        self.block_on_with_timeout(
            "Drive files.get(metadata)",
            self.hub()?
                .files()
                .get(id)
                .param("fields", "id,name,parents,mimeType,webViewLink")
                .add_scope(drive3::api::Scope::Full)
                .doit(),
        )?
        .map(|(_response, file)| file)
        .map_err(|e| err_msg(format!("{:#?}", e)))
    }

    /// Builds the stand-in content served for a file Drive will not hand over,
    /// explaining why and pointing at the web UI where it can still be opened.
    fn unexportable_placeholder(&self, drive_id: &str, reason: &str) -> Vec<u8> {
        let link = self
            .get_file_metadata(drive_id)
            .ok()
            .and_then(|metadata| metadata.web_view_link)
            .unwrap_or_else(|| String::from("<unavailable>"));

        format!(
            "UNEXPORTABLE_FILE: This file could not be retrieved because {}. \
             It can be opened at: {}\n",
            reason.trim_end_matches('.'),
            link
        )
        .into_bytes()
    }

    /// Retrieves the content of a Drive file. If `mime_type` is specified, this method will
    /// attempt to export the file in some appropriate format rather than just download it as is.
    /// This is the only way of retrieving Docs, Sheets, Slides, Sites and Drawings.
    fn get_file_content(
        &self,
        drive_id: &str,
        mime_type: Option<String>,
    ) -> Result<Vec<u8>, Error> {
        if let Some(mime) = mime_type.clone()
            && UNEXPORTABLE_MIME_TYPES.contains::<str>(&mime)
        {
            return Ok(self.unexportable_placeholder(
                drive_id,
                &format!("its MIME type is {:?}, which Drive cannot export", mime),
            ));
        }

        let unexportable_mime = mime_type.clone().unwrap_or_default();
        let export_type: Option<&'static str> = mime_type
            .and_then(|ref t| MIME_TYPES.get::<str>(t))
            .cloned();

        let response = match export_type {
            Some(t) => {
                let result = self.block_on_with_timeout(
                    "Drive files.export",
                    self.hub()?
                        .files()
                        .export(drive_id, t)
                        .add_scope(drive3::api::Scope::Full)
                        .doit(),
                )?;

                match result {
                    Ok(response) => {
                        debug!("response: {:?}", response);
                        response
                    }
                    // These refusals are properties of the file itself, so retrying
                    // will never help. Describe the problem in the file content
                    // rather than failing the read with an error the user cannot
                    // act on. Anything else is treated as a genuine failure.
                    Err(ref e)
                        if error_reasons(e)
                            .iter()
                            .any(|reason| PERMANENT_EXPORT_FAILURES.contains(reason.as_str())) =>
                    {
                        warn!(
                            "Cannot export {}: {}",
                            drive_id,
                            error_messages(e).join("; ")
                        );
                        return Ok(self.unexportable_placeholder(
                            drive_id,
                            &format!(
                                "Drive refused to export it as {:?}: {}",
                                unexportable_mime,
                                error_messages(e).join("; ")
                            ),
                        ));
                    }
                    Err(e) => return Err(err_msg(format!("{:#?}", e))),
                }
            }
            None => {
                let (response, _empty_file) = self
                    .block_on_with_timeout(
                        "Drive files.get(media)",
                        self.hub()?
                            .files()
                            .get(drive_id)
                            .supports_team_drives(false)
                            .param("alt", "media")
                            .add_scope(drive3::api::Scope::Full)
                            .doit(),
                    )?
                    .map_err(|e| err_msg(format!("{:#?}", e)))?;
                response
            }
        };

        let timeout = self.network_timeout;
        self.runtime
            .block_on(collect_body_with_idle_timeout(response.into_body(), timeout))
    }

    fn apply_pending_operations(
        operations: &[PendingOperation],
        data: &mut Vec<u8>,
    ) -> Result<(), Error> {
        for operation in operations {
            match operation {
                PendingOperation::Write {
                    offset,
                    data: write_data,
                } => {
                    let required_size = offset
                        .checked_add(write_data.len())
                        .ok_or_else(|| err_msg("Write offset overflow"))?;
                    Self::grow_data(data, required_size)?;
                    data[*offset..required_size].copy_from_slice(write_data);
                }
                PendingOperation::Truncate { size } => Self::resize_data(data, *size)?,
            }
        }
        Ok(())
    }

    fn grow_data(data: &mut Vec<u8>, size: usize) -> Result<(), Error> {
        if size > data.len() {
            data.try_reserve(size - data.len())
                .map_err(|error| err_msg(format!("Could not grow file buffer: {}", error)))?;
            data.resize(size, 0);
        }
        Ok(())
    }

    fn resize_data(data: &mut Vec<u8>, size: usize) -> Result<(), Error> {
        Self::grow_data(data, size)?;
        data.resize(size, 0);
        Ok(())
    }

    fn data_with_pending_operations(
        &self,
        id: DriveIdRef,
        mut data: Vec<u8>,
    ) -> Result<Vec<u8>, Error> {
        if let Some(operations) = self.pending_writes.get(id) {
            Self::apply_pending_operations(operations, &mut data)?;
        }
        Ok(data)
    }

    /// Validates that the current authentication is working.
    /// Makes a lightweight API call to verify the token is valid.
    /// Returns Ok(()) if valid, or an error describing the auth problem.
    pub fn validate_auth(&mut self) -> Result<(), Error> {
        self.root_id().map(|_| ())
    }

    /// Returns the Drive ID of the root "My Drive" directory
    pub fn root_id(&mut self) -> Result<&String, Error> {
        if self.root_id.is_none() {
            let parent = self
                .block_on_with_timeout(
                    "Drive files.list(root_id)",
                    self.hub()?
                        .files()
                        .list()
                        .param("fields", "files(parents)")
                        .spaces("drive")
                        .corpora("user")
                        .page_size(1)
                        .q("'root' in parents")
                        .add_scope(drive3::api::Scope::Full)
                        .doit(),
                )?
                .map_err(|e| err_msg(format!("{:#?}", e)))?
                .1
                .files
                .ok_or_else(|| err_msg("No files received"))?
                .into_iter()
                .take(1)
                .next()
                .ok_or_else(|| err_msg("No files on drive. Can't deduce drive id for 'My Drive'"))?
                .parents
                .ok_or_else(|| {
                    err_msg("Probed file has no parents. Can't deduce drive id for 'My Drive'")
                })?
                .into_iter()
                .take(1)
                .next()
                .ok_or_else(|| {
                    err_msg("No files on drive. Can't deduce drive id for 'My Drive'")
                })?;

            self.root_id = Some(parent);
        }

        Ok(self.root_id.as_ref().unwrap())
    }

    /// Returns the start page token for the `changes.list` API endpoint.
    fn get_start_page_token(&mut self) -> Result<String, Error> {
        let result = self
            .block_on_with_timeout(
                "Drive changes.getStartPageToken",
                self.hub()?
                    .changes()
                    .get_start_page_token()
                    .add_scope(drive3::api::Scope::Full)
                    .doit(),
            )?
            .map_err(|e| err_msg(format!("{:#?}", e)))?;
        result
            .1
            .start_page_token
            .ok_or_else(|| err_msg("Received OK response from Drive without a startPageToken"))
    }

    /// Returns the current token for the `changes.list` API endpoint, or the start page token if
    /// absent.
    fn changes_token(&mut self) -> Result<&String, Error> {
        if self.changes_token.is_none() {
            self.changes_token = Some(self.get_start_page_token()?);
        }

        Ok(self.changes_token.as_ref().unwrap())
    }

    /// Returns a list of all changes reported by Drive which are more recent than the changes
    /// token indicates.
    pub fn get_all_changes(&mut self) -> Result<(Vec<drive3::api::Change>, String), Error> {
        let mut all_changes = Vec::new();
        let mut token = self.changes_token()?.clone();

        let fields = format!(
            "kind,newStartPageToken,changes(kind,type,time,removed,fileId,file({}))",
            LISTED_FILE_FIELDS.as_str()
        );

        loop {
            let (_response, changelist) = self
                .block_on_with_timeout(
                    "Drive changes.list",
                    self.hub()?
                        .changes()
                        .list(&token)
                        .param("fields", &fields)
                        .spaces("drive")
                        .restrict_to_my_drive(true)
                        // Whether to include changes indicating that items have been removed from the list of changes, for example by deletion or loss of access. (Default: true)
                        .include_removed(true)
                        .supports_team_drives(false)
                        .include_team_drive_items(false)
                        .page_size(PAGE_SIZE)
                        .add_scope(drive3::api::Scope::Full)
                        .doit(),
                )?
                .map_err(|e| err_msg(format!("{:#?}", e)))?;

            match changelist.changes {
                Some(changes) => all_changes.extend(changes),
                _ => warn!("Changelist does not contain any changes!"),
            };

            if let Some(next_page_token) = changelist.next_page_token {
                token = next_page_token;
            } else {
                let new_start_page_token = changelist.new_start_page_token.ok_or_else(|| {
                    err_msg("Drive returned a final changes page without a new start page token")
                })?;
                return Ok((all_changes, new_start_page_token));
            }
        }
    }

    /// Advances the Drive changes cursor after the caller applies the fetched batch locally.
    pub fn commit_changes_token(&mut self, token: String) {
        self.changes_token = Some(token);
    }

    /// Returns a list of all files from Drive. If the `parents` list is provided, only files which are children of any one of the list's elements are returned. If `trashed` is provided, only files which are trashed/not trashed are returned. The two filters can be used together.
    pub fn get_all_files(
        &mut self,
        parents: Option<Vec<DriveId>>,
        trashed: Option<bool>,
    ) -> Result<Vec<drive3::api::File>, Error> {
        let mut all_files = Vec::new();
        let mut page_token: Option<String> = None;
        let mut current_page = 1;
        let fields = format!("nextPageToken,files({})", LISTED_FILE_FIELDS.as_str());
        loop {
            let mut request = self
                .hub()?
                .files()
                .list()
                .param("fields", &fields)
                .spaces("drive") // TODO: maybe add photos as well
                .corpora("user")
                .page_size(PAGE_SIZE)
                .add_scope(drive3::api::Scope::Full);

            if let Some(token) = page_token {
                request = request.page_token(&token);
            };

            let mut query_chain: Vec<String> = Vec::new();
            if let Some(ref p) = parents {
                let q = p
                    .iter()
                    .map(|id| format!("'{}' in parents", id))
                    .collect::<Vec<_>>()
                    .join(" or ");

                query_chain.push(format!("({})", q));
            }
            if let Some(trash) = trashed {
                query_chain.push(format!("trashed = {}", trash));
            }

            let query = query_chain.join(" and ");
            let (_, filelist) = self
                .block_on_with_timeout("Drive files.list", request.q(&query).doit())?
                .map_err(|e| err_msg(format!("{:#?}", e)))?;

            match filelist.files {
                Some(files) => {
                    info!(
                        "Received page {} containing {} files",
                        current_page,
                        files.len()
                    );
                    all_files.extend(files);
                }
                _ => warn!("Filelist does not contain any files!"),
            };

            current_page += 1;
            page_token = filelist.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        Ok(all_files)
    }

    /// Reads the contents of a Drive file starting at a certain offset.
    /// Prefers reading from cache if possible, otherwise fetches the content from Drive.
    pub fn read(
        &mut self,
        drive_id: DriveIdRef,
        mime_type: Option<String>,
        offset: usize,
        size: usize,
    ) -> Option<&[u8]> {
        self.read_with_size(drive_id, mime_type, None, offset, size)
    }

    /// Fetches the current byte size of `id` from Drive metadata (used as a fallback when a
    /// stale range request did not carry an authoritative size in `Content-Range`).
    pub(crate) fn fetch_remote_file_size(&self, id: DriveIdRef) -> Result<Option<u64>, Error> {
        let (_, file) = self
            .block_on_with_timeout(
                "Drive files.get(size)",
                self.hub()?
                    .files()
                    .get(id)
                    .param("fields", "size")
                    .add_scope(drive3::api::Scope::Full)
                    .doit(),
            )?
            .map_err(|e| err_msg(format!("{:#?}", e)))?;
        Ok(file.size.and_then(|s| u64::try_from(s).ok()))
    }

    pub(crate) fn has_pending_writes(&self, id: DriveIdRef) -> bool {
        self.pending_writes.contains_key(id)
    }

    pub(crate) fn last_read_buffer(&self) -> &[u8] {
        &self.buff
    }

    /// Reads bytes `[offset, offset + size)` of a Drive file, using HTTP Range chunk downloads
    /// whenever `remote_size` is known and the file is a regular binary file.
    pub fn read_with_size(
        &mut self,
        drive_id: DriveIdRef,
        mime_type: Option<String>,
        remote_size: Option<u64>,
        offset: usize,
        size: usize,
    ) -> Option<&[u8]> {
        match self.read_with_size_checked(drive_id, mime_type, remote_size, offset, size) {
            ReadOutcome::Data => Some(&self.buff),
            ReadOutcome::StaleSize { .. } | ReadOutcome::Error => None,
        }
    }

    pub(crate) fn read_with_size_checked(
        &mut self,
        drive_id: DriveIdRef,
        mime_type: Option<String>,
        remote_size: Option<u64>,
        offset: usize,
        size: usize,
    ) -> ReadOutcome {
        if let Some(base) = self.cache.get(drive_id) {
            let operations = self
                .pending_writes
                .get(drive_id)
                .map_or(&[][..], Vec::as_slice);
            self.buff = Self::read_window(base, operations, offset, size);
            return ReadOutcome::Data;
        }

        // Regular binary files with a known Drive size use chunked HTTP Range requests so
        // partial reads (e.g. archive listings, media seeking) do not download the entire file.
        if !Self::is_special_drive_mime(mime_type.as_deref())
            && let Some(remote_size_u64) = remote_size
            && let Ok(base_total_len) = usize::try_from(remote_size_u64)
        {
            let (start, _end, base_end) = {
                let operations = self
                    .pending_writes
                    .get(drive_id)
                    .map_or(&[][..], Vec::as_slice);
                Self::window_bounds(base_total_len, operations, offset, size)
            };

            if start >= base_end {
                let operations = self
                    .pending_writes
                    .get(drive_id)
                    .map_or(&[][..], Vec::as_slice);
                self.buff = Self::read_window_from_slice(
                    start,
                    &[],
                    base_total_len,
                    operations,
                    offset,
                    size,
                );
                return ReadOutcome::Data;
            }

            let chunk_size = self.read_chunk_size.max(1) as u64;
            let first_chunk = (start as u64) / chunk_size;
            let last_chunk = ((base_end - 1) as u64) / chunk_size;
            let generation = self.file_generation(drive_id);
            let Ok(num_chunks) = usize::try_from(last_chunk - first_chunk + 1) else {
                return ReadOutcome::Error;
            };
            let mut chunks: Vec<Arc<Vec<u8>>> = Vec::with_capacity(num_chunks);

            for chunk_idx in first_chunk..=last_chunk {
                let key = (drive_id.to_string(), generation, chunk_idx);
                let chunk = if let Some(cached) = self.chunk_cache.get(&key) {
                    Arc::clone(cached)
                } else {
                    let chunk_start = chunk_idx * chunk_size;
                    let chunk_end_incl =
                        cmp::min(chunk_start.saturating_add(chunk_size - 1), remote_size_u64 - 1);
                    match self.download_range(
                        drive_id,
                        chunk_start,
                        chunk_end_incl,
                        remote_size_u64,
                    ) {
                        Ok(chunk_data) => {
                            self.insert_chunk_if_current(drive_id, chunk_idx, generation, chunk_data)
                        }
                        Err(RangeDownloadError::StaleSize {
                            error,
                            observed_size,
                        }) => {
                            warn!("Detected stale remote size during range read: {:?}", error);
                            self.invalidate_file_cache(drive_id);
                            return ReadOutcome::StaleSize { observed_size };
                        }
                        Err(RangeDownloadError::NotFound(e)) => {
                            error!("Remote file not found during range read: {:?}", e);
                            self.invalidate_file_cache(drive_id);
                            return ReadOutcome::Error;
                        }
                        Err(RangeDownloadError::Transport(e)) => {
                            error!("Got range download error: {:?}", e);
                            return ReadOutcome::Error;
                        }
                    }
                };
                chunks.push(chunk);
            }

            let mut base_slice = Vec::with_capacity(base_end - start);
            for (offset_idx, chunk) in chunks.iter().enumerate() {
                let chunk_idx = first_chunk + offset_idx as u64;
                let chunk_start_u64 = chunk_idx * chunk_size;
                let expected_chunk_len = (cmp::min(
                    chunk_start_u64.saturating_add(chunk_size),
                    remote_size_u64,
                ) - chunk_start_u64) as usize;
                if chunk.len() != expected_chunk_len {
                    error!(
                        "Chunk {} for {} had length {}, expected {}",
                        chunk_idx,
                        drive_id,
                        chunk.len(),
                        expected_chunk_len
                    );
                    self.invalidate_file_cache(drive_id);
                    return ReadOutcome::Error;
                }
                let chunk_start = chunk_start_u64 as usize;
                let copy_from = start.saturating_sub(chunk_start);
                let copy_to = cmp::min(base_end - chunk_start, chunk.len());
                if copy_from < copy_to {
                    base_slice.extend_from_slice(&chunk[copy_from..copy_to]);
                }
            }

            let operations = self
                .pending_writes
                .get(drive_id)
                .map_or(&[][..], Vec::as_slice);
            self.buff = Self::read_window_from_slice(
                start,
                &base_slice,
                base_total_len,
                operations,
                offset,
                size,
            );
            return ReadOutcome::Data;
        }

        match self.get_file_content(drive_id, mime_type) {
            Ok(data) => {
                self.cache.insert(drive_id.to_string(), data);
            }
            Err(e) => {
                error!("Got error: {:?}", e);
                return ReadOutcome::Error;
            }
        }

        let Some(base) = self.cache.peek(drive_id) else {
            return ReadOutcome::Error;
        };
        let operations = self
            .pending_writes
            .get(drive_id)
            .map_or(&[][..], Vec::as_slice);
        self.buff = Self::read_window(base, operations, offset, size);
        ReadOutcome::Data
    }

    fn window_bounds(
        base_total_len: usize,
        operations: &[PendingOperation],
        offset: usize,
        size: usize,
    ) -> (usize, usize, usize) {
        let final_len = operations
            .iter()
            .fold(base_total_len, |len, operation| match operation {
                PendingOperation::Write { offset, data } => {
                    cmp::max(len, offset.saturating_add(data.len()))
                }
                PendingOperation::Truncate { size } => *size,
            });
        let surviving_base_len = operations
            .iter()
            .fold(base_total_len, |len, operation| match operation {
                PendingOperation::Truncate { size } => cmp::min(len, *size),
                PendingOperation::Write { .. } => len,
            });
        let start = cmp::min(final_len, offset);
        let end = cmp::min(final_len, offset.saturating_add(size));
        let base_end = cmp::min(surviving_base_len, end);
        (start, end, base_end)
    }

    /// Returns bytes `[offset, offset + size)` of the content obtained by applying `operations` to
    /// `base`, clamped to the resulting length. Only the requested window is materialized, so the
    /// cost does not depend on the size of `base`.
    fn read_window(
        base: &[u8],
        operations: &[PendingOperation],
        offset: usize,
        size: usize,
    ) -> Vec<u8> {
        let (start, _end, base_end) = Self::window_bounds(base.len(), operations, offset, size);
        let slice = if start < base_end {
            &base[start..base_end]
        } else {
            &[]
        };
        Self::read_window_from_slice(start, slice, base.len(), operations, offset, size)
    }

    /// Like `read_window`, except `base_slice` only needs to cover `[base_offset, base_end)` of a
    /// remote file of length `base_total_len`.
    fn read_window_from_slice(
        base_offset: usize,
        base_slice: &[u8],
        base_total_len: usize,
        operations: &[PendingOperation],
        offset: usize,
        size: usize,
    ) -> Vec<u8> {
        let (start, end, base_end) = Self::window_bounds(base_total_len, operations, offset, size);

        // Bytes past the end of the surviving base content start out as zeros, which is what
        // growing the file (sparse writes or extending truncates) fills them with.
        let mut window = vec![0; end - start];
        if start < base_end {
            let slice_end = base_offset.saturating_add(base_slice.len());
            let from = cmp::max(start, base_offset);
            let to = cmp::min(base_end, slice_end);
            if from < to {
                window[from - start..to - start]
                    .copy_from_slice(&base_slice[from - base_offset..to - base_offset]);
            }
        }

        for operation in operations {
            match operation {
                PendingOperation::Write {
                    offset: write_offset,
                    data,
                } => {
                    let write_end = write_offset.saturating_add(data.len());
                    let from = cmp::max(start, *write_offset);
                    let to = cmp::min(end, write_end);
                    if from < to {
                        window[from - start..to - start]
                            .copy_from_slice(&data[from - write_offset..to - write_offset]);
                    }
                }
                // Shrinking discards the tail; if the file later grows again, the regrown
                // region reads as zeros. Within the window both cases mean zeroing.
                PendingOperation::Truncate { size } => {
                    let from = cmp::max(start, *size);
                    if from < end {
                        window[from - start..].fill(0);
                    }
                }
            }
        }

        window
    }

    /// Creates a new file on Drive. If successful, returns the metadata Drive assigned to it,
    /// which includes the file id and everything in `DriveAttributes::DRIVE_FIELDS`.
    pub fn create(&mut self, drive_file: &drive3::api::File) -> Result<drive3::api::File, Error> {
        let dummy_file = DummyFile::new(&[]);
        let (_, file) = self
            .block_on_with_timeout(
                "Drive files.create",
                self.hub()?
                    .files()
                    .create(drive_file.clone())
                    .use_content_as_indexable_text(true)
                    .supports_team_drives(false)
                    .ignore_default_visibility(true)
                    .param("fields", &CREATED_FILE_FIELDS)
                    .upload(dummy_file, "application/octet-stream".parse().unwrap()),
            )?
            .map_err(|e| err_msg(format!("{:#?}", e)))?;
        let id = file
            .id
            .clone()
            .ok_or_else(|| err_msg("Received file from Drive without an id"))?;
        self.uploaded_content.insert(id, ContentMetadata::of(&file));
        Ok(file)
    }

    /// Returns the content metadata of a file as it currently is on Drive, preferring what was
    /// reported for this instance's latest upload over `listed` (taken from the file's listed
    /// metadata). While the file has pending operations, its content as seen through GCSF
    /// differs from what Drive has checksummed, so only the MIME type is returned.
    pub fn content_metadata(&self, id: DriveIdRef, listed: ContentMetadata) -> ContentMetadata {
        let content = self.uploaded_content.get(id).cloned().unwrap_or(listed);
        if self.pending_writes.contains_key(id) {
            content.without_content_identity()
        } else {
            content
        }
    }

    /// Discards content metadata recorded from uploads, once fresher metadata for the file has
    /// arrived from Drive.
    pub fn forget_uploaded_content(&mut self, id: DriveIdRef) {
        self.uploaded_content.remove(id);
    }

    #[cfg(test)]
    pub(crate) fn record_uploaded_content_for_testing(
        &mut self,
        id: DriveIdRef,
        content: ContentMetadata,
    ) {
        self.uploaded_content.insert(id.to_string(), content);
    }

    /// Writes some data to a Drive file starting at a certain offset.
    /// This is a lazy operation. It creates a pending write which only gets executed when flush()
    /// is called.
    pub fn write(&mut self, id: DriveId, offset: usize, data: &[u8]) -> Result<(), Error> {
        offset
            .checked_add(data.len())
            .ok_or_else(|| err_msg("Write offset overflow"))?;
        let pending_write = PendingOperation::Write {
            offset,
            data: data.to_vec(),
        };

        self.pending_writes
            .entry(id)
            .or_insert_with(|| Vec::with_capacity(3000))
            .push(pending_write);
        Ok(())
    }

    /// Writes data and persists it before returning.
    pub fn write_and_flush(
        &mut self,
        id: DriveId,
        offset: usize,
        data: &[u8],
    ) -> Result<(), Error> {
        self.write_and_flush_and_report_size(id, offset, data)
            .map(|_| ())
    }

    pub(crate) fn write_and_flush_and_report_size(
        &mut self,
        id: DriveId,
        offset: usize,
        data: &[u8],
    ) -> Result<Option<u64>, Error> {
        offset
            .checked_add(data.len())
            .ok_or_else(|| err_msg("Write offset overflow"))?;
        let operation_index = self.pending_writes.get(&id).map_or(0, Vec::len);
        self.write(id.clone(), offset, data)?;
        match self.flush_inner(&id) {
            Ok(uploaded_size) => Ok(uploaded_size),
            Err(failure) => {
                if !failure.outcome_indeterminate {
                    self.remove_pending_operation(&id, operation_index);
                }
                Err(failure.error)
            }
        }
    }

    /// Changes the file length when the pending operations are next flushed.
    pub fn truncate(&mut self, id: DriveId, size: usize) {
        self.pending_writes
            .entry(id)
            .or_insert_with(|| Vec::with_capacity(3000))
            .push(PendingOperation::Truncate { size });
    }

    /// Truncates a file and persists the new length before returning.
    pub fn truncate_and_flush(&mut self, id: DriveId, size: usize) -> Result<(), Error> {
        self.truncate_and_flush_and_report_size(id, size)
            .map(|_| ())
    }

    pub(crate) fn truncate_and_flush_and_report_size(
        &mut self,
        id: DriveId,
        size: usize,
    ) -> Result<Option<u64>, Error> {
        let operation_index = self.pending_writes.get(&id).map_or(0, Vec::len);
        self.truncate(id.clone(), size);
        match self.flush_inner(&id) {
            Ok(uploaded_size) => Ok(uploaded_size),
            Err(failure) => {
                if !failure.outcome_indeterminate {
                    self.remove_pending_operation(&id, operation_index);
                }
                Err(failure.error)
            }
        }
    }

    fn remove_pending_operation(&mut self, id: DriveIdRef, operation_index: usize) {
        if let Some(operations) = self.pending_writes.get_mut(id)
            && operations.len() > operation_index
        {
            operations.remove(operation_index);
            if operations.is_empty() {
                self.pending_writes.remove(id);
            }
        }
    }

    /// Deletes a file permanently from Drive.
    pub fn delete_permanently(&mut self, id: DriveIdRef) -> Result<bool, Error> {
        match self.block_on_with_timeout(
            "Drive files.delete",
            self.hub()?
                .files()
                .delete(id)
                .supports_team_drives(false)
                .add_scope(drive3::api::Scope::Full)
                .doit(),
        )? {
            Ok(response) => Ok(response.status().is_success()),
            Err(delete_error) => match self.contains(id) {
                Ok(false) => Ok(true),
                _ => Err(err_msg(format!("{:#?}", delete_error))),
            },
        }
    }

    /// `mv` operation. Can potentially move a file to a new directory and/or rename it.
    pub fn move_to(
        &mut self,
        id: DriveIdRef,
        parent: DriveIdRef,
        new_name: &str,
    ) -> Result<
        (
            Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>,
            drive3::api::File,
        ),
        Error,
    > {
        let current_parents = self
            .get_file_metadata(id)?
            .parents
            .unwrap_or_else(|| vec![String::from("root")])
            .join(",");

        let f = drive3::api::File {
            name: Some(new_name.to_string()),
            ..Default::default()
        };
        self.block_on_with_timeout(
            "Drive files.update(move_to)",
            self.hub()?
                .files()
                .update(f, id)
                .remove_parents(&current_parents)
                .add_parents(parent)
                .add_scope(drive3::api::Scope::Full)
                .doit_without_upload(),
        )?
        .map_err(|e| err_msg(format!("DriveFacade::move_to() {}", e)))
    }

    /// Marks a Google Drive file as trashed.
    pub fn move_to_trash(&mut self, id: DriveId) -> Result<(), Error> {
        let f = drive3::api::File {
            trashed: Some(true),
            ..Default::default()
        };

        self.block_on_with_timeout(
            "Drive files.update(move_to_trash)",
            self.hub()?
                .files()
                .update(f, &id)
                .add_scope(drive3::api::Scope::Full)
                .doit_without_upload(),
        )?
        .map(|_| ())
        .map_err(|e| err_msg(format!("DriveFacade::move_to_trash() {}", e)))
    }

    /// Renames a file and marks it as trashed in one Drive update.
    pub fn move_to_trash_with_name(&mut self, id: DriveIdRef, new_name: &str) -> Result<(), Error> {
        let file = drive3::api::File {
            name: Some(new_name.to_string()),
            trashed: Some(true),
            ..Default::default()
        };

        self.block_on_with_timeout(
            "Drive files.update(move_to_trash_with_name)",
            self.hub()?
                .files()
                .update(file, id)
                .add_scope(drive3::api::Scope::Full)
                .doit_without_upload(),
        )?
        .map(|_| ())
        .map_err(|error| err_msg(format!("DriveFacade::move_to_trash_with_name() {}", error)))
    }

    /// Applies pending write operations. Similar to flushing a stream.
    pub fn flush(&mut self, id: DriveIdRef) -> Result<(), Error> {
        self.flush_and_report_size(id).map(|_| ())
    }

    pub(crate) fn flush_and_report_size(&mut self, id: DriveIdRef) -> Result<Option<u64>, Error> {
        self.flush_inner(id).map_err(|failure| failure.error)
    }

    fn flush_inner(&mut self, id: DriveIdRef) -> Result<Option<u64>, FlushFailure> {
        if !self.pending_writes.contains_key(id) {
            debug!("flush({}): no pending writes", id);
            return Ok(None);
        }
        if let Ok(false) = self.contains(id) {
            return Err(FlushFailure {
                error: err_msg(format!("flush({}): file doesn't exist on drive!", id)),
                outcome_indeterminate: false,
            });
        }

        let skip_base_download = self
            .pending_writes
            .get(id)
            .is_some_and(|ops| matches!(ops.first(), Some(PendingOperation::Truncate { size: 0 })));
        let file_data = if skip_base_download {
            Vec::new()
        } else {
            // Pending writes are patches applied on top of the current content, so a
            // failure to fetch it must abort the flush. Defaulting to an empty buffer
            // here would upload the patches alone, discarding everything else the file
            // holds on Drive. The pending writes are left in place for a later retry.
            self.get_file_content(id, None)
                .map_err(|error| FlushFailure {
                    error: err_msg(format!(
                        "flush({}): refusing to overwrite, could not fetch current content: {}",
                        id, error
                    )),
                    outcome_indeterminate: false,
                })?
        };
        let file_data = self
            .data_with_pending_operations(id, file_data)
            .map_err(|error| FlushFailure {
                error,
                outcome_indeterminate: false,
            })?;
        let (_, uploaded) = self
            .update_file_content(DriveId::from(id), &file_data)
            .map_err(|error| match error {
                UpdateFileError::BeforeUpload(error) => FlushFailure {
                    error,
                    outcome_indeterminate: false,
                },
                UpdateFileError::Drive(error) => FlushFailure {
                    outcome_indeterminate: Self::upload_outcome_is_indeterminate(&error),
                    error: err_msg(format!("{:#?}", error)),
                },
                UpdateFileError::TimedOut(error) => FlushFailure {
                    error,
                    outcome_indeterminate: true,
                },
            })?;
        let uploaded_len = file_data.len() as u64;
        self.pending_writes.remove(id);
        self.invalidate_file_cache(id);
        if file_data.len() <= self.read_cache_max_bytes {
            self.cache.insert(id.to_string(), file_data);
        }
        self.uploaded_content
            .insert(id.to_string(), ContentMetadata::of(&uploaded));

        Ok(Some(uploaded_len))
    }

    fn upload_outcome_is_indeterminate(error: &drive3::Error) -> bool {
        match error {
            drive3::Error::HttpError(_)
            | drive3::Error::JsonDecodeError(_, _)
            | drive3::Error::Io(_) => true,
            drive3::Error::Failure(response) => response.status().is_server_error(),
            drive3::Error::UploadSizeLimitExceeded(_, _)
            | drive3::Error::BadRequest(_)
            | drive3::Error::MissingAPIKey
            | drive3::Error::MissingToken(_)
            | drive3::Error::Cancelled
            | drive3::Error::FieldClash(_) => false,
        }
    }

    /// Flushes every file with staged content, retaining failed operations for retry.
    pub fn flush_all(&mut self) -> Result<(), Error> {
        self.flush_all_and_report_sizes().1
    }

    pub(crate) fn flush_all_and_report_sizes(&mut self) -> (Vec<(DriveId, u64)>, Result<(), Error>) {
        let ids: Vec<DriveId> = self.pending_writes.keys().cloned().collect();
        let mut flushed_sizes = Vec::new();
        let mut failures = Vec::new();
        for id in ids {
            match self.flush_and_report_size(&id) {
                Ok(Some(size)) => flushed_sizes.push((id, size)),
                Ok(None) => {}
                Err(error) => failures.push(format!("{}: {}", id, error)),
            }
        }

        let result = if failures.is_empty() {
            Ok(())
        } else {
            Err(err_msg(format!(
                "Could not flush all pending writes: {}",
                failures.join("; ")
            )))
        };
        (flushed_sizes, result)
    }

    /// Discards cached and staged content after a file has been permanently deleted.
    pub fn discard_file_state(&mut self, id: DriveIdRef) {
        self.pending_writes.remove(id);
        self.invalidate_file_cache(id);
        self.uploaded_content.remove(id);
    }

    /// Updates the content of a file on Drive. The MIME type is guessed appropriately based on the
    /// content.
    fn update_file_content(
        &mut self,
        id: DriveId,
        data: &[u8],
    ) -> Result<
        (
            Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>,
            drive3::api::File,
        ),
        UpdateFileError,
    > {
        let mime_guess = data.sniff_mime_type().unwrap_or("application/octet-stream");
        debug!(
            "Updating file content for {}. Mime type guess based on content: {}",
            id, mime_guess
        );

        let file = drive3::api::File {
            mime_type: Some(mime_guess.to_string()),
            ..Default::default()
        };

        let hub = self.hub().map_err(UpdateFileError::BeforeUpload)?;
        let result = if data.is_empty() {
            let request = hub
                .files()
                .update(file, &id)
                .param("fields", &format!("id,{}", ContentMetadata::DRIVE_FIELDS))
                .add_scope(drive3::api::Scope::Full);
            self.block_on_with_timeout(
                "Drive files.update(empty upload)",
                request.upload(DummyFile::new(data), mime_guess.parse().unwrap()),
            )
            .map_err(UpdateFileError::TimedOut)?
        } else {
            // Ensure a valid token before starting the untimed resumable upload so a failed
            // token refresh cannot fall back to waiting indefinitely for an OAuth browser flow.
            let scopes = [drive3::api::Scope::Full.as_ref()];
            self.block_on_with_timeout("Drive auth token refresh", hub.auth.get_token(&scopes))
                .map_err(UpdateFileError::BeforeUpload)?
                .map_err(|error| {
                    UpdateFileError::BeforeUpload(err_msg(format!(
                        "Drive authentication failed: {}",
                        error
                    )))
                })?;
            let request = hub
                .files()
                .update(file, &id)
                .param("fields", &format!("id,{}", ContentMetadata::DRIVE_FIELDS))
                .add_scope(drive3::api::Scope::Full);
            self.runtime.block_on(
                request.upload_resumable(DummyFile::new(data), mime_guess.parse().unwrap()),
            )
        };
        result.map_err(|error| UpdateFileError::Drive(Box::new(error)))
    }

    /// Returns the size and capacity of the Drive account. In some cases, the limit can be absent.
    pub fn size_and_capacity(&mut self) -> Result<(u64, Option<u64>), Error> {
        let (_response, about) = self
            .block_on_with_timeout(
                "Drive about.get",
                self.hub()?
                    .about()
                    .get()
                    .param("fields", "storageQuota")
                    .add_scope(drive3::api::Scope::Full)
                    .doit(),
            )?
            .map_err(|e| err_msg(format!("{:#?}", e)))?;

        let storage_quota = about
            .storage_quota
            .ok_or_else(|| err_msg("size_and_capacity(): no storage quota in response"))?;

        let usage = u64::try_from(
            storage_quota
                .usage
                .ok_or_else(|| err_msg("size_and_capacity(): no usage in storage quota"))?,
        )?;
        let limit = storage_quota
            .limit
            .map(|s| u64::try_from(s).unwrap_or_default());

        Ok((usage, limit))
    }
}

/// A virtual (in-memory) file which implements the Read + Seek traits. Can be constructed from a
/// slice of bytes. Useful for uploading some file content to Drive without actually storing the
/// file locally on disk.
struct DummyFile {
    cursor: u64,
    data: Vec<u8>,
}

impl DummyFile {
    fn new(data: &[u8]) -> DummyFile {
        DummyFile {
            cursor: 0,
            data: Vec::from(data),
        }
    }
}

impl Seek for DummyFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let position: i64 = match pos {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::End(offset) => self.data.len() as i64 - offset,
            SeekFrom::Current(offset) => self.cursor as i64 + offset,
        };

        if position < 0 {
            Err(io::Error::from(io::ErrorKind::InvalidInput))
        } else {
            self.cursor = position as u64;
            Ok(self.cursor)
        }
    }
}

impl Read for DummyFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.data.len() - self.cursor as usize;
        let copied = cmp::min(buf.len(), remaining);

        if copied > 0 {
            buf[..copied]
                .copy_from_slice(&self.data[self.cursor as usize..self.cursor as usize + copied]);
        }

        self.cursor += copied as u64;
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::{ContentMetadata, DriveFacade, PendingOperation, is_not_found};

    fn write(offset: usize, data: &[u8]) -> PendingOperation {
        PendingOperation::Write {
            offset,
            data: data.to_vec(),
        }
    }

    #[test]
    fn recognizes_json_not_found_errors() {
        let error = drive3::Error::BadRequest(serde_json::json!({
            "error": { "code": 404 }
        }));
        assert!(is_not_found(&error));
    }

    #[test]
    fn partial_write_preserves_existing_suffix() {
        let mut data = b"abcdefghij".to_vec();
        DriveFacade::apply_pending_operations(&[write(2, b"XY")], &mut data).unwrap();
        assert_eq!(data, b"abXYefghij");
    }

    #[test]
    fn append_preserves_existing_content() {
        let mut data = b"first".to_vec();
        DriveFacade::apply_pending_operations(&[write(5, b" second")], &mut data).unwrap();
        assert_eq!(data, b"first second");
    }

    #[test]
    fn sparse_write_zero_fills_gap() {
        let mut data = b"abc".to_vec();
        DriveFacade::apply_pending_operations(&[write(5, b"z")], &mut data).unwrap();
        assert_eq!(data, b"abc\0\0z");
    }

    #[test]
    fn operations_apply_in_order() {
        let operations = [
            write(4, b"EF"),
            PendingOperation::Truncate { size: 3 },
            write(5, b"Z"),
        ];
        let mut data = b"abcdef".to_vec();
        DriveFacade::apply_pending_operations(&operations, &mut data).unwrap();
        assert_eq!(data, b"abc\0\0Z");
    }

    #[test]
    fn write_offset_overflow_is_rejected_without_mutating_data() {
        let mut data = b"unchanged".to_vec();
        let result = DriveFacade::apply_pending_operations(&[write(usize::MAX, b"x")], &mut data);
        assert!(result.is_err());
        assert_eq!(data, b"unchanged");
    }

    #[test]
    fn synchronous_write_overflow_does_not_create_pending_entry() {
        let mut facade = DriveFacade::new_for_testing();
        let result = facade.write_and_flush("file".to_string(), usize::MAX, b"x");
        assert!(result.is_err());
        assert!(!facade.pending_writes.contains_key("file"));
    }

    #[test]
    fn definitive_drive_errors_are_not_indeterminate() {
        let error = drive3::Error::BadRequest(serde_json::json!({
            "error": { "code": 400 }
        }));
        assert!(!DriveFacade::upload_outcome_is_indeterminate(&error));
    }

    #[test]
    fn preparing_data_does_not_clear_pending_operations() {
        let mut facade = DriveFacade::new_for_testing();
        facade.write("file".to_string(), 1, b"X").unwrap();

        let data = facade
            .data_with_pending_operations("file", b"abc".to_vec())
            .unwrap();

        assert_eq!(data, b"aXc");
        assert_eq!(facade.pending_writes["file"].len(), 1);
    }

    #[test]
    fn failed_flush_retains_pending_operations_for_retry() {
        let mut facade = DriveFacade::new_for_testing();
        facade.write("file".to_string(), 0, b"data").unwrap();

        assert!(facade.flush("file").is_err());
        assert_eq!(facade.pending_writes["file"].len(), 1);
    }

    #[test]
    fn failed_synchronous_truncate_rolls_back_before_upload() {
        let mut facade = DriveFacade::new_for_testing();
        facade.write("file".to_string(), 0, b"data").unwrap();

        assert!(facade.truncate_and_flush("file".to_string(), 0).is_err());
        assert_eq!(facade.pending_writes["file"], vec![write(0, b"data")]);
    }

    #[test]
    fn failed_synchronous_write_rolls_back_before_upload() {
        let mut facade = DriveFacade::new_for_testing();
        facade.write("file".to_string(), 0, b"old").unwrap();

        assert!(
            facade
                .write_and_flush("file".to_string(), 3, b"new")
                .is_err()
        );
        assert_eq!(facade.pending_writes["file"], vec![write(0, b"old")]);
    }

    #[test]
    fn oversized_truncate_is_rejected_without_mutating_data() {
        let mut data = b"unchanged".to_vec();
        let result = DriveFacade::apply_pending_operations(
            &[PendingOperation::Truncate { size: usize::MAX }],
            &mut data,
        );
        assert!(result.is_err());
        assert_eq!(data, b"unchanged");
    }

    #[test]
    fn reads_include_pending_operations() {
        let mut facade = DriveFacade::new_for_testing();
        facade.cache.insert("file".to_string(), b"abcdef".to_vec());
        facade.write("file".to_string(), 2, b"XY").unwrap();
        facade.truncate("file".to_string(), 5);

        assert_eq!(facade.read("file", None, 0, 20), Some(&b"abXYe"[..]));
    }

    #[test]
    fn reads_do_not_copy_or_modify_the_cached_content() {
        // Regression test: read() used to clone the whole cached file on every call, making each
        // small read O(file size) and sequential reads of large files quadratic. The cached
        // buffer must be served in place and must keep holding the content as it is on Drive.
        let mut facade = DriveFacade::new_for_testing();
        facade.cache.insert("file".to_string(), b"abcdef".to_vec());
        let cached_ptr = facade.cache.peek("file").unwrap().as_ptr();

        assert_eq!(facade.read("file", None, 1, 2), Some(&b"bc"[..]));
        assert_eq!(facade.read("file", None, 4, 10), Some(&b"ef"[..]));
        assert_eq!(facade.read("file", None, 10, 10), Some(&b""[..]));

        facade.write("file".to_string(), 0, b"XY").unwrap();
        assert_eq!(facade.read("file", None, 0, 3), Some(&b"XYc"[..]));

        let cached = facade.cache.peek("file").unwrap();
        assert_eq!(cached.as_ptr(), cached_ptr);
        assert_eq!(cached, b"abcdef");
    }

    #[test]
    fn read_window_matches_applying_operations_to_whole_file() {
        // Deterministic pseudo-random differential test against apply_pending_operations, which
        // is the reference for what the file content looks like after the pending operations.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as usize) % bound
        };

        for _ in 0..2000 {
            let base: Vec<u8> = (0..next(24)).map(|i| b'a' + (i % 26) as u8).collect();
            let operations: Vec<PendingOperation> = (0..next(5))
                .map(|_| {
                    if next(3) == 0 {
                        PendingOperation::Truncate { size: next(32) }
                    } else {
                        let len = next(8);
                        write(next(32), &vec![b'A' + next(26) as u8; len])
                    }
                })
                .collect();
            let offset = next(40);
            let size = next(40);

            let mut expected = base.clone();
            DriveFacade::apply_pending_operations(&operations, &mut expected).unwrap();
            let start = expected.len().min(offset);
            let end = expected.len().min(offset + size);

            assert_eq!(
                DriveFacade::read_window(&base, &operations, offset, size),
                &expected[start..end],
                "base={:?} operations={:?} offset={} size={}",
                base,
                operations,
                offset,
                size
            );
        }
    }

    fn content(md5: &str) -> ContentMetadata {
        ContentMetadata {
            md5: Some(md5.to_string()),
            sha1: Some(format!("sha1-of-{}", md5)),
            sha256: Some(format!("sha256-of-{}", md5)),
            revision: Some(format!("revision-of-{}", md5)),
            mime_type: Some(format!("mime-of-{}", md5)),
        }
    }

    fn mime_only(md5: &str) -> ContentMetadata {
        ContentMetadata {
            mime_type: Some(format!("mime-of-{}", md5)),
            ..Default::default()
        }
    }

    #[test]
    fn content_metadata_comes_from_listed_metadata_by_default() {
        let facade = DriveFacade::new_for_testing();
        assert_eq!(
            facade.content_metadata("file", content("listed")),
            content("listed")
        );
    }

    #[test]
    fn uploaded_content_metadata_supersedes_listed_until_forgotten() {
        let mut facade = DriveFacade::new_for_testing();
        facade
            .uploaded_content
            .insert("file".to_string(), content("uploaded"));
        assert_eq!(
            facade.content_metadata("file", content("listed")),
            content("uploaded")
        );

        facade.forget_uploaded_content("file");
        assert_eq!(
            facade.content_metadata("file", content("listed")),
            content("listed")
        );
    }

    #[test]
    fn uploads_without_reported_checksums_hide_listed_ones() {
        // The listed checksums describe content from before the upload, so they must not be
        // reported even if Drive did not return checksums for the upload itself.
        let mut facade = DriveFacade::new_for_testing();
        facade
            .uploaded_content
            .insert("file".to_string(), ContentMetadata::default());
        assert_eq!(
            facade.content_metadata("file", content("listed")),
            ContentMetadata::default()
        );
    }

    #[test]
    fn only_mime_type_is_reported_while_operations_are_pending() {
        let mut facade = DriveFacade::new_for_testing();
        facade
            .uploaded_content
            .insert("file".to_string(), content("uploaded"));
        facade.write("file".to_string(), 0, b"new").unwrap();
        assert_eq!(
            facade.content_metadata("file", content("listed")),
            mime_only("uploaded")
        );

        let mut facade = DriveFacade::new_for_testing();
        facade.truncate("file".to_string(), 0);
        assert_eq!(
            facade.content_metadata("file", content("listed")),
            mime_only("listed")
        );
    }

    #[test]
    fn failed_flush_keeps_content_identity_hidden() {
        let mut facade = DriveFacade::new_for_testing();
        facade.write("file".to_string(), 0, b"data").unwrap();
        assert!(facade.flush("file").is_err());
        assert_eq!(
            facade.content_metadata("file", content("listed")),
            mime_only("listed")
        );
    }

    #[test]
    fn discarding_file_state_forgets_uploaded_content_metadata() {
        let mut facade = DriveFacade::new_for_testing();
        facade
            .uploaded_content
            .insert("file".to_string(), content("uploaded"));
        facade.discard_file_state("file");
        assert!(facade.uploaded_content.is_empty());
    }

    #[test]
    fn listing_requests_every_exposed_field_exactly_once() {
        for fields in [
            super::LISTED_FILE_FIELDS.as_str(),
            super::CREATED_FILE_FIELDS.as_str(),
        ] {
            let names: Vec<&str> = fields.split(',').collect();
            for required in [
                "id",
                "owners(emailAddress)",
                "webViewLink",
                "mimeType",
                "md5Checksum",
                "sha1Checksum",
                "sha256Checksum",
                "headRevisionId",
            ] {
                assert_eq!(
                    names.iter().filter(|name| **name == required).count(),
                    1,
                    "{} in {}",
                    required,
                    fields
                );
            }
        }
    }

    #[test]
    fn read_window_handles_extreme_offsets() {
        let base = b"abc";
        assert_eq!(
            DriveFacade::read_window(base, &[], usize::MAX, usize::MAX),
            b""
        );
        assert_eq!(DriveFacade::read_window(base, &[], 1, usize::MAX), b"bc");
    }

    #[test]
    fn stalled_response_body_times_out_cleanly() {
        use super::hyper::body;
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use std::time::Duration;

        struct StalledBody;

        impl body::Body for StalledBody {
            type Data = bytes::Bytes;
            type Error = std::io::Error;

            fn poll_frame(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<Result<body::Frame<Self::Data>, Self::Error>>> {
                Poll::Pending
            }
        }

        let facade = DriveFacade::new_for_testing();
        let result = facade.runtime.block_on(super::collect_body_with_idle_timeout(
            StalledBody,
            Duration::from_millis(50),
        ));
        assert!(result.is_err());
    }

    #[test]
    fn authenticate_is_not_bounded_by_network_timeout() {
        use std::future::Future;
        use std::pin::Pin;
        use std::time::Duration;

        #[derive(Clone)]
        struct SlowToken(Duration);

        impl drive3::common::GetToken for SlowToken {
            fn get_token<'a>(
                &'a self,
                _scopes: &'a [&str],
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<
                                Option<String>,
                                Box<dyn std::error::Error + Send + Sync>,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                let delay = self.0;
                Box::pin(async move {
                    tokio::time::sleep(delay).await;
                    Ok(Some("test-token".to_string()))
                })
            }
        }

        let mut facade = DriveFacade::new_for_testing();
        facade.network_timeout = Duration::from_millis(20);
        let client = DriveFacade::build_http_client(&super::Config::default()).unwrap();
        facade.hub = Some(google_drive3::DriveHub::new(
            client,
            SlowToken(Duration::from_millis(60)),
        ));

        assert!(facade.authenticate().is_ok());
        assert!(
            facade
                .block_on_with_timeout("slow call", async {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                })
                .is_err()
        );
    }

    #[test]
    fn chunked_range_reads_fetch_only_requested_chunks_and_cache_them() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::thread;
        use std::time::Duration;

        let total_size = 64usize;
        let full_content: Vec<u8> = (0..total_size).map(|i| b'a' + (i % 26) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bytes_served = Arc::new(AtomicUsize::new(0));
        let request_count = Arc::new(AtomicUsize::new(0));

        let server_content = full_content.clone();
        let server_bytes = Arc::clone(&bytes_served);
        let server_reqs = Arc::clone(&request_count);

        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let range_line = req_str
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .expect("Range header missing");
                let range_spec = range_line.split("bytes=").nth(1).unwrap().trim();
                let mut parts = range_spec.split('-');
                let start: usize = parts.next().unwrap().parse().unwrap();
                let end_incl: usize = parts.next().unwrap().parse().unwrap();
                let slice = &server_content[start..=end_incl.min(server_content.len() - 1)];

                server_reqs.fetch_add(1, Ordering::SeqCst);
                server_bytes.fetch_add(slice.len(), Ordering::SeqCst);

                let resp_head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    start,
                    start + slice.len() - 1,
                    server_content.len()
                );
                stream.write_all(resp_head.as_bytes()).unwrap();
                stream.write_all(slice).unwrap();
                stream.flush().unwrap();
            }
        });

        let mut facade = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            64,
            Duration::from_secs(5),
        );

        let tail = facade
            .read_with_size("big-zip", Some("application/zip".to_string()), Some(64), 56, 8)
            .unwrap()
            .to_vec();
        assert_eq!(tail, &full_content[56..64]);
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert_eq!(bytes_served.load(Ordering::SeqCst), 16);

        // Second read inside the same cached chunk requires no network request.
        let tail2 = facade
            .read_with_size("big-zip", Some("application/zip".to_string()), Some(64), 48, 8)
            .unwrap()
            .to_vec();
        assert_eq!(tail2, &full_content[48..56]);
        assert_eq!(request_count.load(Ordering::SeqCst), 1);

        // Reading across chunk boundary [12..24) fetches chunks 0 and 1; chunk 2 is never fetched.
        let cross = facade
            .read_with_size("big-zip", Some("application/zip".to_string()), Some(64), 12, 12)
            .unwrap()
            .to_vec();
        assert_eq!(cross, &full_content[12..24]);
        assert_eq!(request_count.load(Ordering::SeqCst), 3);
        assert_eq!(bytes_served.load(Ordering::SeqCst), 48);

        // Pending writes overlay cleanly on top of cached chunks.
        facade.write("big-zip".to_string(), 14, b"ZZZZ").unwrap();
        let overlaid = facade
            .read_with_size("big-zip", Some("application/zip".to_string()), Some(64), 12, 10)
            .unwrap()
            .to_vec();
        let mut expected = full_content[12..22].to_vec();
        expected[2..6].copy_from_slice(b"ZZZZ");
        assert_eq!(overlaid, expected);
        assert_eq!(request_count.load(Ordering::SeqCst), 3);

        handle.join().unwrap();
    }

    #[test]
    fn empty_or_eof_reads_skip_network() {
        let mut facade = DriveFacade::new_for_testing_with_chunk_size(16, 64);
        assert_eq!(
            facade.read_with_size("empty", None, Some(0), 0, 10),
            Some(&b""[..])
        );
        assert_eq!(
            facade.read_with_size("file", None, Some(100), 100, 10),
            Some(&b""[..])
        );
    }

    #[test]
    fn stale_generation_chunk_is_not_inserted_into_cache() {
        let mut facade = DriveFacade::new_for_testing_with_chunk_size(16, 64);
        let gen0 = facade.file_generation("file");
        facade.invalidate_file_cache("file");
        facade.insert_chunk_if_current("file", 0, gen0, b"stale-data".to_vec());
        let gen1 = facade.file_generation("file");
        assert!(facade.chunk_cache.peek(&("file".to_string(), gen0, 0)).is_none());
        assert!(facade.chunk_cache.peek(&("file".to_string(), gen1, 0)).is_none());
    }

    #[test]
    fn stalled_range_download_times_out_cleanly() {
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                thread::sleep(Duration::from_secs(3));
            }
        });

        let facade = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            64,
            Duration::from_millis(150),
        );
        assert!(facade.download_range("stalled", 0, 15, 64).is_err());
    }

    #[test]
    fn cross_chunk_read_succeeds_with_single_chunk_cache() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let full_content: Vec<u8> = (0u8..32).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_content = full_content.clone();

        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let range_line = req_str
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .unwrap();
                let range_spec = range_line.split("bytes=").nth(1).unwrap().trim();
                let mut parts = range_spec.split('-');
                let start: usize = parts.next().unwrap().parse().unwrap();
                let end_incl: usize = parts.next().unwrap().parse().unwrap();
                let slice = &server_content[start..=end_incl];
                let resp = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    start,
                    end_incl,
                    server_content.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(slice).unwrap();
            }
        });

        let mut facade = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            16, // max_chunks == 1
            Duration::from_secs(5),
        );

        let data = facade
            .read_with_size("file", Some("application/octet-stream".to_string()), Some(32), 8, 16)
            .unwrap()
            .to_vec();
        assert_eq!(data, &full_content[8..24]);
        handle.join().unwrap();
    }

    #[test]
    fn range_416_and_short_206_return_error_instead_of_zeros() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = thread::spawn(move || {
            let responses = [
                // 1. 416 Range Not Satisfiable (file shrank remotely)
                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
                // 2. 206 with mismatched total size in Content-Range
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 16\r\nContent-Range: bytes 0-15/20\r\nConnection: close\r\n\r\n0123456789abcdef"
                    .to_vec(),
                // 3. 206 with matching Content-Range but truncated body (12 of 16 bytes)
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 12\r\nContent-Range: bytes 0-15/64\r\nConnection: close\r\n\r\n0123456789ab"
                    .to_vec(),
            ];
            for resp in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                stream.write_all(&resp).unwrap();
            }
        });

        let mut facade = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            64,
            Duration::from_secs(5),
        );

        let gen0 = facade.file_generation("f");
        assert!(facade.read_with_size("f", None, Some(64), 32, 8).is_none());
        let gen1 = facade.file_generation("f");
        assert_ne!(gen0, gen1, "416 must invalidate cached chunks");

        assert!(facade.read_with_size("f", None, Some(64), 0, 16).is_none());
        let gen2 = facade.file_generation("f");
        assert_ne!(gen1, gen2, "Content-Range total mismatch must invalidate cached chunks");

        assert!(facade.read_with_size("f", None, Some(64), 0, 16).is_none());
        assert!(
            facade.chunk_cache.peek(&("f".to_string(), gen2, 0)).is_none(),
            "short 206 body must not be cached"
        );

        handle.join().unwrap();
    }

    #[test]
    fn range_200_ok_streams_requested_slice_and_rejects_mismatched_size() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let full_content: Vec<u8> = (0u8..40).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_content = full_content.clone();

        let handle = thread::spawn(move || {
            // 1. 200 OK with matching full content (server ignored Range)
            {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    server_content.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&server_content).unwrap();
            }
            // 2. 200 OK with smaller Content-Length (stale local size)
            {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
                    )
                    .unwrap();
            }
        });

        let mut facade = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            64,
            Duration::from_secs(5),
        );

        let slice = facade
            .read_with_size("f200", None, Some(40), 20, 8)
            .unwrap()
            .to_vec();
        assert_eq!(slice, &full_content[20..28]);

        // Reading chunk 0 hits the second response (Content-Length 10 != 40) -> None + invalidate.
        let gen_before = facade.file_generation("f200");
        assert!(facade.read_with_size("f200", None, Some(40), 0, 8).is_none());
        assert_ne!(facade.file_generation("f200"), gen_before);

        handle.join().unwrap();
    }

    #[test]
    fn parse_content_range_validates_format_and_bounds() {
        assert_eq!(
            super::parse_content_range("bytes 0-15/64"),
            Some((0, 15, Some(64)))
        );
        assert_eq!(
            super::parse_content_range("BYTES 16-31/*"),
            Some((16, 31, None))
        );
        assert_eq!(super::parse_content_range("bytes 16-10/64"), None);
        assert_eq!(super::parse_content_range("bytes 0-64/64"), None);
        assert_eq!(super::parse_content_range("items 0-15/64"), None);
        assert_eq!(super::parse_content_range("bytes */64"), None);
        assert_eq!(super::parse_unsatisfied_content_range("bytes */64"), Some(64));
        assert_eq!(super::parse_unsatisfied_content_range("BYTES */0"), Some(0));
        assert_eq!(super::parse_unsatisfied_content_range("bytes 0-15/64"), None);
    }
}
