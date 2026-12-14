use std::collections::VecDeque;

use crate::types::DecodedFrameRecord;

pub const DEFAULT_MAX_FRAME_HISTORY: usize = 10_000;

#[derive(Debug, Clone)]
pub struct FrameHistoryStore {
    max_frames: usize,
    frames: VecDeque<DecodedFrameRecord>,
    checksum_errors: u64,
    total_frames_seen: u64,
    monotonic_ids: bool,
}

impl Default for FrameHistoryStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRAME_HISTORY)
    }
}

impl FrameHistoryStore {
    #[must_use]
    pub fn new(max_frames: usize) -> Self {
        Self {
            max_frames,
            frames: VecDeque::new(),
            checksum_errors: 0,
            total_frames_seen: 0,
            monotonic_ids: true,
        }
    }

    #[must_use]
    pub fn max_frames(&self) -> usize {
        self.max_frames
    }

    pub fn push(&mut self, record: DecodedFrameRecord) {
        self.total_frames_seen = self.total_frames_seen.saturating_add(1);
        if record.checksum_ok == Some(false) {
            self.checksum_errors = self.checksum_errors.saturating_add(1);
        }
        if self.max_frames == 0 {
            return;
        }
        if self
            .frames
            .back()
            .is_some_and(|last| record.frame_id <= last.frame_id)
        {
            self.monotonic_ids = false;
        }
        while self.frames.len() >= self.max_frames {
            self.frames.pop_front();
        }
        self.frames.push_back(record);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.checksum_errors = 0;
        self.total_frames_seen = 0;
        self.monotonic_ids = true;
    }

    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, DecodedFrameRecord> {
        self.frames.iter()
    }

    #[must_use]
    pub fn get_by_index(&self, index: usize) -> Option<&DecodedFrameRecord> {
        self.frames.get(index)
    }

    #[must_use]
    pub fn find_by_frame_id(&self, frame_id: u64) -> Option<&DecodedFrameRecord> {
        if self.frames.is_empty() {
            return None;
        }
        if self.monotonic_ids {
            let (s1, s2) = self.frames.as_slices();
            if let Some(last_s1) = s1.last() {
                if frame_id <= last_s1.frame_id {
                    return s1
                        .binary_search_by_key(&frame_id, |r| r.frame_id)
                        .ok()
                        .and_then(|idx| s1.get(idx));
                }
                return s2
                    .binary_search_by_key(&frame_id, |r| r.frame_id)
                    .ok()
                    .and_then(|idx| s2.get(idx));
            }
            return s2
                .binary_search_by_key(&frame_id, |r| r.frame_id)
                .ok()
                .and_then(|idx| s2.get(idx));
        }
        self.frames.iter().find(|r| r.frame_id == frame_id)
    }

    #[must_use]
    pub fn checksum_error_count(&self) -> u64 {
        self.checksum_errors
    }

    #[must_use]
    pub fn total_frames_seen(&self) -> u64 {
        self.total_frames_seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TimeSource;

    fn make_record(
        frame_id: u64,
        seq: Option<u64>,
        checksum_ok: Option<bool>,
    ) -> DecodedFrameRecord {
        DecodedFrameRecord {
            frame_id,
            host_rx_ns: frame_id * 150_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq,
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("READ_SAMPLE".to_string()),
            checksum_ok,
            checksum_detail: String::new(),
            raw_bytes: vec![0x01, 0x01, seq.unwrap_or(0) as u8, 0x03],
            header_len: 1,
            checksum_len: 2,
            fields: Vec::new(),
            plot_channel_names: Vec::new(),
            plot_values: Vec::new(),
        }
    }

    #[test]
    fn test_frame_history_ring_eviction_and_monotonic_binary_search_across_wraparound() {
        let mut store = FrameHistoryStore::new(4);
        for id in 1..=7u64 {
            let ok = if id == 5 { Some(false) } else { Some(true) };
            store.push(make_record(id, Some(id), ok));
        }

        assert_eq!(store.len(), 4);
        assert_eq!(store.total_frames_seen(), 7);
        assert_eq!(store.checksum_error_count(), 1);
        assert!(store.find_by_frame_id(1).is_none());
        assert!(store.find_by_frame_id(3).is_none());

        for id in 4..=7u64 {
            let rec = store
                .find_by_frame_id(id)
                .expect("expected retained frame id");
            assert_eq!(rec.frame_id, id);
        }
        assert!(store.find_by_frame_id(8).is_none());
        assert_eq!(store.get_by_index(0).unwrap().frame_id, 4);
        assert_eq!(store.get_by_index(3).unwrap().frame_id, 7);
        assert_eq!(store.iter().count(), 4);
    }

    #[test]
    fn test_frame_history_non_monotonic_fallback_zero_cap_and_clear() {
        let mut store = FrameHistoryStore::new(10);
        store.push(make_record(10, Some(1), Some(true)));
        store.push(make_record(5, Some(2), Some(false)));
        store.push(make_record(20, Some(3), None));

        assert_eq!(store.find_by_frame_id(5).unwrap().frame_id, 5);
        assert_eq!(store.find_by_frame_id(10).unwrap().frame_id, 10);
        assert_eq!(store.find_by_frame_id(20).unwrap().frame_id, 20);
        assert_eq!(store.checksum_error_count(), 1);
        assert_eq!(store.total_frames_seen(), 3);

        store.clear();
        assert!(store.is_empty());
        assert_eq!(store.checksum_error_count(), 0);
        assert_eq!(store.total_frames_seen(), 0);
        assert!(store.find_by_frame_id(10).is_none());

        let mut zero = FrameHistoryStore::new(0);
        zero.push(make_record(1, Some(1), Some(false)));
        assert!(zero.is_empty());
        assert_eq!(zero.total_frames_seen(), 1);
        assert_eq!(zero.checksum_error_count(), 1);

        let default_store = FrameHistoryStore::default();
        assert_eq!(default_store.max_frames(), DEFAULT_MAX_FRAME_HISTORY);
    }
}
