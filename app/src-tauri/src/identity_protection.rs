use std::io;
use zeroize::Zeroizing;

const CONTEXT: &[u8] = b"dev.stadesk.identity.platform.v2";
const MAGIC: &[u8; 4] = b"SDK2";
pub const KEY_UNAVAILABLE: &str = "StaDesk platform identity storage is unavailable";

pub trait KeyProtector {
    fn protect(&self, key: &[u8; 32]) -> io::Result<Vec<u8>>;
    fn unprotect(&self, reference: &[u8]) -> io::Result<Zeroizing<[u8; 32]>>;
}

pub fn seal_record(
    protector: &impl KeyProtector,
    identity: &stade_core::Identity,
) -> io::Result<Vec<u8>> {
    let mut key = Zeroizing::new([0u8; 32]);
    stadesk_core::fill_random(key.as_mut_slice()).map_err(io::Error::other)?;
    let reference = protector.protect(&key)?;
    let length = u16::try_from(reference.len()).map_err(io::Error::other)?;
    let digest = stade_core::blake2b_256(identity.public().encode());
    let envelope = stade_core::identity_envelope::seal(identity, key.as_slice(), CONTEXT)
        .map_err(io::Error::other)?;
    Ok([
        MAGIC.as_slice(),
        &digest,
        &length.to_be_bytes(),
        &reference,
        &envelope,
    ]
    .concat())
}

pub fn open_record(
    protector: &impl KeyProtector,
    record: &[u8],
) -> io::Result<stade_core::Identity> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid StaDesk identity envelope",
        )
    };
    if record.len() < 38 || record.len() > 8192 || &record[..4] != MAGIC {
        return Err(invalid());
    }
    let size = u16::from_be_bytes([record[36], record[37]]) as usize;
    let reference = record.get(38..38 + size).ok_or_else(invalid)?;
    let key = protector
        .unprotect(reference)
        .map_err(|_| io::Error::other(KEY_UNAVAILABLE))?;
    stade_core::identity_envelope::open(
        &record[38 + size..],
        key.as_slice(),
        CONTEXT,
        &record[4..36],
    )
    .map_err(io::Error::other)
}

#[cfg(any(windows, target_os = "linux"))]
pub struct PlatformStore;

#[cfg(windows)]
impl KeyProtector for PlatformStore {
    fn protect(&self, key: &[u8; 32]) -> io::Result<Vec<u8>> {
        dpapi(key, true).map(|bytes| bytes.to_vec())
    }

    fn unprotect(&self, reference: &[u8]) -> io::Result<Zeroizing<[u8; 32]>> {
        let bytes = dpapi(reference, false)?;
        let key: &[u8; 32] = bytes.as_slice().try_into().map_err(io::Error::other)?;
        Ok(Zeroizing::new(*key))
    }
}

#[cfg(windows)]
fn dpapi(bytes: &[u8], protect: bool) -> io::Result<Zeroizing<Vec<u8>>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use zeroize::Zeroize;

    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(io::Error::other)?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: CONTEXT.len() as u32,
        pbData: CONTEXT.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(io::Error::last_os_error());
    }
    let result = unsafe {
        let returned = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let bytes = Zeroizing::new(returned.to_vec());
        returned.zeroize();
        LocalFree(output.pbData.cast());
        bytes
    };
    Ok(result)
}

#[cfg(target_os = "linux")]
impl KeyProtector for PlatformStore {
    fn protect(&self, key: &[u8; 32]) -> io::Result<Vec<u8>> {
        use std::io::Write;
        use std::process::Stdio;

        let mut slot = [0u8; 16];
        stadesk_core::fill_random(&mut slot).map_err(io::Error::other)?;
        let slot = crate::config::encode_hex(&slot);
        let mut process = secret_tool()
            .args([
                "store",
                "--label=StaDesk identity",
                "application",
                "dev.stadesk",
                "slot",
                &slot,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let encoded = Zeroizing::new(crate::config::encode_hex(key));
        let written = process
            .stdin
            .take()
            .ok_or_else(|| io::Error::other(KEY_UNAVAILABLE))?
            .write_all(encoded.as_bytes());
        let status = process.wait()?;
        written?;
        if !status.success() {
            return Err(io::Error::other(KEY_UNAVAILABLE));
        }
        let stored = self.unprotect(slot.as_bytes())?;
        if !bool::from(subtle::ConstantTimeEq::ct_eq(
            stored.as_slice(),
            key.as_slice(),
        )) {
            return Err(io::Error::other(KEY_UNAVAILABLE));
        }
        Ok(slot.into_bytes())
    }

    fn unprotect(&self, reference: &[u8]) -> io::Result<Zeroizing<[u8; 32]>> {
        use std::process::Stdio;
        let slot = std::str::from_utf8(reference).map_err(io::Error::other)?;
        if slot.len() != 32 || !slot.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::other(KEY_UNAVAILABLE));
        }
        let output = secret_tool()
            .args(["lookup", "application", "dev.stadesk", "slot", slot])
            .stdin(Stdio::null())
            .output()?;
        let stdout = Zeroizing::new(output.stdout);
        if !output.status.success() {
            return Err(io::Error::other(KEY_UNAVAILABLE));
        }
        let text = std::str::from_utf8(stdout.as_slice()).map_err(io::Error::other)?;
        let bytes = Zeroizing::new(
            crate::config::decode_hex(text.trim())
                .ok_or_else(|| io::Error::other(KEY_UNAVAILABLE))?,
        );
        let key: &[u8; 32] = bytes.as_slice().try_into().map_err(io::Error::other)?;
        Ok(Zeroizing::new(*key))
    }
}

#[cfg(target_os = "linux")]
fn secret_tool() -> std::process::Command {
    let mut process = std::process::Command::new("/usr/bin/secret-tool");
    process.stderr(std::process::Stdio::null());
    process
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FixtureStore(Mutex<Option<Zeroizing<[u8; 32]>>>);

    impl KeyProtector for FixtureStore {
        fn protect(&self, key: &[u8; 32]) -> io::Result<Vec<u8>> {
            *self.0.lock().unwrap() = Some(Zeroizing::new(*key));
            Ok(vec![42; 16])
        }

        fn unprotect(&self, reference: &[u8]) -> io::Result<Zeroizing<[u8; 32]>> {
            if reference != [42; 16] {
                return Err(io::Error::other(KEY_UNAVAILABLE));
            }
            self.0
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| io::Error::other(KEY_UNAVAILABLE))
        }
    }

    #[test]
    fn envelope_retains_identity_and_rejects_missing_key_and_tampering() {
        let provider = FixtureStore::default();
        let identity = stade_core::Identity::from_secret_seeds(&[26; 64]);
        let record = seal_record(&provider, &identity).unwrap();
        assert_eq!(
            open_record(&provider, &record).unwrap().public(),
            identity.public()
        );
        assert!(open_record(&FixtureStore::default(), &record).is_err());
        for offset in [0, 4, 36, 38, record.len() - 1] {
            let mut damaged = record.clone();
            damaged[offset] ^= 1;
            assert!(open_record(&provider, &damaged).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an unlocked test Secret Service collection"]
    fn secret_service_opens_and_removes_a_synthetic_record() {
        let identity = stade_core::Identity::from_secret_seeds(&[21; 64]);
        let record = seal_record(&PlatformStore, &identity).unwrap();
        let length = u16::from_be_bytes([record[36], record[37]]) as usize;
        let slot = std::str::from_utf8(&record[38..38 + length]).unwrap();
        let restored = open_record(&PlatformStore, &record);
        let cleared = secret_tool()
            .args(["clear", "application", "dev.stadesk", "slot", slot])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(cleared.success());
        assert_eq!(restored.unwrap().public(), identity.public());
        assert!(open_record(&PlatformStore, &record).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_scope_opens_synthetic_record() {
        let identity = stade_core::Identity::from_secret_seeds(&[17; 64]);
        let record = seal_record(&PlatformStore, &identity).unwrap();
        assert_eq!(
            open_record(&PlatformStore, &record).unwrap().public(),
            identity.public()
        );
    }
}
