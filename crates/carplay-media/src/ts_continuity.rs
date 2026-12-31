use std::collections::BTreeMap;

const PACKET_BYTES: usize = 188;
const SYNC_BYTE: u8 = 0x47;
const PAYLOAD_FLAG: u8 = 0x10;
const ADAPTATION_FLAG: u8 = 0x20;
const FULL_ADAPTATION_BYTES: u8 = 183;
const NULL_PID: u16 = 0x1fff;

#[derive(Debug, Default)]
pub(super) struct TsContinuity {
    position: usize,
    pid: u16,
    may_be_empty: bool,
    counters: BTreeMap<u16, u8>,
}

impl TsContinuity {
    pub(super) fn restart(&mut self) {
        *self = Self::default();
    }

    pub(super) fn renumber(&mut self, data: &mut [u8]) {
        let mut index = 0;
        while let Some(byte) = data.get_mut(index) {
            match self.position {
                0 if *byte != SYNC_BYTE => {
                    index += 1;
                    continue;
                }
                1 => self.pid = u16::from(*byte & 0x1f) << 8,
                2 => self.pid |= u16::from(*byte),
                3 => *byte = self.next_header(*byte),
                4 if self.may_be_empty && *byte >= FULL_ADAPTATION_BYTES => self.uncount(),
                _ => {}
            }
            let step = if self.position < 4 {
                1
            } else {
                (PACKET_BYTES - self.position).min(data.len() - index)
            };
            index += step;
            self.position = (self.position + step) % PACKET_BYTES;
        }
    }

    fn next_header(&mut self, header: u8) -> u8 {
        self.may_be_empty = false;
        if self.pid == NULL_PID {
            return header;
        }
        self.may_be_empty = header & PAYLOAD_FLAG != 0 && header & ADAPTATION_FLAG != 0;
        let advance = u8::from(header & PAYLOAD_FLAG != 0);
        let counter = self
            .counters
            .entry(self.pid)
            .and_modify(|counter| *counter = (*counter + advance) & 0x0f)
            .or_insert(header & 0x0f);
        (header & 0xf0) | *counter
    }
    fn uncount(&mut self) {
        if let Some(counter) = self.counters.get_mut(&self.pid) {
            *counter = counter.wrapping_sub(1) & 0x0f;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pid: u16, payload: bool, counter: u8) -> Vec<u8> {
        let mut packet = vec![SYNC_BYTE; PACKET_BYTES];
        packet[1..3].copy_from_slice(&pid.to_be_bytes());
        packet[3] = if payload { PAYLOAD_FLAG } else { 0x20 } | counter;
        packet
    }

    fn empty(pid: u16, counter: u8) -> Vec<u8> {
        let mut packet = packet(pid, true, counter);
        packet[3] |= ADAPTATION_FLAG;
        packet[4] = FULL_ADAPTATION_BYTES;
        packet
    }

    fn counters(data: &[u8]) -> Vec<u8> {
        data.chunks(PACKET_BYTES)
            .map(|packet| packet[3] & 0x0f)
            .collect()
    }

    #[test]
    fn restarted_counters_continue_per_stream_at_any_buffer_size() {
        let original: Vec<u8> = [
            packet(0x100, true, 14),
            packet(0x101, true, 3),
            packet(0x100, true, 15),
            packet(0x100, false, 15),
            packet(0x100, true, 0),
            packet(0x100, true, 0),
            packet(NULL_PID, true, 9),
            packet(0x101, true, 0),
            packet(0x100, true, 1),
        ]
        .concat();
        for size in [1, 3, 187, 188, 189, 500, original.len()] {
            let mut data = original.clone();
            let mut continuity = TsContinuity::default();
            for buffer in data.chunks_mut(size) {
                continuity.renumber(buffer);
            }
            assert_eq!(counters(&data), [14, 3, 15, 15, 0, 1, 9, 4, 2]);
            for (index, (old, new)) in original.iter().zip(&data).enumerate() {
                assert!(old == new || index % PACKET_BYTES == 3, "payload changed");
            }
        }
    }

    #[test]
    fn packets_without_payload_bytes_are_not_counted() {
        let original = [
            packet(0x100, true, 12),
            empty(0x100, 13),
            empty(0x100, 14),
            empty(0x100, 15),
            packet(0x100, true, 0),
            packet(0x100, true, 1),
        ]
        .concat();
        for size in [1, 4, 188, original.len()] {
            let mut data = original.clone();
            let mut continuity = TsContinuity::default();
            for buffer in data.chunks_mut(size) {
                continuity.renumber(buffer);
            }
            let counters = counters(&data);
            assert_eq!([counters[0], counters[4], counters[5]], [12, 13, 14]);
        }
    }

    #[test]
    fn a_restart_begins_a_new_packet() {
        let mut continuity = TsContinuity::default();
        continuity.renumber(&mut packet(0x100, true, 5)[..100]);
        continuity.restart();
        let mut data = packet(0x100, true, 9);
        continuity.renumber(&mut data);
        assert_eq!(counters(&data), [9]);
    }
}
