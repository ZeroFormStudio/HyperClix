//! Async HTTPS (OpenSSL TLS 1.2+ + `hyper` 1.x) file server for dragging files into phone apps.
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    net::Ipv4Addr,
    os::unix::fs::FileExt,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Frame, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use openssl::ssl::{Ssl, SslAcceptor, SslMethod, SslVersion};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};
use tokio_openssl::SslStream;

use crate::{
    Result,
    protocol::messages::files::{ResourceEntry, resource_list},
    session::{Channel, Session},
};

struct Resource {
    file: File,
    name: String,
    size: u64,
    complete: AtomicBool,
}

struct Shared {
    files: BTreeMap<String, Arc<Resource>>,
    bytes: AtomicU64,
    completed: AtomicUsize,
    screen_id: u32,
}

pub(crate) struct ResourceServer {
    shared: Arc<Shared>,
    port: u16,
    address: Ipv4Addr,
    stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<Result<()>>>,
}

impl ResourceServer {
    pub(crate) async fn start(
        session: &Session,
        channel: &Channel,
        screen_id: u32,
        paths: Vec<PathBuf>,
    ) -> Result<Self> {
        let mut files = BTreeMap::new();
        for path in paths {
            let file = File::open(&path).context("failed to open dropped file")?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_file(),
                "dropping into an app currently requires regular files"
            );
            let name = path
                .file_name()
                .context("dropped file has no filename")?
                .to_string_lossy()
                .into_owned();
            files.insert(
                uuid::Uuid::new_v4().simple().to_string(),
                Arc::new(Resource {
                    file,
                    name,
                    size: metadata.len(),
                    complete: AtomicBool::new(false),
                }),
            );
        }
        let local_ip = channel.local_ip();
        let bind_iface = channel
            .bind_iface()
            .map(str::to_owned)
            .or_else(|| session.bind_iface_for_link(channel.link_kind()));
        let listener = hyperclix_media::net::bind_tcp_listener(local_ip, 0, bind_iface.as_deref())?;
        let port = listener.local_addr()?.port();
        let mut tls = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server())?;
        tls.set_min_proto_version(Some(SslVersion::TLS1_2))?;
        tls.set_certificate(&session.account().cert3)?;
        tls.set_private_key(&session.account().pkey)?;
        tls.add_extra_chain_cert(session.account().cert2.clone())?;
        tls.check_private_key()?;
        let tls = Arc::new(tls.build());
        let shared = Arc::new(Shared {
            files,
            bytes: AtomicU64::new(0),
            completed: AtomicUsize::new(0),
            screen_id,
        });
        let (stop, mut stopped) = watch::channel(false);
        let peer_ip = channel.peer_ip();
        let state = shared.clone();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stopped.changed() => break,
                    accepted = listener.accept() => {
                        let (socket, peer) = accepted?;
                        if peer.ip() != std::net::IpAddr::V4(peer_ip) {
                            continue;
                        }
                        let state = state.clone();
                        let tls = tls.clone();
                        let mut conn_stop = stopped.clone();
                        connections.spawn(async move {
                            let res = tokio::select! {
                                r = serve_connection(socket, tls, state.clone()) => r,
                                _ = conn_stop.changed() => Ok(()),
                            };
                            if let Err(error) = res {
                                tracing::info!(
                                    "[app-drop screen={}] resource request failed: {error:#}",
                                    state.screen_id
                                );
                            }
                        });
                    }
                    Some(_) = connections.join_next() => {}
                }
            }
            drop(listener);
            connections.abort_all();
            while connections.join_next().await.is_some() {}
            Ok(())
        });
        tracing::info!(
            "[app-drop screen={screen_id}] resource server started: port={port} files={}",
            shared.files.len()
        );
        Ok(Self {
            shared,
            port,
            address: local_ip,
            stop,
            task: Some(task),
        })
    }

    pub(crate) fn clip_data(&self) -> Vec<u8> {
        let entries: Vec<ResourceEntry> = self
            .shared
            .files
            .iter()
            .map(|(id, file)| ResourceEntry {
                url: format!(
                    "https://{}:{}/api/1.0/file?id={id}",
                    self.address, self.port
                ),
                name: file.name.clone(),
                size: file.size,
            })
            .collect();
        resource_list(&entries)
    }

    pub(crate) async fn close(mut self) -> Result<(usize, usize, u64)> {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            task.await??;
        }
        Ok((
            self.shared.files.len(),
            self.shared.completed.load(Ordering::Relaxed),
            self.shared.bytes.load(Ordering::Relaxed),
        ))
    }
}

impl Drop for ResourceServer {
    fn drop(&mut self) {
        if self.task.is_some() {
            self.stop.send_replace(true);
        }
    }
}

async fn serve_connection(
    socket: tokio::net::TcpStream,
    tls: Arc<SslAcceptor>,
    shared: Arc<Shared>,
) -> Result<()> {
    let ssl = Ssl::new(tls.context()).context("failed to initialize TLS context")?;
    let mut tls_stream = SslStream::new(ssl, socket).context("failed to construct TLS stream")?;
    tokio::time::timeout(Duration::from_secs(30), Pin::new(&mut tls_stream).accept())
        .await
        .context("dropped-file TLS handshake timed out")?
        .context("dropped-file TLS handshake failed")?;

    let io = TokioIo::new(tls_stream);
    let svc = service_fn(move |req: Request<Incoming>| {
        let shared = shared.clone();
        async move { Ok::<_, hyper::Error>(handle_request(&req, shared)) }
    });
    http1::Builder::new()
        .keep_alive(false)
        .serve_connection(io, svc)
        .await
        .context("dropped-file HTTP/1.1 server error")?;
    Ok(())
}

type RespBody = BoxBody<Bytes, io::Error>;

fn empty_response(status: StatusCode) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, 0)
        .body(
            Empty::<Bytes>::new()
                .map_err(|never| match never {})
                .boxed(),
        )
        .unwrap()
}

fn handle_request(req: &Request<Incoming>, shared: Arc<Shared>) -> Response<RespBody> {
    let method = req.method();
    if method != Method::GET && method != Method::HEAD {
        return empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }

    let path = req.uri().path();
    if path != "/file" && path != "/api/1.0/file" {
        return empty_response(StatusCode::NOT_FOUND);
    }

    let id = req
        .uri()
        .query()
        .and_then(|q| {
            q.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == "id").then_some(v)
            })
        })
        .unwrap_or_default();
    let Some(resource) = shared.files.get(id).cloned() else {
        return empty_response(StatusCode::NOT_FOUND);
    };

    let (start, length, partial) = match req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
    {
        Some(range_header) => match parse_byte_range(range_header, resource.size) {
            Some((start, length)) => (start, length, true),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_LENGTH, 0)
                    .header(header::CONTENT_RANGE, format!("bytes */{}", resource.size))
                    .body(
                        Empty::<Bytes>::new()
                            .map_err(|never| match never {})
                            .boxed(),
                    )
                    .unwrap();
            }
        },
        None => (0, resource.size, false),
    };

    let mut builder = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_LENGTH, length)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes");
    if partial {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{}", start + length - 1, resource.size),
        );
    }

    if method == Method::HEAD {
        return builder
            .body(
                Empty::<Bytes>::new()
                    .map_err(|never| match never {})
                    .boxed(),
            )
            .unwrap();
    }

    let (tx, rx) = mpsc::channel::<io::Result<Frame<Bytes>>>(4);
    tokio::task::spawn_blocking(move || {
        stream_file_range(&resource, &shared, start, length, &tx);
    });
    builder.body(ChannelBody(rx).boxed()).unwrap()
}

fn stream_file_range(
    resource: &Resource,
    shared: &Shared,
    start: u64,
    length: u64,
    tx: &mpsc::Sender<io::Result<Frame<Bytes>>>,
) {
    let mut sent = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    while sent < length {
        let wanted = (length - sent).min(buf.len() as u64) as usize;
        match resource.file.read_at(&mut buf[..wanted], start + sent) {
            Ok(0) => {
                let _ = tx.blocking_send(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "dropped file was truncated during transfer",
                )));
                return;
            }
            Ok(count) => {
                sent += count as u64;
                shared.bytes.fetch_add(count as u64, Ordering::Relaxed);
                if tx
                    .blocking_send(Ok(Frame::data(Bytes::copy_from_slice(&buf[..count]))))
                    .is_err()
                {
                    return;
                }
            }
            Err(err) => {
                let _ = tx.blocking_send(Err(err));
                return;
            }
        }
    }
    if start == 0 && length == resource.size && !resource.complete.swap(true, Ordering::AcqRel) {
        shared.completed.fetch_add(1, Ordering::Relaxed);
    }
    tracing::info!(
        "[app-drop screen={}] resource served: bytes={sent} completed_files={}/{}",
        shared.screen_id,
        shared.completed.load(Ordering::Relaxed),
        shared.files.len()
    );
}

struct ChannelBody(mpsc::Receiver<io::Result<Frame<Bytes>>>);

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        self.0.poll_recv(cx)
    }
}

fn parse_byte_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let range = header.trim().strip_prefix("bytes=")?;
    let (start_s, end_s) = range.split_once('-')?;
    let (start, end) = if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 || size == 0 {
            return None;
        }
        (size.saturating_sub(suffix), size - 1)
    } else {
        let start: u64 = start_s.parse().ok()?;
        let end = if end_s.is_empty() {
            size.checked_sub(1)?
        } else {
            end_s.parse::<u64>().ok()?
        };
        (start, end)
    };
    if start >= size || end < start || end >= size {
        return None;
    }
    Some((start, end - start + 1))
}

#[cfg(test)]
mod tests {
    use super::parse_byte_range;

    #[test]
    fn parses_standard_and_suffix_http_ranges() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 100)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 500)));
        assert_eq!(parse_byte_range("bytes=-200", 1000), Some((800, 200)));
        assert_eq!(parse_byte_range("bytes=1000-1001", 1000), None);
        assert_eq!(parse_byte_range("bytes=10-5", 1000), None);
        assert_eq!(parse_byte_range("items=0-1", 1000), None);
    }
}
