use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::{Body, Frame, SizeHint};

use crate::error::ExtError;

/// HTTP response body served on an extension listener.
///
/// Uses a zero-allocation `Full` body on the common path, supports multi-chunk streaming for large
/// exports, and supports transport-level mid-stream aborts for fault injection.
#[derive(Debug)]
pub struct ExtBody(BodyKind);

#[derive(Debug)]
enum BodyKind {
    Full(Full<Bytes>),
    Chunks {
        chunks: VecDeque<Bytes>,
        remaining: u64,
    },
    Aborted {
        stage: AbortStage,
        declared_len: u64,
    },
}

#[derive(Debug)]
enum AbortStage {
    Prefix(Bytes),
    Flush,
    Fail,
}

impl ExtBody {
    #[must_use]
    pub fn empty() -> ExtBody {
        ExtBody(BodyKind::Full(Full::new(Bytes::new())))
    }

    #[must_use]
    pub fn full(bytes: impl Into<Bytes>) -> ExtBody {
        ExtBody(BodyKind::Full(Full::new(bytes.into())))
    }

    #[must_use]
    pub fn chunks(chunks: Vec<Bytes>) -> ExtBody {
        let mut queue = VecDeque::with_capacity(chunks.len());
        let mut remaining = 0u64;
        for chunk in chunks {
            if !chunk.is_empty() {
                remaining = remaining.saturating_add(u64::try_from(chunk.len()).unwrap_or(0));
                queue.push_back(chunk);
            }
        }
        ExtBody(BodyKind::Chunks {
            chunks: queue,
            remaining,
        })
    }

    /// Sends `prefix`, flushes the response head and prefix, and then returns
    /// [`ExtError::StreamAborted`] so Hyper terminates the connection or stream before
    /// `declared_len` bytes are delivered.
    #[must_use]
    pub fn aborted(prefix: Bytes, declared_len: u64) -> ExtBody {
        let prefix_len = u64::try_from(prefix.len()).unwrap_or(0);
        let declared = declared_len.max(prefix_len.saturating_add(1));
        let stage = if prefix.is_empty() {
            AbortStage::Flush
        } else {
            AbortStage::Prefix(prefix)
        };
        ExtBody(BodyKind::Aborted {
            stage,
            declared_len: declared,
        })
    }
}

impl Body for ExtBody {
    type Data = Bytes;
    type Error = ExtError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut self.get_mut().0 {
            BodyKind::Full(full) => Pin::new(full)
                .poll_frame(cx)
                .map(|opt| opt.map(|res| res.map_err(|never| match never {}))),
            BodyKind::Chunks { chunks, remaining } => match chunks.pop_front() {
                Some(chunk) => {
                    let len = u64::try_from(chunk.len()).unwrap_or(0);
                    *remaining = remaining.saturating_sub(len);
                    Poll::Ready(Some(Ok(Frame::data(chunk))))
                }
                None => Poll::Ready(None),
            },
            BodyKind::Aborted { stage, .. } => match std::mem::replace(stage, AbortStage::Fail) {
                AbortStage::Prefix(chunk) => {
                    *stage = AbortStage::Flush;
                    Poll::Ready(Some(Ok(Frame::data(chunk))))
                }
                AbortStage::Flush => {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                AbortStage::Fail => Poll::Ready(Some(Err(ExtError::StreamAborted))),
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.0 {
            BodyKind::Full(full) => full.is_end_stream(),
            BodyKind::Chunks { chunks, .. } => chunks.is_empty(),
            BodyKind::Aborted { .. } => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.0 {
            BodyKind::Full(full) => full.size_hint(),
            BodyKind::Chunks { remaining, .. } => SizeHint::with_exact(*remaining),
            BodyKind::Aborted { declared_len, .. } => SizeHint::with_exact(*declared_len),
        }
    }
}
