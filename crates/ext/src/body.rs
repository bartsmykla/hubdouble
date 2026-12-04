use std::collections::VecDeque;
use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::{Body, Frame, SizeHint};

use crate::error::ExtError;

/// Lazy producer yielding sequential non-empty body chunks as Hyper polls the response stream.
pub type ByteChunkStream = Box<dyn FnMut() -> Option<Bytes> + Send>;

/// HTTP response body served on an extension listener.
///
/// Uses a zero-allocation `Full` body on the common path, supports lazy multi-chunk streaming for
/// large exports, and supports incremental truncation and transport-level mid-stream aborts for
/// fault injection without buffering streaming responses.
pub struct ExtBody(BodyKind);

impl fmt::Debug for ExtBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ExtBody").finish_non_exhaustive()
    }
}

enum BodyKind {
    Full(Full<Bytes>),
    Chunks {
        chunks: VecDeque<Bytes>,
        remaining: u64,
    },
    Stream {
        next: ByteChunkStream,
        done: bool,
    },
    Truncated {
        inner: Box<BodyKind>,
        remaining: usize,
    },
    Aborted {
        stage: AbortStage,
        declared_len: u64,
    },
    AbortedStream {
        inner: Box<BodyKind>,
        remaining: usize,
        stage: StreamAbortStage,
    },
}

enum AbortStage {
    Prefix(Bytes),
    Flush,
    Fail,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamAbortStage {
    Draining,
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

    #[must_use]
    pub fn stream(next: ByteChunkStream) -> ExtBody {
        ExtBody(BodyKind::Stream { next, done: false })
    }

    /// Truncates this body lazily to at most `limit` bytes without buffering streaming frames.
    #[must_use]
    pub fn truncate(self, limit: usize) -> ExtBody {
        ExtBody(BodyKind::Truncated {
            inner: Box::new(self.0),
            remaining: limit,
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

    /// Streams at most `abort_after` bytes from this streaming body lazily, flushes, and then
    /// returns [`ExtError::StreamAborted`] without buffering the entire response.
    #[must_use]
    pub fn abort_stream_after(self, abort_after: usize) -> ExtBody {
        let stage = if abort_after == 0 {
            StreamAbortStage::Flush
        } else {
            StreamAbortStage::Draining
        };
        ExtBody(BodyKind::AbortedStream {
            inner: Box::new(self.0),
            remaining: abort_after,
            stage,
        })
    }
}

impl BodyKind {
    fn poll_next_frame(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, ExtError>>> {
        match self {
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
            BodyKind::Stream { next, done } => {
                if *done {
                    return Poll::Ready(None);
                }
                loop {
                    match next() {
                        Some(chunk) if chunk.is_empty() => {}
                        Some(chunk) => return Poll::Ready(Some(Ok(Frame::data(chunk)))),
                        None => {
                            *done = true;
                            return Poll::Ready(None);
                        }
                    }
                }
            }
            BodyKind::Truncated { inner, remaining } => poll_truncated(inner, remaining, cx),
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
            BodyKind::AbortedStream {
                inner,
                remaining,
                stage,
            } => poll_aborted_stream(inner, remaining, stage, cx),
        }
    }

    fn is_end(&self) -> bool {
        match self {
            BodyKind::Full(full) => full.is_end_stream(),
            BodyKind::Chunks { chunks, .. } => chunks.is_empty(),
            BodyKind::Stream { done, .. } => *done,
            BodyKind::Truncated { inner, remaining } => *remaining == 0 || inner.is_end(),
            BodyKind::Aborted { .. } | BodyKind::AbortedStream { .. } => false,
        }
    }

    fn hint(&self) -> SizeHint {
        match self {
            BodyKind::Full(full) => full.size_hint(),
            BodyKind::Chunks { remaining, .. } => SizeHint::with_exact(*remaining),
            BodyKind::Stream { .. } | BodyKind::AbortedStream { .. } => SizeHint::default(),
            BodyKind::Truncated { inner, remaining } => {
                let limit = u64::try_from(*remaining).unwrap_or(u64::MAX);
                if let Some(exact) = inner.hint().exact() {
                    SizeHint::with_exact(exact.min(limit))
                } else {
                    let mut h = SizeHint::new();
                    h.set_upper(limit);
                    h
                }
            }
            BodyKind::Aborted { declared_len, .. } => SizeHint::with_exact(*declared_len),
        }
    }
}

impl Body for ExtBody {
    type Data = Bytes;
    type Error = ExtError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.get_mut().0.poll_next_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.hint()
    }
}

fn poll_truncated(
    inner: &mut BodyKind,
    remaining: &mut usize,
    cx: &mut Context<'_>,
) -> Poll<Option<Result<Frame<Bytes>, ExtError>>> {
    if *remaining == 0 {
        return Poll::Ready(None);
    }
    match inner.poll_next_frame(cx) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(None) => {
            *remaining = 0;
            Poll::Ready(None)
        }
        Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
        Poll::Ready(Some(Ok(frame))) => {
            if let Ok(data) = frame.into_data() {
                if data.len() <= *remaining {
                    *remaining -= data.len();
                    Poll::Ready(Some(Ok(Frame::data(data))))
                } else {
                    let cut = *remaining;
                    *remaining = 0;
                    Poll::Ready(Some(Ok(Frame::data(data.slice(..cut)))))
                }
            } else {
                Poll::Ready(None)
            }
        }
    }
}

fn poll_aborted_stream(
    inner: &mut BodyKind,
    remaining: &mut usize,
    stage: &mut StreamAbortStage,
    cx: &mut Context<'_>,
) -> Poll<Option<Result<Frame<Bytes>, ExtError>>> {
    match *stage {
        StreamAbortStage::Fail => Poll::Ready(Some(Err(ExtError::StreamAborted))),
        StreamAbortStage::Flush => {
            *stage = StreamAbortStage::Fail;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
        StreamAbortStage::Draining => {
            if *remaining == 0 {
                *stage = StreamAbortStage::Fail;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            match inner.poll_next_frame(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(None) => {
                    *stage = StreamAbortStage::Fail;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        if data.len() < *remaining {
                            *remaining -= data.len();
                            Poll::Ready(Some(Ok(Frame::data(data))))
                        } else {
                            let cut = *remaining;
                            *remaining = 0;
                            *stage = StreamAbortStage::Flush;
                            Poll::Ready(Some(Ok(Frame::data(data.slice(..cut)))))
                        }
                    } else {
                        *stage = StreamAbortStage::Fail;
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                }
            }
        }
    }
}
