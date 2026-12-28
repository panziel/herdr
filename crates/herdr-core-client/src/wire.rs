//! herdr-core 帧复用线协议编解码。
//! 帧格式：`[channel u32 LE][kind u8][len u32 LE][payload]`，单帧负载上限 16 MiB。

use std::fmt;
use std::io;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt};

pub const HEADER_LEN: usize = 9;
pub const MAX_PAYLOAD: usize = 16 << 20;
pub const INITIAL_WINDOW: usize = 256 * 1024;
pub const CREDIT_REPLENISH_THRESHOLD: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Data,
    Credit,
    Close,
    Resize,
    Focus,
    Facts,
    AutomaticInput,
    SizeControl,
    Unknown(u8),
}

impl FrameKind {
    pub const DATA: u8 = 0;
    pub const CREDIT: u8 = 1;
    pub const CLOSE: u8 = 2;
    pub const RESIZE: u8 = 3;
    pub const FOCUS: u8 = 4;
    pub const FACTS: u8 = 5;
    pub const AUTOMATIC_INPUT: u8 = 6;
    pub const SIZE_CONTROL: u8 = 7;

    pub fn as_u8(self) -> u8 {
        match self {
            Self::Data => Self::DATA,
            Self::Credit => Self::CREDIT,
            Self::Close => Self::CLOSE,
            Self::Resize => Self::RESIZE,
            Self::Focus => Self::FOCUS,
            Self::Facts => Self::FACTS,
            Self::AutomaticInput => Self::AUTOMATIC_INPUT,
            Self::SizeControl => Self::SIZE_CONTROL,
            Self::Unknown(raw) => raw,
        }
    }
}

impl From<u8> for FrameKind {
    fn from(raw: u8) -> Self {
        match raw {
            Self::DATA => Self::Data,
            Self::CREDIT => Self::Credit,
            Self::CLOSE => Self::Close,
            Self::RESIZE => Self::Resize,
            Self::FOCUS => Self::Focus,
            Self::FACTS => Self::Facts,
            Self::AUTOMATIC_INPUT => Self::AutomaticInput,
            Self::SIZE_CONTROL => Self::SizeControl,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeControl {
    pub cols: u16,
    pub rows: u16,
    pub leads: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub channel: u32,
    pub kind: FrameKind,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    PayloadTooLarge {
        len: usize,
        max: usize,
    },
    InvalidPayloadLen {
        kind: &'static str,
        expected: usize,
        actual: usize,
    },
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { len, max } => {
                write!(f, "帧负载长度 {len} 字节超过上限 {max} 字节")
            }
            Self::InvalidPayloadLen {
                kind,
                expected,
                actual,
            } => write!(f, "{kind} 帧长度应为 {expected} 字节，实际为 {actual} 字节"),
        }
    }
}

impl std::error::Error for WireError {}

pub fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Result<Vec<u8>, WireError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(WireError::PayloadTooLarge {
            len: payload.len(),
            max: MAX_PAYLOAD,
        });
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn decode_header(header: &[u8; HEADER_LEN]) -> Result<(u32, u8, usize), WireError> {
    let channel = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let kind = header[4];
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(WireError::PayloadTooLarge {
            len,
            max: MAX_PAYLOAD,
        });
    }
    Ok((channel, kind, len))
}

pub fn encode_credit(channel: u32, bytes: u32) -> Vec<u8> {
    let payload = bytes.to_le_bytes();
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(FrameKind::CREDIT);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

pub fn encode_resize(channel: u32, cols: u16, rows: u16) -> Vec<u8> {
    let mut payload = [0u8; 4];
    payload[0..2].copy_from_slice(&cols.to_le_bytes());
    payload[2..4].copy_from_slice(&rows.to_le_bytes());
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(FrameKind::RESIZE);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

pub fn encode_focus(channel: u32, focused: bool) -> Vec<u8> {
    let flag = [u8::from(focused)];
    let mut out = Vec::with_capacity(HEADER_LEN + 1);
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(FrameKind::FOCUS);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&flag);
    out
}

pub fn decode_resize(payload: &[u8]) -> Result<(u16, u16), WireError> {
    if payload.len() != 4 {
        return Err(WireError::InvalidPayloadLen {
            kind: "RESIZE",
            expected: 4,
            actual: payload.len(),
        });
    }
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    Ok((cols, rows))
}

pub fn decode_size_control(payload: &[u8]) -> Result<SizeControl, WireError> {
    if payload.len() != 5 {
        return Err(WireError::InvalidPayloadLen {
            kind: "SIZE_CONTROL",
            expected: 5,
            actual: payload.len(),
        });
    }
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    let leads = (payload[4] & 1) != 0;
    Ok(SizeControl { cols, rows, leads })
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<RawFrame>> {
    let mut header = [0u8; HEADER_LEN];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let (channel, kind, len) = decode_header(&header).map_err(io::Error::other)?;
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Some(RawFrame {
        channel,
        kind: FrameKind::from(kind),
        payload: Bytes::from(payload),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_and_endianness() {
        let encoded = encode_frame(7, FrameKind::DATA, b"hi").unwrap();
        assert_eq!(&encoded[0..4], &7u32.to_le_bytes());
        assert_eq!(encoded[4], FrameKind::DATA);
        assert_eq!(&encoded[5..9], &2u32.to_le_bytes());
        assert_eq!(&encoded[9..], b"hi");

        let header: [u8; HEADER_LEN] = encoded[..HEADER_LEN].try_into().unwrap();
        assert_eq!(decode_header(&header).unwrap(), (7, FrameKind::DATA, 2));
    }

    #[test]
    fn rejects_oversized_header_and_payload() {
        let mut header = [0u8; HEADER_LEN];
        header[5..9].copy_from_slice(&((MAX_PAYLOAD as u32) + 1).to_le_bytes());
        assert!(matches!(
            decode_header(&header),
            Err(WireError::PayloadTooLarge { .. })
        ));

        let oversized = vec![0u8; MAX_PAYLOAD + 1];
        assert!(matches!(
            encode_frame(0, FrameKind::DATA, &oversized),
            Err(WireError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn unknown_frame_kind_is_preserved() {
        assert_eq!(FrameKind::from(99), FrameKind::Unknown(99));
        assert_eq!(FrameKind::Unknown(99).as_u8(), 99);
    }

    #[test]
    fn control_frame_codecs() {
        let credit = encode_credit(3, 4096);
        assert_eq!(credit[4], FrameKind::CREDIT);
        assert_eq!(&credit[9..], &4096u32.to_le_bytes());

        let resize = encode_resize(4, 120, 40);
        assert_eq!(resize[4], FrameKind::RESIZE);
        assert_eq!(decode_resize(&resize[9..]).unwrap(), (120, 40));
        assert!(decode_resize(&[1, 2, 3]).is_err());

        let focus_on = encode_focus(5, true);
        let focus_off = encode_focus(5, false);
        assert_eq!(focus_on[9], 1);
        assert_eq!(focus_off[9], 0);

        let sc_lead = decode_size_control(&[80, 0, 24, 0, 1]).unwrap();
        assert_eq!(
            sc_lead,
            SizeControl {
                cols: 80,
                rows: 24,
                leads: true
            }
        );
        let sc_follow = decode_size_control(&[100, 0, 30, 0, 0b10]).unwrap();
        assert_eq!(
            sc_follow,
            SizeControl {
                cols: 100,
                rows: 30,
                leads: false
            }
        );
        assert!(decode_size_control(&[80, 0, 24, 0]).is_err());
    }

    #[tokio::test]
    async fn read_frame_handles_eof_and_payload() {
        let (mut client, mut server) = tokio::io::duplex(128);
        let frame = encode_frame(2, FrameKind::AUTOMATIC_INPUT, b"\x1b[?2048;1$y").unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut server, &frame)
            .await
            .unwrap();
        drop(server);

        let first = read_frame(&mut client).await.unwrap().unwrap();
        assert_eq!(first.channel, 2);
        assert_eq!(first.kind, FrameKind::AutomaticInput);
        assert_eq!(&first.payload[..], b"\x1b[?2048;1$y");
        assert!(read_frame(&mut client).await.unwrap().is_none());
    }
}
