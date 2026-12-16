//! Merge codec-config packets into the next media packet.
//!
//! Upstream does the same in `app/src/packet_merger.c`, and the comment in
//! `app/src/demuxer.c` explains why: for H.264/H.265 the config packet only
//! carries SPS/PPS, and the FFmpeg decoder rejects a packet that yields no
//! picture. Prepending it to the next media packet keeps the parameter sets and
//! avoids a spurious decode error on every session start.
//!
//! AV1 and the audio codecs are *not* merged upstream, so callers should only
//! use this for H.264/H.265.

/// Holds a pending config payload until the next media packet arrives.
#[derive(Default)]
pub struct PacketMerger {
    config: Option<Vec<u8>>,
}

impl PacketMerger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Remember a config packet. A newer config replaces an older one, exactly
    /// like upstream's merger.
    pub fn push_config(&mut self, packet: &[u8]) {
        self.config = Some(packet.to_vec());
    }

    /// Prepend any pending config to `packet`. Returns `true` when a merge
    /// happened.
    pub fn merge_into(&mut self, packet: &mut Vec<u8>) -> bool {
        let Some(mut config) = self.config.take() else {
            return false;
        };

        config.extend_from_slice(packet);
        *packet = config;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepends_config_to_the_next_media_packet() {
        let mut merger = PacketMerger::new();
        merger.push_config(&[0xaa, 0xbb]);

        let mut media = vec![0x01, 0x02];
        assert!(merger.merge_into(&mut media));
        assert_eq!(media, vec![0xaa, 0xbb, 0x01, 0x02]);
    }

    #[test]
    fn leaves_later_packets_untouched() {
        let mut merger = PacketMerger::new();
        merger.push_config(&[0xaa]);

        let mut first = vec![0x01];
        assert!(merger.merge_into(&mut first));

        let mut second = vec![0x02, 0x03];
        assert!(!merger.merge_into(&mut second));
        assert_eq!(second, vec![0x02, 0x03]);
    }

    #[test]
    fn newer_config_replaces_the_pending_one() {
        let mut merger = PacketMerger::new();
        merger.push_config(&[0x01]);
        merger.push_config(&[0x02]);

        let mut media = vec![0x03];
        assert!(merger.merge_into(&mut media));
        assert_eq!(media, vec![0x02, 0x03]);
    }
}
