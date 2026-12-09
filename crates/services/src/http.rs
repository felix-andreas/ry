//! The HTTP and HTTPS client behind `url()`, `download.file(method = "libcurl")` and
//! `curlGetHeaders()`. GNU R uses libcurl; ry uses a blocking `reqwest` client with the
//! platform's root certificates and the standard proxy variables, and reports failures in
//! libcurl's words because R code and tests match on them. The interpreter calls it through
//! `interp::http`.

use {
    hyper::ext::ReasonPhrase,
    interp::{
        envir::get_option,
        help_server,
        http::{FetchError, Opened, Status, status_text},
        unwind::request_interrupt,
        values::first_string,
    },
    reqwest::{
        Method, Version,
        blocking::{Client, Response},
        redirect::Policy,
    },
    std::{
        borrow::Cow,
        io::Read,
        sync::{
            OnceLock,
            mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
        },
        time::Duration,
    },
};

/// The URL as libcurl prints it: parsed and normalized, so a bare host gains its trailing slash.
pub fn normalized(url: &str) -> String {
    reqwest::Url::parse(url).map_or_else(|_| url.to_owned(), |parsed| parsed.to_string())
}

/// The host name in `url`, when it parses as a URL that has one.
pub fn host(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
}

/// What the response headers declared.
struct Head {
    content_type: Option<String>,
    content_length: Option<u64>,
}

/// A response body that a transfer thread reads and passes on in chunks.
struct Body {
    /// The chunks still to come; `None` once the body ended or failed.
    chunks: Option<Receiver<Result<Vec<u8>, FetchError>>>,
    pending: Vec<u8>,
    offset: usize,
}

impl Read for Body {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.offset == self.pending.len() {
            let Some(chunks) = &self.chunks else {
                return Ok(0);
            };
            let failure = match receive(chunks) {
                Some(Ok(chunk)) => {
                    self.pending = chunk;
                    self.offset = 0;
                    continue;
                }
                Some(Err(failure)) => failure,
                None => {
                    self.chunks = None;
                    return Ok(0);
                }
            };
            self.chunks = None;
            // R code reports libcurl's description, as GNU R does.
            return Err(std::io::Error::other(match failure {
                FetchError::Transport { message, .. } => message.to_owned(),
                FetchError::Status(status) => status_text(status),
            }));
        }
        let available = &self.pending[self.offset..];
        let count = available.len().min(buffer.len());
        buffer[..count].copy_from_slice(&available[..count]);
        self.offset += count;
        Ok(count)
    }
}

/// GETs `url` with the extra request `headers` (each `"Name: value"`), following redirects,
/// returning once the response headers arrive. A thread of its own sends the request and then
/// reads the body a few chunks ahead of the reader, stopping once the reader drops it: the
/// blocking client runs an async runtime inside, which must not nest in one the embedding
/// program may already be running on the caller's thread.
pub fn open(url: &str, headers: &[String]) -> Result<Opened, FetchError> {
    let agent = user_agent();
    let (head_sender, head_receiver) = sync_channel(1);
    let (chunk_sender, chunk_receiver) = sync_channel(BODY_CHUNKS_AHEAD);
    let url = url.to_owned();
    let headers = headers.to_vec();
    let spawned = std::thread::Builder::new()
        .name("ry-http".to_owned())
        .spawn(move || {
            let response = match respond(&url, &headers, agent.as_deref()) {
                Ok((head, response)) => {
                    if head_sender.send(Ok(head)).is_err() {
                        return;
                    }
                    response
                }
                Err(failure) => {
                    // The reader is gone when the send fails, so nobody needs the failure.
                    drop(head_sender.send(Err(failure)));
                    return;
                }
            };
            stream_body(response, &chunk_sender);
        });
    if let Err(failure) = spawned {
        return Err(FetchError::Transport {
            code: 2,
            message: "Failed initialization",
            detail: failure.to_string(),
        });
    }
    let head = receive(&head_receiver).unwrap_or_else(|| {
        Err(FetchError::Transport {
            code: 2,
            message: "Failed initialization",
            detail: "the transfer thread stopped unexpectedly".to_owned(),
        })
    })?;
    Ok(Opened {
        content_type: head.content_type,
        content_length: head.content_length,
        body: Box::new(Body {
            chunks: Some(chunk_receiver),
            pending: Vec::new(),
            offset: 0,
        }),
    })
}

/// How many chunks the transfer thread reads ahead of the connection.
const BODY_CHUNKS_AHEAD: usize = 4;

/// The size of a chunk the transfer thread reads.
const BODY_CHUNK: usize = 64 * 1024;

/// Sends the request and checks its final status.
fn respond(
    url: &str,
    headers: &[String],
    agent: Option<&str>,
) -> Result<(Head, Response), FetchError> {
    let response = send(client(true)?, Method::GET, url, headers, agent, None)?;
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        return Err(FetchError::Status(Status {
            code: status.as_u16(),
            reason: status.canonical_reason(),
        }));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let content_length = response.content_length();
    Ok((
        Head {
            content_type,
            content_length,
        },
        response,
    ))
}

/// Reads the body into chunks until it ends, fails, or the reader is gone.
fn stream_body(mut response: Response, chunks: &SyncSender<Result<Vec<u8>, FetchError>>) {
    loop {
        let mut chunk = vec![0; BODY_CHUNK];
        let sent = match response.read(&mut chunk) {
            Ok(0) => return,
            Ok(count) => {
                chunk.truncate(count);
                chunks.send(Ok(chunk))
            }
            Err(failure) => {
                let failure = match failure.into_inner() {
                    Some(inner) => match inner.downcast::<reqwest::Error>() {
                        Ok(failure) => transport(*failure),
                        Err(other) => receiving(other.to_string()),
                    },
                    None => receiving("the connection failed".to_owned()),
                };
                // Whether or not the reader is still there, the transfer ends here.
                drop(chunks.send(Err(failure)));
                return;
            }
        };
        if sent.is_err() {
            return;
        }
    }
}

/// libcurl's failure while a body arrives.
fn receiving(detail: String) -> FetchError {
    FetchError::Transport {
        code: 56,
        message: "Failure when receiving data from the peer",
        detail,
    }
}

/// The next message from a transfer thread, or `None` once it has stopped. Meanwhile the
/// caller answers the help server's requests, as GNU R's libcurl loop runs R's event loop, so a
/// session can read pages from its own help server.
fn receive<T>(receiver: &Receiver<T>) -> Option<T> {
    loop {
        if !help_server::running() {
            return receiver.recv().ok();
        }
        match receiver.recv_timeout(Duration::from_millis(5)) {
            Ok(message) => return Some(message),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {
                // SAFETY: transfers are read from R calls on the interpreter's thread, where
                // GNU R runs event handlers too.
                if unsafe { help_server::wait_and_serve(Duration::ZERO) }.is_err() {
                    // The transfer cannot be cut short from here, so the Ctrl-C waits for the
                    // next interrupt check after it.
                    request_interrupt();
                }
            }
        }
    }
}

/// The response headers of `url` as libcurl reports them: for every hop, the status line, one
/// `Name: value` line per header and a blank line, each ending in CRLF, and the final status.
pub fn header_lines(
    url: &str,
    follow: bool,
    timeout: Option<Duration>,
) -> Result<(Vec<String>, u16), FetchError> {
    let agent = user_agent();
    on_transfer_thread(|| header_lines_here(url, follow, agent.as_deref(), timeout))
}

fn header_lines_here(
    url: &str,
    follow: bool,
    agent: Option<&str>,
    timeout: Option<Duration>,
) -> Result<(Vec<String>, u16), FetchError> {
    let mut lines = Vec::new();
    let mut current = url.to_owned();
    // libcurl's default limit on followed redirects in GNU R's configuration.
    for _ in 0..20 {
        // libcurl asks with HEAD, as GNU R sets `CURLOPT_NOBODY`.
        let response = send(client(false)?, Method::HEAD, &current, &[], agent, timeout)?;
        let status = response.status();
        let version = match response.version() {
            Version::HTTP_09 => "HTTP/0.9",
            Version::HTTP_10 => "HTTP/1.0",
            Version::HTTP_2 => "HTTP/2",
            Version::HTTP_3 => "HTTP/3",
            _ => "HTTP/1.1",
        };
        // HTTP/2 has no reason phrase, so libcurl prints the code followed by a space. An
        // HTTP/1 server's own phrase is kept when it differs from the standard one.
        let reason = if response.version() >= Version::HTTP_2 {
            Cow::Borrowed("")
        } else if let Some(phrase) = response.extensions().get::<ReasonPhrase>() {
            String::from_utf8_lossy(phrase.as_bytes())
        } else {
            Cow::Borrowed(status.canonical_reason().unwrap_or(""))
        };
        lines.push(format!("{version} {} {reason}\r\n", status.as_u16()));
        for (name, value) in response.headers() {
            lines.push(format!(
                "{name}: {}\r\n",
                String::from_utf8_lossy(value.as_bytes())
            ));
        }
        lines.push("\r\n".to_owned());
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| response.url().join(location).ok());
        match location {
            Some(next) if follow && status.is_redirection() => current = next.to_string(),
            _ => return Ok((lines, status.as_u16())),
        }
    }
    Err(FetchError::Transport {
        code: 47,
        message: "Number of redirects hit maximum amount",
        detail: "Maximum (20) redirects followed".to_owned(),
    })
}

/// Runs a whole transfer on a thread of its own, for the reason [`open`] gives, while the
/// caller answers the help server's requests.
fn on_transfer_thread<T: Send>(
    transfer: impl FnOnce() -> Result<T, FetchError> + Send,
) -> Result<T, FetchError> {
    let (sender, receiver) = sync_channel(1);
    std::thread::scope(|scope| {
        let thread = scope.spawn(move || {
            // The receiver outlives the scope, so the send cannot fail.
            drop(sender.send(transfer()));
        });
        let received = receive(&receiver);
        // Joining here keeps a panicked transfer from unwinding into the caller.
        thread.join().ok().and(received)
    })
    .unwrap_or_else(|| {
        Err(FetchError::Transport {
            code: 2,
            message: "Failed initialization",
            detail: "the transfer thread stopped unexpectedly".to_owned(),
        })
    })
}

/// One client per redirect policy for the whole session, so connections are reused.
fn client(follow: bool) -> Result<&'static Client, FetchError> {
    static FOLLOWING: OnceLock<Result<Client, String>> = OnceLock::new();
    static SINGLE: OnceLock<Result<Client, String>> = OnceLock::new();
    let (cell, policy) = if follow {
        (&FOLLOWING, Policy::limited(20))
    } else {
        (&SINGLE, Policy::none())
    };
    let built = cell.get_or_init(|| {
        Client::builder()
            .redirect(policy)
            .user_agent(concat!("R (ry ", env!("CARGO_PKG_VERSION"), ")"))
            .build()
            .map_err(|failure| failure.to_string())
    });
    built.as_ref().map_err(|detail| FetchError::Transport {
        code: 2,
        message: "Failed initialization",
        detail: detail.clone(),
    })
}

/// `getOption("HTTPUserAgent")`, which GNU R's libcurl transfers send on every request. It is
/// read on the caller's thread, where the R session lives.
fn user_agent() -> Option<String> {
    // SAFETY: called from the R thread, before the transfer thread starts.
    unsafe { first_string(get_option("HTTPUserAgent")) }.map(Cow::into_owned)
}

fn send(
    client: &'static Client,
    method: Method,
    url: &str,
    headers: &[String],
    agent: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Response, FetchError> {
    let mut request = client.request(method, url);
    // A `User-Agent` among the request's own headers replaces the option's, as in libcurl.
    let explicit_agent = headers.iter().any(|header| {
        header
            .split_once(':')
            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("user-agent"))
    });
    if let Some(agent) = agent.filter(|_| !explicit_agent) {
        request = request.header(reqwest::header::USER_AGENT, agent);
    }
    for header in headers {
        if let Some((name, value)) = header.split_once(':') {
            request = request.header(name.trim(), value.trim());
        }
    }
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    request.send().map_err(transport)
}

/// Maps a client error to the libcurl code and description GNU R would have reported.
fn transport(failure: reqwest::Error) -> FetchError {
    let mut detail = failure.to_string();
    let mut source = std::error::Error::source(&failure);
    while let Some(cause) = source {
        detail = cause.to_string();
        source = cause.source();
    }
    let lowered = detail.to_lowercase();
    let (code, message) = if failure.is_builder() {
        (3, "URL using bad/illegal format or missing URL")
    } else if failure.is_timeout() {
        (28, "Timeout was reached")
    } else if lowered.contains("dns")
        || lowered.contains("resolve")
        || lowered.contains("name or service not known")
    {
        (6, "Couldn't resolve host name")
    } else if lowered.contains("certificate") || lowered.contains("tls") {
        (60, "SSL peer certificate or SSH remote key was not OK")
    } else if failure.is_connect() {
        (7, "Couldn't connect to server")
    } else if lowered.contains("end of file before message length")
        || lowered.contains("unexpected eof")
    {
        (18, "Transferred a partial file")
    } else {
        (56, "Failure when receiving data from the peer")
    };
    FetchError::Transport {
        code,
        message,
        detail,
    }
}
