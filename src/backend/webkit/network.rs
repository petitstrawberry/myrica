//! One-hop HTTP transport for WebCore's asynchronous resource loader.
//!
//! WebCore owns redirects, cookies, credentials, CSP, and CORS. This executor
//! sends exactly the request it receives and never enters WebCore from its
//! network workers. Response events cross bounded channels to the browser thread.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;
#[cfg(test)]
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use reqwest::Url;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::backend::{BackendError, WakeCallback};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_CONTENT_ENCODINGS: usize = 16;
const EVENT_BYTES: usize = 64 * 1024;
const NETWORK_STACK_BYTES: usize = 8 * 1024 * 1024;
const USER_AGENT: &str = "Myrica/0.1 (+https://github.com/petitstrawberry/myrica)";

#[derive(Debug)]
pub(super) struct Request {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct FetchResponse {
    pub final_url: String,
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct Completion {
    pub id: u64,
    pub result: Result<NetworkEvent, String>,
}

#[derive(Debug)]
pub(super) enum NetworkEvent {
    Response(FetchResponse),
    Data(Vec<u8>),
    Finished,
}

impl Completion {
    pub(super) fn is_terminal(&self) -> bool {
        matches!(self.result, Err(_) | Ok(NetworkEvent::Finished))
    }
}

enum NetworkJob {
    Submit { id: u64, request: Request },
    Cancel(u64),
    Shutdown,
}

pub(super) struct NetworkService {
    sender: UnboundedSender<NetworkJob>,
    completion_sender: tokio::sync::mpsc::Sender<Completion>,
    completions: tokio::sync::mpsc::Receiver<Completion>,
    wake: WakeCallback,
    #[cfg(test)]
    test_responses: HashMap<u64, FetchResponse>,
}

impl NetworkService {
    pub(super) fn new(wake: WakeCallback) -> Result<Self, BackendError> {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .cookie_store(false)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| BackendError::new(format!("create HTTP client: {error}")))?;
        let runtime = network_runtime()?;
        let (sender, receiver) = unbounded_channel();
        let (completion_sender, completions) = tokio::sync::mpsc::channel(32);
        let worker_completions = completion_sender.clone();
        let worker_wake = Arc::clone(&wake);

        thread::Builder::new()
            .name(String::from("myrica-webkit-network"))
            .stack_size(NETWORK_STACK_BYTES)
            .spawn(move || {
                runtime.block_on(run_worker(
                    client,
                    receiver,
                    worker_completions,
                    worker_wake,
                ));
            })
            .map_err(|error| BackendError::new(format!("start network worker: {error}")))?;

        Ok(Self {
            sender,
            completion_sender,
            completions,
            wake,
            #[cfg(test)]
            test_responses: HashMap::new(),
        })
    }

    /// IDs must be unique until their completion has been received.
    pub(super) fn submit(&self, id: u64, request: Request) {
        if self
            .sender
            .send(NetworkJob::Submit { id, request })
            .is_err()
        {
            let _ = self.completion_sender.try_send(Completion {
                id,
                result: Err(String::from("network worker stopped")),
            });
            (self.wake)();
        }
    }

    /// Abort the actual HTTP future. The resulting cancellation completion
    /// lets callers retire bookkeeping; cancelled bridge requests can ignore it.
    pub(super) fn cancel(&self, id: u64) {
        let _ = self.sender.send(NetworkJob::Cancel(id));
    }

    pub(super) fn try_recv(&mut self) -> Option<Completion> {
        self.completions.try_recv().ok()
    }

    #[cfg(test)]
    pub(super) fn poll(&mut self) -> impl Iterator<Item = Completion> + '_ {
        std::iter::from_fn(|| self.completions.try_recv().ok())
    }
}

impl Drop for NetworkService {
    fn drop(&mut self) {
        // Stop the supervisor and abort its HTTP tasks when the backend leaves.
        let _ = self.sender.send(NetworkJob::Shutdown);
    }
}

fn network_runtime() -> Result<tokio::runtime::Runtime, BackendError> {
    // CPU-count discovery may be unavailable on the target. Keep at least two
    // HTTP workers so TLS work cannot serialize all requests, and bound both
    // pools rather than spawning one OS thread per resource.
    let workers = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(2)
        .clamp(2, 4);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(workers)
        .thread_name("myrica-webkit-http")
        .thread_stack_size(NETWORK_STACK_BYTES)
        .enable_all()
        .build()
        .map_err(|error| BackendError::new(format!("create network runtime: {error}")))
}

async fn run_worker(
    client: reqwest::Client,
    mut receiver: UnboundedReceiver<NetworkJob>,
    completions: tokio::sync::mpsc::Sender<Completion>,
    wake: WakeCallback,
) {
    // Chunk size and both event queues are bounded. Awaiting downstream space
    // applies backpressure to response.chunk(), including HTTP/2 flow control.
    let (events, mut incoming) = tokio::sync::mpsc::channel::<Completion>(32);
    let mut active: HashMap<u64, tokio::task::AbortHandle> = HashMap::new();
    loop {
        tokio::select! {
            job = receiver.recv() => match job {
                Some(NetworkJob::Submit { id, request }) => {
                    if active.contains_key(&id) {
                        active.remove(&id).unwrap().abort();
                        if completions.send(Completion { id, result: Err(String::from("duplicate active resource request ID")) }).await.is_ok() { wake(); }
                        continue;
                    }
                    let client = client.clone();
                    let events = events.clone();
                    let task = tokio::spawn(async move {
                        let result = fetch(client, request, id, &events).await;
                        let result = result.map(|()| NetworkEvent::Finished);
                        let _ = events.send(Completion { id, result }).await;
                    });
                    active.insert(id, task.abort_handle());
                }
                Some(NetworkJob::Cancel(id)) => {
                    if let Some(task) = active.remove(&id) {
                        task.abort();
                        if completions.send(Completion { id, result: Err(String::from("resource request cancelled")) }).await.is_ok() { wake(); }
                    }
                }
                Some(NetworkJob::Shutdown) | None => break,
            },
            Some(event) = incoming.recv() => {
                if !active.contains_key(&event.id) { continue; }
                if event.is_terminal() { active.remove(&event.id); }
                if completions.send(event).await.is_err() { break; }
                wake();
            }
        }
    }
    for task in active.into_values() {
        task.abort();
    }
}

async fn publish(
    events: &tokio::sync::mpsc::Sender<Completion>,
    id: u64,
    event: NetworkEvent,
) -> Result<(), String> {
    events
        .send(Completion {
            id,
            result: Ok(event),
        })
        .await
        .map_err(|_| String::from("network consumer stopped"))
}

async fn fetch(
    client: reqwest::Client,
    request: Request,
    id: u64,
    events: &tokio::sync::mpsc::Sender<Completion>,
) -> Result<(), String> {
    let url = Url::parse(&request.url).map_err(|error| format!("invalid resource URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("unsupported resource URL scheme: {}", url.scheme()));
    }

    // Reqwest converts URL user-info into Basic authorization. The initial
    // embedding profile cannot support that without both inventing credentials
    // and changing the response URL checked by WebCore, so reject it outright.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(String::from("HTTP URL user-info is unsupported"));
    }

    let method = reqwest::Method::from_bytes(request.method.as_bytes())
        .map_err(|error| format!("invalid HTTP method: {error}"))?;
    let request_has_entity = method != reqwest::Method::HEAD;
    let empty_post = method == reqwest::Method::POST && request.body.is_empty();
    let mut has_request_framing = false;
    let mut chooses_encoding = false;
    // As in other browsers, only TLS connections offer Brotli: some HTTP
    // intermediaries damage encodings that they do not know.
    let accepted_encodings = if url.scheme() == "https" {
        "gzip, deflate, br"
    } else {
        "gzip, deflate"
    };
    let mut builder = client.request(method, url);
    for (name, value) in request.headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| format!("invalid request header name: {error}"))?;
        has_request_framing |=
            name == reqwest::header::CONTENT_LENGTH || name == reqwest::header::TRANSFER_ENCODING;
        // A range counts encoded bytes, so its parts cannot be decoded alone.
        chooses_encoding |=
            name == reqwest::header::ACCEPT_ENCODING || name == reqwest::header::RANGE;
        // The C ABI presents HTTP ByteString octets as Unicode Latin-1
        // characters. Encode that mapping back to bytes, never to UTF-8.
        let bytes = value
            .chars()
            .map(|character| u8::try_from(u32::from(character)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| {
                String::from("invalid request header value: character outside Latin-1 byte range")
            })?;
        let value = reqwest::header::HeaderValue::from_bytes(&bytes)
            .map_err(|error| format!("invalid request header value: {error}"))?;
        builder = builder.header(name, value);
    }
    if !chooses_encoding {
        builder = builder.header(reqwest::header::ACCEPT_ENCODING, accepted_encodings);
    }
    // Hyper treats an empty body as end-of-stream and does not infer an
    // entity length. Frame a zero-byte POST explicitly for servers requiring
    // Content-Length; preserve caller framing and leave GET/HEAD unchanged.
    if empty_post && !has_request_framing {
        builder = builder.header(reqwest::header::CONTENT_LENGTH, "0");
    }
    // Non-empty bodies retain their original bytes, including form and binary
    // uploads. An empty GET does not acquire an invented payload.
    if !request.body.is_empty() {
        builder = builder.body(request.body);
    }

    let mut response = builder.send().await.map_err(|error| error.to_string())?;
    profile_http_version(&response);
    let response_has_entity =
        request_has_entity && !matches!(response.status().as_u16(), 204 | 304);
    if response_has_entity
        && response
            .content_length()
            .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return Err(body_limit_error());
    }
    let final_url = response.url().to_string();
    let status = response.status().as_u16();
    let status_text = response
        .status()
        .canonical_reason()
        .unwrap_or("")
        .to_owned();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            // Isomorphic Latin-1 mapping keeps obs-text header bytes as well.
            (
                name.as_str().to_owned(),
                value.as_bytes().iter().copied().map(char::from).collect(),
            )
        })
        .collect();
    let mut decoder = if response_has_entity {
        EntityDecoder::new(&headers, MAX_BODY_BYTES)?
    } else {
        None
    };
    // Publish headers at once and decode each chunk as it arrives, so that
    // WebCore parses and preloads while the rest is still on the network.
    let metadata = FetchResponse {
        final_url,
        status,
        status_text,
        headers,
        body: Vec::new(),
    };
    publish(events, id, NetworkEvent::Response(metadata)).await?;
    let mut received = 0usize;
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        received = received
            .checked_add(chunk.len())
            .filter(|&length| length <= MAX_BODY_BYTES)
            .ok_or_else(body_limit_error)?;
        match &mut decoder {
            Some(decoder) => publish_data(events, id, &decoder.decode(&chunk)?).await?,
            None => publish_data(events, id, &chunk).await?,
        }
    }
    if let Some(decoder) = decoder {
        publish_data(events, id, &decoder.finish()?).await?;
    }
    Ok(())
}

async fn publish_data(
    events: &tokio::sync::mpsc::Sender<Completion>,
    id: u64,
    bytes: &[u8],
) -> Result<(), String> {
    for bytes in bytes.chunks(EVENT_BYTES) {
        publish(events, id, NetworkEvent::Data(bytes.to_vec())).await?;
    }
    Ok(())
}

fn profile_http_version(response: &reqwest::Response) {
    use std::sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    };
    static ENABLED: OnceLock<bool> = OnceLock::new();
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if *ENABLED.get_or_init(|| std::env::var("SCARLET_WEBVIEW_PROFILE").is_ok_and(|v| v == "1"))
        && response.version() == reqwest::Version::HTTP_2
        && !REPORTED.swap(true, Ordering::Relaxed)
    {
        eprintln!(
            "[myrica:webkit] transport=http2 host={}",
            response.url().host_str().unwrap_or("")
        );
    }
}

/// ResourceHandle receives entity bytes after HTTP content decoding, as it
/// does with the Curl loader. Original headers are kept for WebCore's response
/// policy checks; reqwest's automatic decoders would remove those headers.
///
/// Decodes an entity as it arrives. Every layer is bounded on its own, not just
/// the final result, and must reach the end of its stream with a valid checksum
/// and no trailing bytes. Errors therefore may follow delivered bytes, like a
/// connection that breaks off.
struct EntityDecoder {
    /// In decoding order: the reverse of the order they were applied in.
    layers: Vec<Layer>,
}

impl EntityDecoder {
    /// `None` means that the entity is not encoded.
    fn new(headers: &[(String, String)], limit: usize) -> Result<Option<Self>, String> {
        let mut layers = Vec::new();
        let mut count = 0usize;
        for (_, value) in headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
        {
            for token in value.split(',') {
                let encoding = token.trim().to_ascii_lowercase();
                let codec = match encoding.as_str() {
                    // RFC 9110, 5.6.1.2: a recipient ignores empty list elements.
                    "" => continue,
                    "identity" => None,
                    "gzip" | "x-gzip" => Some(Codec::Gzip(flate2::write::MultiGzDecoder::new(
                        DecodedBytes::new(limit),
                    ))),
                    "deflate" => Some(Codec::Deflate(Deflate::new(limit))),
                    "br" => Some(Codec::Brotli(Box::new(Brotli::new(limit)))),
                    _ => return Err(format!("unsupported HTTP content encoding: {encoding}")),
                };
                count += 1;
                if count > MAX_CONTENT_ENCODINGS {
                    return Err(String::from("too many HTTP content encoding layers"));
                }
                layers.extend(codec.map(|codec| Layer {
                    codec,
                    encoding,
                    started: false,
                }));
            }
        }
        layers.reverse();
        Ok((!layers.is_empty()).then_some(Self { layers }))
    }

    /// Everything that can be decoded now.
    fn decode(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        let mut bytes = input.to_vec();
        for layer in &mut self.layers {
            bytes = layer.decode(&bytes)?;
        }
        Ok(bytes)
    }

    /// Validate the end of the entity and return what was left to decode.
    fn finish(mut self) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        for layer in &mut self.layers {
            let mut decoded = layer.decode(&bytes)?;
            decoded.append(&mut layer.finish()?);
            bytes = decoded;
        }
        Ok(bytes)
    }
}

struct Layer {
    codec: Codec,
    encoding: String,
    started: bool,
}

enum Codec {
    Gzip(flate2::write::MultiGzDecoder<DecodedBytes>),
    Deflate(Deflate),
    Brotli(Box<Brotli>),
}

impl Layer {
    fn decode(&mut self, input: &[u8]) -> Result<Vec<u8>, String> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        self.started = true;
        match &mut self.codec {
            // Flushing hands over what the decoder still buffers.
            Codec::Gzip(decoder) => decoder
                .write_all(input)
                .and_then(|()| decoder.flush())
                .map(|()| decoder.get_mut().take()),
            Codec::Deflate(decoder) => decoder.decode(input).map(|()| decoder.output.take()),
            Codec::Brotli(decoder) => decoder.decode(input).map(|()| decoder.output.take()),
        }
        .map_err(|error| self.error(&error))
    }

    fn finish(&mut self) -> Result<Vec<u8>, String> {
        // Servers label empty bodies with the encoding they would have used.
        if !self.started {
            return Ok(Vec::new());
        }
        match &mut self.codec {
            Codec::Gzip(decoder) => decoder.try_finish().map(|()| decoder.get_mut().take()),
            Codec::Deflate(decoder) => decoder.finish().map(|()| decoder.output.take()),
            Codec::Brotli(decoder) => decoder.finish().map(|()| decoder.output.take()),
        }
        .map_err(|error| self.error(&error))
    }

    fn error(&self, error: &io::Error) -> String {
        format!("invalid HTTP {} entity: {error}", self.encoding)
    }
}

/// Output of one layer, bounded over the whole entity.
struct DecodedBytes {
    bytes: Vec<u8>,
    remaining: usize,
}

impl DecodedBytes {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            remaining: limit,
        }
    }

    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }
}

impl Write for DecodedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other(body_limit_error()))?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const DECODE_BUFFER_BYTES: usize = 32 * 1024;

fn corrupt_entity(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn incomplete_entity() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete stream")
}

/// HTTP deflate is RFC 1950 zlib. Some servers send raw RFC 1951 instead;
/// identify the wrapper from CMF/FLG instead of retrying a corrupt zlib
/// stream as raw data after an Adler-32 or dictionary error.
struct Deflate {
    /// Input held back until both wrapper bytes have arrived.
    header: Vec<u8>,
    inflate: Option<flate2::Decompress>,
    buffer: Vec<u8>,
    finished: bool,
    output: DecodedBytes,
}

impl Deflate {
    fn new(limit: usize) -> Self {
        Self {
            header: Vec::new(),
            inflate: None,
            buffer: vec![0; DECODE_BUFFER_BYTES],
            finished: false,
            output: DecodedBytes::new(limit),
        }
    }

    fn decode(&mut self, input: &[u8]) -> io::Result<()> {
        if self.inflate.is_some() {
            return self.inflate(input);
        }
        self.header.extend_from_slice(input);
        let &[method, flags, ..] = self.header.as_slice() else {
            return Ok(());
        };
        let zlib = method & 0x0f == 8
            && method >> 4 <= 7
            && u16::from_be_bytes([method, flags]).is_multiple_of(31);
        self.inflate = Some(flate2::Decompress::new(zlib));
        let input = std::mem::take(&mut self.header);
        self.inflate(&input)
    }

    fn inflate(&mut self, mut input: &[u8]) -> io::Result<()> {
        let inflate = self.inflate.as_mut().expect("wrapper was identified");
        while !self.finished {
            let (consumed, produced) = (inflate.total_in(), inflate.total_out());
            let status =
                inflate.decompress(input, &mut self.buffer, flate2::FlushDecompress::None)?;
            let consumed = (inflate.total_in() - consumed) as usize;
            let produced = (inflate.total_out() - produced) as usize;
            input = &input[consumed..];
            self.output.write_all(&self.buffer[..produced])?;
            self.finished = status == flate2::Status::StreamEnd;
            if !self.finished && consumed == 0 && produced == 0 {
                return if input.is_empty() {
                    Ok(())
                } else {
                    Err(corrupt_entity("stalled deflate stream"))
                };
            }
        }
        if input.is_empty() {
            Ok(())
        } else {
            Err(corrupt_entity("trailing bytes"))
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        self.finished.then_some(()).ok_or_else(incomplete_entity)
    }
}

/// The crate's usual Read decoder accepts the nonstandard large-window
/// extension and may return EOF before validating trailing bytes. Its strict
/// streaming API keeps standard Brotli windows, and requires the entire
/// encoded entity to be consumed before success.
struct Brotli {
    state: brotli_decompressor::BrotliState<
        brotli_decompressor::StandardAlloc,
        brotli_decompressor::StandardAlloc,
        brotli_decompressor::StandardAlloc,
    >,
    total_out: usize,
    buffer: Vec<u8>,
    finished: bool,
    output: DecodedBytes,
}

impl Brotli {
    fn new(limit: usize) -> Self {
        Self {
            state: brotli_decompressor::BrotliState::new_strict(
                brotli_decompressor::StandardAlloc::default(),
                brotli_decompressor::StandardAlloc::default(),
                brotli_decompressor::StandardAlloc::default(),
            ),
            total_out: 0,
            buffer: vec![0; DECODE_BUFFER_BYTES],
            finished: false,
            output: DecodedBytes::new(limit),
        }
    }

    fn decode(&mut self, input: &[u8]) -> io::Result<()> {
        let (mut offset, mut available_in) = (0, input.len());
        while !self.finished {
            let (mut produced, mut available_out) = (0, self.buffer.len());
            let result = brotli_decompressor::BrotliDecompressStream(
                &mut available_in,
                &mut offset,
                input,
                &mut available_out,
                &mut produced,
                &mut self.buffer,
                &mut self.total_out,
                &mut self.state,
            );
            self.output.write_all(&self.buffer[..produced])?;
            match result {
                brotli_decompressor::BrotliResult::ResultSuccess => self.finished = true,
                brotli_decompressor::BrotliResult::NeedsMoreInput if available_out != 0 => {
                    return Ok(());
                }
                // A full buffer leaves decoded bytes behind in the decoder.
                brotli_decompressor::BrotliResult::NeedsMoreInput => {}
                brotli_decompressor::BrotliResult::NeedsMoreOutput if produced != 0 => {}
                _ => return Err(corrupt_entity("corrupt stream")),
            }
        }
        if available_in == 0 {
            Ok(())
        } else {
            Err(corrupt_entity("trailing bytes"))
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        self.finished.then_some(()).ok_or_else(incomplete_entity)
    }
}

fn body_limit_error() -> String {
    String::from("resource body exceeds the 64 MiB limit")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    const ENCODED_HTML: &str = "<!doctype html><p>いちご</p>";
    // Interoperability fixtures produced by Node's native Brotli encoder,
    // independently of the Rust decoder used by the transport.
    const BROTLI_HTML: &[u8] = &[
        27, 30, 0, 248, 141, 148, 172, 229, 153, 58, 144, 144, 50, 84, 243, 248, 192, 141, 107, 4,
        20, 129, 69, 24, 73, 0, 6, 200, 92, 33, 71, 108, 19,
    ];
    const BROTLI_GZIP_HTML: &[u8] = &[
        11, 25, 128, 31, 139, 8, 0, 0, 0, 0, 0, 0, 19, 179, 81, 76, 201, 79, 46, 169, 44, 72, 85,
        200, 40, 201, 205, 177, 179, 41, 176, 123, 220, 216, 242, 184, 113, 225, 227, 198, 41, 54,
        250, 5, 118, 0, 113, 127, 222, 211, 31, 0, 0, 0, 3,
    ];

    fn gzip(body: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    fn zlib(body: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    fn raw_deflate(body: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    fn encoding_headers(encoding: &str) -> Vec<(String, String)> {
        vec![(String::from("content-encoding"), encoding.to_owned())]
    }

    /// Decode in one piece and byte by byte; both must agree.
    fn decode_entity(
        headers: &[(String, String)],
        body: Vec<u8>,
        limit: usize,
    ) -> Result<Vec<u8>, String> {
        let decode = |step: usize| {
            let Some(mut decoder) = EntityDecoder::new(headers, limit)? else {
                return Ok(body.clone());
            };
            let mut decoded = Vec::new();
            for input in body.chunks(step) {
                decoded.append(&mut decoder.decode(input)?);
            }
            decoded.append(&mut decoder.finish()?);
            Ok(decoded)
        };
        let whole = decode(body.len().max(1));
        let split: Result<_, String> = decode(1);
        assert_eq!(whole.as_ref().ok(), split.as_ref().ok());
        whole
    }

    fn get(url: impl Into<String>) -> Request {
        Request {
            method: String::from("GET"),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    fn service() -> (NetworkService, mpsc::Receiver<()>) {
        let (wake_sender, wakes) = mpsc::channel();
        let service = NetworkService::new(Arc::new(move || {
            let _ = wake_sender.send(());
        }))
        .unwrap();
        (service, wakes)
    }

    struct TestCompletion {
        id: u64,
        result: Result<FetchResponse, String>,
    }

    fn next_event(service: &mut NetworkService, wakes: &mpsc::Receiver<()>) -> Completion {
        loop {
            if let Some(event) = service.try_recv() {
                return event;
            }
            wakes.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }

    fn complete(service: &mut NetworkService, wakes: &mpsc::Receiver<()>) -> TestCompletion {
        loop {
            let event = next_event(service, wakes);
            let id = event.id;
            match event.result {
                Ok(NetworkEvent::Response(response)) => {
                    assert!(service.test_responses.insert(id, response).is_none());
                }
                Ok(NetworkEvent::Data(bytes)) => service
                    .test_responses
                    .get_mut(&id)
                    .expect("headers before body")
                    .body
                    .extend_from_slice(&bytes),
                Ok(NetworkEvent::Finished) => {
                    return TestCompletion {
                        id,
                        result: Ok(service
                            .test_responses
                            .remove(&id)
                            .expect("headers before finish")),
                    };
                }
                Err(error) => {
                    service.test_responses.remove(&id);
                    return TestCompletion {
                        id,
                        result: Err(error),
                    };
                }
            }
        }
    }

    fn read_request(stream: &mut TcpStream) -> (String, Vec<String>, Vec<u8>) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            assert!(!line.is_empty(), "connection closed before request headers");
            headers.push(line.trim_end().to_owned());
        }
        let length = headers
            .iter()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        (request, headers, body)
    }

    fn wait_for_release(gate: &Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>) {
        let (released, ready) = &**gate;
        let mut released = released.lock().unwrap();
        while !*released {
            released = ready.wait(released).unwrap();
        }
    }

    fn release_tasks(gate: &Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>) {
        let (released, ready) = &**gate;
        *released.lock().unwrap() = true;
        ready.notify_all();
    }

    #[test]
    fn http_executor_runs_tasks_on_multiple_threads() {
        let runtime = network_runtime().unwrap();
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let (arrived_sender, arrived) = mpsc::channel();
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                let gate = Arc::clone(&gate);
                let arrived_sender = arrived_sender.clone();
                runtime.spawn(async move {
                    let id = thread::current().id();
                    arrived_sender.send(id).unwrap();
                    // Both tasks must enter before either can return. This
                    // proves parallel execution, not just async IO overlap.
                    wait_for_release(&gate);
                    id
                })
            })
            .collect();
        let first = arrived.recv_timeout(Duration::from_secs(5));
        let second = arrived.recv_timeout(Duration::from_secs(5));
        // Release even after a timeout so runtime teardown cannot deadlock.
        release_tasks(&gate);
        assert_ne!(first.unwrap(), second.unwrap());
        runtime.block_on(async {
            for task in tasks {
                assert_ne!(task.await.unwrap(), thread::current().id());
            }
        });
    }

    #[test]
    fn headers_and_body_arrive_before_the_server_finishes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/media", listener.local_addr().unwrap());
        let (release, released) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nfirst",
                )
                .unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
            stream.write_all(b"later").unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(1, get(url));
        assert!(matches!(
            next_event(&mut service, &wakes).result,
            Ok(NetworkEvent::Response(_))
        ));
        let mut body = Vec::new();
        while body.len() < 5 {
            match next_event(&mut service, &wakes).result {
                Ok(NetworkEvent::Data(bytes)) => body.extend(bytes),
                other => panic!("body must arrive before EOF: {other:?}"),
            }
        }
        assert_eq!(body, b"first");
        release.send(()).unwrap();
        loop {
            match next_event(&mut service, &wakes).result {
                Ok(NetworkEvent::Data(bytes)) => body.extend(bytes),
                Ok(NetworkEvent::Finished) => break,
                other => panic!("unexpected stream event: {other:?}"),
            }
        }
        assert_eq!(body, b"firstlater");
        server.join().unwrap();
    }

    #[test]
    fn truncated_stream_fails_after_delivering_its_prefix() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/broken", listener.local_addr().unwrap());
        let (release, released) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nprefix",
                )
                .unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(2, get(url));
        assert!(matches!(
            next_event(&mut service, &wakes).result,
            Ok(NetworkEvent::Response(_))
        ));
        assert!(matches!(
            next_event(&mut service, &wakes).result,
            Ok(NetworkEvent::Data(_))
        ));
        release.send(()).unwrap();
        assert!(next_event(&mut service, &wakes).result.is_err());
        server.join().unwrap();
        assert!(service.try_recv().is_none());
    }

    #[test]
    fn cancellation_after_headers_terminates_the_stream_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/cancel", listener.local_addr().unwrap());
        let (release, released) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n")
                .unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(3, get(url));
        assert!(matches!(
            next_event(&mut service, &wakes).result,
            Ok(NetworkEvent::Response(_))
        ));
        service.cancel(3);
        assert!(
            next_event(&mut service, &wakes)
                .result
                .unwrap_err()
                .contains("cancelled")
        );
        release.send(()).unwrap();
        server.join().unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(service.try_recv().is_none());
    }

    #[test]
    fn pending_http_response_does_not_hold_up_other_resources() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (arrived_sender, arrived) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut slow, _) = listener.accept().unwrap();
            let (request, _, _) = read_request(&mut slow);
            assert!(request.starts_with("GET /slow "));
            arrived_sender.send(()).unwrap();
            let (mut fast, _) = listener.accept().unwrap();
            let (request, _, _) = read_request(&mut fast);
            assert!(request.starts_with("GET /fast "));
            fast.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfast",
            )
            .unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
            slow.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow",
            )
            .unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(1, get(format!("{origin}/slow")));
        arrived.recv_timeout(Duration::from_secs(5)).unwrap();
        service.submit(2, get(format!("{origin}/fast")));
        let fast = complete(&mut service, &wakes);
        assert_eq!(fast.id, 2);
        assert_eq!(fast.result.unwrap().body, b"fast");
        release.send(()).unwrap();
        let slow = complete(&mut service, &wakes);
        assert_eq!(slow.id, 1);
        assert_eq!(slow.result.unwrap().body, b"slow");
        server.join().unwrap();
    }

    #[test]
    fn redirects_and_cookies_are_left_to_webcore() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (request, _, _) = read_request(&mut stream);
            assert!(request.starts_with("GET /redirect "));
            stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /final\r\nSet-Cookie: session=ok; Path=/\r\nSet-Cookie: second=retained; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let (request, headers, _) = read_request(&mut stream);
            // An automatic redirect would request /final instead.
            assert!(request.starts_with("GET /probe "));
            assert!(!headers.iter().any(|header| header.starts_with("cookie:")));
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing").unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(42, get(format!("{origin}/redirect")));
        let completion = complete(&mut service, &wakes);
        assert_eq!(completion.id, 42);
        let response = completion.result.unwrap();
        assert_eq!(response.final_url, format!("{origin}/redirect"));
        assert_eq!(response.status, 302);
        assert_eq!(response.status_text, "Found");
        assert!(response.body.is_empty());
        assert!(
            response
                .headers
                .contains(&(String::from("location"), String::from("/final")))
        );
        assert_eq!(
            response
                .headers
                .iter()
                .filter(|(name, _)| name == "set-cookie")
                .count(),
            2
        );
        service.submit(43, get(format!("{origin}/probe")));
        let response = complete(&mut service, &wakes).result.unwrap();
        assert_eq!(response.status, 404);
        assert_eq!(response.status_text, "Not Found");
        assert_eq!(response.body, b"missing");
        server.join().unwrap();
    }

    #[test]
    fn empty_post_has_zero_content_length_and_preserves_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/empty", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (request, headers, body) = read_request(&mut stream);
            assert!(request.starts_with("POST /empty "));
            assert!(body.is_empty());
            assert!(
                headers
                    .iter()
                    .any(|header| header == "origin: https://origin.test")
            );
            assert!(
                headers
                    .iter()
                    .any(|header| header == "content-type: application/octet-stream")
            );
            let lengths: Vec<_> = headers
                .iter()
                .filter(|header| header.starts_with("content-length:"))
                .collect();
            let framed = lengths.len() == 1 && lengths[0].as_str() == "content-length: 0";
            let response = if framed {
                b"HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: https://origin.test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()
            } else {
                b"HTTP/1.1 411 Length Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .as_slice()
            };
            stream.write_all(response).unwrap();
            framed
        });
        let (mut service, wakes) = service();
        service.submit(
            1,
            Request {
                method: String::from("POST"),
                url,
                headers: vec![
                    (String::from("Origin"), String::from("https://origin.test")),
                    (
                        String::from("Content-Type"),
                        String::from("application/octet-stream"),
                    ),
                ],
                body: Vec::new(),
            },
        );
        let response = complete(&mut service, &wakes).result.unwrap();
        let framed = server.join().unwrap();
        assert_eq!(
            response.status, 200,
            "zero-byte POST lacked explicit entity length"
        );
        assert!(framed);
        assert!(response.body.is_empty());
        assert!(response.headers.contains(&(
            String::from("access-control-allow-origin"),
            String::from("https://origin.test")
        )));
    }

    #[test]
    fn explicit_empty_post_length_is_not_duplicated_and_get_head_stay_unframed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/framing", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for method in ["POST", "GET", "HEAD"] {
                let (mut stream, _) = listener.accept().unwrap();
                let (request, headers, body) = read_request(&mut stream);
                assert!(request.starts_with(&format!("{method} /framing ")));
                assert!(body.is_empty());
                let lengths: Vec<_> = headers
                    .iter()
                    .filter(|header| header.starts_with("content-length:"))
                    .collect();
                if method == "POST" {
                    assert_eq!(lengths, [&String::from("content-length: 0")]);
                } else {
                    assert!(
                        lengths.is_empty(),
                        "{method} acquired an invented empty payload"
                    );
                }
                assert!(
                    !headers
                        .iter()
                        .any(|header| header.starts_with("transfer-encoding:"))
                );
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
        });
        let (mut service, wakes) = service();
        for (id, method) in ["POST", "GET", "HEAD"].into_iter().enumerate() {
            service.submit(
                id as u64,
                Request {
                    method: method.into(),
                    url: url.clone(),
                    headers: if method == "POST" {
                        vec![(String::from("Content-Length"), String::from("0"))]
                    } else {
                        Vec::new()
                    },
                    body: Vec::new(),
                },
            );
            assert_eq!(complete(&mut service, &wakes).result.unwrap().status, 200);
        }
        server.join().unwrap();
    }

    #[test]
    fn post_body_headers_and_response_encoding_are_preserved() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (request, headers, body) = read_request(&mut stream);
            assert!(request.starts_with("POST /upload "));
            assert!(headers.iter().any(|header| header == "x-test: upload"));
            assert!(
                headers
                    .iter()
                    .any(|header| header == "cookie: explicit=only")
            );
            assert_eq!(body, [0, 255, b'&']);
            stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Type: text/html; charset=Shift_JIS\r\nContent-Length: 3\r\nConnection: close\r\n\r\n\x82\xa0!").unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(
            7,
            Request {
                method: String::from("POST"),
                url,
                headers: vec![
                    (String::from("X-Test"), String::from("upload")),
                    (String::from("Cookie"), String::from("explicit=only")),
                ],
                body: vec![0, 255, b'&'],
            },
        );
        let response = complete(&mut service, &wakes).result.unwrap();
        assert_eq!(response.status, 201);
        assert_eq!(response.body, [0x82, 0xa0, b'!']);
        assert!(response.headers.contains(&(
            String::from("content-type"),
            String::from("text/html; charset=Shift_JIS")
        )));
        server.join().unwrap();
    }

    #[test]
    fn url_user_info_is_rejected_before_tcp_and_explicit_authorization_is_preserved() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (mut service, wakes) = service();
        for (id, user_info, authorization) in [
            (1, "hidden:password", false),
            (2, "hidden:password", true),
            (3, ":password", false),
            (4, "hidden", false),
        ] {
            let mut request = get(format!("http://{user_info}@{address}/credentials"));
            if authorization {
                request.headers.push((
                    String::from("Authorization"),
                    String::from("Bearer explicit"),
                ));
            }
            service.submit(id, request);
            let error = complete(&mut service, &wakes).result.unwrap_err();
            assert!(error.contains("URL user-info is unsupported"), "{error}");
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }

        listener.set_nonblocking(false).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (_, headers, _) = read_request(&mut stream);
            assert_eq!(
                headers
                    .iter()
                    .filter(|header| header.starts_with("authorization:"))
                    .count(),
                1
            );
            assert!(
                headers
                    .iter()
                    .any(|header| header == "authorization: Bearer explicit")
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let url = format!("http://{address}/credentials");
        let mut request = get(url.clone());
        request.headers.push((
            String::from("Authorization"),
            String::from("Bearer explicit"),
        ));
        service.submit(5, request);
        let response = complete(&mut service, &wakes).result.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.final_url, url);
        server.join().unwrap();
    }

    #[test]
    fn header_latin1_octets_are_preserved_and_non_byte_characters_are_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/header-bytes", listener.local_addr().unwrap());
        let server_listener = listener.try_clone().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = server_listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut found = false;
            loop {
                let mut line = Vec::new();
                assert_ne!(reader.read_until(b'\n', &mut line).unwrap(), 0);
                if line == b"\r\n" {
                    break;
                }
                if line.starts_with(b"x-byte:") {
                    assert_eq!(line, b"x-byte: \xff\r\n");
                    found = true;
                }
            }
            assert!(found);
            stream.write_all(b"HTTP/1.1 200 OK\r\nX-Byte: \xff\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let (mut service, wakes) = service();
        let mut request = get(url.clone());
        request
            .headers
            .push((String::from("X-Byte"), String::from("ÿ")));
        service.submit(1, request);
        let response = complete(&mut service, &wakes).result.unwrap();
        assert!(
            response
                .headers
                .contains(&(String::from("x-byte"), String::from("ÿ")))
        );
        server.join().unwrap();

        let mut request = get(url);
        request
            .headers
            .push((String::from("X-Byte"), String::from("苺")));
        service.submit(2, request);
        let error = complete(&mut service, &wakes).result.unwrap_err();
        assert!(error.contains("outside Latin-1 byte range"), "{error}");
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn excessive_content_length_and_non_http_urls_fail_explicitly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/large", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_BODY_BYTES + 1
            )
            .unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(1, get(url));
        assert!(
            complete(&mut service, &wakes)
                .result
                .unwrap_err()
                .contains("64 MiB")
        );
        for (id, url) in [
            (2, "ftp://example.invalid/resource"),
            (3, "file:///resource"),
            (4, "data:,hello"),
        ] {
            service.submit(id, get(url));
            assert!(
                complete(&mut service, &wakes)
                    .result
                    .unwrap_err()
                    .contains("unsupported")
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn cancellation_aborts_a_pending_request_and_completes_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pending", listener.local_addr().unwrap());
        let (arrived_sender, arrived) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            arrived_sender.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nlate",
            );
        });
        let (mut service, wakes) = service();
        service.submit(9, get(url));
        arrived.recv_timeout(Duration::from_secs(5)).unwrap();
        service.cancel(9);
        let completion = complete(&mut service, &wakes);
        assert_eq!(completion.id, 9);
        assert!(completion.result.unwrap_err().contains("cancelled"));
        release.send(()).unwrap();
        server.join().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(service.poll().next().is_none());
    }

    #[test]
    fn concurrent_http_finish_and_cancel_emit_one_completion_per_id() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/fast", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("accept test connection: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0; 1024];
                // Some requests are cancelled before their headers arrive.
                while bytes.len() < 4096 {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(length) => bytes.extend_from_slice(&chunk[..length]),
                    }
                    if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                        let _ = stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                        break;
                    }
                }
            }
        });
        let (mut service, wakes) = service();
        for id in 0..128 {
            service.submit(id, get(url.clone()));
            if id % 3 != 0 {
                thread::yield_now();
                service.cancel(id);
            }
        }
        let mut seen = std::collections::HashSet::new();
        for _ in 0..128 {
            let completion = complete(&mut service, &wakes);
            assert!(seen.insert(completion.id), "duplicate completion");
            match completion.result {
                Ok(response) => assert_eq!(response.status, 204),
                Err(error) => assert!(error.contains("cancelled"), "{error}"),
            }
        }
        // Cancelling a retired request also must not publish another result.
        for id in 0..128 {
            service.cancel(id);
        }
        thread::sleep(Duration::from_millis(100));
        assert!(service.poll().next().is_none());
        stop.store(true, Ordering::Relaxed);
        drop(service);
        server.join().unwrap();
    }

    #[test]
    fn compressed_http_entities_are_decoded_and_original_headers_are_preserved() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/encoded", listener.local_addr().unwrap());
        let cases = vec![
            (encoding_headers("gzip"), gzip(ENCODED_HTML.as_bytes())),
            (encoding_headers("br"), BROTLI_HTML.to_vec()),
            (encoding_headers("deflate"), zlib(ENCODED_HTML.as_bytes())),
            (
                encoding_headers("deflate"),
                raw_deflate(ENCODED_HTML.as_bytes()),
            ),
            (encoding_headers("gzip, br"), BROTLI_GZIP_HTML.to_vec()),
            (
                vec![
                    (String::from("content-encoding"), String::from("gzip")),
                    (String::from("content-encoding"), String::from("br")),
                ],
                BROTLI_GZIP_HTML.to_vec(),
            ),
            (
                encoding_headers("identity"),
                ENCODED_HTML.as_bytes().to_vec(),
            ),
        ];
        let expected: Vec<_> = cases
            .iter()
            .map(|(headers, body)| (headers.clone(), body.len()))
            .collect();
        let server = thread::spawn(move || {
            for (headers, body) in cases {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_request(&mut stream);
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n", body.len()).unwrap();
                for (name, value) in headers {
                    write!(stream, "{name}: {value}\r\n").unwrap();
                }
                stream.write_all(b"\r\n").unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let (mut service, wakes) = service();
        for (id, (headers, encoded_size)) in expected.into_iter().enumerate() {
            service.submit(id as u64, get(url.clone()));
            let response = complete(&mut service, &wakes).result.unwrap();
            assert_eq!(response.body, ENCODED_HTML.as_bytes());
            assert_eq!(response.final_url, url);
            assert!(
                response
                    .headers
                    .contains(&(String::from("content-length"), encoded_size.to_string()))
            );
            let actual_encodings: Vec<_> = response
                .headers
                .iter()
                .filter(|(name, _)| name == "content-encoding")
                .cloned()
                .collect();
            assert_eq!(actual_encodings, headers);
        }
        server.join().unwrap();
    }

    #[test]
    fn encoded_bytes_are_delivered_while_the_server_is_still_sending() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        let (delivered, wait_for_delivery) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(b"first").unwrap();
            encoder.flush().unwrap();
            stream.write_all(encoder.get_ref()).unwrap();
            let sent = encoder.get_ref().len();
            wait_for_delivery
                .recv_timeout(Duration::from_secs(5))
                .expect("the first part is decoded before the rest arrives");
            encoder.write_all(b" second").unwrap();
            stream
                .write_all(&encoder.finish().unwrap()[sent..])
                .unwrap();
        });
        let (mut service, wakes) = service();
        service.submit(1, get(url));
        assert!(matches!(
            next_event(&mut service, &wakes).result,
            Ok(NetworkEvent::Response(_))
        ));
        let mut body = Vec::new();
        while body != b"first" {
            let Ok(NetworkEvent::Data(bytes)) = next_event(&mut service, &wakes).result else {
                panic!("data before the end")
            };
            body.extend_from_slice(&bytes);
        }
        delivered.send(()).unwrap();
        loop {
            match next_event(&mut service, &wakes).result.unwrap() {
                NetworkEvent::Data(bytes) => body.extend_from_slice(&bytes),
                NetworkEvent::Finished => break,
                NetworkEvent::Response(_) => panic!("one response"),
            }
        }
        assert_eq!(body, b"first second");
        server.join().unwrap();
    }

    #[test]
    fn compression_is_offered_unless_the_request_chose_an_encoding_or_a_range() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/offer", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            (0..3)
                .map(|_| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let (_, headers, _) = read_request(&mut stream);
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .unwrap();
                    headers
                        .into_iter()
                        .filter(|header| header.to_ascii_lowercase().starts_with("accept-encoding:"))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        });
        let (mut service, wakes) = service();
        let headers = [
            vec![],
            vec![("Accept-Encoding", "identity")],
            vec![("Range", "bytes=0-1")],
        ];
        for (id, headers) in headers.into_iter().enumerate() {
            let mut request = get(url.clone());
            request.headers = headers
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            service.submit(id as u64, request);
            // An empty body needs no compressed stream.
            let response = complete(&mut service, &wakes).result.unwrap();
            assert!(response.body.is_empty());
        }
        assert_eq!(
            server.join().unwrap(),
            [
                vec![String::from("accept-encoding: gzip, deflate")],
                vec![String::from("accept-encoding: identity")],
                vec![],
            ]
        );
    }

    #[test]
    fn a_brotli_chunk_delivers_everything_it_encodes() {
        // 100000 times "a" and a short tail, in one compressed chunk.
        let body: [u8; 64] = [
            129, 106, 54, 12, 0, 242, 230, 48, 85, 67, 211, 157, 7, 98, 234, 186, 149, 193, 96,
            101, 225, 192, 6, 156, 16, 4, 28, 136, 196, 52, 128, 157, 45, 226, 62, 203, 47, 64, 27,
            201, 249, 16, 83, 46, 181, 253, 152, 230, 209, 185, 192, 209, 130, 177, 187, 219, 68,
            1, 155, 220, 247, 25, 77, 0,
        ];
        let mut decoder = EntityDecoder::new(&encoding_headers("br"), MAX_BODY_BYTES)
            .unwrap()
            .unwrap();
        let (last, first) = body.split_last().unwrap();
        let mut decoded = decoder.decode(first).unwrap();
        assert!(decoded.len() >= 100_000, "held back: {}", decoded.len());
        decoded.extend(decoder.decode(&[*last]).unwrap());
        decoded.extend(decoder.finish().unwrap());
        assert_eq!(decoded.len(), 100_046);
        assert!(decoded.ends_with(b"<b>xyz</b>"));
    }

    #[test]
    fn malformed_compressed_entities_and_unsupported_encodings_are_errors() {
        let gzip_body = gzip(ENCODED_HTML.as_bytes());
        let mut wrong_crc = gzip_body.clone();
        let crc_offset = wrong_crc.len() - 8;
        wrong_crc[crc_offset] ^= 1;
        let mut gzip_trailing = gzip_body.clone();
        gzip_trailing.push(0);
        let mut zlib_bad_checksum = zlib(ENCODED_HTML.as_bytes());
        *zlib_bad_checksum.last_mut().unwrap() ^= 1;
        let mut raw_trailing = raw_deflate(ENCODED_HTML.as_bytes());
        raw_trailing.push(0);
        let mut brotli_trailing = BROTLI_HTML.to_vec();
        brotli_trailing.push(0);
        for (encoding, body) in [
            ("gzip", gzip_body[..gzip_body.len() - 1].to_vec()),
            ("gzip", wrong_crc),
            ("gzip", gzip_trailing),
            ("deflate", zlib_bad_checksum),
            ("deflate", raw_trailing),
            ("br", BROTLI_HTML[..BROTLI_HTML.len() - 1].to_vec()),
            ("br", brotli_trailing),
            ("zstd", ENCODED_HTML.as_bytes().to_vec()),
        ] {
            assert!(
                decode_entity(&encoding_headers(encoding), body, MAX_BODY_BYTES).is_err(),
                "{encoding}"
            );
        }
        for encoding in ["gzip,,br", ", gzip, br ,"] {
            assert_eq!(
                decode_entity(
                    &encoding_headers(encoding),
                    BROTLI_GZIP_HTML.to_vec(),
                    MAX_BODY_BYTES
                )
                .unwrap(),
                ENCODED_HTML.as_bytes(),
                "{encoding}"
            );
        }
        // A nonstandard large-window Brotli stream generated with LGWIN=25.
        let large_window = vec![
            17, 89, 120, 0, 224, 55, 82, 178, 150, 103, 234, 64, 66, 202, 80, 205, 227, 3, 55, 174,
            17, 80, 4, 22, 97, 36, 1, 48, 128, 140, 43, 228, 136, 109, 2,
        ];
        assert!(decode_entity(&encoding_headers("br"), large_window, MAX_BODY_BYTES).is_err());
    }

    #[test]
    fn decoded_size_and_nesting_are_bounded_and_gzip_members_are_validated() {
        let plain = vec![b'a'; 4096];
        let compressed = gzip(&plain);
        assert!(compressed.len() < 128);
        assert!(decode_entity(&encoding_headers("gzip"), compressed.clone(), 128).is_err());
        assert_eq!(
            decode_entity(&encoding_headers("gzip"), compressed, plain.len()).unwrap(),
            plain
        );
        let mut members = gzip(&ENCODED_HTML.as_bytes()[..5]);
        members.extend_from_slice(&gzip(&ENCODED_HTML.as_bytes()[5..]));
        assert_eq!(
            decode_entity(&encoding_headers("gzip"), members.clone(), MAX_BODY_BYTES).unwrap(),
            ENCODED_HTML.as_bytes()
        );
        *members.last_mut().unwrap() ^= 1;
        assert!(decode_entity(&encoding_headers("gzip"), members, MAX_BODY_BYTES).is_err());
        let layers = std::iter::repeat_n("identity", MAX_CONTENT_ENCODINGS + 1)
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            decode_entity(
                &encoding_headers(&layers),
                ENCODED_HTML.as_bytes().to_vec(),
                MAX_BODY_BYTES
            )
            .is_err()
        );
    }

    #[test]
    fn head_and_not_modified_responses_do_not_decode_a_missing_entity() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/no-entity", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (request, _, _) = read_request(&mut stream);
            assert!(request.starts_with("HEAD "));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 100000000\r\nConnection: close\r\n\r\n").unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            stream.write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Encoding: br\r\nContent-Length: 100000000\r\nConnection: close\r\n\r\n").unwrap();
        });
        let (mut service, wakes) = service();
        let mut request = get(url.clone());
        request.method = String::from("HEAD");
        service.submit(1, request);
        let response = complete(&mut service, &wakes).result.unwrap();
        assert_eq!(response.status, 200);
        assert!(response.body.is_empty());
        service.submit(2, get(url));
        let response = complete(&mut service, &wakes).result.unwrap();
        assert_eq!(response.status, 304);
        assert!(response.body.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn invalid_method_and_header_values_are_not_sent() {
        let (mut service, wakes) = service();
        let mut request = get("http://127.0.0.1:9/");
        request.method = String::from("bad method");
        service.submit(1, request);
        assert!(
            complete(&mut service, &wakes)
                .result
                .unwrap_err()
                .contains("invalid HTTP method")
        );
        let mut request = get("http://127.0.0.1:9/");
        request.headers.push((
            String::from("X-Test"),
            String::from("injected\r\nHeader: value"),
        ));
        service.submit(2, request);
        assert!(
            complete(&mut service, &wakes)
                .result
                .unwrap_err()
                .contains("invalid request header value")
        );
    }
}
