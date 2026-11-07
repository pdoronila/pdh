//! The AWS event-stream binary framing (`application/vnd.amazon.eventstream`):
//! `total_len u32 | headers_len u32 | prelude_crc u32 | headers | payload |
//! message_crc u32`, big-endian, CRC32 over the bytes before each CRC.

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
}

impl Message {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Incremental decoder: push bytes, take complete messages.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Message>, String> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.buf.len() < 12 {
                break;
            }
            let total = be32(&self.buf[0..4]) as usize;
            let headers_len = be32(&self.buf[4..8]) as usize;
            if total < 16 || headers_len > total - 16 {
                return Err(format!(
                    "bad event-stream frame (total {total}, headers {headers_len})"
                ));
            }
            if crc32fast::hash(&self.buf[0..8]) != be32(&self.buf[8..12]) {
                return Err("event-stream prelude CRC mismatch".into());
            }
            if self.buf.len() < total {
                break;
            }
            let frame: Vec<u8> = self.buf.drain(..total).collect();
            if crc32fast::hash(&frame[..total - 4]) != be32(&frame[total - 4..]) {
                return Err("event-stream message CRC mismatch".into());
            }
            let headers = parse_headers(&frame[12..12 + headers_len])?;
            out.push(Message {
                headers,
                payload: frame[12 + headers_len..total - 4].to_vec(),
            });
        }
        Ok(out)
    }
}

fn parse_headers(mut b: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let short = || "truncated event-stream header".to_owned();
    while !b.is_empty() {
        let n = *b.first().ok_or_else(short)? as usize;
        let name = String::from_utf8_lossy(b.get(1..1 + n).ok_or_else(short)?).into_owned();
        b = &b[1 + n..];
        let kind = *b.first().ok_or_else(short)?;
        b = &b[1..];
        let fixed = |len: usize, b: &mut &[u8]| -> Result<String, String> {
            let v = b.get(..len).ok_or_else(short)?;
            let s = v.iter().map(|x| format!("{x:02x}")).collect();
            *b = &b[len..];
            Ok(s)
        };
        let value = match kind {
            0 => "true".to_owned(),
            1 => "false".to_owned(),
            2 => fixed(1, &mut b)?,
            3 => fixed(2, &mut b)?,
            4 => fixed(4, &mut b)?,
            5 | 8 => fixed(8, &mut b)?,
            9 => fixed(16, &mut b)?,
            6 | 7 => {
                let len = u16::from_be_bytes([
                    *b.first().ok_or_else(short)?,
                    *b.get(1).ok_or_else(short)?,
                ]) as usize;
                let v = b.get(2..2 + len).ok_or_else(short)?;
                let s = String::from_utf8_lossy(v).into_owned();
                b = &b[2 + len..];
                s
            }
            other => return Err(format!("unknown event-stream header type {other}")),
        };
        out.push((name, value));
    }
    Ok(out)
}

/// Encodes a message with string headers (tests and fakes).
pub fn encode(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut h = Vec::new();
    for (k, v) in headers {
        h.push(k.len() as u8);
        h.extend_from_slice(k.as_bytes());
        h.push(7);
        h.extend_from_slice(&(v.len() as u16).to_be_bytes());
        h.extend_from_slice(v.as_bytes());
    }
    let total = 12 + h.len() + payload.len() + 4;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(h.len() as u32).to_be_bytes());
    let prelude_crc = crc32fast::hash(&out);
    out.extend_from_slice(&prelude_crc.to_be_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(payload);
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_in_any_split() {
        let a = encode(
            &[
                (":event-type", "contentBlockDelta"),
                (":message-type", "event"),
            ],
            br#"{"delta":{"text":"hi"}}"#,
        );
        let b = encode(
            &[(":event-type", "messageStop")],
            br#"{"stopReason":"end_turn"}"#,
        );
        let all = [a.clone(), b].concat();
        for split in [1, 7, 13, a.len(), all.len()] {
            let mut d = Decoder::default();
            let mut got = Vec::new();
            for chunk in all.chunks(split) {
                got.extend(d.push(chunk).unwrap_or_else(|e| panic!("{e}")));
            }
            assert_eq!(got.len(), 2, "split {split}");
            assert_eq!(got[0].header(":event-type"), Some("contentBlockDelta"));
            assert_eq!(got[1].payload, br#"{"stopReason":"end_turn"}"#);
        }
        let mut bad = a.clone();
        let n = bad.len();
        bad[n - 6] ^= 1;
        assert!(Decoder::default().push(&bad).is_err());
    }
}
