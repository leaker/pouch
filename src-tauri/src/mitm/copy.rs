//! Copies of the responses that pass through the proxy.

use std::io::{self, Read};
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use http::{header, HeaderMap};
use hyper::body::{Body, Bytes, Frame, SizeHint};

use crate::hook::policy;

/// The largest copy of a response that does not say how long it is. Some of
/// those never end, such as live video. WebView2 has nearly the same limit.
const MAX_WITHOUT_LENGTH: u64 = 128 * 1024 * 1024;

type Done = Box<dyn FnOnce(Result<Vec<u8>, &'static str>) + Send>;

/// A body that is copied while it goes on to the page.
pub struct Copied<B> {
    body: B,
    copy: Vec<u8>,
    limit: u64,
    /// Gone as soon as the outcome is known.
    done: Option<Done>,
}

impl<B: Body<Data = Bytes> + Unpin> Copied<B> {
    /// `done` gets the copy when the whole body went through, or else the
    /// reason why there is none. The page never waits for it.
    pub fn new(body: B, done: impl FnOnce(Result<Vec<u8>, &'static str>) + Send + 'static) -> Self {
        let length = body.size_hint().exact();
        Self {
            body,
            copy: Vec::new(),
            limit: length.map_or(MAX_WITHOUT_LENGTH, |_| policy::MAX_BODY),
            done: Some(Box::new(done)),
        }
    }

    fn add(&mut self, data: &[u8]) {
        if self.done.is_none() {
            return;
        }
        if (self.copy.len() + data.len()) as u64 > self.limit {
            self.copy = Vec::new();
            self.finish(Err("size"));
        } else {
            self.copy.extend_from_slice(data);
        }
    }
}

impl<B> Copied<B> {
    fn finish(&mut self, outcome: Result<(), &'static str>) {
        if let Some(done) = self.done.take() {
            done(outcome.map(|()| std::mem::take(&mut self.copy)));
        }
    }
}

impl<B: Body<Data = Bytes> + Unpin> Body for Copied<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        let frame = ready!(Pin::new(&mut self.body).poll_frame(cx));
        match &frame {
            Some(Ok(part)) => {
                if let Some(data) = part.data_ref() {
                    self.add(data);
                }
                // Nobody asks for more once the announced length is there.
                if self.body.is_end_stream() || self.body.size_hint().exact() == Some(0) {
                    self.finish(Ok(()));
                }
            }
            Some(Err(_)) => self.finish(Err("broke off")),
            None => self.finish(Ok(())),
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl<B> Drop for Copied<B> {
    fn drop(&mut self) {
        self.finish(Err("the page did not want the rest"));
    }
}

/// How the body of this response is packed.
pub fn encoding(headers: &HeaderMap) -> String {
    let encodings: Vec<_> = policy::tokens(headers, header::CONTENT_ENCODING).collect();
    encodings.join(", ")
}

/// Unpack a body the way WebKit does, so that the file is what the page gets:
/// what follows the packed data is ignored, and a body with an encoding that
/// WebKit does not know stays as it is.
///
/// A few kilobytes can unpack to more than the memory holds, hence `limit`.
pub fn unpack(body: Vec<u8>, encoding: &str, limit: u64) -> io::Result<Vec<u8>> {
    let packed = body.as_slice();
    let unpacked: Box<dyn Read + '_> = match encoding {
        "gzip" | "x-gzip" => Box::new(flate2::read::GzDecoder::new(packed)),
        "deflate" if has_zlib_header(packed) => Box::new(flate2::read::ZlibDecoder::new(packed)),
        "deflate" => Box::new(flate2::read::DeflateDecoder::new(packed)),
        "br" => Box::new(brotli_decompressor::Decompressor::new(packed, 4096)),
        "zstd" => Box::new(zstd::stream::read::Decoder::with_buffer(packed)?),
        several if several.contains(',') => {
            return Err(io::Error::other("packed several times"));
        }
        _ => return Ok(body),
    };
    let mut file = Vec::new();
    unpacked.take(limit + 1).read_to_end(&mut file)?;
    if file.len() as u64 > limit {
        return Err(io::Error::other("too large"));
    }
    Ok(file)
}

/// Servers disagree on what "deflate" is: with this header or without.
fn has_zlib_header(packed: &[u8]) -> bool {
    matches!(packed, [first, second, ..]
        if first & 0x0f == 8 && u16::from_be_bytes([*first, *second]) % 31 == 0)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::mpsc::{channel, Receiver, TryRecvError};

    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use flate2::Compression;
    use http_body_util::{BodyExt, Full};

    use super::*;

    /// Hands out its frames one by one, and says how much is left if asked to.
    struct Parts {
        left: std::vec::IntoIter<Result<&'static str, &'static str>>,
        length: Option<u64>,
    }

    fn parts(parts: Vec<Result<&'static str, &'static str>>, length: Option<u64>) -> Parts {
        let left = parts.into_iter();
        Parts { left, length }
    }

    impl Body for Parts {
        type Data = Bytes;
        type Error = &'static str;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, &'static str>>> {
            let part = self.left.next();
            if let (Some(Ok(text)), Some(left)) = (part, &mut self.length) {
                *left -= text.len() as u64;
            }
            Poll::Ready(part.map(|part| part.map(|text| Frame::data(Bytes::from(text)))))
        }

        fn size_hint(&self) -> SizeHint {
            self.length
                .map_or(SizeHint::default(), SizeHint::with_exact)
        }
    }

    type Outcome = Result<Vec<u8>, &'static str>;

    fn copied(body: Parts) -> (Copied<Parts>, Receiver<Outcome>) {
        let (done, outcome) = channel();
        let body = Copied::new(body, move |copy| drop(done.send(copy)));
        (body, outcome)
    }

    #[tokio::test]
    async fn the_copy_is_complete_when_the_body_ends() {
        let (mut body, copy) = copied(parts(vec![Ok("one "), Ok("two")], None));
        assert_eq!(
            body.frame().await.unwrap().unwrap().data_ref().unwrap(),
            "one "
        );
        assert_eq!(
            body.frame().await.unwrap().unwrap().data_ref().unwrap(),
            "two"
        );
        assert_eq!(copy.try_recv(), Err(TryRecvError::Empty));
        assert!(body.frame().await.is_none());
        assert_eq!(copy.try_recv(), Ok(Ok(b"one two".to_vec())));
        drop(body);
        assert_eq!(copy.try_recv(), Err(TryRecvError::Disconnected));
    }

    /// hyper stops asking at that point, so the body never gets to its end.
    #[tokio::test]
    async fn the_copy_is_complete_at_the_announced_length() {
        let (mut body, copy) = copied(parts(vec![Ok("one "), Ok("two")], Some(7)));
        body.frame().await.unwrap().unwrap();
        assert_eq!(body.size_hint().exact(), Some(3));
        body.frame().await.unwrap().unwrap();
        assert_eq!(copy.try_recv(), Ok(Ok(b"one two".to_vec())));
    }

    #[tokio::test]
    async fn half_a_body_is_no_copy() {
        let (mut body, copy) = copied(parts(vec![Ok("one "), Err("lost")], None));
        body.frame().await.unwrap().unwrap();
        assert_eq!(body.frame().await.unwrap().unwrap_err(), "lost");
        assert_eq!(copy.try_recv(), Ok(Err("broke off")));

        let (mut body, copy) = copied(parts(vec![Ok("one "), Ok("two")], None));
        body.frame().await.unwrap().unwrap();
        drop(body);
        assert!(matches!(copy.try_recv(), Ok(Err(_))));
    }

    #[tokio::test]
    async fn what_is_too_long_still_reaches_the_page() {
        let (mut body, copy) = copied(parts(vec![Ok("one "), Ok("two"), Ok("three")], None));
        body.limit = 6;
        let page = body.collect().await.unwrap().to_bytes();
        assert_eq!(page, "one twothree");
        assert_eq!(copy.try_recv(), Ok(Err("size")));
    }

    #[tokio::test]
    async fn the_page_sees_no_difference() {
        let body = Copied::new(Full::new(Bytes::from("text")), |_| ());
        assert_eq!(body.size_hint().exact(), Some(4));
        assert!(!body.is_end_stream());
        assert_eq!(body.collect().await.unwrap().to_bytes(), "text");
    }

    #[test]
    fn bodies_are_unpacked_the_way_webkit_does() {
        let text = b"0123456789".repeat(100);
        let gzip = |text: &[u8]| {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(text).unwrap();
            encoder.finish().unwrap()
        };
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
        zlib.write_all(&text).unwrap();
        let zlib = zlib.finish().unwrap();
        let mut deflate = DeflateEncoder::new(Vec::new(), Compression::fast());
        deflate.write_all(&text).unwrap();
        let deflate = deflate.finish().unwrap();
        let zstd = zstd::encode_all(text.as_slice(), 1).unwrap();
        // printf 'brotli brotli brotli brotli' | brotli -c
        let brotli = [
            0x1f, 0x1a, 0x00, 0xf8, 0x8d, 0x54, 0xb5, 0xbf, 0x06, 0x11, 0x93, 0xa3, 0x93, 0x69,
            0x6c, 0x6f, 0x31, 0x4f, 0x24, 0x50, 0xfb, 0x00,
        ];

        let unpack = |encoding: &str, packed: &[u8]| unpack(packed.to_vec(), encoding, 1000);
        let unpacked = |encoding: &str, packed: &[u8]| unpack(encoding, packed).unwrap();
        for encoding in ["gzip", "x-gzip"] {
            assert_eq!(unpacked(encoding, &gzip(&text)), text);
        }
        assert_eq!(unpacked("deflate", &zlib), text);
        assert_eq!(unpacked("deflate", &deflate), text);
        assert_eq!(unpacked("zstd", &zstd), text);
        assert_eq!(unpacked("br", &brotli), b"brotli brotli brotli brotli");

        // Only the first of several parts, and nothing that comes after it.
        let two = [gzip(&text), gzip(b"second")].concat();
        assert_eq!(unpacked("gzip", &two), text);
        assert_eq!(
            unpacked("gzip", &[gzip(&text), b"rest".to_vec()].concat()),
            text
        );
        assert_eq!(
            unpacked("deflate", &[zlib, b"rest".to_vec()].concat()),
            text
        );

        // Not an encoding, but some servers send such things.
        for encoding in ["", "identity", "utf-8", "none"] {
            assert_eq!(unpacked(encoding, &text), text);
        }

        assert!(unpack("gzip", &gzip(&text)[..20]).is_err());
        assert!(unpack("br", &brotli[..brotli.len() - 3]).is_err());
        assert!(unpack("zstd", &zstd[..zstd.len() - 3]).is_err());
        assert!(unpack("gzip", &text).is_err());
        assert!(unpack("gzip, br", &text).is_err());

        let large = unpack("gzip", &gzip(&[0; 1001]));
        assert_eq!(large.unwrap_err().to_string(), "too large");
    }

    #[test]
    fn encodings_come_from_every_line() {
        let mut headers = HeaderMap::new();
        assert_eq!(encoding(&headers), "");
        headers.append(header::CONTENT_ENCODING, "GZip".parse().unwrap());
        assert_eq!(encoding(&headers), "gzip");
        headers.append(header::CONTENT_ENCODING, "br".parse().unwrap());
        assert_eq!(encoding(&headers), "gzip, br");
    }
}
