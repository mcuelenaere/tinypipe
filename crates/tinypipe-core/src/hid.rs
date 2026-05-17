//! HID enumeration + blocking I/O of 64-byte frames.
//!
//! JetKVM's clipboard interface is identified by HID Usage Page `0xFF54` and
//! Application Usage `0x4B56` (ASCII `"KV"`) — see §2 of HID_PROTOCOL.md.
//! Vendor/Product IDs and string descriptors are user-mutable via the web UI,
//! so we MUST NOT enumerate by VID/PID. The Usage Page + Usage tuple is the
//! stable signature.
//!
//! All reads / writes are 64-byte frames, prefixed by a 1-byte HID Report ID
//! (1 for input from device, 2 for output to device).

use hidapi::{HidApi, HidDevice, HidError as HidapiError};
use thiserror::Error;
use tracing::{debug, trace};

use tinypipe_protocol::{Frame, FRAME_SIZE};

/// JetKVM clipboard HID Usage Page.
pub const JETKVM_USAGE_PAGE: u16 = 0xFF54;
/// JetKVM clipboard HID Application Usage (ASCII "KV", little-endian).
pub const JETKVM_USAGE: u16 = 0x4B56;

/// Input report ID — frames sent device → host.
const REPORT_ID_INPUT: u8 = 0x01;
/// Output report ID — frames sent host → device.
const REPORT_ID_OUTPUT: u8 = 0x02;

/// One HID transfer is `1 (report ID) + 64 (frame)` bytes.
const WIRE_LEN: usize = 1 + FRAME_SIZE;

#[derive(Error, Debug)]
pub enum HidError {
    #[error("hidapi: {0}")]
    Hidapi(#[from] HidapiError),

    #[error("no JetKVM clipboard interface found (Usage Page {JETKVM_USAGE_PAGE:#06x}, Usage {JETKVM_USAGE:#06x})")]
    NotFound,

    #[error("HID write returned {written} bytes, expected {WIRE_LEN}")]
    ShortWrite { written: usize },

    #[error("HID read returned report ID {report_id:#04x}, expected {REPORT_ID_INPUT:#04x}")]
    UnexpectedReportId { report_id: u8 },

    #[error("HID read returned {read} bytes, expected {WIRE_LEN}")]
    ShortRead { read: usize },

    #[error("frame decode: {0}")]
    Decode(#[from] tinypipe_protocol::Error),
}

/// One device-side endpoint we can talk to. Wraps `hidapi`'s blocking
/// `HidDevice`. Send via [`HidConn::write_frame`], receive via
/// [`HidConn::read_frame`].
pub struct HidConn {
    device: HidDevice,
}

/// Identity of a discovered JetKVM clipboard interface. Filled in by
/// [`discover_jetkvm`] before we open the device — handy for picking the
/// right keychain account (account = serial number).
#[derive(Clone, Debug)]
pub struct JetKvmInfo {
    /// USB iSerialNumber, lower-cased and trimmed. Falls back to
    /// `"jetkvm-default"` when the JetKVM advertises an empty serial.
    pub serial: String,
    pub vendor_id: u16,
    pub product_id: u16,
}

impl HidConn {
    /// Send one frame to the device. Always emits Report ID 2 (output).
    pub fn write_frame(&self, frame: &Frame) -> Result<(), HidError> {
        let mut wire = [0u8; WIRE_LEN];
        wire[0] = REPORT_ID_OUTPUT;
        let mut frame_bytes = [0u8; FRAME_SIZE];
        frame.encode_into(&mut frame_bytes)?;
        wire[1..].copy_from_slice(&frame_bytes);

        let n = self.device.write(&wire)?;
        if n != WIRE_LEN {
            return Err(HidError::ShortWrite { written: n });
        }
        trace!(
            opcode = frame.opcode.as_byte(),
            last_fragment = frame.last_fragment,
            payload_len = frame.payload.len(),
            "wrote frame"
        );
        Ok(())
    }

    /// Block up to `timeout_ms` waiting for one frame from the device. Returns
    /// `Ok(None)` on timeout. Verifies the Report ID and decodes the frame.
    pub fn read_frame(&self, timeout_ms: i32) -> Result<Option<Frame>, HidError> {
        let mut wire = [0u8; WIRE_LEN];
        let n = self.device.read_timeout(&mut wire, timeout_ms)?;
        if n == 0 {
            return Ok(None);
        }
        if n != WIRE_LEN {
            return Err(HidError::ShortRead { read: n });
        }
        if wire[0] != REPORT_ID_INPUT {
            return Err(HidError::UnexpectedReportId { report_id: wire[0] });
        }
        let frame = Frame::decode(&wire[1..])?;
        trace!(
            opcode = frame.opcode.as_byte(),
            last_fragment = frame.last_fragment,
            payload_len = frame.payload.len(),
            "read frame"
        );
        Ok(Some(frame))
    }
}

/// Enumerate connected HID devices and return the identity of the first
/// JetKVM clipboard interface, without opening it. Lets callers look up the
/// pairing token (keyed by serial) before they spend a HID handle.
pub fn discover_jetkvm() -> Result<JetKvmInfo, HidError> {
    let api = HidApi::new()?;
    let info = api
        .device_list()
        .find(|d| d.usage_page() == JETKVM_USAGE_PAGE && d.usage() == JETKVM_USAGE)
        .ok_or(HidError::NotFound)?;
    Ok(JetKvmInfo {
        serial: normalize_serial(info.serial_number()),
        vendor_id: info.vendor_id(),
        product_id: info.product_id(),
    })
}

/// Enumerate connected HID devices and open the first one matching JetKVM's
/// clipboard signature (Usage Page `0xFF54`, Usage `0x4B56`).
///
/// Note: a single JetKVM USB gadget exposes four HID interfaces (keyboard,
/// abs/rel mouse, clipboard). Only the clipboard one carries our usage tuple.
pub fn open_jetkvm() -> Result<HidConn, HidError> {
    let api = HidApi::new()?;
    let mut matches: Vec<_> = api
        .device_list()
        .filter(|d| d.usage_page() == JETKVM_USAGE_PAGE && d.usage() == JETKVM_USAGE)
        .collect();

    let info = matches.pop().ok_or(HidError::NotFound)?;
    if !matches.is_empty() {
        debug!(
            count = matches.len() + 1,
            "multiple JetKVM clipboard interfaces found; opening the last one"
        );
    }
    debug!(
        vendor_id = format!("{:#06x}", info.vendor_id()),
        product_id = format!("{:#06x}", info.product_id()),
        path = ?info.path(),
        "opening JetKVM clipboard HID interface"
    );
    let device = info.open_device(&api)?;
    Ok(HidConn { device })
}

/// Lower-case + trim the iSerialNumber, with a stable fallback for empty
/// strings (JetKVM lets the user clear it via the web UI).
fn normalize_serial(raw: Option<&str>) -> String {
    let s = raw.unwrap_or("").trim().to_ascii_lowercase();
    if s.is_empty() {
        "jetkvm-default".to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_serial;

    #[test]
    fn empty_serial_uses_fallback() {
        assert_eq!(normalize_serial(None), "jetkvm-default");
        assert_eq!(normalize_serial(Some("")), "jetkvm-default");
        assert_eq!(normalize_serial(Some("   ")), "jetkvm-default");
    }

    #[test]
    fn normalizes_case_and_whitespace() {
        assert_eq!(normalize_serial(Some("  ABC123  ")), "abc123");
        assert_eq!(normalize_serial(Some("JetKVM-7")), "jetkvm-7");
    }
}
