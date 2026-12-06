//! The codec on the HDA link: one audio function group with a stereo DAC feeding a line-out
//! jack. Nothing vendor specific, so Linux binds snd_hda_codec_generic and Windows its
//! in-box UAA class driver.
//!
//! Nodes: 0x00 root, 0x01 audio function group, 0x02 DAC, 0x03 pin complex.

const AFG: u8 = 0x01;
const DAC: u8 = 0x02;
const PIN: u8 = 0x03;
const NODES: usize = 4;

/// Vendor 0x1AF4 (Red Hat), as QEMU's hda-output: no vendor driver claims it.
const VENDOR_ID: u32 = 0x1AF4_0010;
const SUBSYSTEM_ID: u32 = 0x1AF4_1100;
/// 16-bit samples at 44.1 and 48 kHz.
const PCM_CAPS: u32 = 1 << 17 | 1 << 6 | 1 << 5;
/// Mute, 1 dB steps (step size field 3), 74 steps, 0 dB at 74.
const AMP_CAPS: u32 = 1 << 31 | 3 << 16 | (ZERO_DB as u32) << 8 | ZERO_DB as u32;
const ZERO_DB: u8 = 0x4A;
const AMP_MUTE: u8 = 0x80;
/// Line out jack at the rear, green, association 1.
const PIN_CONFIG: u32 = 0x0101_4010;
const PIN_OUT_ENABLE: u8 = 0x40;

pub struct Codec {
    /// Stream format of the DAC, as SDnFMT.
    format: u16,
    /// Stream tag (high nibble) and first channel (low nibble) the DAC plays.
    stream: u8,
    /// Output amplifier of the DAC, left and right: gain, and mute in bit 7.
    amp: [u8; 2],
    pin_control: u8,
    eapd: u8,
    unsolicited: u8,
    power: [u8; NODES],
}

impl Default for Codec {
    fn default() -> Self {
        Self {
            format: 0x0011, // 48 kHz, 16-bit, stereo.
            stream: 0,
            amp: [ZERO_DB; 2],
            pin_control: 0,
            eapd: 0,
            unsolicited: 0,
            power: [0; NODES],
        }
    }
}

impl Codec {
    /// The stream tag the DAC listens to; 0 is none.
    pub fn stream_tag(&self) -> u8 {
        self.stream >> 4
    }

    /// Linear gain of the left and right channels: the DAC's amplifier, silent when muted or
    /// when the pin's output is off.
    pub fn gain(&self) -> [f32; 2] {
        self.amp.map(|amp| {
            if amp & AMP_MUTE != 0 || self.pin_control & PIN_OUT_ENABLE == 0 {
                0.0
            } else {
                let db = f32::from(amp & 0x7F) - f32::from(ZERO_DB);
                10f32.powf(db / 20.0)
            }
        })
    }

    /// Runs one verb (the low 20 bits of a command) on node `nid` and returns the response.
    pub fn command(&mut self, nid: u8, verb: u32) -> u32 {
        // Verbs whose top nibble is 7 or F have 12 bits and an 8-bit payload; others have
        // 4 bits and a 16-bit payload.
        if matches!(verb >> 16, 0x7 | 0xF) {
            self.verb12(nid, (verb >> 8) as u16, verb as u8)
        } else {
            self.verb4(nid, (verb >> 16) as u8, verb as u16)
        }
    }

    fn verb4(&mut self, nid: u8, verb: u8, payload: u16) -> u32 {
        match (verb, nid) {
            (0x2, DAC) => self.format = payload,
            (0xA, DAC) => return u32::from(self.format),
            // Set amplifier: bit 15 output, 13 left, 12 right; gain and mute in the low byte.
            (0x3, DAC) if payload & 0x8000 != 0 => {
                for (side, bit) in [(0, 0x2000), (1, 0x1000)] {
                    if payload & bit != 0 {
                        self.amp[side] = payload as u8;
                    }
                }
            }
            // Get amplifier: bit 15 output, bit 13 left.
            (0xB, DAC) if payload & 0x8000 != 0 => {
                return u32::from(self.amp[usize::from(payload & 0x2000 == 0)]);
            }
            _ => {}
        }
        0
    }

    fn verb12(&mut self, nid: u8, verb: u16, payload: u8) -> u32 {
        let node = usize::from(nid);
        match verb {
            0xF00 => parameter(nid, payload),
            0xF02 if nid == PIN && payload == 0 => u32::from(DAC),
            0xF05 if node < NODES => u32::from(self.power[node]) * 0x11,
            0x705 if node < NODES => {
                self.power[node] = payload & 0x0F;
                0
            }
            0xF06 if nid == DAC => u32::from(self.stream),
            0x706 if nid == DAC => {
                self.stream = payload;
                0
            }
            0xF07 if nid == PIN => u32::from(self.pin_control),
            0x707 if nid == PIN => {
                self.pin_control = payload;
                0
            }
            0xF08 => u32::from(self.unsolicited),
            0x708 => {
                self.unsolicited = payload;
                0
            }
            0xF09 if nid == PIN => 0x8000_0000, // Something is plugged in.
            0xF0C if nid == PIN => u32::from(self.eapd),
            0x70C if nid == PIN => {
                self.eapd = payload;
                0
            }
            0xF1C if nid == PIN => PIN_CONFIG,
            0xF20 if nid == AFG => SUBSYSTEM_ID,
            // Function group reset.
            0x7FF if nid == AFG => {
                *self = Self::default();
                0
            }
            _ => 0,
        }
    }
}

/// GET_PARAMETER: what each node is and can do.
fn parameter(nid: u8, id: u8) -> u32 {
    match (id, nid) {
        (0x00, _) => VENDOR_ID,
        (0x02, _) => 0x0010_0100, // HDA 1.0, revision 1.
        // Subordinate nodes: first one, and how many.
        (0x04, 0) => 0x0001_0001,
        (0x04, AFG) => 0x0002_0002,
        (0x05, AFG) => 0x01, // Audio function group.
        // Widget capabilities: type in bits 23:20; stereo, output amplifier with its own
        // parameters, own format; the pin has a connection list.
        (0x09, DAC) => 0x0000_001D,
        (0x09, PIN) => 0x0040_0101,
        (0x0A, AFG | DAC) => PCM_CAPS,
        (0x0B, AFG | DAC) => 0x01, // PCM.
        (0x0C, PIN) => 0x10,       // Output capable.
        (0x0E, PIN) => 1,          // One connection: the DAC.
        (0x0F, AFG) => 0x0F,       // D0 to D3.
        (0x12, AFG | DAC) => AMP_CAPS,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_its_nodes() {
        let mut codec = Codec::default();
        assert_eq!(codec.command(0, 0xF0000), VENDOR_ID);
        assert_eq!(codec.command(AFG, 0xF0004), 0x0002_0002);
        assert_eq!(codec.command(PIN, 0xF0200), u32::from(DAC));
        assert_eq!(codec.command(PIN, 0xF1C00), PIN_CONFIG);
    }

    #[test]
    fn amplifier_and_stream_settings_stick() {
        let mut codec = Codec::default();
        codec.command(DAC, 0x70651); // Stream 5, channel 1.
        assert_eq!(codec.stream_tag(), 5);
        codec.command(DAC, 0x3A000 | 0x80); // Output, left: mute.
        assert_eq!(codec.command(DAC, 0xBA000), 0x80);
        assert_eq!(codec.command(DAC, 0xB8000), u32::from(ZERO_DB));
        codec.command(PIN, 0x70740);
        assert_eq!(codec.gain(), [0.0, 1.0]);
        codec.command(DAC, 0x24011);
        assert_eq!(codec.command(DAC, 0xA0000), 0x4011);
    }
}
