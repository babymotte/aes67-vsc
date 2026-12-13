/*
 *  Copyright (C) 2025 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! Encoding and decoding of PTP management messages (IEEE 1588-2008, clause 15).

use crate::{
    Error, Result,
    types::{ClockIdentity, ClockQuality, ManagementId, PortIdentity},
};

const HEADER_LEN: usize = 34;
/// Header, target port identity, boundary hops and action
const MANAGEMENT_LEN: usize = HEADER_LEN + 14;
const MESSAGE_TYPE_MANAGEMENT: u8 = 0x0D;
const PTP_VERSION: u8 = 2;
const CONTROL_FIELD_MANAGEMENT: u8 = 0x04;
const LOG_MESSAGE_INTERVAL_NONE: u8 = 0x7F;
const ACTION_GET: u8 = 0;
const ACTION_RESPONSE: u8 = 2;
const TLV_MANAGEMENT: u16 = 0x0001;
const TLV_MANAGEMENT_ERROR_STATUS: u16 = 0x0002;

/// The target port identity that addresses all clocks and ports.
pub const ALL_PORTS: PortIdentity = PortIdentity {
    clock_identity: ClockIdentity([0xff; 8]),
    port_number: 0xffff,
};

/// Encode a management `GET` request.
pub fn encode_get(
    domain: u8,
    sequence_id: u16,
    source: PortIdentity,
    target: PortIdentity,
    id: ManagementId,
) -> Vec<u8> {
    let len = MANAGEMENT_LEN + 6;
    let mut msg = Vec::with_capacity(len);
    msg.push(MESSAGE_TYPE_MANAGEMENT);
    msg.push(PTP_VERSION);
    msg.extend_from_slice(&(len as u16).to_be_bytes());
    msg.push(domain);
    // minorSdoId, flags, correction field, message type specific
    msg.extend_from_slice(&[0; 15]);
    push_port_identity(&mut msg, source);
    msg.extend_from_slice(&sequence_id.to_be_bytes());
    msg.push(CONTROL_FIELD_MANAGEMENT);
    msg.push(LOG_MESSAGE_INTERVAL_NONE);
    push_port_identity(&mut msg, target);
    // starting boundary hops, boundary hops: only the clock behind the socket
    msg.extend_from_slice(&[0, 0]);
    msg.push(ACTION_GET);
    msg.push(0);
    msg.extend_from_slice(&TLV_MANAGEMENT.to_be_bytes());
    msg.extend_from_slice(&2u16.to_be_bytes());
    msg.extend_from_slice(&id.0.to_be_bytes());
    debug_assert_eq!(msg.len(), len);
    msg
}

fn push_port_identity(msg: &mut Vec<u8>, port: PortIdentity) {
    msg.extend_from_slice(&port.clock_identity.0);
    msg.extend_from_slice(&port.port_number.to_be_bytes());
}

/// A decoded management response.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub domain: u8,
    pub sequence_id: u16,
    pub source: PortIdentity,
    pub id: ManagementId,
    pub body: ResponseBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResponseBody {
    /// The data of the requested data set.
    Data(Vec<u8>),
    /// The request was rejected.
    Error { code: u16, message: String },
}

/// Decode a received message. Returns `Ok(None)` for valid PTP messages that are not management
/// responses.
pub fn decode_response(msg: &[u8]) -> Result<Option<Response>> {
    let mut r = Reader::new(msg);
    let message_type = r.u8()? & 0x0F;
    let version = r.u8()? & 0x0F;
    let length = r.u16()? as usize;
    if version != PTP_VERSION {
        return Err(Error::Malformed("unsupported PTP version"));
    }
    if length > msg.len() || length < MANAGEMENT_LEN {
        return Err(Error::Malformed("invalid message length"));
    }
    if message_type != MESSAGE_TYPE_MANAGEMENT {
        return Ok(None);
    }

    let mut r = Reader::new(&msg[..length]);
    r.skip(4)?;
    let domain = r.u8()?;
    r.skip(15)?;
    let source = r.port_identity()?;
    let sequence_id = r.u16()?;
    r.skip(2)?;
    // target port identity, boundary hops
    r.skip(12)?;
    let action = r.u8()? & 0x0F;
    r.skip(1)?;
    if action != ACTION_RESPONSE {
        return Ok(None);
    }

    let tlv_type = r.u16()?;
    let tlv_len = r.u16()? as usize;
    let mut tlv = Reader::new(r.bytes(tlv_len)?);
    let (id, body) = match tlv_type {
        TLV_MANAGEMENT => {
            let id = ManagementId(tlv.u16()?);
            (id, ResponseBody::Data(tlv.rest().to_vec()))
        }
        TLV_MANAGEMENT_ERROR_STATUS => {
            let code = tlv.u16()?;
            let id = ManagementId(tlv.u16()?);
            tlv.skip(4)?;
            // the display data is optional
            let message = tlv.text().unwrap_or_default();
            (id, ResponseBody::Error { code, message })
        }
        _ => return Err(Error::Malformed("unexpected TLV type")),
    };

    Ok(Some(Response {
        domain,
        sequence_id,
        source,
        id,
        body,
    }))
}

/// Name of a management error status code.
pub fn error_name(code: u16) -> &'static str {
    match code {
        0x0001 => "RESPONSE_TOO_BIG",
        0x0002 => "NO_SUCH_ID",
        0x0003 => "WRONG_LENGTH",
        0x0004 => "WRONG_VALUE",
        0x0005 => "NOT_SETABLE",
        0x0006 => "NOT_SUPPORTED",
        0xFFFE => "GENERAL_ERROR",
        _ => "UNKNOWN_ERROR",
    }
}

/// Bounds-checked big endian reader.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .ok_or(Error::Malformed("message too short"))?;
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut array = [0; N];
        array.copy_from_slice(self.bytes(N)?);
        Ok(array)
    }

    pub(crate) fn rest(&mut self) -> &'a [u8] {
        let rest = &self.data[self.pos..];
        self.pos = self.data.len();
        rest
    }

    pub(crate) fn skip(&mut self, len: usize) -> Result<()> {
        self.bytes(len).map(|_| ())
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn i8(&mut self) -> Result<i8> {
        Ok(self.u8()? as i8)
    }

    pub(crate) fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    pub(crate) fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    pub(crate) fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.array()?))
    }

    /// TimeInterval: nanoseconds multiplied by 2^16
    pub(crate) fn time_interval(&mut self) -> Result<f64> {
        Ok(self.i64()? as f64 / 65536.0)
    }

    pub(crate) fn clock_identity(&mut self) -> Result<ClockIdentity> {
        Ok(ClockIdentity(self.array()?))
    }

    pub(crate) fn port_identity(&mut self) -> Result<PortIdentity> {
        Ok(PortIdentity {
            clock_identity: self.clock_identity()?,
            port_number: self.u16()?,
        })
    }

    pub(crate) fn clock_quality(&mut self) -> Result<ClockQuality> {
        Ok(ClockQuality {
            clock_class: self.u8()?,
            clock_accuracy: self.u8()?,
            offset_scaled_log_variance: self.u16()?,
        })
    }

    /// PTPText: length byte followed by UTF-8 text
    pub(crate) fn text(&mut self) -> Result<String> {
        let len = self.u8()? as usize;
        let text = self.bytes(len)?;
        String::from_utf8(text.to_vec()).map_err(|_| Error::Malformed("text is not UTF-8"))
    }
}
