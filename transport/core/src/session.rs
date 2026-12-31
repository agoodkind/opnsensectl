//! Delimit sessions independently of any partially received stream frame.
use std::io;

const START: u8 = 0;
const ESCAPE: u8 = 255;
const PREFIX: &[u8; 4] = b"VSP2";
/// FreeBSD acknowledges a block after reading it from its virtual terminal.
pub const ACK: [u8; 2] = [ESCAPE, 3];
const DIGITS: &[u8; 16] = b"0123456789abcdef";
const ID_BYTES: usize = 16;
const HEADER: usize = PREFIX.len() + ID_BYTES * 2;

/// A fresh identifier distinguishes acknowledgments from old guest output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionId([u8; ID_BYTES]);

impl SessionId {
    pub fn from_bytes(bytes: [u8; ID_BYTES]) -> Self {
        Self(bytes)
    }
}

/// Encode a session request or its acknowledgment without embedded delimiters.
pub fn marker(id: SessionId) -> [u8; HEADER + 1] {
    let mut bytes = [START; HEADER + 1];
    bytes[1..=PREFIX.len()].copy_from_slice(PREFIX);
    for (byte, pair) in
        id.0.iter()
            .zip(bytes[1 + PREFIX.len()..].as_chunks_mut::<2>().0)
    {
        pair[0] = DIGITS[(byte >> 4) as usize];
        pair[1] = DIGITS[(byte & 15) as usize];
    }
    bytes
}

pub fn encode(data: &[u8], output: &mut Vec<u8>) {
    output.reserve(data.len());
    for &byte in data {
        match byte {
            START => output.extend([ESCAPE, 1]),
            ESCAPE => output.extend([ESCAPE, 2]),
            _ => output.push(byte),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Event {
    Start(SessionId),
    Data(u8),
    Acknowledged,
}

#[derive(Default)]
enum State {
    #[default]
    Searching,
    Header(usize),
    Payload,
    Escape,
}

/// A zero byte always begins a marker, even after an incomplete escape pair.
pub struct Decoder {
    header: [u8; HEADER],
    state: State,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            header: [0; HEADER],
            state: State::Searching,
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid serial escape or session marker",
    )
}

fn digit(b: u8) -> io::Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(invalid()),
    }
}

impl Decoder {
    pub fn feed(&mut self, b: u8) -> io::Result<Option<Event>> {
        if b == START {
            self.state = State::Header(0);
            return Ok(None);
        }
        match self.state {
            State::Searching => Ok(None),
            State::Header(pos) => {
                self.header[pos] = b;
                if pos + 1 != HEADER {
                    self.state = State::Header(pos + 1);
                    return Ok(None);
                }
                self.state = State::Searching;
                let payload = self.header.strip_prefix(PREFIX).ok_or_else(invalid)?;
                let mut id = [0; ID_BYTES];
                for (byte, pair) in id.iter_mut().zip(payload.as_chunks::<2>().0) {
                    *byte = digit(pair[0])? << 4 | digit(pair[1])?;
                }
                self.state = State::Payload;
                Ok(Some(Event::Start(SessionId(id))))
            }
            State::Payload if b == ESCAPE => {
                self.state = State::Escape;
                Ok(None)
            }
            State::Payload => Ok(Some(Event::Data(b))),
            State::Escape => {
                self.state = State::Payload;
                match b {
                    1 => Ok(Some(Event::Data(START))),
                    2 => Ok(Some(Event::Data(ESCAPE))),
                    3 => Ok(Some(Event::Acknowledged)),
                    _ => {
                        self.state = State::Searching;
                        Err(invalid())
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_after_every_marker_prefix_and_partial_escape() -> io::Result<()> {
        let stale = marker(SessionId([0xff; 16]));
        let current = SessionId([0; 16]);
        for end in 1..=stale.len() {
            let mut decoder = Decoder::default();
            for &b in &stale[..end] {
                decoder.feed(b)?;
            }
            if end == stale.len() {
                decoder.feed(ESCAPE)?;
            }
            let mut output = Vec::new();
            for b in marker(current) {
                if let Some(event) = decoder.feed(b)? {
                    output.push(event);
                }
            }
            assert_eq!(output, [Event::Start(current)]);
            assert_eq!(decoder.feed(17)?, Some(Event::Data(17)));
        }
        Ok(())
    }

    #[test]
    fn preserve_all_bytes_and_resynchronize_after_a_bad_escape() -> io::Result<()> {
        let token = SessionId([67; 16]);
        let input = (0..=255).collect::<Vec<_>>();
        let mut packet = marker(token).to_vec();
        encode(&input, &mut packet);
        let mut decoder = Decoder::default();
        let mut output = Vec::new();
        for b in packet {
            match decoder.feed(b)? {
                Some(Event::Data(byte)) => output.push(byte),
                Some(Event::Acknowledged) => panic!("Payload generated an acknowledgment"),
                Some(Event::Start(id)) => {
                    assert_eq!(token, id);
                    assert!(output.is_empty());
                }
                None => {}
            }
        }
        assert_eq!(output, input);
        decoder.feed(ESCAPE)?;
        assert_eq!(decoder.feed(3)?, Some(Event::Acknowledged));
        decoder.feed(ESCAPE)?;
        assert!(decoder.feed(4).is_err());
        assert_eq!(decoder.feed(42)?, None);
        for b in marker(token) {
            decoder.feed(b)?;
        }
        assert_eq!(decoder.feed(42)?, Some(Event::Data(42)));
        Ok(())
    }
}
