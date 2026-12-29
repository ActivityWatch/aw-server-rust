use std::fs::File;
use std::io::{self, copy, pipe, Cursor, PipeReader, PipeWriter, Seek};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::thread;

use aw_models::Event;
use chrono::{DateTime, Duration, Utc};
use rocket::data::{self, Data, FromData};
use rocket::http::ContentType;
use rocket::http::Header;
use rocket::http::Status;
use rocket::request::Request;
use rocket::response::{self, Responder, Response};
use rocket::serde::json::Json;
use rocket::tokio::io::{AsyncRead, ReadBuf};
use serde::Deserialize;
use serde::Serialize;

#[derive(Serialize, Debug)]
pub struct HttpErrorJson {
    #[serde(skip_serializing)]
    status: Status,
    message: String,
}

impl HttpErrorJson {
    pub fn new(status: Status, err: String) -> HttpErrorJson {
        HttpErrorJson {
            status,
            message: err,
        }
    }
}

impl<'r> Responder<'r, 'static> for HttpErrorJson {
    fn respond_to(self, _: &Request) -> response::Result<'static> {
        let body = serde_json::to_string(&self).map_err(|err| {
            error!("Failed to serialize error response: {err}");
            Status::InternalServerError
        })?;
        Response::build()
            .status(self.status)
            .sized_body(body.len(), Cursor::new(body))
            .header(ContentType::new("application", "json"))
            .ok()
    }
}

/// Rejects events with a negative duration; they cannot represent a valid time
/// span and silently corrupt totals in the Activity view (#602, #239).
pub fn reject_negative_durations<'a>(
    bucket_id: &str,
    events: impl IntoIterator<Item = &'a Event>,
) -> Result<(), HttpErrorJson> {
    for event in events {
        if event.duration < Duration::zero() {
            // Debug-format the client-supplied ID so it cannot inject newlines
            // into the log.
            let err_msg = format!(
                "Invalid event at {} in bucket {bucket_id:?}: duration must be non-negative, got {}s",
                event.timestamp.to_rfc3339(),
                event.duration.num_seconds() as f64
                    + event.duration.subsec_nanos() as f64 / 1_000_000_000.0
            );
            warn!("{}", err_msg);
            return Err(HttpErrorJson::new(Status::BadRequest, err_msg));
        }
    }
    Ok(())
}

/// Reason a JSON request body was rejected, stashed in the request-local cache
/// so the `/api` error catchers can report it (Rocket only logs it).
#[derive(Default)]
struct BodyError(std::sync::Mutex<Option<String>>);

/// Drop-in replacement for `Json<T>` as a data guard: identical parsing, but the
/// serde error is kept so [`api_error_json`] can return it to the client.
pub struct ApiJson<T>(pub T);

impl<T> ApiJson<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> std::ops::Deref for ApiJson<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

#[rocket::async_trait]
impl<'r, T: Deserialize<'r>> FromData<'r> for ApiJson<T> {
    type Error = String;

    async fn from_data(req: &'r Request<'_>, data: Data<'r>) -> data::Outcome<'r, Self> {
        match <Json<T> as FromData>::from_data(req, data).await {
            data::Outcome::Success(json) => data::Outcome::Success(ApiJson(json.into_inner())),
            data::Outcome::Error((status, err)) => {
                let msg = err.to_string();
                *req.local_cache(BodyError::default).0.lock().unwrap() = Some(msg.clone());
                data::Outcome::Error((status, msg))
            }
            data::Outcome::Forward(data) => data::Outcome::Forward(data),
        }
    }
}

/// Build the JSON error body shared by the `/api` catchers.
pub fn api_error_json(status: Status, req: &Request) -> HttpErrorJson {
    let reason = req.local_cache(BodyError::default).0.lock().unwrap().take();
    let message = match reason {
        Some(detail) => format!("{}: {}", status.reason_lossy(), detail),
        None => status.reason_lossy().to_string(),
    };
    HttpErrorJson::new(status, message)
}

pub struct BucketsExportRocket {
    datastore: aw_datastore::Datastore,
    bucket_id: Option<String>,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    filename: String,
}

/// Make a client-supplied bucket id safe to interpolate into a response header.
///
/// Bucket ids are not restricted at creation, and Rocket percent-decodes path
/// segments, so an id containing CR/LF would otherwise split the
/// `Content-Disposition` header (response splitting / header injection).
fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            c if c.is_control() => '_',
            '"' | '\\' | ';' => '_',
            c => c,
        })
        .collect()
}

/// Build a `Content-Disposition` value for an attachment download.
///
/// The filename is quoted: bucket ids may legally contain spaces, and an
/// unquoted `filename=my bucket.csv` is a malformed parameter that clients may
/// drop. [`sanitize_header_value`] has already removed the characters that could
/// break out of the quoted string.
fn content_disposition(filename: &str) -> String {
    format!(
        "attachment; filename=\"{}\"",
        sanitize_header_value(filename)
    )
}

fn export_filename(
    datastore: &aw_datastore::Datastore,
    bucket_id: Option<&str>,
) -> Result<String, HttpErrorJson> {
    let name = match bucket_id {
        Some(id) => {
            datastore.get_bucket(id)?;
            Some(id.to_owned())
        }
        None => {
            let buckets = datastore.get_buckets()?;
            (buckets.len() == 1).then(|| buckets.into_keys().next().unwrap())
        }
    };
    Ok(match name {
        Some(id) => content_disposition(&format!("aw-bucket-export_{id}.json")),
        None => content_disposition("aw-buckets-export.json"),
    })
}

#[cfg(not(any(unix, windows)))]
compile_error!("export streaming requires unix or windows anonymous pipes");

fn pipe_reader_to_file(reader: PipeReader) -> File {
    #[cfg(unix)]
    {
        File::from(std::os::fd::OwnedFd::from(reader))
    }
    #[cfg(windows)]
    {
        File::from(std::os::windows::io::OwnedHandle::from(reader))
    }
}

fn pipe_writer_to_file(writer: PipeWriter) -> File {
    #[cfg(unix)]
    {
        File::from(std::os::fd::OwnedFd::from(writer))
    }
    #[cfg(windows)]
    {
        File::from(std::os::windows::io::OwnedHandle::from(writer))
    }
}

/// The body of an export, sent after the headers.
///
/// Another thread stages the export in a private tempfile, then copies it to the
/// client. The datastore worker stays disk-paced; a slow or dropped download
/// must not stall heartbeats (see `ServerState`).
///
/// The status is already sent when an export fails, so the body ends with an
/// error instead: Rocket then breaks off the connection, and the client sees a
/// failed download, not a complete one that is empty or cut short.
struct ExportBody {
    pipe: rocket::tokio::fs::File,
    complete: Arc<AtomicBool>,
}

impl ExportBody {
    fn spawn(stage: impl FnOnce() -> Result<File, String> + Send + 'static) -> io::Result<Self> {
        let (reader, writer) = pipe()?;
        let mut writer = pipe_writer_to_file(writer);
        let complete = Arc::new(AtomicBool::new(false));
        let body = ExportBody {
            pipe: rocket::tokio::fs::File::from_std(pipe_reader_to_file(reader)),
            complete: complete.clone(),
        };
        thread::spawn(move || {
            let sent = stage().and_then(|mut staging| {
                staging
                    .rewind()
                    .and_then(|()| copy(&mut staging, &mut writer))
                    .map_err(|err| format!("could not send it: {err}"))
            });
            match sent {
                Ok(_) => complete.store(true, Ordering::Release),
                Err(err) => error!("Export failed: {err}"),
            }
            // The reader looks at `complete` when the pipe ends, so end it last.
            drop(writer);
        });
        Ok(body)
    }
}

impl AsyncRead for ExportBody {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.remaining();
        let read = Pin::new(&mut self.pipe).poll_read(cx, buf);
        let at_end = matches!(read, Poll::Ready(Ok(()))) && before > 0 && buf.remaining() == before;
        if at_end && !self.complete.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::Error::other("the export failed")));
        }
        read
    }
}

impl BucketsExportRocket {
    pub fn new(
        datastore: &aw_datastore::Datastore,
        bucket_id: Option<&str>,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> Result<Self, HttpErrorJson> {
        // Resolve the download name and 404 missing buckets before the
        // response is built. Serialization itself runs after headers so a
        // slow export does not look like a hung connection.
        let filename = export_filename(datastore, bucket_id)?;
        Ok(Self {
            datastore: datastore.clone(),
            bucket_id: bucket_id.map(str::to_owned),
            start,
            end,
            filename,
        })
    }
}

impl<'r> Responder<'r, 'static> for BucketsExportRocket {
    fn respond_to(self, _: &Request) -> response::Result<'static> {
        let Self {
            datastore,
            bucket_id,
            start,
            end,
            filename,
        } = self;
        let body = ExportBody::spawn(move || {
            let staging = tempfile::tempfile()
                .map_err(|err| format!("could not create the staging file: {err}"))?;
            datastore
                .export_to_file(bucket_id.as_deref(), start, end, staging)
                .map(|(file, _)| file)
                .map_err(|err| format!("{err:?}"))
        })
        .map_err(|err| {
            error!("Failed to open export pipe: {err}");
            Status::InternalServerError
        })?;
        Response::build()
            .status(Status::Ok)
            .header(Header::new("Content-Disposition", filename))
            .header(ContentType::JSON)
            .streamed_body(body)
            .ok()
    }
}

// ── CSV streaming export ──────────────────────────────────────────────────────

pub struct BucketEventsCsvRocket {
    datastore: aw_datastore::Datastore,
    bucket_id: String,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    limit: Option<u64>,
    filename: String,
    staging: File,
}

impl BucketEventsCsvRocket {
    pub fn new(
        datastore: &aw_datastore::Datastore,
        bucket_id: &str,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        limit: Option<u64>,
    ) -> Result<Self, HttpErrorJson> {
        // Resolve 404/500 before headers commit. get_bucket catches a missing
        // bucket; LIMIT 1 forces the same SQL the full export will run so a
        // down worker or a prepare/read failure still returns JSON instead of
        // a 200 with an empty CSV. The staging file is also created here: a
        // full staging filesystem is still reportable as JSON at this point.
        // Mid-stream failures after 200 cannot change the status without
        // delaying headers until serialization finishes — that hung-connection
        // behavior is what this endpoint exists to avoid (same tradeoff as
        // JSON export / #721).
        datastore.get_bucket(bucket_id)?;
        datastore.get_events(bucket_id, start, end, Some(1))?;
        let staging = tempfile::tempfile().map_err(|err| {
            HttpErrorJson::new(
                Status::InternalServerError,
                format!("Failed to create CSV staging file: {err}"),
            )
        })?;
        let filename = content_disposition(&format!("aw-events-export-{bucket_id}.csv"));
        Ok(Self {
            datastore: datastore.clone(),
            bucket_id: bucket_id.to_owned(),
            start,
            end,
            limit,
            filename,
            staging,
        })
    }
}

impl<'r> Responder<'r, 'static> for BucketEventsCsvRocket {
    fn respond_to(self, _: &Request) -> response::Result<'static> {
        let Self {
            datastore,
            bucket_id,
            start,
            end,
            limit,
            filename,
            staging,
        } = self;
        // Serialized one SQL row at a time: the full event set is never
        // materialized in memory. The staging file exists since the preflight.
        let body = ExportBody::spawn(move || {
            datastore
                .export_csv_to_file(&bucket_id, start, end, limit, staging)
                .map_err(|err| format!("{err:?}"))
        })
        .map_err(|err| {
            error!("Failed to open CSV export pipe: {err}");
            Status::InternalServerError
        })?;
        Response::build()
            .status(Status::Ok)
            .header(Header::new("Content-Disposition", filename))
            .header(ContentType::new("text", "csv"))
            .streamed_body(body)
            .ok()
    }
}

use aw_datastore::DatastoreError;

impl From<DatastoreError> for HttpErrorJson {
    fn from(val: DatastoreError) -> Self {
        match val {
            DatastoreError::NoSuchBucket(bucket_id) => HttpErrorJson::new(
                Status::NotFound,
                format!("The requested bucket '{bucket_id}' does not exist"),
            ),
            DatastoreError::BucketAlreadyExists(bucket_id) => HttpErrorJson::new(
                Status::NotModified,
                format!("Bucket '{bucket_id}' already exists"),
            ),
            DatastoreError::NoSuchKey(key) => HttpErrorJson::new(
                Status::NotFound,
                format!("The requested key(s) '{key}' do not exist"),
            ),
            DatastoreError::NoSuchEvent(bucket_id, event_id) => HttpErrorJson::new(
                Status::NotFound,
                format!("The requested event '{event_id}' does not exist in bucket '{bucket_id}'"),
            ),
            DatastoreError::InvalidEvent(msg) => HttpErrorJson::new(Status::BadRequest, msg),
            DatastoreError::MpscError => HttpErrorJson::new(
                Status::InternalServerError,
                "Unexpected Mpsc error!".to_string(),
            ),
            DatastoreError::InternalError(msg) => {
                HttpErrorJson::new(Status::InternalServerError, msg)
            }
            DatastoreError::CorruptEvent(msg) => {
                HttpErrorJson::new(Status::InternalServerError, msg)
            }
            // When upgrade is disabled
            DatastoreError::Uninitialized(msg) => {
                HttpErrorJson::new(Status::InternalServerError, msg)
            }
            DatastoreError::OldDbVersion(msg) => {
                HttpErrorJson::new(Status::InternalServerError, msg)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{content_disposition, sanitize_header_value};

    #[test]
    fn content_disposition_quotes_the_filename() {
        // Spaces are legal in bucket ids; an unquoted filename= parameter with a
        // space is malformed and clients may drop it.
        assert_eq!(
            content_disposition("aw-events-export-my bucket.csv"),
            "attachment; filename=\"aw-events-export-my bucket.csv\""
        );
        assert_eq!(
            content_disposition("aw-buckets-export.json"),
            "attachment; filename=\"aw-buckets-export.json\""
        );
    }

    #[test]
    fn sanitize_header_value_strips_header_metacharacters() {
        assert_eq!(
            sanitize_header_value("aw-watcher-window_host"),
            "aw-watcher-window_host"
        );
        // CR/LF would split the header; quote/backslash/semicolon would end or
        // re-parameterize the filename value.
        assert_eq!(
            sanitize_header_value("evil\r\nX-Injected: 1"),
            "evil__X-Injected: 1"
        );
        assert_eq!(sanitize_header_value("a\"b\\c;d"), "a_b_c_d");
    }
}
