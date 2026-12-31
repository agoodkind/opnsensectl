//! A simulated Proxmox host sends zero to announce a new session.
//! A marker resets decoding even if a host stopped midway through a byte pair.
const ESCAPE: u8 = 0xff;
pub const START: u8 = 0;

pub fn encode(data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(data.len());
    for &byte in data {
        match byte {
            START => bytes.extend([ESCAPE, 1]),
            ESCAPE => bytes.extend([ESCAPE, 2]),
            _ => bytes.push(byte),
        }
    }
    bytes
}

#[derive(Default)]
pub struct Decoder {
    escaped: bool,
}

pub enum Event {
    Start,
    Byte(u8),
}

impl Decoder {
    pub fn feed(&mut self, byte: u8) -> Option<Event> {
        if byte == START {
            self.escaped = false;
            return Some(Event::Start);
        }
        if self.escaped {
            self.escaped = false;
            return Some(Event::Byte(match byte {
                1 => START,
                2 => ESCAPE,
                _ => panic!("Invalid serial escape {byte}"),
            }));
        }
        if byte == ESCAPE {
            self.escaped = true;
            return None;
        }
        Some(Event::Byte(byte))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_data_cannot_signal_a_restart() {
        let payload: Vec<_> = (0..=255).collect();
        let mut decoder = Decoder::default();
        let decoded: Vec<_> = encode(&payload)
            .into_iter()
            .filter_map(|byte| decoder.feed(byte))
            .map(|event| match event {
                Event::Byte(b) => b,
                Event::Start => panic!("Payload started a new session"),
            })
            .collect();
        assert_eq!(payload, decoded);
    }

    #[test]
    fn reconnect_after_half_an_escape() {
        let mut decoder = Decoder::default();
        assert!(decoder.feed(ESCAPE).is_none());
        assert!(matches!(decoder.feed(START), Some(Event::Start)));
        assert!(matches!(decoder.feed(42), Some(Event::Byte(42))));
    }
}
