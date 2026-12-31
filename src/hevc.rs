//! RFC 7798 RTP/HEVC depacketisation.
//!
//! Ported from pymobiledevice3 `remote/core_device/screen_stream.py`
//! (lines 129-270) which matches Apple's DisplayService output.

/// Apple's DisplayService appends this fixed 14-byte proprietary footer to
/// the final fragment of each coded-slice NAL. It is not HEVC and is dropped
/// exactly when present as a suffix.
pub const DISPLAYSERVICE_NAL_TRAILER: [u8; 14] = [
    0x04, 0xf0, 0x0a, 0xc0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x04, 0xec, 0x0a, 0xb0, 0x03,
];

pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_AP: u8 = 48;
pub const NAL_FU: u8 = 49;

pub fn nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| (b >> 1) & 0x3f)
}

/// IRAP pictures (BLA/IDR/CRA) start a clean decode point.
pub fn is_keyframe_nal(nal: &[u8]) -> bool {
    matches!(nal_type(nal), Some(16..=23))
}

pub fn strip_trailer(nal: &[u8]) -> Vec<u8> {
    if nal.ends_with(&DISPLAYSERVICE_NAL_TRAILER) {
        nal[..nal.len() - DISPLAYSERVICE_NAL_TRAILER.len()].to_vec()
    } else {
        nal.to_vec()
    }
}

/// Stateful RTP payload reassembler for one timestamp-ordered stream.
#[derive(Debug, Default)]
pub struct HevcDepacketizer {
    fu_buffer: Vec<u8>,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl HevcDepacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears an in-progress fragmented NAL (e.g. after an RTP sequence gap).
    pub fn clear_partial(&mut self) {
        self.fu_buffer.clear();
    }

    /// True once VPS, SPS and PPS have all been observed, which is the gate
    /// for starting the software decoder at a clean keyframe.
    pub fn has_parameter_sets(&self) -> bool {
        self.vps.is_some() && self.sps.is_some() && self.pps.is_some()
    }

    /// Feed one RTP payload. Complete NAL units are appended to `out` and
    /// parameter sets are cached when seen.
    pub fn push_payload(&mut self, payload: &[u8], out: &mut Vec<Vec<u8>>) {
        if payload.len() < 2 {
            return;
        }
        let ty = (payload[0] >> 1) & 0x3f;
        match ty {
            NAL_AP => {
                let mut i = 2usize;
                while i + 2 <= payload.len() {
                    let size = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if size == 0 || i + size > payload.len() {
                        break;
                    }
                    self.emit(strip_trailer(&payload[i..i + size]), out);
                    i += size;
                }
            }
            NAL_FU => {
                if payload.len() < 3 {
                    return;
                }
                let fu_header = payload[2];
                let start = fu_header & 0x80 != 0;
                let end = fu_header & 0x40 != 0;
                let original_type = fu_header & 0x3f;
                if start {
                    let orig_byte0 = (payload[0] & 0x81) | (original_type << 1);
                    self.fu_buffer.clear();
                    self.fu_buffer.push(orig_byte0);
                    self.fu_buffer.push(payload[1]);
                    self.fu_buffer.extend_from_slice(&payload[3..]);
                } else {
                    if self.fu_buffer.is_empty() {
                        // Tail fragment without a start; unusable.
                        return;
                    }
                    self.fu_buffer.extend_from_slice(&payload[3..]);
                }
                if end {
                    let nal = strip_trailer(&self.fu_buffer);
                    self.fu_buffer.clear();
                    self.emit(nal, out);
                }
            }
            _ => {
                self.emit(strip_trailer(payload), out);
            }
        }
    }

    fn emit(&mut self, nal: Vec<u8>, out: &mut Vec<Vec<u8>>) {
        match nal_type(&nal) {
            Some(NAL_VPS) => self.vps = Some(nal.clone()),
            Some(NAL_SPS) => self.sps = Some(nal.clone()),
            Some(NAL_PPS) => self.pps = Some(nal.clone()),
            _ => {}
        }
        out.push(nal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_trailer_only_on_exact_suffix() {
        let mut with = vec![0x26, 0x01, 0xAA];
        with.extend_from_slice(&DISPLAYSERVICE_NAL_TRAILER);
        assert_eq!(strip_trailer(&with), vec![0x26, 0x01, 0xAA]);
        let without = vec![0x26, 0x01, 0xAA];
        assert_eq!(strip_trailer(&without), without);
        let mut partial_suffix = vec![0x26, 0x01];
        partial_suffix.extend_from_slice(&DISPLAYSERVICE_NAL_TRAILER[..5]);
        assert_eq!(strip_trailer(&partial_suffix), partial_suffix);
    }

    #[test]
    fn single_nal_and_ap_are_emitted() {
        let mut d = HevcDepacketizer::new();
        let mut out = Vec::new();
        let sps = [0x42u8, 0x01, 0x11, 0x22];
        let pps = [0x44u8, 0x01, 0x33];
        let mut ap = vec![NAL_AP << 1, 0x01];
        ap.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        ap.extend_from_slice(&sps);
        ap.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        ap.extend_from_slice(&pps);
        d.push_payload(&ap, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], sps);
        assert_eq!(out[1], pps);
        out.clear();
        let idr = [0x26u8, 0x01, 0x55];
        d.push_payload(&idr, &mut out);
        assert_eq!(out, vec![idr.to_vec()]);
        assert!(!d.has_parameter_sets());
        let vps = [0x40u8, 0x01, 0x0C];
        d.push_payload(&vps, &mut out);
        assert!(d.has_parameter_sets());
    }

    #[test]
    fn fu_reassembles_and_strips_trailer() {
        let mut d = HevcDepacketizer::new();
        let mut out = Vec::new();
        let orig_type = 19u8; // IDR_W_RADL
        let payload = [NAL_FU << 1, 0x01];
        let start = [payload[0], payload[1], 0x80 | orig_type, 0xAA, 0xBB];
        d.push_payload(&start, &mut out);
        assert!(out.is_empty());
        let mut end = vec![payload[0], payload[1], 0x40 | orig_type, 0xCC, 0xDD];
        end.extend_from_slice(&DISPLAYSERVICE_NAL_TRAILER);
        d.push_payload(&end, &mut out);
        assert_eq!(out.len(), 1);
        let expected = vec![(orig_type << 1), 0x01, 0xAA, 0xBB, 0xCC, 0xDD];
        assert_eq!(out[0], expected);
        assert!(d.fu_buffer.is_empty());
    }

    #[test]
    fn fu_tail_without_start_is_dropped() {
        let mut d = HevcDepacketizer::new();
        let mut out = Vec::new();
        let tail = [NAL_FU << 1, 0x01, 0x40 | 19, 0xAA];
        d.push_payload(&tail, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn clear_partial_discards_open_fragment() {
        let mut d = HevcDepacketizer::new();
        let mut out = Vec::new();
        let start = [NAL_FU << 1, 0x01, 0x80 | 19, 0xAA];
        d.push_payload(&start, &mut out);
        d.clear_partial();
        let end = [NAL_FU << 1, 0x01, 0x40 | 19, 0xBB];
        d.push_payload(&end, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn keyframe_detection() {
        assert!(is_keyframe_nal(&[19 << 1, 1]));
        assert!(is_keyframe_nal(&[20 << 1, 1]));
        assert!(is_keyframe_nal(&[21 << 1, 1]));
        assert!(!is_keyframe_nal(&[0 << 1, 1]));
        assert!(!is_keyframe_nal(&[1 << 1, 1]));
        assert!(!is_keyframe_nal(&[32 << 1, 1]));
    }
}
