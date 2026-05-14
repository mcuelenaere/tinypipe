//! Message layer (§9): plaintext payload of a CLIPBOARD_WRITE frame —
//! a multi-format clipboard item.

use nom::{
    bytes::complete::take,
    combinator::{all_consuming, cond, verify},
    multi::length_data,
    number::complete::{le_u32, le_u8},
    IResult, Parser,
};

use crate::compression::Encoding;
use crate::nack::{Error, NackReason, Result};

/// Largest single representation (after decompression).
pub const MAX_REPRESENTATION_BYTES: usize = 64 * 1024;

/// Total plaintext cap for a single `ClipboardWrite` message.
pub const MAX_CLIPBOARD_WRITE_PLAINTEXT: usize = 256 * 1024;

/// Upper bound on a literal-follows MIME string.
pub const MAX_MIME_LITERAL_LEN: usize = 254;

/// 1-byte registry identifier for a MIME type.
///
/// Held as a u8 newtype rather than an enum so unknown IDs round-trip cleanly
/// — receivers are required by §9 to skip unrecognised representations rather
/// than fail the whole message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct MimeId(pub u8);

impl MimeId {
    pub const RESERVED: Self = Self(0x00);
    pub const TEXT_PLAIN_UTF8: Self = Self(0x01);
    pub const TEXT_PLAIN: Self = Self(0x02);
    pub const TEXT_HTML: Self = Self(0x03);
    pub const TEXT_RTF: Self = Self(0x04);
    pub const APPLICATION_RTF: Self = Self(0x05);
    pub const IMAGE_PNG: Self = Self(0x06);
    pub const IMAGE_JPEG: Self = Self(0x07);
    pub const IMAGE_GIF: Self = Self(0x08);
    pub const IMAGE_BMP: Self = Self(0x09);
    pub const IMAGE_TIFF: Self = Self(0x0A);
    pub const IMAGE_WEBP: Self = Self(0x0B);
    pub const APPLICATION_FILES: Self = Self(0x0C);
    pub const TEXT_URI_LIST: Self = Self(0x0D);
    pub const APPLICATION_OCTET_STREAM: Self = Self(0x80);
    pub const LITERAL_FOLLOWS: Self = Self(0xFF);

    pub fn as_u8(self) -> u8 {
        self.0
    }

    /// Canonical MIME string for this ID, or `None` if the ID is unknown or
    /// is `LITERAL_FOLLOWS` (in which case the [`Representation::mime_literal`]
    /// field is authoritative).
    pub fn canonical_mime(self) -> Option<&'static str> {
        Some(match self {
            Self::TEXT_PLAIN_UTF8 => "text/plain;charset=utf-8",
            Self::TEXT_PLAIN => "text/plain",
            Self::TEXT_HTML => "text/html",
            Self::TEXT_RTF => "text/rtf",
            Self::APPLICATION_RTF => "application/rtf",
            Self::IMAGE_PNG => "image/png",
            Self::IMAGE_JPEG => "image/jpeg",
            Self::IMAGE_GIF => "image/gif",
            Self::IMAGE_BMP => "image/bmp",
            Self::IMAGE_TIFF => "image/tiff",
            Self::IMAGE_WEBP => "image/webp",
            Self::APPLICATION_FILES => "application/x-jetkvm-files",
            Self::TEXT_URI_LIST => "text/uri-list",
            Self::APPLICATION_OCTET_STREAM => "application/octet-stream",
            _ => return None,
        })
    }
}

/// One `(MIME, encoding, data)` tuple inside a `ClipboardWrite`.
///
/// `data` is the **on-wire** bytes — i.e. *after* the given `encoding` has
/// been applied. Use [`crate::compression::apply`] / [`crate::compression::remove`]
/// to move between raw and on-wire forms.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Representation {
    pub mime_id: MimeId,
    /// Only meaningful when `mime_id == MimeId::LITERAL_FOLLOWS`; otherwise empty.
    pub mime_literal: String,
    pub encoding: Encoding,
    pub data: Vec<u8>,
}

impl Representation {
    /// MIME string in canonical form. For literal-follows entries returns
    /// `mime_literal`; for unknown IDs returns the empty string.
    pub fn mime_string(&self) -> &str {
        if self.mime_id == MimeId::LITERAL_FOLLOWS {
            self.mime_literal.as_str()
        } else {
            self.mime_id.canonical_mime().unwrap_or("")
        }
    }
}

/// Decoded payload of a CLIPBOARD_WRITE message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipboardWrite {
    pub formats: Vec<Representation>,
}

impl ClipboardWrite {
    /// Encode the multi-format payload.
    ///
    /// Each representation's `data` is written verbatim; the caller is
    /// responsible for compressing first if `encoding != Identity`.
    pub fn marshal(&self) -> Result<Vec<u8>> {
        if self.formats.is_empty() || self.formats.len() > 255 {
            return Err(Error::Frame("ClipboardWrite must have 1..255 formats"));
        }
        let mut out = Vec::new();
        out.push(self.formats.len() as u8);
        for r in &self.formats {
            write_representation(&mut out, r)?;
        }
        if out.len() > MAX_CLIPBOARD_WRITE_PLAINTEXT {
            return Err(Error::nack(
                NackReason::MessageTooLarge,
                "encoded payload exceeds 256 KiB plaintext cap",
            ));
        }
        Ok(out)
    }

    /// Decode the multi-format payload. Returns a [`Error::Nack`] for violations
    /// the caller should surface as a NACK on the wire.
    pub fn unmarshal(data: &[u8]) -> Result<Self> {
        match all_consuming(parse_clipboard_write).parse(data) {
            Ok((_, cw)) => Ok(cw),
            Err(nom::Err::Error(e)) | Err(nom::Err::Failure(e)) => Err(e.into_error()),
            Err(nom::Err::Incomplete(_)) => {
                Err(Error::nack(NackReason::Protocol, "truncated input"))
            }
        }
    }
}

fn write_representation(out: &mut Vec<u8>, r: &Representation) -> Result<()> {
    if r.mime_id == MimeId::RESERVED {
        return Err(Error::nack(NackReason::BadMime, "mime_id 0x00 is reserved"));
    }
    out.push(r.mime_id.as_u8());
    if r.mime_id == MimeId::LITERAL_FOLLOWS {
        if r.mime_literal.len() > MAX_MIME_LITERAL_LEN {
            return Err(Error::nack(NackReason::BadMime, "literal MIME too long"));
        }
        out.push(r.mime_literal.len() as u8);
        out.extend_from_slice(r.mime_literal.as_bytes());
    }
    out.push(r.encoding.as_u8());
    out.extend_from_slice(&(r.data.len() as u32).to_le_bytes());
    out.extend_from_slice(&r.data);
    Ok(())
}

// ----- nom parsers -----

/// Parse error variants carry the [`NackReason`] the public API should emit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MessageErr {
    /// Generic truncation / "didn't consume the bytes we expected".
    Truncated,
    /// `n_formats == 0`, trailing bytes after the last format, or other §9
    /// shape violations the caller should NACK with `Protocol`.
    Protocol(&'static str),
    /// `mime_id == 0x00` or a literal-follows MIME that's too long / not UTF-8.
    BadMime(&'static str),
    /// `data_len` exceeds the 256 KiB plaintext cap.
    MessageTooLarge(&'static str),
}

impl MessageErr {
    fn into_error(self) -> Error {
        match self {
            MessageErr::Truncated => Error::nack(NackReason::Protocol, "truncated input"),
            MessageErr::Protocol(m) => Error::nack(NackReason::Protocol, m),
            MessageErr::BadMime(m) => Error::nack(NackReason::BadMime, m),
            MessageErr::MessageTooLarge(m) => Error::nack(NackReason::MessageTooLarge, m),
        }
    }
}

impl<I> nom::error::ParseError<I> for MessageErr {
    fn from_error_kind(_: I, _: nom::error::ErrorKind) -> Self {
        MessageErr::Truncated
    }
    fn append(_: I, _: nom::error::ErrorKind, other: Self) -> Self {
        other
    }
}

fn parse_clipboard_write(input: &[u8]) -> IResult<&[u8], ClipboardWrite, MessageErr> {
    let (input, n) = verify(le_u8, |&n| n != 0)
        .parse(input)
        .map_err(re_tag(MessageErr::Protocol("n_formats = 0 or input empty")))?;
    let mut formats = Vec::with_capacity(n as usize);
    let mut cur = input;
    for _ in 0..n {
        let (rest, rep) = parse_representation(cur)?;
        formats.push(rep);
        cur = rest;
    }
    Ok((cur, ClipboardWrite { formats }))
}

fn parse_representation(input: &[u8]) -> IResult<&[u8], Representation, MessageErr> {
    // mime_id: u8, but 0x00 is reserved.
    let (input, mime_id) = verify(le_u8, |b| *b != MimeId::RESERVED.0)
        .parse(input)
        .map_err(re_tag(MessageErr::BadMime("mime_id 0x00 is reserved")))?;
    let mime_id = MimeId(mime_id);

    // mime_literal: only present when mime_id == LITERAL_FOLLOWS.
    let (input, mime_literal_bytes) =
        cond(mime_id == MimeId::LITERAL_FOLLOWS, length_data(le_u8)).parse(input)?;
    let mime_literal = match mime_literal_bytes {
        Some(b) => {
            if b.len() > MAX_MIME_LITERAL_LEN {
                return Err(nom::Err::Failure(MessageErr::BadMime(
                    "literal MIME too long",
                )));
            }
            std::str::from_utf8(b)
                .map_err(|_| nom::Err::Failure(MessageErr::BadMime("mime literal not UTF-8")))?
                .to_string()
        }
        None => String::new(),
    };

    // encoding: u8, must be a recognised codec.
    let (input, encoding_byte) = le_u8(input)?;
    let encoding = Encoding::from_u8(encoding_byte)
        .ok_or(nom::Err::Failure(MessageErr::Protocol("unknown encoding")))?;

    // data: u32 LE length, then that many bytes. Reject lengths beyond the
    // plaintext cap before consuming so we don't allocate gigabytes on a bad
    // input.
    let (input, data_len) = verify(le_u32, |&l| (l as usize) <= MAX_CLIPBOARD_WRITE_PLAINTEXT)
        .parse(input)
        .map_err(re_tag(MessageErr::MessageTooLarge(
            "data_len exceeds plaintext cap",
        )))?;
    let (input, data) = take(data_len as usize).parse(input)?;

    Ok((
        input,
        Representation {
            mime_id,
            mime_literal,
            encoding,
            data: data.to_vec(),
        },
    ))
}

/// Re-tag the result of a `verify` so the boundary mapping carries the right
/// `NackReason`. nom's `verify` always returns a generic error kind; this
/// converts it to a domain-specific variant.
fn re_tag(reason: MessageErr) -> impl FnOnce(nom::Err<MessageErr>) -> nom::Err<MessageErr> {
    move |e| match e {
        nom::Err::Error(_) => nom::Err::Error(reason),
        nom::Err::Failure(_) => nom::Err::Failure(reason),
        nom::Err::Incomplete(i) => nom::Err::Incomplete(i),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marshal_unmarshal_single_text() {
        let cw = ClipboardWrite {
            formats: vec![Representation {
                mime_id: MimeId::TEXT_PLAIN_UTF8,
                mime_literal: String::new(),
                encoding: Encoding::Identity,
                data: b"hello world".to_vec(),
            }],
        };
        let bytes = cw.marshal().unwrap();
        // 1 (n_formats) + 1 (mime_id) + 1 (encoding) + 4 (data_len) + 11 = 18
        assert_eq!(bytes.len(), 18);
        assert_eq!(bytes[0], 1);
        assert_eq!(bytes[1], 0x01);
        assert_eq!(bytes[2], 0x00);
        assert_eq!(&bytes[3..7], &11u32.to_le_bytes());
        assert_eq!(&bytes[7..18], b"hello world");

        let back = ClipboardWrite::unmarshal(&bytes).unwrap();
        assert_eq!(back, cw);
    }

    #[test]
    fn unmarshal_rejects_reserved_mime() {
        let bytes = [
            0x01, // n_formats = 1
            0x00, // mime_id = reserved
            0x00, // encoding
            0x00, 0x00, 0x00, 0x00, // data_len = 0
        ];
        let err = ClipboardWrite::unmarshal(&bytes).unwrap_err();
        assert_eq!(err.nack_reason(), Some(NackReason::BadMime));
    }

    #[test]
    fn unmarshal_rejects_trailing_bytes() {
        let mut bytes = ClipboardWrite {
            formats: vec![Representation {
                mime_id: MimeId::TEXT_PLAIN_UTF8,
                mime_literal: String::new(),
                encoding: Encoding::Identity,
                data: b"x".to_vec(),
            }],
        }
        .marshal()
        .unwrap();
        bytes.push(0xFF);
        let err = ClipboardWrite::unmarshal(&bytes).unwrap_err();
        assert_eq!(err.nack_reason(), Some(NackReason::Protocol));
    }

    #[test]
    fn literal_follows_roundtrip() {
        let cw = ClipboardWrite {
            formats: vec![Representation {
                mime_id: MimeId::LITERAL_FOLLOWS,
                mime_literal: "application/vnd.example".to_string(),
                encoding: Encoding::Identity,
                data: b"...".to_vec(),
            }],
        };
        let bytes = cw.marshal().unwrap();
        let back = ClipboardWrite::unmarshal(&bytes).unwrap();
        assert_eq!(back, cw);
    }
}
