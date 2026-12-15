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

/// A cloneable, thread-safe Drive API client carrying a shared Tokio runtime and HTTP pool.
///
/// Cloning `DriveClient` is cheap (`Arc` clones) and allows FUSE worker threads to run network
/// I/O without holding the global filesystem metadata lock.
#[derive(Clone)]
pub(crate) struct DriveClient {
    #[cfg(not(test))]
    hub: DriveHub,
    #[cfg(test)]
    hub: Option<DriveHub>,
    runtime: Arc<Runtime>,
    network_timeout: Duration,
    #[cfg(test)]
    range_base_url: Option<String>,
}

/// Result of checking the local caches before issuing any network I/O for a FUSE `read`.
pub(crate) enum ReadCacheLookup {
    /// The entire requested window was satisfied from local caches (plus pending writes).
    Hit(Vec<u8>),
    /// A Google Docs export or unsized file needs a whole-file fetch.
    NeedFullExport { generation: u64 },
    /// A regular binary file needs one or more fixed-size byte chunks fetched via HTTP Range.
    NeedChunks {
        generation: u64,
        /// `(chunk_index, range_start_inclusive, range_end_inclusive)` for each missing chunk.
        missing_chunks: Vec<(u64, u64, u64)>,
    },
}

/// Provides a simple high-level interface for interacting with the Google Drive API.
pub struct DriveFacade {
    /// The `drive3::DriveHub` used for interacting with the API.
    #[cfg(not(test))]
    pub hub: DriveHub,

    /// The optional Drive client used by offline unit tests.
    #[cfg(test)]
    pub hub: Option<DriveHub>,

    /// Shared async runtime and Drive client used for lock-free network I/O.
    client: DriveClient,

    /// Size in bytes of each HTTP Range chunk fetched for regular binary files.
    read_chunk_size: usize,

    /// Maximum total bytes kept in the chunk cache (also caps post-flush full caching).
    read_cache_max_bytes: usize,

    /// A buffer used for temporarily caching read blocks. Storing this inside the struct makes it possible to return a reference to the data without the danger of the data outliving the struct.
    buff: Vec<u8>,

    /// Maps Drive IDs to a list of pending write operations that must be applied on them.
    pending_writes: HashMap<DriveId, Vec<PendingOperation>>,

    /// Whole-file LRU cache used for Google Docs exports, unexportable placeholders, and small
    /// files cached during tests or flush.
    cache: LruCache<DriveId, Vec<u8>>,

    /// Fixed-size chunk LRU cache keyed by `(drive_id, chunk_index)` for HTTP Range reads.
    chunk_cache: LruCache<(DriveId, u64), Arc<Vec<u8>>>,

    /// Tracks which chunk indices are currently cached per file so invalidation is fast.
    cached_chunk_indices: HashMap<DriveId, HashSet<u64>>,

    /// Monotonic version per Drive ID, incremented whenever cached content is invalidated
    /// (on flush, remote change, or delete). Prevents stale in-flight downloads from polluting
    /// the cache after a newer write or remote change.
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
pub(crate) enum PendingOperation {
    Write { offset: usize, data: Vec<u8> },
    Truncate { size: usize },
}

pub(crate) struct FlushFailure {
    pub(crate) error: Error,
    pub(crate) outcome_indeterminate: bool,
}

pub(crate) enum UpdateFileError {
    BeforeUpload(Error),
    Drive(Box<drive3::Error>),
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
        "{},{}",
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
            Some(Err(e)) => return Err(err_msg(format!("Error reading Drive response body: {}", e))),
            None => break,
        }
    }
    Ok(out)
}

impl DriveClient {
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

    fn range_base_url(&self) -> &str {
        #[cfg(test)]
        if let Some(ref base) = self.range_base_url {
            return base.as_str();
        }
        DEFAULT_DRIVE_API_BASE
    }

    fn block_on_with_timeout<F, T>(&self, label: &str, fut: F) -> Result<T, Error>
    where
        F: Future<Output = T>,
    {
        let timeout = self.network_timeout;
        self.runtime
            .block_on(tokio::time::timeout(timeout, fut))
            .map_err(|_| err_msg(format!("{} timed out after {:?}", label, timeout)))
    }

    /// Downloads an inclusive byte range `[start, end_inclusive]` of a regular Drive file via
    /// an HTTP `Range` request, avoiding downloading the entire file.
    pub(crate) fn download_range(
        &self,
        drive_id: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Vec<u8>, Error> {
        if end_inclusive < start {
            return Ok(Vec::new());
        }

        let hub = self.hub()?;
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
            .map_err(|_| err_msg(format!("OAuth token fetch timed out after {:?}", timeout)))?
            .map_err(|e| err_msg(format!("Could not obtain OAuth token: {}", e)))?;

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
            let req = req_builder
                .body(empty_body)
                .map_err(|e| err_msg(format!("Could not build range request: {}", e)))?;

            let response = tokio::time::timeout(timeout, hub.client.request(req))
                .await
                .map_err(|_| {
                    err_msg(format!(
                        "Drive range request ({}) timed out after {:?}",
                        range_header, timeout
                    ))
                })?
                .map_err(|e| err_msg(format!("Drive range request failed: {}", e)))?;

            let status = response.status();
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                return Ok(Vec::new());
            }

            let body = collect_body_with_idle_timeout(response.into_body(), timeout).await?;

            if status == StatusCode::PARTIAL_CONTENT {
                Ok(body)
            } else if status == StatusCode::OK {
                // If the server returned the full entity instead of 206, slice the requested range.
                let start_idx = usize::try_from(start).unwrap_or(usize::MAX);
                let end_excl = usize::try_from(end_inclusive.saturating_add(1)).unwrap_or(usize::MAX);
                let clamped_start = cmp::min(start_idx, body.len());
                let clamped_end = cmp::min(end_excl, body.len());
                Ok(body[clamped_start..clamped_end].to_vec())
            } else {
                let preview = String::from_utf8_lossy(&body[..body.len().min(256)]);
                Err(err_msg(format!(
                    "Drive range request ({}) failed with HTTP {}: {}",
                    range_header, status, preview
                )))
            }
        })
    }

    /// Will still detect a file even if it is in Trash.
    pub(crate) fn contains(&self, id: DriveIdRef) -> Result<bool, Error> {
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

    pub(crate) fn get_file_metadata(&self, id: DriveIdRef) -> Result<drive3::api::File, Error> {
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

    /// Retrieves the full content of a Drive file (or exports a Google Docs Editors file).
    pub(crate) fn get_file_content(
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

    pub(crate) fn get_start_page_token(&self) -> Result<String, Error> {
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

    pub(crate) fn get_all_changes_with_token(
        &self,
        initial_token: Option<String>,
    ) -> Result<(Vec<drive3::api::Change>, String), Error> {
        let mut all_changes = Vec::new();
        let mut token = match initial_token {
            Some(t) => t,
            None => self.get_start_page_token()?,
        };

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

    pub(crate) fn create(&self, drive_file: &drive3::api::File) -> Result<drive3::api::File, Error> {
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
        Ok(file)
    }

    pub(crate) fn delete_permanently(&self, id: DriveIdRef) -> Result<bool, Error> {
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

    pub(crate) fn move_to(
        &self,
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

    pub(crate) fn move_to_trash(&self, id: DriveIdRef) -> Result<(), Error> {
        let f = drive3::api::File {
            trashed: Some(true),
            ..Default::default()
        };

        self.block_on_with_timeout(
            "Drive files.update(move_to_trash)",
            self.hub()?
                .files()
                .update(f, id)
                .add_scope(drive3::api::Scope::Full)
                .doit_without_upload(),
        )?
        .map(|_| ())
        .map_err(|e| err_msg(format!("DriveFacade::move_to_trash() {}", e)))
    }

    pub(crate) fn move_to_trash_with_name(&self, id: DriveIdRef, new_name: &str) -> Result<(), Error> {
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

    pub(crate) fn update_file_content(
        &self,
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

        let request = self
            .hub()
            .map_err(UpdateFileError::BeforeUpload)?
            .files()
            .update(file, &id)
            .param("fields", &format!("id,{}", ContentMetadata::DRIVE_FIELDS))
            .add_scope(drive3::api::Scope::Full);
        let result = if data.is_empty() {
            self.runtime
                .block_on(request.upload(DummyFile::new(data), mime_guess.parse().unwrap()))
        } else {
            self.runtime.block_on(
                request.upload_resumable(DummyFile::new(data), mime_guess.parse().unwrap()),
            )
        };
        result.map_err(|error| UpdateFileError::Drive(Box::new(error)))
    }

    pub(crate) fn size_and_capacity(&self) -> Result<(u64, Option<u64>), Error> {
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

    /// Executes the network portion of flushing `operations` for `drive_id` without requiring
    /// exclusive access to `FileManager` or `DriveFacade`.
    pub(crate) fn upload_flushed_content(
        &self,
        id: DriveIdRef,
        operations: &[PendingOperation],
        skip_base_download: bool,
    ) -> Result<(Vec<u8>, drive3::api::File), FlushFailure> {
        if let Ok(false) = self.contains(id) {
            return Err(FlushFailure {
                error: err_msg(format!("flush({}): file doesn't exist on drive!", id)),
                outcome_indeterminate: false,
            });
        }

        let mut file_data = if skip_base_download {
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

        DriveFacade::apply_pending_operations(operations, &mut file_data).map_err(|error| {
            FlushFailure {
                error,
                outcome_indeterminate: false,
            }
        })?;

        let (_, uploaded) = self
            .update_file_content(DriveId::from(id), &file_data)
            .map_err(|error| match error {
                UpdateFileError::BeforeUpload(error) => FlushFailure {
                    error,
                    outcome_indeterminate: false,
                },
                UpdateFileError::Drive(error) => FlushFailure {
                    outcome_indeterminate: DriveFacade::upload_outcome_is_indeterminate(&error),
                    error: err_msg(format!("{:#?}", error)),
                },
            })?;

        Ok((file_data, uploaded))
    }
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
        let hub = DriveFacade::create_drive(config, &runtime).unwrap();

        let client = DriveClient {
            #[cfg(not(test))]
            hub: hub.clone(),
            #[cfg(test)]
            hub: Some(hub.clone()),
            runtime,
            network_timeout: config.network_timeout(),
            #[cfg(test)]
            range_base_url: None,
        };

        DriveFacade {
            #[cfg(not(test))]
            hub,
            #[cfg(test)]
            hub: Some(hub),
            client,
            read_chunk_size,
            read_cache_max_bytes,
            buff: Vec::new(),
            pending_writes: HashMap::new(),
            cache: LruCache::<String, Vec<u8>>::with_expiry_duration_and_capacity(ttl, max_count),
            chunk_cache: LruCache::<(DriveId, u64), Arc<Vec<u8>>>::with_expiry_duration_and_capacity(
                ttl,
                max_chunks,
            ),
            cached_chunk_indices: HashMap::new(),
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
        let runtime = build_shared_runtime();
        Self {
            hub: None,
            client: DriveClient {
                hub: None,
                runtime,
                network_timeout: Duration::from_secs(5),
                range_base_url: None,
            },
            read_chunk_size,
            read_cache_max_bytes,
            buff: Vec::new(),
            pending_writes: HashMap::new(),
            cache: LruCache::with_capacity(10),
            chunk_cache: LruCache::with_capacity(max_chunks),
            cached_chunk_indices: HashMap::new(),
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
            .with_native_roots()
            .unwrap()
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        let client_http =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(connector);
        let hub = google_drive3::DriveHub::new(client_http, drive3::common::NoToken);
        let max_chunks = (read_cache_max_bytes / read_chunk_size.max(1)).max(1);

        let client = DriveClient {
            hub: Some(hub.clone()),
            runtime,
            network_timeout,
            range_base_url: Some(base_url),
        };
        Self {
            hub: Some(hub),
            client,
            read_chunk_size,
            read_cache_max_bytes,
            buff: Vec::new(),
            pending_writes: HashMap::new(),
            cache: LruCache::with_capacity(10),
            chunk_cache: LruCache::with_capacity(max_chunks),
            cached_chunk_indices: HashMap::new(),
            file_generations: HashMap::new(),
            uploaded_content: HashMap::new(),
            changes_token: None,
            root_id: None,
        }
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

    /// Returns a cheap cloneable handle to the underlying HTTP/Drive client.
    pub(crate) fn client(&self) -> DriveClient {
        self.client.clone()
    }

    /// Returns whether a Drive MIME type requires export (or placeholder) rather than raw byte
    /// range downloads.
    pub(crate) fn is_special_drive_mime(mime_type: Option<&str>) -> bool {
        mime_type.is_some_and(|mime| {
            MIME_TYPES.contains_key(mime) || UNEXPORTABLE_MIME_TYPES.contains(mime)
        })
    }

    /// Returns the current cache generation for `drive_id`.
    pub(crate) fn file_generation(&self, drive_id: DriveIdRef) -> u64 {
        self.file_generations.get(drive_id).copied().unwrap_or(0)
    }

    /// Invalidates all cached whole-file and chunk entries for `drive_id` and bumps its generation.
    pub(crate) fn invalidate_file_cache(&mut self, drive_id: DriveIdRef) {
        self.cache.remove(drive_id);
        if let Some(indices) = self.cached_chunk_indices.remove(drive_id) {
            for idx in indices {
                self.chunk_cache.remove(&(drive_id.to_string(), idx));
            }
        }
        let generation = self
            .file_generations
            .entry(drive_id.to_string())
            .or_insert(0);
        *generation = generation.wrapping_add(1);
    }

    /// Checks whether the requested read window can be served immediately from cache, or
    /// returns the exact missing chunks / full export required.
    pub(crate) fn lookup_read_cache(
        &mut self,
        drive_id: DriveIdRef,
        mime_type: Option<&str>,
        remote_size: Option<u64>,
        offset: usize,
        size: usize,
    ) -> ReadCacheLookup {
        let operations = self
            .pending_writes
            .get(drive_id)
            .map_or(&[][..], Vec::as_slice);

        // 1. If the whole file is already cached (Google Docs export, small cached file, or test),
        //    serve directly without copying the cached buffer.
        if let Some(base) = self.cache.get(drive_id) {
            return ReadCacheLookup::Hit(Self::read_window(base, operations, offset, size));
        }

        let generation = self.file_generation(drive_id);

        // 2. Google Docs / unexportable files / files without a known binary size must be fetched
        //    as a whole via export or media GET.
        if Self::is_special_drive_mime(mime_type) {
            return ReadCacheLookup::NeedFullExport { generation };
        }
        let Some(remote_size_u64) = remote_size else {
            return ReadCacheLookup::NeedFullExport { generation };
        };
        let Ok(base_total_len) = usize::try_from(remote_size_u64) else {
            return ReadCacheLookup::NeedFullExport { generation };
        };

        let (start, _end, base_end) =
            Self::window_bounds(base_total_len, operations, offset, size);

        // 3. Nothing from the remote base file is needed (EOF, 0-byte file, or truncated away).
        if start >= base_end {
            return ReadCacheLookup::Hit(Self::read_window_from_slice(
                start,
                &[],
                base_total_len,
                operations,
                offset,
                size,
            ));
        }

        // 4. Determine which fixed-size chunks cover `[start, base_end)`.
        let chunk_size = self.read_chunk_size as u64;
        let first_chunk = (start as u64) / chunk_size;
        let last_chunk = ((base_end - 1) as u64) / chunk_size;

        let mut missing_chunks = Vec::new();
        for chunk_idx in first_chunk..=last_chunk {
            if self
                .chunk_cache
                .peek(&(drive_id.to_string(), chunk_idx))
                .is_none()
            {
                let chunk_start = chunk_idx * chunk_size;
                let chunk_end_incl = cmp::min(
                    chunk_start + chunk_size - 1,
                    remote_size_u64 - 1,
                );
                missing_chunks.push((chunk_idx, chunk_start, chunk_end_incl));
            }
        }

        if !missing_chunks.is_empty() {
            return ReadCacheLookup::NeedChunks {
                generation,
                missing_chunks,
            };
        }

        // 5. All needed chunks are cached: assemble `[start..base_end)` and overlay pending ops.
        let mut base_slice = Vec::with_capacity(base_end - start);
        for chunk_idx in first_chunk..=last_chunk {
            let chunk_start = (chunk_idx * chunk_size) as usize;
            let Some(chunk) = self.chunk_cache.get(&(drive_id.to_string(), chunk_idx)) else {
                // Entry expired between peek and get; ask caller to refetch.
                let cs = chunk_idx * chunk_size;
                let ce = cmp::min(cs + chunk_size - 1, remote_size_u64 - 1);
                return ReadCacheLookup::NeedChunks {
                    generation,
                    missing_chunks: vec![(chunk_idx, cs, ce)],
                };
            };
            let copy_from = start.saturating_sub(chunk_start);
            let copy_to = cmp::min(base_end - chunk_start, chunk.len());
            if copy_from < copy_to {
                base_slice.extend_from_slice(&chunk[copy_from..copy_to]);
            }
        }

        ReadCacheLookup::Hit(Self::read_window_from_slice(
            start,
            &base_slice,
            base_total_len,
            operations,
            offset,
            size,
        ))
    }

    /// Inserts a downloaded chunk into the chunk cache if the file's generation has not changed.
    pub(crate) fn insert_chunk_if_current(
        &mut self,
        drive_id: DriveIdRef,
        chunk_idx: u64,
        generation: u64,
        data: Vec<u8>,
    ) {
        if self.file_generation(drive_id) != generation {
            return;
        }
        let key = (drive_id.to_string(), chunk_idx);
        self.chunk_cache.insert(key, Arc::new(data));
        self.cached_chunk_indices
            .entry(drive_id.to_string())
            .or_default()
            .insert(chunk_idx);
    }

    /// Inserts a full file (e.g. Google Docs export) into the whole-file cache if current.
    pub(crate) fn insert_full_if_current(
        &mut self,
        drive_id: DriveIdRef,
        generation: u64,
        data: Vec<u8>,
    ) {
        if self.file_generation(drive_id) != generation {
            return;
        }
        self.cache.insert(drive_id.to_string(), data);
    }

    /// Returns whether `drive_id` currently has staged writes or truncates.
    pub(crate) fn has_pending_writes(&self, drive_id: DriveIdRef) -> bool {
        self.pending_writes
            .get(drive_id)
            .is_some_and(|ops| !ops.is_empty())
    }

    /// Returns a cloned snapshot of all pending operations for `drive_id`, if any.
    pub(crate) fn snapshot_pending_operations(
        &self,
        drive_id: DriveIdRef,
    ) -> Option<Vec<PendingOperation>> {
        self.pending_writes
            .get(drive_id)
            .filter(|ops| !ops.is_empty())
            .cloned()
    }

    /// Returns `true` when the pending operations completely replace the file from scratch
    /// (so flushing does not need to download the previous remote content first).
    pub(crate) fn pending_ops_replace_entire_file(
        operations: &[PendingOperation],
        known_remote_size: Option<u64>,
    ) -> bool {
        if known_remote_size == Some(0) {
            return true;
        }
        matches!(operations.first(), Some(PendingOperation::Truncate { size: 0 }))
    }

    /// Commits the result of an out-of-lock flush back into local state.
    pub(crate) fn commit_flushed_operations(
        &mut self,
        id: DriveIdRef,
        flushed_count: usize,
        uploaded_data: Vec<u8>,
        uploaded: &drive3::api::File,
    ) {
        if let Some(ops) = self.pending_writes.get_mut(id) {
            let drain_len = cmp::min(flushed_count, ops.len());
            ops.drain(..drain_len);
            if ops.is_empty() {
                self.pending_writes.remove(id);
            }
        }
        self.invalidate_file_cache(id);
        // Only cache the uploaded content in RAM if it fits within our memory budget;
        // avoids pinning multi-GB uploads in memory.
        if uploaded_data.len() <= self.read_cache_max_bytes {
            self.cache.insert(id.to_string(), uploaded_data);
        }
        self.uploaded_content
            .insert(id.to_string(), ContentMetadata::of(uploaded));
    }

    /// Rolls back a single staged operation at `operation_index` after a non-indeterminate
    /// synchronous write/truncate failure.
    pub(crate) fn rollback_pending_operation(&mut self, id: DriveIdRef, operation_index: usize) {
        self.remove_pending_operation(id, operation_index);
    }

    /// Returns the number of pending operations currently queued for `id`.
    pub(crate) fn pending_operation_count(&self, id: DriveIdRef) -> usize {
        self.pending_writes.get(id).map_or(0, Vec::len)
    }

    /// Returns the current changes page token (if initialized).
    pub(crate) fn peek_changes_token(&self) -> Option<String> {
        self.changes_token.clone()
    }

    /// Records uploaded content metadata after `create`.
    pub(crate) fn record_created_content(&mut self, id: DriveId, file: &drive3::api::File) {
        self.uploaded_content.insert(id, ContentMetadata::of(file));
    }

    /// Creates a Drive authenticator.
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

        let auth = runtime.block_on(
            oauth2::InstalledFlowAuthenticator::builder(
                secret,
                // Always use HTTPPortRedirect - the OOB/Interactive flow is deprecated by Google
                oauth2::InstalledFlowReturnMethod::HTTPPortRedirect(config.auth_port()),
            )
            .persist_tokens_to_disk(config.token_file())
            .build(),
        )?;
        Ok(auth)
    }

    /// Creates a drive hub with connect timeout and TCP keepalive enabled so stalled mobile
    /// connections fail instead of hanging indefinitely.
    fn create_drive(config: &Config, runtime: &Runtime) -> Result<DriveHub, Error> {
        let auth = Self::create_drive_auth(config, runtime)?;

        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(config.network_timeout()));
        http.set_keepalive(Some(Duration::from_secs(30)));
        http.set_keepalive_interval(Some(Duration::from_secs(10)));
        http.set_keepalive_retries(Some(3));

        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()?
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(http);

        Ok(google_drive3::DriveHub::new(
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(connector),
            auth,
        ))
    }

    #[allow(dead_code)]
    fn get_file_size(&self, drive_id: DriveIdRef, mime_type: Option<String>) -> u64 {
        self.client
            .get_file_content(drive_id, mime_type)
            .unwrap()
            .len() as u64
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

    #[cfg(test)]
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
                .client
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

    /// Returns the current token for the `changes.list` API endpoint, or the start page token if
    /// absent.
    fn changes_token(&mut self) -> Result<&String, Error> {
        if self.changes_token.is_none() {
            self.changes_token = Some(self.client.get_start_page_token()?);
        }

        Ok(self.changes_token.as_ref().unwrap())
    }

    /// Returns a list of all changes reported by Drive which are more recent than the changes
    /// token indicates.
    pub fn get_all_changes(&mut self) -> Result<(Vec<drive3::api::Change>, String), Error> {
        let token = self.changes_token()?.clone();
        self.client.get_all_changes_with_token(Some(token))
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
                .client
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

    /// Reads a byte window `[offset, offset + size)` of a Drive file, using HTTP Range chunks
    /// whenever `remote_size` is known and the file is a regular binary file.
    pub fn read_with_size(
        &mut self,
        drive_id: DriveIdRef,
        mime_type: Option<String>,
        remote_size: Option<u64>,
        offset: usize,
        size: usize,
    ) -> Option<&[u8]> {
        match self.lookup_read_cache(drive_id, mime_type.as_deref(), remote_size, offset, size) {
            ReadCacheLookup::Hit(window) => {
                self.buff = window;
                Some(&self.buff)
            }
            ReadCacheLookup::NeedFullExport { generation } => {
                match self.client.get_file_content(drive_id, mime_type) {
                    Ok(data) => {
                        self.insert_full_if_current(drive_id, generation, data);
                        let base = self.cache.peek(drive_id)?;
                        let operations = self
                            .pending_writes
                            .get(drive_id)
                            .map_or(&[][..], Vec::as_slice);
                        self.buff = Self::read_window(base, operations, offset, size);
                        Some(&self.buff)
                    }
                    Err(e) => {
                        error!("Got error: {:?}", e);
                        None
                    }
                }
            }
            ReadCacheLookup::NeedChunks {
                generation,
                missing_chunks,
                ..
            } => {
                for (chunk_idx, range_start, range_end_incl) in missing_chunks {
                    match self
                        .client
                        .download_range(drive_id, range_start, range_end_incl)
                    {
                        Ok(chunk_data) => {
                            self.insert_chunk_if_current(
                                drive_id,
                                chunk_idx,
                                generation,
                                chunk_data,
                            );
                        }
                        Err(e) => {
                            error!("Got range download error: {:?}", e);
                            return None;
                        }
                    }
                }
                match self.lookup_read_cache(
                    drive_id,
                    mime_type.as_deref(),
                    remote_size,
                    offset,
                    size,
                ) {
                    ReadCacheLookup::Hit(window) => {
                        self.buff = window;
                        Some(&self.buff)
                    }
                    _ => None,
                }
            }
        }
    }

    /// Computes `(start, end, base_end)` for a read of `[offset, offset + size)` on a file whose
    /// remote base length is `base_total_len` with pending `operations`.
    ///
    /// `base_end` is the upper bound of bytes from the remote base file that can remain visible
    /// after applying `operations` (accounting for any `Truncate` that discards tail bytes).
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

    /// Like `read_window`, except `base_slice` only needs to cover `[base_offset, base_end)` of
    /// a remote file of length `base_total_len`. This lets chunked HTTP Range reads overlay
    /// pending writes/truncates without ever downloading the entire file.
    pub(crate) fn read_window_from_slice(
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
        let file = self.client.create(drive_file)?;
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
        offset
            .checked_add(data.len())
            .ok_or_else(|| err_msg("Write offset overflow"))?;
        let operation_index = self.pending_writes.get(&id).map_or(0, Vec::len);
        self.write(id.clone(), offset, data)?;
        match self.flush_inner(&id, None) {
            Ok(()) => Ok(()),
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
        let operation_index = self.pending_writes.get(&id).map_or(0, Vec::len);
        self.truncate(id.clone(), size);
        match self.flush_inner(&id, None) {
            Ok(()) => Ok(()),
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
        self.client.delete_permanently(id)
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
        self.client.move_to(id, parent, new_name)
    }

    /// Marks a Google Drive file as trashed.
    pub fn move_to_trash(&mut self, id: DriveId) -> Result<(), Error> {
        self.client.move_to_trash(&id)
    }

    /// Renames a file and marks it as trashed in one Drive update.
    pub fn move_to_trash_with_name(&mut self, id: DriveIdRef, new_name: &str) -> Result<(), Error> {
        self.client.move_to_trash_with_name(id, new_name)
    }

    /// Applies pending write operations. Similar to flushing a stream.
    pub fn flush(&mut self, id: DriveIdRef) -> Result<(), Error> {
        self.flush_inner(id, None).map_err(|failure| failure.error)
    }

    fn flush_inner(
        &mut self,
        id: DriveIdRef,
        known_remote_size: Option<u64>,
    ) -> Result<(), FlushFailure> {
        let Some(operations) = self.snapshot_pending_operations(id) else {
            debug!("flush({}): no pending writes", id);
            return Ok(());
        };
        let flushed_count = operations.len();
        let skip_base_download =
            Self::pending_ops_replace_entire_file(&operations, known_remote_size);
        let (file_data, uploaded) =
            self.client
                .upload_flushed_content(id, &operations, skip_base_download)?;
        self.commit_flushed_operations(id, flushed_count, file_data, &uploaded);
        Ok(())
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
        let ids: Vec<DriveId> = self.pending_writes.keys().cloned().collect();
        let mut failures = Vec::new();
        for id in ids {
            if let Err(error) = self.flush(&id) {
                failures.push(format!("{}: {}", id, error));
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(err_msg(format!(
                "Could not flush all pending writes: {}",
                failures.join("; ")
            )))
        }
    }

    /// Discards cached and staged content after a file has been permanently deleted.
    pub fn discard_file_state(&mut self, id: DriveIdRef) {
        self.pending_writes.remove(id);
        self.invalidate_file_cache(id);
        self.uploaded_content.remove(id);
    }

    /// Returns the size and capacity of the Drive account. In some cases, the limit can be absent.
    pub fn size_and_capacity(&mut self) -> Result<(u64, Option<u64>), Error> {
        self.client.size_and_capacity()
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
    use super::{ContentMetadata, DriveFacade, PendingOperation, ReadCacheLookup, is_not_found};
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::thread;
    use std::time::Duration;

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

    #[test]
    fn chunked_range_reads_fetch_only_requested_chunks_and_cache_them() {
        // Simulates a large file (e.g. reading the zip central directory at the end) and verifies
        // that only the touched chunk(s) are downloaded over HTTP Range rather than the whole file.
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
            // Serve 3 range requests then stop.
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
                let range_spec = range_line
                    .split("bytes=")
                    .nth(1)
                    .unwrap()
                    .trim();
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

        // 16-byte chunks over a 64-byte file (4 chunks total).
        let mut facade = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            64,
            Duration::from_secs(5),
        );

        // Read the last 8 bytes (like `unzip -l` reading the EOCD record): only chunk 3 (16 bytes)
        // should be fetched, not all 64 bytes!
        let tail = facade
            .read_with_size("big-zip", Some("application/zip".to_string()), Some(64), 56, 8)
            .unwrap()
            .to_vec();
        assert_eq!(tail, &full_content[56..64]);
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert_eq!(bytes_served.load(Ordering::SeqCst), 16);

        // Reading another slice inside chunk 3 hits the chunk cache (still only 1 HTTP request).
        let tail2 = facade
            .read_with_size("big-zip", Some("application/zip".to_string()), Some(64), 48, 8)
            .unwrap()
            .to_vec();
        assert_eq!(tail2, &full_content[48..56]);
        assert_eq!(request_count.load(Ordering::SeqCst), 1);

        // Reading across chunk boundary [12..24) fetches chunks 0 and 1 (2 more requests).
        let cross = facade
            .read_with_size("big-zip", Some("application/zip".to_string()), Some(64), 12, 12)
            .unwrap()
            .to_vec();
        assert_eq!(cross, &full_content[12..24]);
        assert_eq!(request_count.load(Ordering::SeqCst), 3);
        assert_eq!(bytes_served.load(Ordering::SeqCst), 48); // Chunk 2 was NEVER downloaded!

        // Pending write overlays seamlessly on top of cached chunks without refetching.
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
    fn stale_generation_chunk_is_not_inserted_into_cache() {
        let mut facade = DriveFacade::new_for_testing_with_chunk_size(16, 64);
        let gen0 = facade.file_generation("file");
        facade.invalidate_file_cache("file");
        facade.insert_chunk_if_current("file", 0, gen0, b"stale-data".to_vec());

        assert!(matches!(
            facade.lookup_read_cache("file", None, Some(16), 0, 10),
            ReadCacheLookup::NeedChunks { .. }
        ));
    }

    #[test]
    fn empty_or_eof_reads_hit_cache_without_network() {
        let mut facade = DriveFacade::new_for_testing_with_chunk_size(16, 64);
        assert!(matches!(
            facade.lookup_read_cache("empty", None, Some(0), 0, 10),
            ReadCacheLookup::Hit(ref v) if v.is_empty()
        ));
        assert!(matches!(
            facade.lookup_read_cache("file", None, Some(100), 100, 10),
            ReadCacheLookup::Hit(ref v) if v.is_empty()
        ));
    }

    #[test]
    fn stalled_range_download_times_out_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                // Intentionally hold socket open without replying.
                thread::sleep(Duration::from_secs(3));
            }
        });

        let facade = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            64,
            Duration::from_millis(150),
        );
        let result = facade.client().download_range("stalled", 0, 15);
        assert!(result.is_err());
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
        let result = facade
            .client
            .runtime
            .block_on(super::collect_body_with_idle_timeout(
                StalledBody,
                Duration::from_millis(50),
            ));
        assert!(result.is_err());
    }
}
