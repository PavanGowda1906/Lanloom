//! RNDIS wire codec: control messages (EP0 encapsulated command/response) and data packets (bulk).
//!
//! Pure and allocation-light; every phone-supplied length/offset is bounds-checked and malformed input returns
//! `CodecError`, never panics (fuzzed later, PLAN.md T-R1). All fields are little-endian u32. Offsets inside a
//! message are relative to byte 8 (just after MessageType + MessageLength), per the RNDIS spec.
//!
//! Field layout cross-checked against TetherKitNext `include/tetherkitnext/rndis/protocol.h` (MIT).

use thiserror::Error;

// ---------- message types ----------
pub const MSG_PACKET: u32 = 0x0000_0001;
pub const MSG_INITIALIZE: u32 = 0x0000_0002;
pub const MSG_HALT: u32 = 0x0000_0003;
pub const MSG_QUERY: u32 = 0x0000_0004;
pub const MSG_SET: u32 = 0x0000_0005;
pub const MSG_RESET: u32 = 0x0000_0006;
pub const MSG_INDICATE_STATUS: u32 = 0x0000_0007;
pub const MSG_KEEPALIVE: u32 = 0x0000_0008;
pub const COMPLETION: u32 = 0x8000_0000;

// ---------- status codes (subset) ----------
pub const STATUS_SUCCESS: u32 = 0x0000_0000;
pub const STATUS_MEDIA_CONNECT: u32 = 0x4001_000B;
pub const STATUS_MEDIA_DISCONNECT: u32 = 0x4001_000C;

// ---------- OIDs used by the link ----------
pub const OID_GEN_CURRENT_PACKET_FILTER: u32 = 0x0001_010E;
pub const OID_802_3_PERMANENT_ADDRESS: u32 = 0x0101_0101;
/// DIRECTED | MULTICAST | ALL_MULTICAST | BROADCAST (what aarif2 sets and the V2437 accepted in T0.16).
pub const PACKET_FILTER_DEFAULT: u32 = 0x0000_000F;

// ---------- class requests on the comm interface (PLAN.md O-R3) ----------
pub const REQ_SEND_ENCAPSULATED_COMMAND: u8 = 0x00;
pub const REQ_GET_ENCAPSULATED_RESPONSE: u8 = 0x01;

pub const RNDIS_MAJOR: u32 = 1;
pub const RNDIS_MINOR: u32 = 0;
pub const PACKET_HEADER_LEN: usize = 44;
const HDR: usize = 8; // MessageType + MessageLength
const OFFSET_BASE: usize = 8;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CodecError {
    #[error("truncated: need {need} bytes, have {have}")]
    Truncated { need: usize, have: usize },
    #[error("message length {len} invalid for buffer of {buf}")]
    BadLength { len: usize, buf: usize },
    #[error("field {field} out of bounds")]
    OutOfBounds { field: &'static str },
    #[error("frame too large for transfer ({len} > {max})")]
    TooLarge { len: usize, max: usize },
}

#[inline]
fn rd(b: &[u8], at: usize) -> Result<u32, CodecError> {
    let s = b.get(at..at + 4).ok_or(CodecError::Truncated { need: at + 4, have: b.len() })?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
#[inline]
fn wr(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

// ============================================================ control: host -> device

/// REMOTE_NDIS_INITIALIZE_MSG (24 bytes).
pub fn encode_initialize(request_id: u32, max_transfer: u32) -> [u8; 24] {
    let mut m = [0u8; 24];
    wr(&mut m, 0, MSG_INITIALIZE);
    wr(&mut m, 4, 24);
    wr(&mut m, 8, request_id);
    wr(&mut m, 12, RNDIS_MAJOR);
    wr(&mut m, 16, RNDIS_MINOR);
    wr(&mut m, 20, max_transfer);
    m
}

/// REMOTE_NDIS_QUERY_MSG with an empty input buffer (28 bytes).
pub fn encode_query(request_id: u32, oid: u32) -> [u8; 28] {
    let mut m = [0u8; 28];
    wr(&mut m, 0, MSG_QUERY);
    wr(&mut m, 4, 28);
    wr(&mut m, 8, request_id);
    wr(&mut m, 12, oid);
    // InformationBufferLength = 0, InformationBufferOffset = 20 (relative to byte 8), DeviceVcHandle = 0
    wr(&mut m, 20, 20);
    m
}

/// REMOTE_NDIS_SET_MSG carrying `info` inline after the 28-byte header.
pub fn encode_set(request_id: u32, oid: u32, info: &[u8]) -> Vec<u8> {
    let len = 28 + info.len();
    let mut m = vec![0u8; len];
    wr(&mut m, 0, MSG_SET);
    wr(&mut m, 4, len as u32);
    wr(&mut m, 8, request_id);
    wr(&mut m, 12, oid);
    wr(&mut m, 16, info.len() as u32);
    wr(&mut m, 20, 20);
    m[28..].copy_from_slice(info);
    m
}

/// REMOTE_NDIS_KEEPALIVE_CMPLT (16 bytes): our answer to a device-initiated keepalive.
pub fn encode_keepalive_cmplt(request_id: u32) -> [u8; 16] {
    let mut m = [0u8; 16];
    wr(&mut m, 0, MSG_KEEPALIVE | COMPLETION);
    wr(&mut m, 4, 16);
    wr(&mut m, 8, request_id);
    wr(&mut m, 12, STATUS_SUCCESS);
    m
}

// ============================================================ control: device -> host

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    InitializeCmplt { request_id: u32, status: u32, max_packets_per_transfer: u32, max_transfer: u32, alignment: u32 },
    QueryCmplt { request_id: u32, status: u32, info: Vec<u8> },
    SetCmplt { request_id: u32, status: u32 },
    ResetCmplt { status: u32 },
    KeepAlive { request_id: u32 },
    KeepAliveCmplt { request_id: u32, status: u32 },
    IndicateStatus { status: u32 },
    Other { message_type: u32 },
}

/// Parse one GET_ENCAPSULATED_RESPONSE payload.
pub fn parse_control(b: &[u8]) -> Result<ControlMsg, CodecError> {
    let ty = rd(b, 0)?;
    let len = rd(b, 4)? as usize;
    if len < HDR || len > b.len() {
        return Err(CodecError::BadLength { len, buf: b.len() });
    }
    let b = &b[..len];
    Ok(match ty {
        t if t == MSG_INITIALIZE | COMPLETION => ControlMsg::InitializeCmplt {
            request_id: rd(b, 8)?,
            status: rd(b, 12)?,
            max_packets_per_transfer: rd(b, 32)?,
            max_transfer: rd(b, 36)?,
            alignment: rd(b, 40)?,
        },
        t if t == MSG_QUERY | COMPLETION => {
            let request_id = rd(b, 8)?;
            let status = rd(b, 12)?;
            let ilen = rd(b, 16)? as usize;
            let ioff = rd(b, 20)? as usize;
            let info = if ilen == 0 {
                Vec::new()
            } else {
                let start = OFFSET_BASE.checked_add(ioff).ok_or(CodecError::OutOfBounds { field: "info offset" })?;
                let end = start.checked_add(ilen).ok_or(CodecError::OutOfBounds { field: "info length" })?;
                b.get(start..end).ok_or(CodecError::OutOfBounds { field: "info buffer" })?.to_vec()
            };
            ControlMsg::QueryCmplt { request_id, status, info }
        }
        t if t == MSG_SET | COMPLETION => ControlMsg::SetCmplt { request_id: rd(b, 8)?, status: rd(b, 12)? },
        t if t == MSG_RESET | COMPLETION => ControlMsg::ResetCmplt { status: rd(b, 8)? },
        MSG_KEEPALIVE => ControlMsg::KeepAlive { request_id: rd(b, 8)? },
        t if t == MSG_KEEPALIVE | COMPLETION => {
            ControlMsg::KeepAliveCmplt { request_id: rd(b, 8)?, status: rd(b, 12)? }
        }
        MSG_INDICATE_STATUS => ControlMsg::IndicateStatus { status: rd(b, 8)? },
        other => ControlMsg::Other { message_type: other },
    })
}

// ============================================================ data path

/// Iterates the Ethernet frames inside one bulk-IN transfer (the device may aggregate several PACKET_MSGs).
/// Stops at the first malformed record and reports it once; frames before it are still yielded.
pub struct PacketIter<'a> {
    buf: &'a [u8],
    pos: usize,
    done: bool,
}

pub fn packets(buf: &[u8]) -> PacketIter<'_> {
    PacketIter { buf, pos: 0, done: false }
}

impl<'a> Iterator for PacketIter<'a> {
    type Item = Result<&'a [u8], CodecError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.done {
                return None;
            }
            let rest = &self.buf[self.pos..];
            // Trailing zero padding / short tail (e.g. ZLP alignment) ends the transfer quietly.
            if rest.len() < HDR || rd(rest, 0).ok() == Some(0) {
                self.done = true;
                return None;
            }
            let r = (|| {
                let ty = rd(rest, 0)?;
                let len = rd(rest, 4)? as usize;
                if len < HDR || len > rest.len() {
                    return Err(CodecError::BadLength { len, buf: rest.len() });
                }
                Ok((ty, len))
            })();
            let (ty, len) = match r {
                Ok(v) => v,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            };
            let msg = &rest[..len];
            self.pos += len;
            if ty != MSG_PACKET {
                continue; // not data (should not appear on bulk IN); skip it
            }
            let frame = (|| {
                let doff = rd(msg, 8)? as usize;
                let dlen = rd(msg, 12)? as usize;
                let start = OFFSET_BASE.checked_add(doff).ok_or(CodecError::OutOfBounds { field: "data offset" })?;
                let end = start.checked_add(dlen).ok_or(CodecError::OutOfBounds { field: "data length" })?;
                msg.get(start..end).ok_or(CodecError::OutOfBounds { field: "data" })
            })();
            match frame {
                Ok([]) => continue,
                Ok(f) => return Some(Ok(f)),
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Append one Ethernet frame as a PACKET_MSG to `out` (multi-packet TX aggregation: call repeatedly while
/// `out.len() + PACKET_HEADER_LEN + frame.len() <= max_transfer`). Returns the bytes appended.
pub fn push_packet(out: &mut Vec<u8>, frame: &[u8], max_transfer: usize) -> Result<usize, CodecError> {
    let total = PACKET_HEADER_LEN + frame.len();
    if out.len() + total > max_transfer {
        return Err(CodecError::TooLarge { len: out.len() + total, max: max_transfer });
    }
    let at = out.len();
    out.resize(at + PACKET_HEADER_LEN, 0);
    wr(out, at, MSG_PACKET);
    wr(out, at + 4, total as u32);
    wr(out, at + 8, (PACKET_HEADER_LEN - OFFSET_BASE) as u32); // DataOffset = 36
    wr(out, at + 12, frame.len() as u32);
    out.extend_from_slice(frame);
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_layout() {
        let m = encode_initialize(7, 16384);
        assert_eq!(rd(&m, 0).unwrap(), 2);
        assert_eq!(rd(&m, 4).unwrap(), 24);
        assert_eq!(rd(&m, 8).unwrap(), 7);
        assert_eq!((rd(&m, 12).unwrap(), rd(&m, 16).unwrap()), (1, 0));
        assert_eq!(rd(&m, 20).unwrap(), 16384);
    }

    #[test]
    fn query_and_set_layout() {
        let q = encode_query(3, OID_802_3_PERMANENT_ADDRESS);
        assert_eq!(rd(&q, 4).unwrap(), 28);
        assert_eq!(rd(&q, 12).unwrap(), OID_802_3_PERMANENT_ADDRESS);
        assert_eq!(rd(&q, 16).unwrap(), 0);
        assert_eq!(rd(&q, 20).unwrap(), 20);
        let s = encode_set(4, OID_GEN_CURRENT_PACKET_FILTER, &PACKET_FILTER_DEFAULT.to_le_bytes());
        assert_eq!(s.len(), 32);
        assert_eq!(rd(&s, 4).unwrap(), 32);
        assert_eq!(rd(&s, 16).unwrap(), 4);
        assert_eq!(rd(&s, 28).unwrap(), 0x0F);
    }

    fn init_cmplt(req: u32) -> Vec<u8> {
        let mut m = vec![0u8; 52];
        wr(&mut m, 0, MSG_INITIALIZE | COMPLETION);
        wr(&mut m, 4, 52);
        wr(&mut m, 8, req);
        wr(&mut m, 16, 1);
        wr(&mut m, 32, 1);
        wr(&mut m, 36, 15800);
        m
    }

    #[test]
    fn parse_init_cmplt() {
        // max_transfer 15800 is what the V2437 reported to AndroidTether ("init complete: max_transfer=15800").
        let m = parse_control(&init_cmplt(1)).unwrap();
        assert_eq!(
            m,
            ControlMsg::InitializeCmplt { request_id: 1, status: 0, max_packets_per_transfer: 1, max_transfer: 15800, alignment: 0 }
        );
    }

    #[test]
    fn parse_query_cmplt_mac() {
        let mac = [0x02, 0xb4, 0x5a, 0x41, 0x3a, 0x6b]; // device-reported MAC seen in T0.16
        let mut m = vec![0u8; 24 + 6];
        wr(&mut m, 0, MSG_QUERY | COMPLETION);
        wr(&mut m, 4, 30);
        wr(&mut m, 8, 2);
        wr(&mut m, 16, 6);
        wr(&mut m, 20, 16);
        m[24..].copy_from_slice(&mac);
        assert_eq!(parse_control(&m).unwrap(), ControlMsg::QueryCmplt { request_id: 2, status: 0, info: mac.to_vec() });
    }

    #[test]
    fn parse_rejects_hostile_offsets() {
        let mut m = vec![0u8; 24];
        wr(&mut m, 0, MSG_QUERY | COMPLETION);
        wr(&mut m, 4, 24);
        wr(&mut m, 16, 6);
        wr(&mut m, 20, u32::MAX); // offset overflow
        assert!(matches!(parse_control(&m), Err(CodecError::OutOfBounds { .. })));
        wr(&mut m, 20, 1000); // past the end
        assert!(matches!(parse_control(&m), Err(CodecError::OutOfBounds { .. })));
        wr(&mut m, 4, 4096); // length larger than buffer
        assert!(matches!(parse_control(&m), Err(CodecError::BadLength { .. })));
        assert!(matches!(parse_control(&[1, 2, 3]), Err(CodecError::Truncated { .. })));
    }

    #[test]
    fn keepalive_roundtrip() {
        let mut k = vec![0u8; 12];
        wr(&mut k, 0, MSG_KEEPALIVE);
        wr(&mut k, 4, 12);
        wr(&mut k, 8, 99);
        assert_eq!(parse_control(&k).unwrap(), ControlMsg::KeepAlive { request_id: 99 });
        let r = encode_keepalive_cmplt(99);
        assert_eq!(parse_control(&r).unwrap(), ControlMsg::KeepAliveCmplt { request_id: 99, status: 0 });
    }

    #[test]
    fn multi_packet_roundtrip() {
        let f1 = vec![0xAAu8; 60];
        let f2 = vec![0xBBu8; 1514];
        let mut out = Vec::new();
        push_packet(&mut out, &f1, 16384).unwrap();
        push_packet(&mut out, &f2, 16384).unwrap();
        out.extend_from_slice(&[0u8; 7]); // trailing padding must be ignored
        let got: Vec<_> = packets(&out).collect::<Result<_, _>>().unwrap();
        assert_eq!(got, vec![&f1[..], &f2[..]]);
    }

    #[test]
    fn tx_aggregation_respects_max_transfer() {
        let mut out = Vec::new();
        let f = vec![0u8; 1514];
        let mut n = 0;
        while push_packet(&mut out, &f, 15800).is_ok() {
            n += 1;
        }
        assert_eq!(n, 15800 / (PACKET_HEADER_LEN + 1514));
        assert!(out.len() <= 15800);
    }

    #[test]
    fn packets_stop_on_malformed_record() {
        let mut out = Vec::new();
        push_packet(&mut out, &[1u8; 64], 4096).unwrap();
        let mut bad = vec![0u8; 44];
        wr(&mut bad, 0, MSG_PACKET);
        wr(&mut bad, 4, 44);
        wr(&mut bad, 8, 36);
        wr(&mut bad, 12, 5000); // data length beyond the record
        out.extend_from_slice(&bad);
        let mut it = packets(&out);
        assert_eq!(it.next().unwrap().unwrap(), &[1u8; 64][..]);
        assert!(matches!(it.next(), Some(Err(CodecError::OutOfBounds { .. }))));
        assert!(it.next().is_none());
    }

    #[test]
    fn packets_never_panic_on_garbage() {
        // Cheap stand-in for the cargo-fuzz target (T-R1): deterministic pseudo-random buffers.
        let mut x: u32 = 0x1234_5678;
        for len in 0..600 {
            let buf: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            for r in packets(&buf) {
                let _ = r;
            }
            let _ = parse_control(&buf);
        }
    }
}
