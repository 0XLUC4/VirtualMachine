//! A software TPM 2.0: what firmware needs to measure the boot (startup, self test,
//! capabilities, PCR extend and read) and what systems read to find a TPM 2.0 (properties,
//! algorithms, random numbers). One SHA-256 PCR bank; no keys, no NV storage: object and NV
//! commands answer "not supported" or "no such handle", as a TPM without them would.
//!
//! The state lives as long as the machine: a reset or power cycle builds a new TPM, as a
//! real one starts over at power-on.

use std::time::Instant;

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_SHA256_ALG_HANDLE, BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, BCryptHash,
};

const ST_NO_SESSIONS: u16 = 0x8001;
const ST_SESSIONS: u16 = 0x8002;

const RC_SUCCESS: u32 = 0x000;
const RC_INITIALIZE: u32 = 0x100;
const RC_COMMAND_SIZE: u32 = 0x142;
const RC_COMMAND_CODE: u32 = 0x143;
const RC_BAD_TAG: u32 = 0x01E;
/// Format-one errors name the parameter or handle they are about.
const RC_VALUE: u32 = 0x084;
const RC_HASH: u32 = 0x083;
const RC_HANDLE: u32 = 0x08B;
const RC_PARAMETER_1: u32 = 0x140;
const RC_HANDLE_1: u32 = 0x100;

const ALG_SHA256: u16 = 0x000B;
const PCRS: usize = 24;
const DIGEST: usize = 32;
const SELECT_SIZE: u8 = 3;

const STARTUP: u32 = 0x144;
const SHUTDOWN: u32 = 0x145;
const SELF_TEST: u32 = 0x143;
const INCREMENTAL_SELF_TEST: u32 = 0x142;
const GET_TEST_RESULT: u32 = 0x17C;
const GET_CAPABILITY: u32 = 0x17A;
const GET_RANDOM: u32 = 0x17B;
const STIR_RANDOM: u32 = 0x146;
const PCR_READ: u32 = 0x17E;
const PCR_EXTEND: u32 = 0x182;
const PCR_EVENT: u32 = 0x13C;
const READ_CLOCK: u32 = 0x181;
const TEST_PARMS: u32 = 0x18A;
const FLUSH_CONTEXT: u32 = 0x165;
const READ_PUBLIC: u32 = 0x173;
const NV_READ_PUBLIC: u32 = 0x169;
const HIERARCHY_CONTROL: u32 = 0x121;
const HIERARCHY_CHANGE_AUTH: u32 = 0x129;
const CLEAR: u32 = 0x126;
const CLEAR_CONTROL: u32 = 0x127;
const DA_LOCK_RESET: u32 = 0x139;
const DA_PARAMETERS: u32 = 0x13A;

/// The commands this TPM runs, sorted by code as GetCapability lists them, and how many
/// handles precede their parameters.
const COMMANDS: [(u32, u32); 22] = [
    (HIERARCHY_CONTROL, 1),
    (CLEAR, 1),
    (CLEAR_CONTROL, 1),
    (HIERARCHY_CHANGE_AUTH, 1),
    (DA_LOCK_RESET, 1),
    (DA_PARAMETERS, 1),
    (PCR_EVENT, 1),
    (INCREMENTAL_SELF_TEST, 0),
    (SELF_TEST, 0),
    (STARTUP, 0),
    (SHUTDOWN, 0),
    (STIR_RANDOM, 0),
    (FLUSH_CONTEXT, 0),
    (NV_READ_PUBLIC, 1),
    (READ_PUBLIC, 1),
    (GET_CAPABILITY, 0),
    (GET_RANDOM, 0),
    (GET_TEST_RESULT, 0),
    (PCR_READ, 0),
    (READ_CLOCK, 0),
    (PCR_EXTEND, 1),
    (TEST_PARMS, 0),
];

/// Hierarchies HierarchyControl turns off: platform, storage (owner), endorsement.
const PLATFORM: u32 = 0x4000_000C;
const OWNER: u32 = 0x4000_0001;
const ENDORSEMENT: u32 = 0x4000_000B;
const PLATFORM_NV: u32 = 0x4000_000D;

pub fn sha256(parts: &[&[u8]]) -> [u8; DIGEST] {
    let input = parts.concat();
    let mut digest = [0u8; DIGEST];
    // SAFETY: the buffers outlive the call; the algorithm handle is a Windows pseudo-handle.
    unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            std::ptr::null(),
            0,
            input.as_ptr(),
            input.len() as u32,
            digest.as_mut_ptr(),
            DIGEST as u32,
        )
    };
    digest
}

fn random(out: &mut [u8]) {
    // SAFETY: `out` is a valid buffer of its length.
    unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            out.as_mut_ptr(),
            out.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
}

/// Digest sizes of the algorithms commands may name.
fn digest_size(algorithm: u16) -> Option<usize> {
    match algorithm {
        0x0004 => Some(20),          // SHA-1
        0x000B | 0x0012 => Some(32), // SHA-256, SM3
        0x000C => Some(48),          // SHA-384
        0x000D => Some(64),          // SHA-512
        _ => None,
    }
}

/// Big-endian fields of a command, read in turn.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        if self.bytes.len() < count {
            return None;
        }
        let (head, tail) = self.bytes.split_at(count);
        self.bytes = tail;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    /// A TPM2B: a 16-bit size, then that many bytes.
    fn sized(&mut self) -> Option<&'a [u8]> {
        let size = self.u16()?;
        self.take(usize::from(size))
    }
}

/// A command's outcome: a response code, or success with its parameters.
type Outcome = Result<Vec<u8>, u32>;

pub struct Tpm {
    started: bool,
    pcrs: [[u8; DIGEST]; PCRS],
    update_counter: u32,
    /// STARTUP_CLEAR bits: platform, storage, endorsement hierarchies and platform NV on.
    enabled: u32,
    since: Instant,
}

impl Default for Tpm {
    fn default() -> Self {
        Self {
            started: false,
            pcrs: [[0; DIGEST]; PCRS],
            update_counter: 0,
            enabled: 0b1111,
            since: Instant::now(),
        }
    }
}

impl Tpm {
    /// Runs one command and returns the response.
    pub fn execute(&mut self, command: &[u8]) -> Vec<u8> {
        match self.dispatch(command) {
            Ok((tag, parameters, sessions)) => {
                let mut body = Vec::new();
                if tag == ST_SESSIONS {
                    body.extend((parameters.len() as u32).to_be_bytes());
                    body.extend(parameters);
                    // A password session answers with an empty nonce and HMAC, its
                    // continueSession bit kept.
                    for attributes in sessions {
                        body.extend([0, 0, attributes & 1, 0, 0]);
                    }
                } else {
                    body = parameters;
                }
                response(tag, RC_SUCCESS, &body)
            }
            Err(code) => response(ST_NO_SESSIONS, code, &[]),
        }
    }

    /// Splits the command, runs it; on success, the response tag, parameters and the
    /// attributes of each session the command carried.
    fn dispatch(&mut self, command: &[u8]) -> Result<(u16, Vec<u8>, Vec<u8>), u32> {
        let mut reader = Reader { bytes: command };
        let (tag, size, code) = (|| Some((reader.u16()?, reader.u32()?, reader.u32()?)))()
            .ok_or(RC_COMMAND_SIZE)?;
        if size as usize != command.len() {
            return Err(RC_COMMAND_SIZE);
        }
        if tag != ST_SESSIONS && tag != ST_NO_SESSIONS {
            return Err(RC_BAD_TAG);
        }
        let handle_count = COMMANDS
            .iter()
            .find(|&&(known, _)| known == code)
            .map(|&(_, handles)| handles)
            .ok_or(RC_COMMAND_CODE)?;
        if !self.started && code != STARTUP {
            return Err(RC_INITIALIZE);
        }
        let handles: Vec<u32> = (0..handle_count)
            .map(|_| reader.u32())
            .collect::<Option<_>>()
            .ok_or(RC_COMMAND_SIZE)?;
        let mut sessions = Vec::new();
        if tag == ST_SESSIONS {
            let area = reader
                .u32()
                .and_then(|size| reader.take(size as usize))
                .ok_or(RC_COMMAND_SIZE)?;
            let mut area = Reader { bytes: area };
            while !area.bytes.is_empty() {
                let attributes = (|| {
                    area.u32()?;
                    area.sized()?;
                    let attributes = area.u8()?;
                    area.sized()?;
                    Some(attributes)
                })()
                .ok_or(RC_COMMAND_SIZE)?;
                sessions.push(attributes);
            }
        }
        let parameters = self.run(code, &handles, &mut reader)?;
        Ok((tag, parameters, sessions))
    }

    fn run(&mut self, code: u32, handles: &[u32], input: &mut Reader) -> Outcome {
        let short = RC_COMMAND_SIZE;
        match code {
            STARTUP => {
                if self.started {
                    return Err(RC_INITIALIZE);
                }
                input.u16().ok_or(short)?;
                self.started = true;
                self.reset_pcrs();
                Ok(Vec::new())
            }
            SHUTDOWN | SELF_TEST | STIR_RANDOM | TEST_PARMS | FLUSH_CONTEXT | CLEAR
            | CLEAR_CONTROL | DA_LOCK_RESET | DA_PARAMETERS | HIERARCHY_CHANGE_AUTH => Ok(Vec::new()),
            INCREMENTAL_SELF_TEST => Ok(0u32.to_be_bytes().to_vec()),
            // An empty output buffer, then the test result: passed.
            GET_TEST_RESULT => Ok(vec![0, 0, 0, 0, 0, 0]),
            GET_CAPABILITY => {
                let (capability, property, count) =
                    (|| Some((input.u32()?, input.u32()?, input.u32()?)))().ok_or(short)?;
                self.capability(capability, property, count)
            }
            GET_RANDOM => {
                let requested = usize::from(input.u16().ok_or(short)?).min(DIGEST);
                let mut bytes = vec![0u8; requested];
                random(&mut bytes);
                let mut out = (requested as u16).to_be_bytes().to_vec();
                out.extend(bytes);
                Ok(out)
            }
            PCR_READ => self.pcr_read(input),
            PCR_EXTEND => {
                let count = input.u32().ok_or(short)?;
                let mut digests = Vec::new();
                for _ in 0..count {
                    let algorithm = input.u16().ok_or(short)?;
                    let size = digest_size(algorithm).ok_or(RC_HASH | RC_PARAMETER_1)?;
                    digests.push((algorithm, input.take(size).ok_or(short)?));
                }
                for (algorithm, digest) in digests {
                    if algorithm == ALG_SHA256 {
                        self.extend(handles[0], digest)?;
                    }
                }
                Ok(Vec::new())
            }
            PCR_EVENT => {
                let data = input.sized().ok_or(short)?;
                let digest = sha256(&[data]);
                self.extend(handles[0], &digest)?;
                let mut out = 1u32.to_be_bytes().to_vec();
                out.extend(ALG_SHA256.to_be_bytes());
                out.extend(digest);
                Ok(out)
            }
            READ_CLOCK => {
                let milliseconds = self.since.elapsed().as_millis() as u64;
                let mut out = milliseconds.to_be_bytes().to_vec();
                out.extend(milliseconds.to_be_bytes()); // Clock.
                out.extend([0; 8]); // Reset and restart counts.
                out.push(1); // Safe.
                Ok(out)
            }
            HIERARCHY_CONTROL => {
                let (hierarchy, state) = (|| Some((input.u32()?, input.u8()?)))().ok_or(short)?;
                let bit = match hierarchy {
                    PLATFORM => 1 << 0,
                    OWNER => 1 << 1,
                    ENDORSEMENT => 1 << 2,
                    PLATFORM_NV => 1 << 3,
                    _ => return Err(RC_VALUE | RC_PARAMETER_1),
                };
                if state != 0 {
                    self.enabled |= bit;
                } else {
                    self.enabled &= !bit;
                }
                Ok(Vec::new())
            }
            // No keys and no NV indices: any handle is unknown.
            READ_PUBLIC | NV_READ_PUBLIC => Err(RC_HANDLE | RC_HANDLE_1),
            _ => Err(RC_COMMAND_CODE),
        }
    }

    fn reset_pcrs(&mut self) {
        for (index, pcr) in self.pcrs.iter_mut().enumerate() {
            // PCRs 17-22 belong to dynamic launch: all ones until one happens.
            *pcr = if (17..=22).contains(&index) { [0xFF; DIGEST] } else { [0; DIGEST] };
        }
        self.update_counter = 0;
    }

    /// PCR = SHA-256(PCR || digest). Extending TPM_RH_NULL does nothing.
    fn extend(&mut self, handle: u32, digest: &[u8]) -> Result<(), u32> {
        const NULL: u32 = 0x4000_0007;
        if handle == NULL {
            return Ok(());
        }
        let pcr = self.pcrs.get_mut(handle as usize).ok_or(RC_VALUE | RC_HANDLE_1)?;
        *pcr = sha256(&[pcr, digest]);
        self.update_counter = self.update_counter.wrapping_add(1);
        Ok(())
    }

    /// The selected SHA-256 PCRs, eight at most as the specification allows; the
    /// selection returned says which came.
    fn pcr_read(&self, input: &mut Reader) -> Outcome {
        let short = RC_COMMAND_SIZE;
        let banks = input.u32().ok_or(short)?;
        let mut selections = Vec::new();
        let mut digests = Vec::new();
        for _ in 0..banks {
            let algorithm = input.u16().ok_or(short)?;
            let size = input.u8().ok_or(short)?;
            let select = input.take(usize::from(size)).ok_or(short)?;
            let mut returned = vec![0u8; select.len()];
            if algorithm == ALG_SHA256 {
                for index in 0..PCRS.min(select.len() * 8) {
                    if select[index / 8] & 1 << (index % 8) != 0 && digests.len() < 8 {
                        returned[index / 8] |= 1 << (index % 8);
                        digests.push(self.pcrs[index]);
                    }
                }
            }
            selections.push((algorithm, returned));
        }
        let mut out = self.update_counter.to_be_bytes().to_vec();
        out.extend((selections.len() as u32).to_be_bytes());
        for (algorithm, select) in selections {
            out.extend(algorithm.to_be_bytes());
            out.push(select.len() as u8);
            out.extend(select);
        }
        out.extend((digests.len() as u32).to_be_bytes());
        for digest in digests {
            out.extend((DIGEST as u16).to_be_bytes());
            out.extend(digest);
        }
        Ok(out)
    }

    fn capability(&self, capability: u32, property: u32, count: u32) -> Outcome {
        let count = count as usize;
        let mut out = Vec::new();
        // Lists of fixed-size items from `property` on: more data, then the items.
        let mut list = |items: Vec<(u32, Vec<u8>)>| {
            let selected: Vec<_> = items.iter().filter(|(key, _)| *key >= property).collect();
            let shown = selected.len().min(count);
            out.push(u8::from(selected.len() > shown));
            out.extend(capability.to_be_bytes());
            out.extend((shown as u32).to_be_bytes());
            for (_, item) in &selected[..shown] {
                out.extend(item);
            }
        };
        match capability {
            // Algorithms and their attributes.
            0 => list(
                [
                    (0x0001, 0x0009), // RSA: asymmetric, object.
                    (0x0005, 0x0104), // HMAC: hash, signing.
                    (0x0006, 0x0002), // AES: symmetric.
                    (0x0008, 0x0308), // Keyed hash: object, signing, encrypting.
                    (0x000B, 0x0004), // SHA-256: hash.
                    (0x0010, 0x0000), // Null.
                    (0x0014, 0x0101), // RSASSA: asymmetric, signing.
                    (0x0015, 0x0201), // RSAES: asymmetric, encrypting.
                    (0x0017, 0x0201), // OAEP: asymmetric, encrypting.
                    (0x0025, 0x0008), // Symmetric cipher object.
                    (0x0043, 0x0202), // CFB: symmetric, encrypting.
                ]
                .into_iter()
                .map(|(id, attributes): (u32, u32)| {
                    let mut item = (id as u16).to_be_bytes().to_vec();
                    item.extend(attributes.to_be_bytes());
                    (id, item)
                })
                .collect(),
            ),
            // Handles: the PCRs and the permanent ones; no objects, sessions or NV.
            1 => {
                let handles: Vec<u32> = match property >> 24 {
                    0x00 => (0..PCRS as u32).collect(),
                    0x40 => vec![OWNER, 0x4000_0007, 0x4000_0009, 0x4000_000A, ENDORSEMENT, PLATFORM, PLATFORM_NV],
                    _ => Vec::new(),
                };
                list(handles.into_iter().map(|handle| (handle, handle.to_be_bytes().to_vec())).collect());
            }
            // Commands: index, then the number of handles in bits 25-27.
            2 => list(
                COMMANDS
                    .iter()
                    .map(|&(code, handles)| (code, (code | handles << 25).to_be_bytes().to_vec()))
                    .collect(),
            ),
            // The PCR banks: SHA-256, every PCR allocated.
            5 => {
                out.push(0);
                out.extend(capability.to_be_bytes());
                out.extend(1u32.to_be_bytes());
                out.extend(ALG_SHA256.to_be_bytes());
                out.push(SELECT_SIZE);
                out.extend([0xFF; SELECT_SIZE as usize]);
            }
            6 => list(
                self.properties()
                    .into_iter()
                    .map(|(tag, value)| {
                        let mut item = tag.to_be_bytes().to_vec();
                        item.extend(value.to_be_bytes());
                        (tag, item)
                    })
                    .collect(),
            ),
            // Physical presence and audited commands, PCR properties, curves: none.
            3 | 4 | 7 | 8 => list(Vec::new()),
            _ => return Err(RC_VALUE | RC_PARAMETER_1),
        }
        Ok(out)
    }

    /// TPM_PT properties, fixed (0x100) then variable (0x200), sorted.
    fn properties(&self) -> Vec<(u32, u32)> {
        let text = |text: &[u8; 4]| u32::from_be_bytes(*text);
        let commands = COMMANDS.len() as u32;
        vec![
            (0x100, text(b"2.0\0")),
            (0x101, 0),          // Level.
            (0x102, 138),        // Specification revision 1.38.
            (0x103, 1),          // Day of year,
            (0x104, 2026),       // year.
            (0x105, text(b"GDVM")),
            (0x106, text(b"GodV")),
            (0x107, text(b"M so")),
            (0x108, text(b"ft T")),
            (0x109, text(b"PM\0\0")),
            (0x10A, 1),          // Vendor TPM type.
            (0x10B, 0x0001_0000), // Firmware version 1.0.
            (0x10C, 0),
            (0x10D, 1024),       // Input buffer.
            (0x10E, 3),          // Transient objects, persistent objects, loaded sessions.
            (0x10F, 7),
            (0x110, 3),
            (0x111, 64),         // Active sessions.
            (0x112, PCRS as u32),
            (0x113, u32::from(SELECT_SIZE)),
            (0x114, 0xFFFF),     // Context gap.
            (0x116, 0),          // NV counters.
            (0x117, 2048),       // NV index size.
            (0x118, 0),
            (0x119, 0x1000),     // Clock update.
            (0x11A, u32::from(ALG_SHA256)),
            (0x11B, 0x0006),     // AES,
            (0x11C, 128),        // 128-bit, for contexts.
            (0x11D, 255),        // Orderly count.
            (0x11E, super::BUFFER_SIZE as u32),
            (0x11F, super::BUFFER_SIZE as u32),
            (0x120, DIGEST as u32),
            (0x121, 0),
            (0x122, 0),
            (0x123, 1),          // PC Client platform,
            (0x124, 0),
            (0x125, 0x105),      // specification 1.05.
            (0x126, 0),
            (0x127, 2026),
            (0x128, 0),
            (0x129, commands),
            (0x12A, commands),
            (0x12B, 0),
            (0x12C, 1024),       // NV buffer.
            (0x12D, 0),
            (0x200, 0),          // Permanent: no authorization values set.
            (0x201, self.enabled | 1 << 31), // Startup clear: hierarchies, orderly.
            (0x202, 0),
            (0x203, 0),
            (0x204, 3),
            (0x205, 0),
            (0x206, 64),
            (0x207, 3),
            (0x208, 0),
            (0x209, 7),
            (0x20A, 0),
            (0x20B, 0),
            (0x20C, 0),
            (0x20D, 0),
            (0x20E, 0),          // Lockout counter,
            (0x20F, 32),         // failures allowed,
            (0x210, 7200),       // interval,
            (0x211, 86400),      // recovery.
            (0x212, 0),
            (0x213, 0),
            (0x214, 0),
        ]
    }
}

fn response(tag: u16, code: u32, body: &[u8]) -> Vec<u8> {
    let mut out = tag.to_be_bytes().to_vec();
    out.extend(((10 + body.len()) as u32).to_be_bytes());
    out.extend(code.to_be_bytes());
    out.extend(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(tag: u16, code: u32, body: &[u8]) -> Vec<u8> {
        let mut out = tag.to_be_bytes().to_vec();
        out.extend(((10 + body.len()) as u32).to_be_bytes());
        out.extend(code.to_be_bytes());
        out.extend(body);
        out
    }

    fn code(response: &[u8]) -> u32 {
        u32::from_be_bytes(response[6..10].try_into().unwrap())
    }

    fn started() -> Tpm {
        let mut tpm = Tpm::default();
        assert_eq!(code(&tpm.execute(&command(ST_NO_SESSIONS, STARTUP, &[0, 0]))), RC_SUCCESS);
        tpm
    }

    #[test]
    fn needs_startup_once() {
        let mut tpm = Tpm::default();
        let random = command(ST_NO_SESSIONS, GET_RANDOM, &[0, 8]);
        assert_eq!(code(&tpm.execute(&random)), RC_INITIALIZE);
        let mut tpm = started();
        assert_eq!(code(&tpm.execute(&command(ST_NO_SESSIONS, STARTUP, &[0, 0]))), RC_INITIALIZE);
        let response = tpm.execute(&random);
        assert_eq!((code(&response), response.len()), (RC_SUCCESS, 10 + 2 + 8));
    }

    #[test]
    fn extends_and_reads_a_pcr() {
        let mut tpm = started();
        // PCR 0, one password session, one SHA-256 digest of ones.
        let mut body = 0u32.to_be_bytes().to_vec();
        body.extend(9u32.to_be_bytes());
        body.extend([0x40, 0, 0, 9, 0, 0, 1, 0, 0]);
        body.extend(1u32.to_be_bytes());
        body.extend(ALG_SHA256.to_be_bytes());
        body.extend([1u8; DIGEST]);
        let response = tpm.execute(&command(ST_SESSIONS, PCR_EXTEND, &body));
        assert_eq!(code(&response), RC_SUCCESS);
        // Parameter size 0, then the session: empty nonce, continueSession, empty HMAC.
        assert_eq!(&response[10..], &[0, 0, 0, 0, 0, 0, 1, 0, 0]);
        let mut read = 1u32.to_be_bytes().to_vec();
        read.extend(ALG_SHA256.to_be_bytes());
        read.extend([3, 1, 0, 0]);
        let response = tpm.execute(&command(ST_NO_SESSIONS, PCR_READ, &read));
        assert_eq!(code(&response), RC_SUCCESS);
        let expected = sha256(&[&[0u8; DIGEST], &[1u8; DIGEST]]);
        assert_eq!(&response[response.len() - DIGEST..], &expected);
    }

    #[test]
    fn reports_a_tpm_2_0() {
        let mut tpm = started();
        let mut body = 6u32.to_be_bytes().to_vec();
        body.extend(0x100u32.to_be_bytes());
        body.extend(1u32.to_be_bytes());
        let response = tpm.execute(&command(ST_NO_SESSIONS, GET_CAPABILITY, &body));
        // More data, capability 6, one property: the family "2.0".
        assert_eq!(response[10], 1);
        assert_eq!(&response[19..23], &0x100u32.to_be_bytes());
        assert_eq!(&response[23..27], b"2.0\0");
        assert_eq!(code(&tpm.execute(&command(ST_NO_SESSIONS, 0x131, &[]))), RC_COMMAND_CODE);
    }

    #[test]
    fn sha256_of_abc() {
        assert_eq!(sha256(&[b"abc"])[..4], [0xBA, 0x78, 0x16, 0xBF]);
    }
}
