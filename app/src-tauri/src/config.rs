use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use stadesk_core::{AccessGate, AccessMethods, PermanentPassword, PublicIdentity};

const CONFIG_FILE: &str = "config.json";
const IDENTITY_FILE: &str = "identity.key";
const IDENTITY_SEED_LEN: usize = 64;
pub const DEFAULT_SERVER_ADDRESS: &str = "relay.stade.dev:21300";
pub const DEFAULT_SERVER_KEY: &str =
    "0XVC-KY51-CPRH-HA18-AQSD-RMJM-93ZN-F4CY-GWE8-1RNX-2N96-RFY4-5NG0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Methods {
    pub accept_prompt: bool,
    pub one_time_password: bool,
    pub permanent_password: bool,
    pub trusted_devices: bool,
}

impl From<AccessMethods> for Methods {
    fn from(methods: AccessMethods) -> Self {
        Self {
            accept_prompt: methods.accept_prompt,
            one_time_password: methods.one_time_password,
            permanent_password: methods.permanent_password,
            trusted_devices: methods.trusted_devices,
        }
    }
}

impl From<Methods> for AccessMethods {
    fn from(methods: Methods) -> Self {
        Self {
            accept_prompt: methods.accept_prompt,
            one_time_password: methods.one_time_password,
            permanent_password: methods.permanent_password,
            trusted_devices: methods.trusted_devices,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub server_address: String,
    pub server_key: String,
    pub methods: Methods,
    pub permanent_password: Option<String>,
    pub trusted_devices: Vec<String>,
    pub language: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_address: DEFAULT_SERVER_ADDRESS.to_owned(),
            server_key: DEFAULT_SERVER_KEY.to_owned(),
            methods: AccessMethods::default().into(),
            permanent_password: None,
            trusted_devices: Vec::new(),
            language: "auto".to_owned(),
        }
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

impl Config {
    pub fn trusted_identities(&self) -> Vec<PublicIdentity> {
        self.trusted_devices
            .iter()
            .filter_map(|encoded| decode_hex(encoded))
            .filter_map(|bytes| PublicIdentity::decode(&bytes).ok())
            .collect()
    }

    pub fn permanent(&self) -> Option<PermanentPassword> {
        self.permanent_password
            .as_deref()
            .and_then(decode_hex)
            .and_then(|bytes| PermanentPassword::decode(&bytes).ok())
    }

    pub fn apply_to(&self, gate: &mut AccessGate) {
        gate.set_methods(self.methods.into());
        gate.set_permanent_password(self.permanent());
        for device in gate.trusted_devices().to_vec() {
            gate.forget_device(&device);
        }
        for device in self.trusted_identities() {
            gate.trust_device(device);
        }
    }
}

fn write_atomically(path: &Path, contents: &[u8], private: bool) -> std::io::Result<()> {
    let mut suffix = [0u8; 16];
    stadesk_core::fill_random(&mut suffix).map_err(std::io::Error::other)?;
    let temporary = path.with_extension(format!("{}.tmp", encode_hex(&suffix)));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(&temporary)?;
    let result = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| replace_file(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(not(windows))]
fn replace_file(source: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(source, target)
}

#[cfg(windows)]
fn replace_file(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let as_wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>()
    };
    let source = as_wide(source);
    let target = as_wide(target);
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub struct Store {
    directory: PathBuf,
}

impl Store {
    pub fn new(directory: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&directory)?;
        Ok(Self { directory })
    }

    pub fn load_config(&self) -> std::io::Result<Config> {
        let bytes = match fs::read(self.directory.join(CONFIG_FILE)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Config::default());
            }
            Err(error) => return Err(error),
        };
        let config: Config = serde_json::from_slice(&bytes).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "StaDesk configuration is damaged",
            )
        })?;
        if config.trusted_identities().len() != config.trusted_devices.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "StaDesk trusted identity is damaged",
            ));
        }
        Ok(config)
    }

    pub fn save_config(&self, config: &Config) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(config).map_err(std::io::Error::other)?;
        write_atomically(&self.directory.join(CONFIG_FILE), &json, true)
    }

    pub fn load_viewer_pins(
        &self,
        identity: &stadesk_core::Identity,
    ) -> std::io::Result<Vec<PublicIdentity>> {
        use subtle::ConstantTimeEq;
        let mut file = match fs::File::open(self.directory.join("viewer-pins.v1")) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(&mut file, 4_000_001), &mut bytes)?;
        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "StaDesk viewer pins are damaged",
            )
        };
        if !(32..=4_000_000).contains(&bytes.len()) {
            return Err(invalid());
        }
        let (tag, body) = bytes.split_at(32);
        if !bool::from(identity.viewer_pin_store_tag(body).ct_eq(tag)) {
            return Err(invalid());
        }
        let pins: Vec<String> = serde_json::from_slice(body).map_err(|_| invalid())?;
        let mut result = Vec::new();
        for pin in pins {
            let key = decode_hex(&pin).ok_or_else(invalid)?;
            let public = PublicIdentity::decode(&key).map_err(|_| invalid())?;
            if result
                .iter()
                .any(|existing: &PublicIdentity| existing.id() == public.id())
            {
                return Err(invalid());
            }
            result.push(public);
        }
        Ok(result)
    }

    pub fn save_viewer_pins(
        &self,
        identity: &stadesk_core::Identity,
        pins: &[PublicIdentity],
    ) -> std::io::Result<()> {
        let keys: Vec<_> = pins.iter().map(|pin| encode_hex(pin.encode())).collect();
        let body = serde_json::to_vec(&keys).map_err(std::io::Error::other)?;
        if body.len() > 4_000_000 - 32 {
            return Err(std::io::Error::other("StaDesk viewer pin limit exceeded"));
        }
        let mut record = identity.viewer_pin_store_tag(&body).to_vec();
        record.extend_from_slice(&body);
        write_atomically(&self.directory.join("viewer-pins.v1"), &record, true)
    }

    fn read_legacy_identity(&self) -> std::io::Result<Option<stadesk_core::Identity>> {
        let bytes = match fs::read(self.directory.join(IDENTITY_FILE)) {
            Ok(bytes) => zeroize::Zeroizing::new(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let seeds: &[u8; IDENTITY_SEED_LEN] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| std::io::Error::other("the identity file is damaged"))?;
        Ok(Some(stadesk_core::Identity::from_secret_seeds(seeds)))
    }

    #[cfg(target_os = "macos")]
    pub fn load_or_create_identity(&self) -> std::io::Result<stadesk_core::Identity> {
        use stade_core::identity_store::{
            IdentityStorageError, open_stadesk_slot, save_stadesk_slot,
        };
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("identity-migration.lock"))?;
        lock.lock()?;
        let directory = fs::canonicalize(&self.directory)?;
        let slot = encode_hex(&stade_core::blake2b_256(
            directory.as_os_str().as_encoded_bytes(),
        ));
        let marker = self.directory.join("identity.keychain.v1");
        let previous = self.read_legacy_identity()?;
        let expected = match fs::read(&marker) {
            Ok(marker) => Some(marker),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let identity = match open_stadesk_slot(&slot) {
            Ok(identity) => identity,
            Err(IdentityStorageError::StoredIdentityNotFound) if expected.is_none() => {
                let generated;
                let source = if let Some(previous) = previous.as_ref() {
                    previous
                } else {
                    generated =
                        stadesk_core::Identity::generate().map_err(std::io::Error::other)?;
                    &generated
                };
                save_stadesk_slot(&slot, source).map_err(std::io::Error::other)?;
                let saved = open_stadesk_slot(&slot).map_err(std::io::Error::other)?;
                if saved.public() != source.public() {
                    return Err(std::io::Error::other("StaDesk Keychain identity mismatch"));
                }
                saved
            }
            Err(error) => return Err(std::io::Error::other(error)),
        };
        let fingerprint = stade_core::blake2b_256(identity.public().encode());
        if expected
            .as_deref()
            .is_some_and(|value| value != fingerprint)
            || previous
                .as_ref()
                .is_some_and(|legacy| legacy.public() != identity.public())
        {
            return Err(std::io::Error::other("StaDesk Keychain identity mismatch"));
        }
        if expected.is_none() {
            write_atomically(&marker, &fingerprint, true)?;
        }
        if previous.is_some() {
            fs::File::open(&self.directory)?.sync_all()?;
            fs::remove_file(self.directory.join(IDENTITY_FILE))?;
        }
        Ok(identity)
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub fn load_or_create_identity(&self) -> std::io::Result<stadesk_core::Identity> {
        use crate::identity_protection::{
            KEY_UNAVAILABLE, PlatformStore, open_record, seal_record,
        };

        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("identity-migration.lock"))?;
        lock.lock()?;
        let marker = self.directory.join("identity.protected.v2");
        let record = self.directory.join("identity.envelope.v2");
        let previous = self.read_legacy_identity()?;
        let fingerprint = match fs::read(&marker) {
            Ok(value) if value.len() == 32 => Some(value),
            Ok(_) => return Err(std::io::Error::other("invalid StaDesk identity marker")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let open = || {
            use std::io::Read;
            let mut contents = Vec::new();
            fs::File::open(&record)?
                .take(8193)
                .read_to_end(&mut contents)?;
            open_record(&PlatformStore, &contents)
        };
        let identity = match open() {
            Ok(identity) => identity,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && fingerprint.is_none() => {
                let generated;
                let source = if let Some(previous) = previous.as_ref() {
                    previous
                } else {
                    generated =
                        stadesk_core::Identity::generate().map_err(std::io::Error::other)?;
                    &generated
                };
                let contents = seal_record(&PlatformStore, source)?;
                write_atomically(&record, &contents, true)?;
                open()?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(std::io::Error::other(KEY_UNAVAILABLE));
            }
            Err(error) => return Err(error),
        };
        let digest = stade_core::blake2b_256(identity.public().encode());
        if fingerprint.as_deref().is_some_and(|value| value != digest)
            || previous
                .as_ref()
                .is_some_and(|legacy| legacy.public() != identity.public())
        {
            return Err(std::io::Error::other("StaDesk protected identity mismatch"));
        }
        if fingerprint.is_none() {
            write_atomically(&marker, &digest, true)?;
        }
        #[cfg(unix)]
        fs::File::open(&self.directory)?.sync_all()?;
        if previous.is_some() {
            fs::remove_file(self.directory.join(IDENTITY_FILE))?;
        }
        Ok(identity)
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    pub fn load_or_create_identity(&self) -> std::io::Result<stadesk_core::Identity> {
        Err(std::io::Error::other(
            "StaDesk platform identity storage is unavailable",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_directory() -> PathBuf {
        let mut name = [0u8; 8];
        stadesk_core::fill_random(&mut name).unwrap();
        std::env::temp_dir().join(format!("stadesk-test-{}", encode_hex(&name)))
    }

    #[test]
    fn default_server_is_valid() {
        assert!(crate::state::server_endpoint(DEFAULT_SERVER_ADDRESS).is_some());
        assert!(
            DEFAULT_SERVER_KEY
                .parse::<stadesk_net::ServerFingerprint>()
                .is_ok()
        );
    }

    #[test]
    fn hex_round_trips_and_rejects_garbage() {
        assert_eq!(
            decode_hex(&encode_hex(&[0, 1, 0xab, 0xff])),
            Some(vec![0, 1, 0xab, 0xff])
        );
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("zz"), None);
        assert_eq!(decode_hex("é0"), None);
    }

    #[test]
    fn config_and_identity_survive_a_restart() {
        let directory = temporary_directory();
        let store = Store::new(directory.clone()).unwrap();
        assert_eq!(store.load_config().unwrap(), Config::default());
        let synthetic = [11; IDENTITY_SEED_LEN];
        write_atomically(&directory.join(IDENTITY_FILE), &synthetic, true).unwrap();
        let identity = store.read_legacy_identity().unwrap().unwrap();
        let config = Config {
            server_address: "relay.example:21300".to_owned(),
            trusted_devices: vec![encode_hex(identity.public().encode())],
            permanent_password: Some(encode_hex(
                &PermanentPassword::from_plaintext("correct horse")
                    .unwrap()
                    .encode(),
            )),
            ..Config::default()
        };
        store.save_config(&config).unwrap();

        let reopened = Store::new(directory.clone()).unwrap();
        assert_eq!(reopened.load_config().unwrap(), config);
        assert_eq!(
            reopened.read_legacy_identity().unwrap().unwrap().id(),
            identity.id()
        );
        assert_eq!(config.trusted_identities(), vec![identity.public().clone()]);
        assert!(config.permanent().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(directory.join(IDENTITY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn viewer_pins_are_separate_and_reject_tampering() {
        let directory = temporary_directory();
        let store = Store::new(directory.clone()).unwrap();
        let local = stadesk_core::Identity::from_secret_seeds(&[19; 64]);
        let peer = stadesk_core::Identity::from_secret_seeds(&[29; 64]);
        store
            .save_viewer_pins(&local, std::slice::from_ref(peer.public()))
            .unwrap();
        assert!(store.load_config().unwrap().trusted_devices.is_empty());
        assert_eq!(
            store.load_viewer_pins(&local).unwrap(),
            vec![peer.public().clone()]
        );
        assert!(store.load_viewer_pins(&peer).is_err());
        let path = directory.join("viewer-pins.v1");
        let mut record = fs::read(&path).unwrap();
        record[35] ^= 1;
        fs::write(path, record).unwrap();
        assert!(store.load_viewer_pins(&local).is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a signed StaDesk test harness in an isolated macOS user"]
    fn macos_stadesk_slot_migrates_synthetic_identity() {
        use security_framework::passwords::{PasswordOptions, delete_generic_password_options};
        use stade_core::identity_store::{IdentityStorageError, open_stadesk_slot};

        assert_eq!(
            std::env::var("STADESK_ISOLATED_STORE_TEST").as_deref(),
            Ok("1")
        );
        let directory = temporary_directory();
        let store = Store::new(directory.clone()).unwrap();
        let canonical = fs::canonicalize(&directory).unwrap();
        let slot = encode_hex(&stade_core::blake2b_256(
            canonical.as_os_str().as_encoded_bytes(),
        ));
        assert!(matches!(
            open_stadesk_slot(&slot),
            Err(IdentityStorageError::StoredIdentityNotFound)
        ));

        struct Fixture {
            directory: PathBuf,
            slot: String,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let mut entry =
                    PasswordOptions::new_generic_password("dev.stadesk.identity.v1", &self.slot);
                entry.set_access_synchronized(Some(false));
                entry.use_protected_keychain();
                let _ = delete_generic_password_options(entry);
                let _ = fs::remove_dir_all(&self.directory);
            }
        }

        let fixture = Fixture {
            directory: directory.clone(),
            slot: slot.clone(),
        };
        let identity = stadesk_core::Identity::from_secret_seeds(&[11; IDENTITY_SEED_LEN]);
        let legacy = directory.join(IDENTITY_FILE);
        write_atomically(&legacy, &[11; IDENTITY_SEED_LEN], true).unwrap();
        assert_eq!(
            store.load_or_create_identity().unwrap().public(),
            identity.public()
        );
        assert!(!legacy.exists());
        assert_eq!(
            open_stadesk_slot(&slot).unwrap().public(),
            identity.public()
        );
        let reopened = Store::new(directory.clone()).unwrap();
        assert_eq!(
            reopened.load_or_create_identity().unwrap().public(),
            identity.public()
        );
        write_atomically(&legacy, &[12; IDENTITY_SEED_LEN], true).unwrap();
        assert!(reopened.load_or_create_identity().is_err());
        assert!(legacy.exists());
        assert_eq!(
            open_stadesk_slot(&slot).unwrap().public(),
            identity.public()
        );

        drop(fixture);
        assert!(matches!(
            open_stadesk_slot(&slot),
            Err(IdentityStorageError::StoredIdentityNotFound)
        ));
        assert!(!directory.exists());
    }

    #[test]
    fn damaged_config_and_identity_fail_closed() {
        let directory = temporary_directory();
        let store = Store::new(directory.clone()).unwrap();
        fs::write(directory.join(CONFIG_FILE), b"{ not json").unwrap();
        assert_eq!(
            store.load_config().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        let config = Config {
            trusted_devices: vec!["invalid pin".to_owned()],
            ..Config::default()
        };
        store.save_config(&config).unwrap();
        assert_eq!(
            store.load_config().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        fs::write(directory.join(IDENTITY_FILE), b"short").unwrap();
        assert!(store.read_legacy_identity().is_err());
        fs::remove_dir_all(directory).unwrap();
    }
}
