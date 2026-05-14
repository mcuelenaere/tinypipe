//! Reference test vectors from HID_PROTOCOL.md §14. These are the gate:
//! if any of them diverges, the agent will fail to handshake or to exchange
//! encrypted messages with a real JetKVM.

use tinypipe_protocol::{
    compression::{apply, remove, Encoding},
    handshake::compute_auth_hmac,
    message::{ClipboardWrite, MimeId, Representation},
    Direction, Opcode, Session,
};

const TOKEN_HEX: &str = "000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F";
// Note: index 4 and 5 are both 0xA4 — this is intentional (matches the Go
// reference test and the byte sequence embedded in the spec).
const NONCE_HEX: &str = "A0A1A2A3A4A4A6A7A8A9AAABACADAEAF";

fn token() -> Vec<u8> {
    hex::decode(TOKEN_HEX).unwrap()
}

fn nonce() -> Vec<u8> {
    hex::decode(NONCE_HEX).unwrap()
}

#[test]
fn vector_a_auth_hmac() {
    let expected_hex = "A784884D56C2F2271E36E617F3C17BE8FDCF85B11DDEB0964B9E23BC1254D0A8";
    let got = compute_auth_hmac(&token(), &nonce());
    assert_eq!(
        hex::encode_upper(got),
        expected_hex,
        "Vector A HMAC mismatch"
    );
}

#[test]
fn vector_b_empty_ack_seal() {
    let expected_hex = "3D9418B2F8CD8085ECA0B9DC364B2BD9";
    let mut sess = Session::derive(&token(), &nonce()).unwrap();
    let sealed = sess
        .seal(Direction::DeviceToHost, Opcode::ACK, &[])
        .unwrap();
    assert_eq!(sealed.len(), 16, "empty ACK seal should be 16 tag bytes");
    assert_eq!(
        hex::encode_upper(&sealed),
        expected_hex,
        "Vector B ciphertext+tag mismatch"
    );
}

#[test]
fn vector_c_hello_world_clipboard_write_seal() {
    let expected_hex = "CC7FB324A891BCC8DB14EECA67E8445502\
75DF9E8C08A266C4C8D2BDF70C8B14D9D3";
    let mut sess = Session::derive(&token(), &nonce()).unwrap();

    // Build the 18-byte message-layer plaintext exactly per spec §14 Vector C.
    let plaintext: Vec<u8> = [
        &[0x01u8] as &[u8],            // n_formats
        &[0x01],                       // mime_id text/plain;charset=utf-8
        &[0x00],                       // encoding = identity
        &11u32.to_le_bytes() as &[u8], // data_len = 11
        b"hello world",
    ]
    .concat();
    assert_eq!(plaintext.len(), 18);

    // Sanity-check: round-trip the plaintext through the message codec.
    let cw = ClipboardWrite::unmarshal(&plaintext).unwrap();
    assert_eq!(cw.formats.len(), 1);
    assert_eq!(cw.formats[0].mime_id, MimeId::TEXT_PLAIN_UTF8);
    assert_eq!(cw.formats[0].data, b"hello world");
    let remarshalled = cw.marshal().unwrap();
    assert_eq!(remarshalled, plaintext);

    let sealed = sess
        .seal(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &plaintext)
        .unwrap();
    assert_eq!(sealed.len(), 18 + 16, "expected 34-byte ciphertext+tag");
    assert_eq!(
        hex::encode_upper(&sealed),
        expected_hex,
        "Vector C ciphertext+tag mismatch"
    );
}

#[test]
fn vector_c_then_open_roundtrip() {
    // The sealed-side and opened-side must agree on the same nonce/aad/key.
    let mut sender = Session::derive(&token(), &nonce()).unwrap();
    let mut receiver = Session::derive(&token(), &nonce()).unwrap();

    let plaintext: Vec<u8> = [
        &[0x01u8] as &[u8],
        &[0x01],
        &[0x00],
        &11u32.to_le_bytes() as &[u8],
        b"hello world",
    ]
    .concat();

    let sealed = sender
        .seal(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &plaintext)
        .unwrap();
    let opened = receiver
        .open(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &sealed)
        .unwrap();
    assert_eq!(opened, plaintext);
}

#[test]
fn vector_d_deflate_roundtrip() {
    // Vectors D/E don't require bit-exact ciphertext (compression library
    // outputs may differ); we just verify round-trip equality.
    let raw = b"hello world ".repeat(200);
    let encoded = apply(Encoding::Deflate, &raw).unwrap();
    assert!(
        encoded.len() < raw.len(),
        "deflate should shrink repetitive input"
    );
    let back = remove(Encoding::Deflate, &encoded).unwrap();
    assert_eq!(back, raw);
}

#[test]
fn vector_e_lz4_roundtrip() {
    let raw = b"hello world ".repeat(200);
    let encoded = apply(Encoding::Lz4, &raw).unwrap();
    let back = remove(Encoding::Lz4, &encoded).unwrap();
    assert_eq!(back, raw);
}

#[test]
fn full_message_through_message_codec_then_aead() {
    // End-to-end: build a ClipboardWrite struct, marshal, seal, open, unmarshal.
    let cw = ClipboardWrite {
        formats: vec![Representation {
            mime_id: MimeId::TEXT_PLAIN_UTF8,
            mime_literal: String::new(),
            encoding: Encoding::Identity,
            data: b"hello world".to_vec(),
        }],
    };
    let plaintext = cw.marshal().unwrap();
    let mut sender = Session::derive(&token(), &nonce()).unwrap();
    let mut receiver = Session::derive(&token(), &nonce()).unwrap();
    let sealed = sender
        .seal(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &plaintext)
        .unwrap();
    let opened = receiver
        .open(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &sealed)
        .unwrap();
    let back = ClipboardWrite::unmarshal(&opened).unwrap();
    assert_eq!(back, cw);
}
