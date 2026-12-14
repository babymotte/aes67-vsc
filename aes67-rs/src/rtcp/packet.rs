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

//! Reading and writing the RTCP packets of RFC 3550 that AES67 devices exchange: sender and receiver
//! reports, source descriptions (only the CNAME is kept) and BYE. Other packet types are skipped.

use thiserror::Error;

const VERSION: u8 = 2;
const PT_SR: u8 = 200;
const PT_RR: u8 = 201;
const PT_SDES: u8 = 202;
const PT_BYE: u8 = 203;
const SDES_END: u8 = 0;
const SDES_CNAME: u8 = 1;
/// The most report blocks (or sources) one packet can hold, the size of the count field.
const MAX_COUNT: usize = 31;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RtcpError {
    #[error("packet is too short")]
    Truncated,
    #[error("unsupported RTCP version {0}")]
    Version(u8),
    #[error("packet length does not match its content")]
    Length,
}

pub type RtcpResult<T> = Result<T, RtcpError>;

/// How a receiver received one source, see RFC 3550 section 6.4.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReportBlock {
    /// The source this block is about.
    pub ssrc: u32,
    /// The fraction of packets lost since the previous report, in 1/256.
    pub fraction_lost: u8,
    /// The number of packets lost since reception started. Negative if duplicates arrived. Limited to
    /// 24 bits.
    pub cumulative_lost: i32,
    pub extended_highest_seq: u32,
    /// Interarrival jitter, in RTP timestamp units.
    pub jitter: u32,
    /// The middle 32 bits of the NTP timestamp of the last sender report received from the source, 0 if
    /// there was none.
    pub last_sr: u32,
    /// The time since that sender report was received, in 1/65536 seconds.
    pub delay_since_last_sr: u32,
}

/// What a sender reports about what it sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SenderInfo {
    /// Wallclock time, in NTP format.
    pub ntp_timestamp: u64,
    /// The RTP timestamp that corresponds to `ntp_timestamp`.
    pub rtp_timestamp: u32,
    pub packet_count: u32,
    pub octet_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcpPacket {
    SenderReport {
        ssrc: u32,
        info: SenderInfo,
        reports: Vec<ReportBlock>,
    },
    ReceiverReport {
        ssrc: u32,
        reports: Vec<ReportBlock>,
    },
    /// The CNAME of each source described; other items are skipped.
    SourceDescription(Vec<(u32, Option<String>)>),
    Bye {
        ssrcs: Vec<u32>,
        reason: Option<String>,
    },
    /// A packet type this module does not handle.
    Other { packet_type: u8 },
}

/// Read all packets of a compound RTCP packet.
pub fn parse_compound(mut data: &[u8]) -> RtcpResult<Vec<RtcpPacket>> {
    let mut packets = vec![];
    while !data.is_empty() {
        if data.len() < 4 {
            return Err(RtcpError::Truncated);
        }
        let version = data[0] >> 6;
        if version != VERSION {
            return Err(RtcpError::Version(version));
        }
        let padding = data[0] & 0x20 != 0;
        let count = (data[0] & 0x1f) as usize;
        let packet_type = data[1];
        let len = (u16::from_be_bytes([data[2], data[3]]) as usize + 1) * 4;
        if data.len() < len {
            return Err(RtcpError::Truncated);
        }
        let mut body = &data[4..len];
        if padding {
            let pad = *body.last().ok_or(RtcpError::Length)? as usize;
            if pad == 0 || pad > body.len() {
                return Err(RtcpError::Length);
            }
            body = &body[..body.len() - pad];
        }
        packets.push(parse_packet(packet_type, count, body)?);
        data = &data[len..];
    }
    Ok(packets)
}

fn parse_packet(packet_type: u8, count: usize, body: &[u8]) -> RtcpResult<RtcpPacket> {
    let mut r = Reader(body);
    Ok(match packet_type {
        PT_SR => RtcpPacket::SenderReport {
            ssrc: r.u32()?,
            info: SenderInfo {
                ntp_timestamp: r.u64()?,
                rtp_timestamp: r.u32()?,
                packet_count: r.u32()?,
                octet_count: r.u32()?,
            },
            reports: report_blocks(&mut r, count)?,
        },
        PT_RR => RtcpPacket::ReceiverReport {
            ssrc: r.u32()?,
            reports: report_blocks(&mut r, count)?,
        },
        PT_SDES => {
            let mut chunks = Vec::with_capacity(count);
            for _ in 0..count {
                chunks.push(sdes_chunk(&mut r)?);
            }
            RtcpPacket::SourceDescription(chunks)
        }
        PT_BYE => {
            let mut ssrcs = Vec::with_capacity(count);
            for _ in 0..count {
                ssrcs.push(r.u32()?);
            }
            let reason = if r.0.is_empty() {
                None
            } else {
                let len = r.u8()? as usize;
                Some(String::from_utf8_lossy(r.bytes(len)?).into_owned())
            };
            RtcpPacket::Bye { ssrcs, reason }
        }
        packet_type => RtcpPacket::Other { packet_type },
    })
}

fn report_blocks(r: &mut Reader, count: usize) -> RtcpResult<Vec<ReportBlock>> {
    let mut blocks = Vec::with_capacity(count);
    for _ in 0..count {
        let ssrc = r.u32()?;
        let lost = r.u32()?;
        // the cumulative number is a signed 24 bit value
        let cumulative_lost = ((lost << 8) as i32) >> 8;
        blocks.push(ReportBlock {
            ssrc,
            fraction_lost: (lost >> 24) as u8,
            cumulative_lost,
            extended_highest_seq: r.u32()?,
            jitter: r.u32()?,
            last_sr: r.u32()?,
            delay_since_last_sr: r.u32()?,
        });
    }
    Ok(blocks)
}

fn sdes_chunk(r: &mut Reader) -> RtcpResult<(u32, Option<String>)> {
    let start = r.0.len();
    let ssrc = r.u32()?;
    let mut cname = None;
    loop {
        let item = r.u8()?;
        if item == SDES_END {
            break;
        }
        let len = r.u8()? as usize;
        let value = r.bytes(len)?;
        if item == SDES_CNAME {
            cname = Some(String::from_utf8_lossy(value).into_owned());
        }
    }
    // chunks are padded with null bytes to a multiple of 4
    let read = start - r.0.len();
    r.bytes(read.next_multiple_of(4) - read)?;
    Ok((ssrc, cname))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> RtcpResult<&'a [u8]> {
        if self.0.len() < len {
            return Err(RtcpError::Truncated);
        }
        let (bytes, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(bytes)
    }

    fn u8(&mut self) -> RtcpResult<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u32(&mut self) -> RtcpResult<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> RtcpResult<u64> {
        Ok((self.u32()? as u64) << 32 | self.u32()? as u64)
    }
}

impl RtcpPacket {
    /// Append the packet to `out`, e.g. to build a compound packet. At most 31 report blocks, SDES chunks
    /// or BYE sources are written, and text is cut to 255 bytes.
    pub fn write(&self, out: &mut Vec<u8>) {
        let start = out.len();
        let (packet_type, count) = match self {
            RtcpPacket::SenderReport {
                ssrc,
                info,
                reports,
            } => {
                out.extend_from_slice(&[0; 4]);
                out.extend_from_slice(&ssrc.to_be_bytes());
                out.extend_from_slice(&info.ntp_timestamp.to_be_bytes());
                out.extend_from_slice(&info.rtp_timestamp.to_be_bytes());
                out.extend_from_slice(&info.packet_count.to_be_bytes());
                out.extend_from_slice(&info.octet_count.to_be_bytes());
                (PT_SR, write_report_blocks(reports, out))
            }
            RtcpPacket::ReceiverReport { ssrc, reports } => {
                out.extend_from_slice(&[0; 4]);
                out.extend_from_slice(&ssrc.to_be_bytes());
                (PT_RR, write_report_blocks(reports, out))
            }
            RtcpPacket::SourceDescription(chunks) => {
                out.extend_from_slice(&[0; 4]);
                let chunks = &chunks[..chunks.len().min(MAX_COUNT)];
                for (ssrc, cname) in chunks {
                    let chunk_start = out.len();
                    out.extend_from_slice(&ssrc.to_be_bytes());
                    if let Some(cname) = cname {
                        out.push(SDES_CNAME);
                        write_text(cname, out);
                    }
                    out.push(SDES_END);
                    pad(out, chunk_start);
                }
                (PT_SDES, chunks.len())
            }
            RtcpPacket::Bye { ssrcs, reason } => {
                out.extend_from_slice(&[0; 4]);
                let ssrcs = &ssrcs[..ssrcs.len().min(MAX_COUNT)];
                for ssrc in ssrcs {
                    out.extend_from_slice(&ssrc.to_be_bytes());
                }
                if let Some(reason) = reason {
                    let reason_start = out.len();
                    write_text(reason, out);
                    pad(out, reason_start);
                }
                (PT_BYE, ssrcs.len())
            }
            // nothing to write, the content is unknown
            RtcpPacket::Other { .. } => return,
        };
        let words = ((out.len() - start) / 4 - 1) as u16;
        out[start] = VERSION << 6 | count as u8;
        out[start + 1] = packet_type;
        out[start + 2..start + 4].copy_from_slice(&words.to_be_bytes());
    }
}

/// Write a compound packet.
pub fn write_compound(packets: &[RtcpPacket]) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    for packet in packets {
        packet.write(&mut out);
    }
    out
}

fn write_report_blocks(reports: &[ReportBlock], out: &mut Vec<u8>) -> usize {
    let reports = &reports[..reports.len().min(MAX_COUNT)];
    for block in reports {
        let cumulative_lost = block.cumulative_lost.clamp(-0x80_0000, 0x7f_ffff) as u32 & 0xff_ffff;
        out.extend_from_slice(&block.ssrc.to_be_bytes());
        out.extend_from_slice(
            &((block.fraction_lost as u32) << 24 | cumulative_lost).to_be_bytes(),
        );
        out.extend_from_slice(&block.extended_highest_seq.to_be_bytes());
        out.extend_from_slice(&block.jitter.to_be_bytes());
        out.extend_from_slice(&block.last_sr.to_be_bytes());
        out.extend_from_slice(&block.delay_since_last_sr.to_be_bytes());
    }
    reports.len()
}

/// Write a length-prefixed text of at most 255 bytes, cut at a character boundary.
fn write_text(text: &str, out: &mut Vec<u8>) {
    let mut len = text.len().min(255);
    while !text.is_char_boundary(len) {
        len -= 1;
    }
    out.push(len as u8);
    out.extend_from_slice(&text.as_bytes()[..len]);
}

/// Pad with null bytes to a multiple of 4 bytes since `start`.
fn pad(out: &mut Vec<u8>, start: usize) {
    let len = out.len() - start;
    out.resize(start + len.next_multiple_of(4), 0);
}

#[cfg(test)]
mod test {
    use super::*;

    fn block(ssrc: u32, cumulative_lost: i32) -> ReportBlock {
        ReportBlock {
            ssrc,
            fraction_lost: 12,
            cumulative_lost,
            extended_highest_seq: 0x0001_ffff,
            jitter: 42,
            last_sr: 0x1234_5678,
            delay_since_last_sr: 65536,
        }
    }

    #[test]
    fn compound_packets_round_trip() {
        let packets = vec![
            RtcpPacket::SenderReport {
                ssrc: 1,
                info: SenderInfo {
                    ntp_timestamp: 0x0102_0304_0506_0708,
                    rtp_timestamp: 9,
                    packet_count: 10,
                    octet_count: 11,
                },
                reports: vec![block(2, 5)],
            },
            RtcpPacket::ReceiverReport {
                ssrc: 3,
                reports: vec![block(1, -1), block(4, 0)],
            },
            RtcpPacket::SourceDescription(vec![
                (1, Some("aes67@192.168.1.1".to_owned())),
                (3, Some("abc".to_owned())),
                (5, None),
            ]),
            RtcpPacket::Bye {
                ssrcs: vec![1],
                reason: Some("stopped".to_owned()),
            },
        ];
        let data = write_compound(&packets);
        assert_eq!(data.len() % 4, 0);
        assert_eq!(parse_compound(&data), Ok(packets));
    }

    #[test]
    fn empty_reports_and_byes_round_trip() {
        let packets = vec![
            RtcpPacket::ReceiverReport {
                ssrc: 7,
                reports: vec![],
            },
            RtcpPacket::Bye {
                ssrcs: vec![7],
                reason: None,
            },
        ];
        let data = write_compound(&packets);
        // header and SSRC only
        assert_eq!(&data[..8], &[0x80, 201, 0, 1, 0, 0, 0, 7]);
        assert_eq!(parse_compound(&data), Ok(packets));
    }

    #[test]
    fn a_receiver_report_from_the_rfc_layout_is_read() {
        // RR from SSRC 0x11223344 about 0x55667788: 1/4 lost, 3 in total, highest seq 0x00010010,
        // jitter 0x20, LSR 0xaabbccdd, DLSR 0x00008000
        let data = [
            0x81, 201, 0, 7, //
            0x11, 0x22, 0x33, 0x44, //
            0x55, 0x66, 0x77, 0x88, //
            0x40, 0x00, 0x00, 0x03, //
            0x00, 0x01, 0x00, 0x10, //
            0x00, 0x00, 0x00, 0x20, //
            0xaa, 0xbb, 0xcc, 0xdd, //
            0x00, 0x00, 0x80, 0x00,
        ];
        assert_eq!(
            parse_compound(&data),
            Ok(vec![RtcpPacket::ReceiverReport {
                ssrc: 0x1122_3344,
                reports: vec![ReportBlock {
                    ssrc: 0x5566_7788,
                    fraction_lost: 64,
                    cumulative_lost: 3,
                    extended_highest_seq: 0x0001_0010,
                    jitter: 0x20,
                    last_sr: 0xaabb_ccdd,
                    delay_since_last_sr: 0x8000,
                }],
            }])
        );
    }

    #[test]
    fn negative_and_large_losses_are_limited_to_24_bits() {
        let packets = |lost| {
            vec![RtcpPacket::ReceiverReport {
                ssrc: 1,
                reports: vec![block(2, lost)],
            }]
        };
        let lost = |data: Vec<u8>| match &parse_compound(&data).expect("valid")[0] {
            RtcpPacket::ReceiverReport { reports, .. } => reports[0].cumulative_lost,
            _ => unreachable!(),
        };
        assert_eq!(lost(write_compound(&packets(-3))), -3);
        assert_eq!(lost(write_compound(&packets(i32::MAX))), 0x7f_ffff);
        assert_eq!(lost(write_compound(&packets(i32::MIN))), -0x80_0000);
    }

    #[test]
    fn unknown_packet_types_are_skipped() {
        let mut data = vec![0x80, 204, 0, 1, 0, 0, 0, 1];
        RtcpPacket::Bye {
            ssrcs: vec![2],
            reason: None,
        }
        .write(&mut data);
        assert_eq!(
            parse_compound(&data),
            Ok(vec![
                RtcpPacket::Other { packet_type: 204 },
                RtcpPacket::Bye {
                    ssrcs: vec![2],
                    reason: None
                }
            ])
        );
    }

    #[test]
    fn padding_is_removed() {
        // BYE for one source with 4 bytes of padding
        let data = [0xa1, 203, 0, 2, 0, 0, 0, 9, 0, 0, 0, 4];
        assert_eq!(
            parse_compound(&data),
            Ok(vec![RtcpPacket::Bye {
                ssrcs: vec![9],
                reason: None
            }])
        );
    }

    #[test]
    fn malformed_packets_are_rejected() {
        assert_eq!(parse_compound(&[0x80, 201, 0]), Err(RtcpError::Truncated));
        assert_eq!(
            parse_compound(&[0x40, 201, 0, 0]),
            Err(RtcpError::Version(1))
        );
        // claims 2 words, has 1
        assert_eq!(
            parse_compound(&[0x80, 201, 0, 2, 0, 0, 0, 1]),
            Err(RtcpError::Truncated)
        );
        // claims one report block, has none
        assert_eq!(
            parse_compound(&[0x81, 201, 0, 1, 0, 0, 0, 1]),
            Err(RtcpError::Truncated)
        );
    }

    #[test]
    fn long_texts_are_cut_at_a_character_boundary() {
        let cname = "ä".repeat(200);
        let data = write_compound(&[RtcpPacket::SourceDescription(vec![(1, Some(cname))])]);
        match &parse_compound(&data).expect("valid")[0] {
            RtcpPacket::SourceDescription(chunks) => {
                let cname = chunks[0].1.as_ref().expect("cname");
                assert_eq!(cname.len(), 254);
                assert!(cname.chars().all(|c| c == 'ä'));
            }
            _ => unreachable!(),
        }
    }
}
