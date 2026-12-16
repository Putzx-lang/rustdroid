//! The scrcpy v5.0.1 wire protocol, as implemented by `scrcpy-server`.
//!
//! Layout references (upstream v5.0.1):
//! - `app/src/demuxer.c` — packet header parsing
//! - `server/.../device/Streamer.java` — packet header writing
//! - `server/.../device/DesktopConnection.java` — device name field
//!
//! All multi-byte integers are big-endian.

use std::io::{ErrorKind, Read};

use anyhow::{Context, Result, bail};

/// Length of the device name field sent once on the first socket.
pub const DEVICE_NAME_LEN: usize = 64;

/// Length of the packet header preceding every video/audio packet.
pub const PACKET_HEADER_LEN: usize = 12;

/// Non-media packet (codec configuration).
pub const PACKET_FLAG_CONFIG: u64 = 1 << 62;
/// Packet is a key frame.
pub const PACKET_FLAG_KEY_FRAME: u64 = 1 << 61;
/// Mask extracting the presentation timestamp.
pub const PACKET_PTS_MASK: u64 = PACKET_FLAG_KEY_FRAME - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
    Av1,
    Vp8,
    Vp9,
    Opus,
    Aac,
    Flac,
    Raw,
    Unknown(u32),
}

impl Codec {
    pub fn from_id(id: u32) -> Self {
        match id {
            0x6832_3634 => Self::H264,
            0x6832_3635 => Self::H265,
            0x0061_7631 => Self::Av1,
            0x0076_7038 => Self::Vp8,
            0x0076_7039 => Self::Vp9,
            0x6f70_7573 => Self::Opus,
            0x0061_6163 => Self::Aac,
            0x666c_6163 => Self::Flac,
            0x0072_6177 => Self::Raw,
            other => Self::Unknown(other),
        }
    }

    pub fn name(self) -> String {
        match self {
            Self::H264 => "h264".into(),
            Self::H265 => "h265".into(),
            Self::Av1 => "av1".into(),
            Self::Vp8 => "vp8".into(),
            Self::Vp9 => "vp9".into(),
            Self::Opus => "opus".into(),
            Self::Aac => "aac".into(),
            Self::Flac => "flac".into(),
            Self::Raw => "raw".into(),
            Self::Unknown(id) => format!("unknown(0x{id:08x})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    /// Video-only: the encoder was reconfigured (e.g. device rotation).
    Session {
        width: u32,
        height: u32,
        client_resized: bool,
    },
    /// A coded frame (or codec config packet) follows.
    Media {
        pts: Option<u64>,
        key_frame: bool,
        config: bool,
        size: u32,
    },
}

impl Header {
    pub fn payload_size(self) -> u32 {
        match self {
            Self::Session { .. } => 0,
            Self::Media { size, .. } => size,
        }
    }
}

pub fn parse_header(buf: &[u8; PACKET_HEADER_LEN]) -> Result<Header> {
    if buf[0] & 0x80 != 0 {
        return Ok(Header::Session {
            client_resized: buf[3] & 1 != 0,
            width: u32::from_be_bytes(buf[4..8].try_into().expect("4 bytes")),
            height: u32::from_be_bytes(buf[8..12].try_into().expect("4 bytes")),
        });
    }

    let pts_flags = u64::from_be_bytes(buf[0..8].try_into().expect("8 bytes"));
    let size = u32::from_be_bytes(buf[8..12].try_into().expect("4 bytes"));
    if size == 0 {
        bail!("invalid packet length: 0");
    }

    let config = pts_flags & PACKET_FLAG_CONFIG != 0;
    Ok(Header::Media {
        pts: if config {
            None
        } else {
            Some(pts_flags & PACKET_PTS_MASK)
        },
        key_frame: pts_flags & PACKET_FLAG_KEY_FRAME != 0,
        config,
        size,
    })
}

/// Read one packet header, or `None` on a clean end of stream.
///
/// One read loop for the whole 12-byte header (the old version issued a
/// 1-byte `read_exact` plus an 11-byte one per packet). A clean EOF before
/// the first byte is `None`; EOF mid-header is an error.
pub fn read_header(reader: &mut impl Read) -> Result<Option<Header>> {
    let mut buf = [0u8; PACKET_HEADER_LEN];
    let mut filled = 0;
    while filled < PACKET_HEADER_LEN {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => bail!("truncated packet header"),
            Ok(read) => filled += read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("could not read packet header"),
        }
    }
    Ok(Some(parse_header(&buf)?))
}

/// Consume the dummy byte the server writes on the first socket.
pub fn read_dummy(reader: &mut impl Read) -> Result<()> {
    let mut byte = [0u8; 1];
    reader
        .read_exact(&mut byte)
        .context("could not read dummy byte (server not reachable?)")?;
    Ok(())
}

pub fn read_device_name(reader: &mut impl Read) -> Result<String> {
    let mut buf = [0u8; DEVICE_NAME_LEN];
    reader
        .read_exact(&mut buf)
        .context("could not read device name")?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(DEVICE_NAME_LEN);
    Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
}

pub fn read_codec_id(reader: &mut impl Read) -> Result<Codec> {
    let mut buf = [0u8; 4];
    reader
        .read_exact(&mut buf)
        .context("could not read codec id")?;
    Ok(Codec::from_id(u32::from_be_bytes(buf)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_session_packet() {
        let buf = [0x80, 0, 0, 1, 0, 0, 0x04, 0x38, 0, 0, 0x07, 0x80];

        assert_eq!(
            parse_header(&buf).unwrap(),
            Header::Session {
                width: 1080,
                height: 1920,
                client_resized: true,
            }
        );
    }

    #[test]
    fn parses_key_frame_and_masks_pts() {
        let pts: u64 = 123_456;
        let header = (pts | PACKET_FLAG_KEY_FRAME).to_be_bytes();
        let mut buf = [0u8; PACKET_HEADER_LEN];
        buf[..8].copy_from_slice(&header);
        buf[8..].copy_from_slice(&4096u32.to_be_bytes());

        assert_eq!(
            parse_header(&buf).unwrap(),
            Header::Media {
                pts: Some(pts),
                key_frame: true,
                config: false,
                size: 4096,
            }
        );
    }

    #[test]
    fn config_packet_has_no_pts() {
        let mut buf = [0u8; PACKET_HEADER_LEN];
        buf[..8].copy_from_slice(&PACKET_FLAG_CONFIG.to_be_bytes());
        buf[8..].copy_from_slice(&17u32.to_be_bytes());

        assert_eq!(
            parse_header(&buf).unwrap(),
            Header::Media {
                pts: None,
                key_frame: false,
                config: true,
                size: 17,
            }
        );
    }

    #[test]
    fn rejects_zero_length_packet() {
        let buf = [0u8; PACKET_HEADER_LEN];
        let err = parse_header(&buf).unwrap_err();
        assert!(err.to_string().contains("invalid packet length"));
    }

    #[test]
    fn maps_codec_ids() {
        assert_eq!(Codec::from_id(0x6832_3634), Codec::H264);
        assert_eq!(Codec::from_id(0x0061_7631), Codec::Av1);
        assert_eq!(Codec::from_id(0x6f70_7573), Codec::Opus);
        assert_eq!(Codec::from_id(0xdead_beef), Codec::Unknown(0xdead_beef));
        assert_eq!(Codec::from_id(0x6832_3634).name(), "h264");
    }

    #[test]
    fn reads_device_name_without_nul() {
        let name = b"Pixel 9 Pro";
        let mut buf = [0u8; DEVICE_NAME_LEN];
        buf[..name.len()].copy_from_slice(name);

        assert_eq!(
            read_device_name(&mut Cursor::new(buf)).unwrap(),
            "Pixel 9 Pro"
        );
    }

    #[test]
    fn reads_device_name_when_field_is_full() {
        let buf = [b'x'; DEVICE_NAME_LEN];
        let name = read_device_name(&mut Cursor::new(buf)).unwrap();
        assert_eq!(name.len(), DEVICE_NAME_LEN);
    }

    #[test]
    fn read_header_returns_none_on_eof() {
        let mut cursor = Cursor::new(Vec::new());
        assert_eq!(read_header(&mut cursor).unwrap(), None);
    }

    #[test]
    fn read_header_reports_truncation() {
        let mut cursor = Cursor::new(vec![0u8; 5]);
        let err = read_header(&mut cursor).unwrap_err();
        assert!(err.to_string().contains("truncated packet header"));
    }
}
