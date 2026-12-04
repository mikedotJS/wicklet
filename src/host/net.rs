//! Outbound `fetch` (allowlisted) and shared HTTP body types.

use anyhow::{anyhow, bail, Context as _, Result};
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Empty, Full, StreamBody};
use hyper::body::{Body, Bytes, Frame};
use std::time::Duration;
use tokio::sync::mpsc;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type BoxBody = UnsyncBoxBody<Bytes, BoxError>;

pub fn empty() -> BoxBody {
    Empty::new().map_err(|never| match never {}).boxed_unsync()
}

pub fn full(bytes: impl Into<Bytes>) -> BoxBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

pub fn boxed<B>(body: B) -> BoxBody
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    body.map_err(Into::into).boxed_unsync()
}

/// Next data chunk, skipping trailers.
pub async fn next_chunk(body: &mut BoxBody) -> Result<Option<Bytes>> {
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.map_err(|e| anyhow!("body error: {e}"))?.into_data() {
            if !data.is_empty() {
                return Ok(Some(data));
            }
        }
    }
    Ok(None)
}

/// Reads and discards a body nobody wants: dropping it instead resets a client
/// that is still uploading. Bounded in time and size.
pub async fn drain(mut body: BoxBody) {
    let read = async {
        let mut left = 64usize << 20;
        while let Ok(Some(chunk)) = next_chunk(&mut body).await {
            let Some(rest) = left.checked_sub(chunk.len()) else {
                break;
            };
            left = rest;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), read).await;
}

/// Fails a body whose sender is too slow: it may keep the reader waiting
/// `grace`, plus one second per 16 KiB received. Time the reader spends not
/// reading does not count, and trickling does not reset anything.
pub fn paced(body: BoxBody, grace: Duration) -> BoxBody {
    let state = Some((body, grace));
    let frames = futures_util::stream::unfold(state, |state| async move {
        let (mut body, budget) = state?;
        let waiting = tokio::time::Instant::now();
        match tokio::time::timeout(budget, body.frame()).await {
            Ok(Some(frame)) => {
                let size = frame
                    .as_ref()
                    .ok()
                    .and_then(|f| f.data_ref())
                    .map_or(0, Bytes::len);
                let earned = Duration::from_secs_f64(size as f64 / (16.0 * 1024.0));
                let left = budget.saturating_sub(waiting.elapsed()) + earned;
                Some((frame, Some((body, left))))
            }
            Ok(None) => None,
            Err(_) => Some((Err(BoxError::from("body read timed out")), None)),
        }
    });
    // `unfold` panics when polled after its end; `fuse` does not.
    boxed(StreamBody::new(Box::pin(frames.fuse())))
}

/// Reads up to `limit` bytes ahead. A body that ends within them comes back
/// whole; a longer one comes back as what was read followed by the rest.
pub async fn read_ahead(mut body: BoxBody, limit: usize) -> Result<BoxBody> {
    let mut head = Vec::new();
    while head.len() <= limit {
        let Some(chunk) = next_chunk(&mut body).await? else {
            return Ok(full(head));
        };
        head.extend_from_slice(&chunk);
    }
    let head = futures_util::stream::once(async { Ok(Frame::data(Bytes::from(head))) });
    let rest = http_body_util::BodyStream::new(body);
    Ok(boxed(StreamBody::new(head.chain(rest))))
}

/// A body fed through a channel.
pub fn channel(rx: mpsc::Receiver<Result<Frame<Bytes>, BoxError>>) -> BoxBody {
    let frames = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|frame| (frame, rx))
    });
    boxed(StreamBody::new(Box::pin(frames.fuse())))
}

/// Header values travel as byte strings (one char per byte), as in Fetch.
pub fn header_text(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

pub fn header_value(text: &str) -> Result<hyper::header::HeaderValue> {
    let bytes = text
        .chars()
        .map(|c| u8::try_from(u32::from(c)).context("header value is not a byte string"))
        .collect::<Result<Vec<u8>>>()?;
    Ok(hyper::header::HeaderValue::from_bytes(&bytes)?)
}

pub fn is_hop_header(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "content-length"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn allowed(allow: &[String], url: &reqwest::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| {
            let host = host.trim_matches(['[', ']']);
            allow.iter().any(|a| a.eq_ignore_ascii_case(host))
        })
}

#[derive(Clone)]
pub struct Outbound {
    follow: reqwest::Client,
    manual: reqwest::Client,
    allow: std::sync::Arc<[String]>,
    max_response: usize,
}

impl Outbound {
    pub fn new(allow: &[String], timeout: Duration, max_response: usize) -> Result<Self> {
        let allow: std::sync::Arc<[String]> = allow.into();
        let hops = allow.clone();
        let builder = || {
            reqwest::Client::builder()
                .timeout(timeout)
                .no_proxy()
                .pool_idle_timeout(Duration::from_secs(30))
        };
        // The allowlist is applied to every redirect hop, not only the first.
        let follow = builder()
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > 10 {
                    attempt.error("too many redirects")
                } else if allowed(&hops, attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("outbound host denied")
                }
            }))
            .build()?;
        let manual = builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            follow,
            manual,
            allow,
            max_response,
        })
    }

    /// Returns the response with its final URL.
    pub async fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[Vec<String>],
        body: Option<Vec<u8>>,
        redirect: &str,
    ) -> Result<(hyper::Response<BoxBody>, String)> {
        let url = reqwest::Url::parse(url)?;
        if !allowed(&self.allow, &url) {
            bail!("outbound host denied: {}", url.host_str().unwrap_or(""));
        }
        let client = if redirect == "follow" {
            &self.follow
        } else {
            &self.manual
        };
        let mut request = client.request(reqwest::Method::from_bytes(method.as_bytes())?, url);
        for pair in headers {
            let [name, value] = pair.as_slice() else {
                bail!("invalid header");
            };
            // `host` would let a caller address another virtual host.
            if name != "host" && !is_hop_header(name) {
                request = request.header(name.as_str(), header_value(value)?);
            }
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|e| {
            // reqwest hides the cause (redirect refusal, TLS, DNS) in sources.
            let mut text = e.to_string();
            let mut source = std::error::Error::source(&e);
            while let Some(cause) = source {
                text = format!("{text}: {cause}");
                source = cause.source();
            }
            anyhow!(text)
        })?;
        if redirect == "error" && response.status().is_redirection() {
            bail!("unexpected redirect");
        }
        let max = self.max_response;
        if response.content_length().is_some_and(|n| n > max as u64) {
            bail!("response too large");
        }
        let final_url = response.url().to_string();
        let mut builder = hyper::Response::builder().status(response.status().as_u16());
        for (name, value) in response.headers() {
            builder = builder.header(name.as_str(), value.as_bytes());
        }
        let mut seen = 0usize;
        let stream = response
            .bytes_stream()
            .map_err(BoxError::from)
            .map(move |chunk| {
                let chunk = chunk?;
                seen += chunk.len();
                if seen > max {
                    return Err(BoxError::from("response too large"));
                }
                Ok(Frame::data(chunk))
            });
        Ok((builder.body(boxed(StreamBody::new(stream)))?, final_url))
    }
}

/// Parsed multipart part: name, file name, content type, bytes.
pub type Part = (String, Option<String>, Option<String>, Vec<u8>);

pub async fn parse_multipart(content_type: &str, body: Vec<u8>) -> Result<Vec<Part>> {
    let boundary = multer::parse_boundary(content_type)?;
    let stream =
        futures_util::stream::once(
            async move { Ok::<_, std::convert::Infallible>(Bytes::from(body)) },
        );
    let mut multipart = multer::Multipart::new(stream, boundary);
    let mut parts = Vec::new();
    while let Some(field) = multipart.next_field().await? {
        if parts.len() >= 1000 {
            bail!("too many form fields");
        }
        let name = field.name().unwrap_or_default().to_owned();
        let file = field.file_name().map(str::to_owned);
        let mime = field.content_type().map(|m| m.to_string());
        parts.push((name, file, mime, field.bytes().await?.to_vec()));
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Consumers may poll again after the end; that must not panic.
    #[tokio::test]
    async fn bodies_can_be_polled_past_their_end() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, BoxError>>(1);
        drop(tx);
        for mut body in [channel(rx), paced(full("x"), Duration::from_secs(1))] {
            while next_chunk(&mut body).await.unwrap().is_some() {}
            assert!(next_chunk(&mut body).await.unwrap().is_none());
            assert!(next_chunk(&mut body).await.unwrap().is_none());
        }
    }
}
