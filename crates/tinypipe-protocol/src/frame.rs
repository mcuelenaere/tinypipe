//! Frame layer (§3): 64-byte HID reports carrying one packed opcode byte,
//! a payload-length byte, and up to 62 bytes of payload.

use nom::{bytes::complete::take, combinator::verify, number::complete::le_u8, IResult, Parser};

use crate::nack::{Error, Result};

/// On-wire size of one HID report.
pub const FRAME_SIZE: usize = 64;

/// Maximum number of meaningful payload bytes per frame.
pub const FRAME_MAX_PAYLOAD: usize = 62;

const FLAG_LAST_FRAGMENT: u8 = 0x01;
const FLAG_ACK_REQ: u8 = 0x02;
const FLAG_RESERVED: u8 = 0x04;

/// 5-bit opcode (high bits of the packed first frame byte). Held as a u8
/// newtype so the framing layer can faithfully decode + re-encode opcodes that
/// the protocol layer doesn't know about (the spec requires receivers to log
/// and drop unknown opcodes — they are not encoding errors).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Opcode(u8);

impl Opcode {
    pub const HELLO: Self = Self(0x01);
    pub const AUTH: Self = Self(0x02);
    pub const ACK: Self = Self(0x03);
    pub const NACK: Self = Self(0x04);
    pub const PING: Self = Self(0x05);
    pub const PONG: Self = Self(0x06);
    pub const CLIPBOARD_WRITE: Self = Self(0x10);
    pub const RESERVED_ESCAPE: Self = Self(0x1F);

    /// Construct an opcode from the raw 5-bit value. Returns an error if the
    /// value exceeds 5 bits (i.e. > 0x1F).
    pub fn from_byte(bits: u8) -> Result<Self> {
        if bits > 0x1F {
            return Err(Error::Frame("opcode exceeds 5-bit range"));
        }
        Ok(Self(bits))
    }

    /// Internal constructor for callers that have pre-masked the input to 5
    /// bits (e.g. the frame decoder, which uses `byte >> 3`).
    pub(crate) fn from_5_bits(bits: u8) -> Self {
        Self(bits & 0x1F)
    }

    /// Additional Authenticated Data byte: opcode bits with the flag bits
    /// cleared (§8 "Associated Data").
    pub fn aad(self) -> u8 {
        self.0 << 3
    }

    /// Raw 5-bit opcode value.
    pub fn as_byte(self) -> u8 {
        self.0
    }
}

/// Decoded HID frame.
///
/// `payload` is owned to keep the API simple; if you need zero-copy decode,
/// inline the parsing logic and slice the input directly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    pub opcode: Opcode,
    pub last_fragment: bool,
    pub ack_req: bool,
    pub payload: Vec<u8>,
}

impl Frame {
    /// Encode `self` into a freshly-allocated 64-byte buffer. Bytes past
    /// `payload_len` are zeroed (matches the Go reference; makes captures
    /// readable and test vectors deterministic).
    pub fn encode(&self) -> Result<[u8; FRAME_SIZE]> {
        let mut out = [0u8; FRAME_SIZE];
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// Encode `self` into the caller-provided 64-byte buffer.
    pub fn encode_into(&self, out: &mut [u8; FRAME_SIZE]) -> Result<()> {
        if self.payload.len() > FRAME_MAX_PAYLOAD {
            return Err(Error::Frame("payload exceeds 62-byte cap"));
        }

        let mut flags = 0u8;
        if self.last_fragment {
            flags |= FLAG_LAST_FRAGMENT;
        }
        if self.ack_req {
            flags |= FLAG_ACK_REQ;
        }

        // Zero entire buffer to make output deterministic.
        for b in out.iter_mut() {
            *b = 0;
        }
        out[0] = (self.opcode.as_byte() << 3) | flags;
        out[1] = self.payload.len() as u8;
        out[2..2 + self.payload.len()].copy_from_slice(&self.payload);
        Ok(())
    }

    /// Decode one 64-byte HID report.
    pub fn decode(input: &[u8]) -> Result<Self> {
        if input.len() != FRAME_SIZE {
            return Err(Error::Frame("input must be 64 bytes"));
        }
        let (_, frame) = parse_frame(input).map_err(|e| match e {
            nom::Err::Error(ParseError::Reserved) | nom::Err::Failure(ParseError::Reserved) => {
                Error::Frame("reserved flag bit set")
            }
            nom::Err::Error(ParseError::PayloadLenOverflow)
            | nom::Err::Failure(ParseError::PayloadLenOverflow) => {
                Error::Frame("payload_len exceeds 62")
            }
            nom::Err::Error(ParseError::Truncated) | nom::Err::Failure(ParseError::Truncated) => {
                Error::Frame("frame truncated")
            }
            nom::Err::Incomplete(_) => Error::Frame("frame incomplete"),
        })?;
        Ok(frame)
    }
}

/// Frame-layer parse errors. Mapped to [`Error::Frame`] at the public boundary.
#[derive(Debug, Eq, PartialEq)]
enum ParseError {
    Reserved,
    PayloadLenOverflow,
    Truncated,
}

impl<I> nom::error::ParseError<I> for ParseError {
    fn from_error_kind(_: I, _: nom::error::ErrorKind) -> Self {
        ParseError::Truncated
    }
    fn append(_: I, _: nom::error::ErrorKind, other: Self) -> Self {
        other
    }
}

fn parse_frame(input: &[u8]) -> IResult<&[u8], Frame, ParseError> {
    // Byte 0: reject the reserved flag bit, but allow any opcode bits (the
    // framing layer faithfully decodes unknown opcodes — log + drop happens
    // higher up).
    let (input, b0) = verify(le_u8::<&[u8], ParseError>, |b: &u8| b & FLAG_RESERVED == 0)
        .parse(input)
        .map_err(map_verify_err(ParseError::Reserved))?;
    // Byte 1: payload_len must be ≤ 62.
    let (input, len) = verify(le_u8::<&[u8], ParseError>, |l: &u8| {
        (*l as usize) <= FRAME_MAX_PAYLOAD
    })
    .parse(input)
    .map_err(map_verify_err(ParseError::PayloadLenOverflow))?;
    let (input, payload) = take(len as usize).parse(input)?;
    Ok((
        input,
        Frame {
            opcode: Opcode::from_5_bits(b0 >> 3),
            last_fragment: b0 & FLAG_LAST_FRAGMENT != 0,
            ack_req: b0 & FLAG_ACK_REQ != 0,
            payload: payload.to_vec(),
        },
    ))
}

/// Re-tag a `nom::Err` so the boundary mapping can distinguish *why* a
/// `verify` rejected the input (reserved bit vs. payload-len overflow).
fn map_verify_err(reason: ParseError) -> impl FnOnce(nom::Err<ParseError>) -> nom::Err<ParseError> {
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
    fn encode_decode_roundtrip_ack() {
        let f = Frame {
            opcode: Opcode::ACK,
            last_fragment: true,
            ack_req: false,
            payload: vec![],
        };
        let bytes = f.encode().unwrap();
        // (0x03 << 3) | 0x01 = 0x19
        assert_eq!(bytes[0], 0x19);
        assert_eq!(bytes[1], 0x00);
        assert!(bytes[2..].iter().all(|&b| b == 0));
        let d = Frame::decode(&bytes).unwrap();
        assert_eq!(d, f);
    }

    #[test]
    fn aad_clipboard_write() {
        assert_eq!(Opcode::CLIPBOARD_WRITE.aad(), 0x80);
        assert_eq!(Opcode::ACK.aad(), 0x18);
    }

    #[test]
    fn decode_rejects_reserved_bit() {
        let mut bytes = [0u8; FRAME_SIZE];
        bytes[0] = (0x03u8 << 3) | 0x04; // ACK opcode with FLAG_RESERVED set
        bytes[1] = 0;
        assert!(Frame::decode(&bytes).is_err());
    }

    #[test]
    fn decode_rejects_payload_overflow() {
        let mut bytes = [0u8; FRAME_SIZE];
        bytes[0] = 0x18;
        bytes[1] = 63; // > 62
        assert!(Frame::decode(&bytes).is_err());
    }
}
