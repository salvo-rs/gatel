use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder, ZstdDecoder};
use futures_util::TryStreamExt;
use salvo_core::http::{ReqBody, StatusCode};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, ReadBuf};
use tokio_util::io::StreamReader;

pub(super) struct Decoded {
    pub data: Vec<u8>,
    pub _permit: tokio::sync::OwnedSemaphorePermit,
}
impl AsRef<[u8]> for Decoded {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

struct LookaheadReader<S> {
    inner: StreamReader<S, bytes::Bytes>,
    queued: VecDeque<bytes::Bytes>,
    seen: Arc<AtomicU64>,
}

impl<S> LookaheadReader<S>
where
    S: futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Unpin,
{
    async fn ensure_seen(&mut self, required: u64) -> std::io::Result<bool> {
        while self.seen.load(Ordering::Relaxed) < required {
            let buf = self.inner.fill_buf().await?;
            if buf.is_empty() {
                return Ok(false);
            }
            let len = buf.len();
            self.queued.push_back(bytes::Bytes::copy_from_slice(buf));
            self.inner.consume(len);
        }
        Ok(true)
    }
}

impl<S> AsyncBufRead for LookaheadReader<S>
where
    S: futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Unpin,
{
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<&[u8]>> {
        let this = self.get_mut();
        while this.queued.front().is_some_and(bytes::Bytes::is_empty) {
            this.queued.pop_front();
        }
        if let Some(front) = this.queued.front() {
            return Poll::Ready(Ok(front.as_ref()));
        }
        Pin::new(&mut this.inner).poll_fill_buf(cx)
    }

    fn consume(self: Pin<&mut Self>, amt: usize) {
        let this = self.get_mut();
        if let Some(front) = this.queued.front_mut() {
            let _ = front.split_to(amt);
            if front.is_empty() {
                this.queued.pop_front();
            }
        } else {
            Pin::new(&mut this.inner).consume(amt);
        }
    }
}

impl<S> AsyncRead for LookaheadReader<S>
where
    S: futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let available = match self.as_mut().poll_fill_buf(cx) {
            Poll::Ready(Ok(slice)) => slice,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        };
        let to_copy = available.len().min(buf.remaining());
        buf.put_slice(&available[..to_copy]);
        self.consume(to_copy);
        Poll::Ready(Ok(()))
    }
}

pub(super) async fn decode(
    input: ReqBody,
    encoding: &str,
    config: &super::Config,
) -> Result<Vec<u8>, StatusCode> {
    let seen = Arc::new(AtomicU64::new(0));
    let slice_seen = seen.clone();
    let frame_counted = Arc::new(AtomicU64::new(0));
    let max = config.max_encoded.bytes();
    let stream = http_body_util::BodyStream::new(input)
        .map_err(std::io::Error::other)
        .and_then(move |frame| {
            let result = match frame.into_data() {
                Ok(bytes) => {
                    let count = frame_counted.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    if bytes.len() as u64 > max.saturating_sub(count) {
                        Err(std::io::Error::other(gatel_plugin_runtime::BodyTooLarge {
                            limit: max,
                        }))
                    } else {
                        Ok(bytes)
                    }
                }
                Err(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "encoded request trailers are unsupported",
                )),
            };
            futures_util::future::ready(result)
        });
    // A decoder can consume many empty members without producing output.
    // Bound each input slice and yield there too, not only after output, so
    // one ready body/frame cannot monopolize a runtime thread until EOF.
    let stream = stream
        .map_ok(move |bytes| {
            let slice_seen = slice_seen.clone();
            futures_util::stream::unfold((bytes, slice_seen), |(mut bytes, slice_seen)| async move {
                tokio::task::yield_now().await;
                if bytes.is_empty() {
                    None
                } else {
                    let chunk = bytes.split_to(bytes.len().min(8192));
                    slice_seen.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    Some((Ok::<_, std::io::Error>(chunk), (bytes, slice_seen)))
                }
            })
        })
        .try_flatten();
    let reader = LookaheadReader {
        inner: StreamReader::new(Box::pin(stream)),
        queued: VecDeque::new(),
        seen: seen.clone(),
    };
    macro_rules! run {
        ($decoder:expr) => {{
            let mut decoder = $decoder;
            decoder.multiple_members(true);
            let mut output = Vec::new();
            let mut chunk = [0; 8192];
            loop {
                let size = decoder.read(&mut chunk).await.map_err(classify)?;
                if size == 0 {
                    break;
                }
                if size as u64 > config.max_decoded.bytes().saturating_sub(output.len() as u64) {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                let next_decoded = (output.len() as u64).saturating_add(size as u64);
                let required_encoded = next_decoded.div_ceil(config.max_ratio as u64);
                if required_encoded > config.max_encoded.bytes() {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                if seen.load(Ordering::Relaxed) < required_encoded
                    && !decoder
                        .get_mut()
                        .ensure_seen(required_encoded)
                        .await
                        .map_err(classify)?
                {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                output.extend_from_slice(&chunk[..size]);
                tokio::task::yield_now().await;
            }
            // Never silently ignore a trailing member or unread input frames.
            if decoder.into_inner().read(&mut [0]).await.map_err(classify)? != 0 {
                return Err(StatusCode::BAD_REQUEST);
            }
            if seen.load(Ordering::Relaxed) == 0 {
                return Err(StatusCode::BAD_REQUEST);
            }
            if output.len() as u64
                > seen
                    .load(Ordering::Relaxed)
                    .saturating_mul(config.max_ratio as u64)
            {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            Ok(output)
        }};
    }
    match encoding {
        "gzip" => run!(GzipDecoder::new(reader)),
        "br" => run!(BrotliDecoder::new(reader)),
        "zstd" => run!(ZstdDecoder::with_params(
            reader,
            &[async_compression::codecs::zstd::params::DParameter::window_log_max(23)]
        )),
        "deflate" => run!(ZlibDecoder::new(reader)),
        _ => Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
}
fn classify(error: std::io::Error) -> StatusCode {
    if gatel_plugin_runtime::BodyTooLarge::find(&error).is_some() {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    }
}
