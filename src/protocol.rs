//! Small length-prefixed binary protocol spoken over the Unix socket.
//!
//! Frame layout: `[kind: u8][len: u32 big-endian][payload: len bytes]`.

use std::io::{self, Read, Write};

pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

// Client -> server
pub const C_INPUT: u8 = 0x01;
pub const C_RESIZE: u8 = 0x02;
pub const C_ATTACH: u8 = 0x04;
pub const C_LIST: u8 = 0x05;
pub const C_KILL_SESSION: u8 = 0x06;
pub const C_KILL_SERVER: u8 = 0x07;

// Server -> client
pub const S_OUTPUT: u8 = 0x10;
pub const S_ATTACH_OK: u8 = 0x11;
pub const S_ERROR: u8 = 0x12;
pub const S_SESSION_LIST: u8 = 0x13;
pub const S_OK: u8 = 0x14;
pub const S_DETACHED: u8 = 0x15;

#[derive(Debug, Clone)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn write_frame<W: Write>(w: &mut W, kind: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..5].copy_from_slice(&len.to_be_bytes());
    w.write_all(&header)?;
    w.write_all(payload)?;
    w.flush()
}

/// Reads one frame. Returns `Ok(None)` on a clean EOF at a frame boundary.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0u8; 5];
    let mut read = 0;
    while read < header.len() {
        match r.read(&mut header[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated frame header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let kind = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds maximum length",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)?;
    }
    Ok(Some(Frame { kind, payload }))
}

#[derive(Debug, Clone)]
pub struct AttachRequest {
    pub create: bool,
    pub rows: u16,
    pub cols: u16,
    pub name: Option<String>,
    pub cwd: Option<String>,
    /// Outer terminal default foreground color, RGB.
    pub fg: [u8; 3],
    /// Outer terminal default background color, RGB.
    pub bg: [u8; 3],
}

pub fn encode_attach(req: &AttachRequest) -> Vec<u8> {
    let name = req.name.as_deref().unwrap_or("").as_bytes();
    let cwd = req.cwd.as_deref().unwrap_or("").as_bytes();
    let mut out = Vec::with_capacity(15 + name.len() + cwd.len());
    out.push(if req.create { 1 } else { 0 });
    out.extend_from_slice(&req.rows.to_be_bytes());
    out.extend_from_slice(&req.cols.to_be_bytes());
    out.extend_from_slice(&(name.len() as u16).to_be_bytes());
    out.extend_from_slice(&(cwd.len() as u16).to_be_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(cwd);
    out.extend_from_slice(&req.fg);
    out.extend_from_slice(&req.bg);
    out
}

pub fn decode_attach(payload: &[u8]) -> Option<AttachRequest> {
    if payload.len() < 15 {
        return None;
    }
    let create = match payload[0] {
        0 => false,
        1 => true,
        _ => return None,
    };
    let rows = u16::from_be_bytes([payload[1], payload[2]]);
    let cols = u16::from_be_bytes([payload[3], payload[4]]);
    let name_len = u16::from_be_bytes([payload[5], payload[6]]) as usize;
    let cwd_len = u16::from_be_bytes([payload[7], payload[8]]) as usize;
    let theme_start = 9 + name_len + cwd_len;
    if payload.len() != theme_start + 6 {
        return None;
    }
    let name_bytes = &payload[9..9 + name_len];
    let cwd_bytes = &payload[9 + name_len..theme_start];
    let fg = [
        payload[theme_start],
        payload[theme_start + 1],
        payload[theme_start + 2],
    ];
    let bg = [
        payload[theme_start + 3],
        payload[theme_start + 4],
        payload[theme_start + 5],
    ];
    let name = if name_len == 0 {
        None
    } else {
        Some(String::from_utf8(name_bytes.to_vec()).ok()?)
    };
    let cwd = if cwd_len == 0 {
        None
    } else {
        Some(String::from_utf8(cwd_bytes.to_vec()).ok()?)
    };
    Some(AttachRequest {
        create,
        rows,
        cols,
        name,
        cwd,
        fg,
        bg,
    })
}

pub fn encode_size(rows: u16, cols: u16) -> [u8; 4] {
    let r = rows.to_be_bytes();
    let c = cols.to_be_bytes();
    [r[0], r[1], c[0], c[1]]
}

pub fn decode_size(payload: &[u8]) -> Option<(u16, u16)> {
    if payload.len() != 4 {
        return None;
    }
    Some((
        u16::from_be_bytes([payload[0], payload[1]]),
        u16::from_be_bytes([payload[2], payload[3]]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, C_INPUT, b"hello").unwrap();
        write_frame(&mut buf, C_RESIZE, &[]).unwrap();
        let mut cursor = io::Cursor::new(buf);
        let f1 = read_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(f1.kind, C_INPUT);
        assert_eq!(f1.payload, b"hello");
        let f2 = read_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(f2.kind, C_RESIZE);
        assert!(f2.payload.is_empty());
        assert!(read_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn truncated_frame_is_error() {
        let mut cursor = io::Cursor::new(vec![C_INPUT, 0, 0, 0, 5, 1, 2]);
        assert!(read_frame(&mut cursor).is_err());
        let mut cursor = io::Cursor::new(vec![C_INPUT, 0, 0]);
        assert!(read_frame(&mut cursor).is_err());
        // Too large
        let mut cursor = io::Cursor::new(vec![C_INPUT, 0xff, 0xff, 0xff, 0xff]);
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn attach_roundtrip() {
        let req = AttachRequest {
            create: true,
            rows: 40,
            cols: 120,
            name: Some("work".into()),
            cwd: Some("/tmp".into()),
            fg: [1, 2, 3],
            bg: [250, 251, 252],
        };
        let payload = encode_attach(&req);
        let decoded = decode_attach(&payload).unwrap();
        assert!(decoded.create);
        assert_eq!(decoded.rows, 40);
        assert_eq!(decoded.cols, 120);
        assert_eq!(decoded.name.as_deref(), Some("work"));
        assert_eq!(decoded.cwd.as_deref(), Some("/tmp"));
        assert_eq!(decoded.fg, [1, 2, 3]);
        assert_eq!(decoded.bg, [250, 251, 252]);

        let req = AttachRequest {
            create: false,
            rows: 24,
            cols: 80,
            name: None,
            cwd: None,
            fg: [0, 0, 0],
            bg: [255, 255, 255],
        };
        let decoded = decode_attach(&encode_attach(&req)).unwrap();
        assert_eq!(decoded.name, None);
        assert_eq!(decoded.cwd, None);
        assert!(!decoded.create);
        assert_eq!(decoded.fg, [0, 0, 0]);
        assert_eq!(decoded.bg, [255, 255, 255]);

        // Truncated theme bytes are rejected.
        assert!(decode_attach(&payload[..payload.len() - 1]).is_none());
    }

    #[test]
    fn size_roundtrip() {
        let bytes = encode_size(31, 105);
        assert_eq!(decode_size(&bytes), Some((31, 105)));
        assert_eq!(decode_size(&bytes[..3]), None);
    }
}
