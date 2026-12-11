//! What the link keeps on disk: who it is, and which devices are paired.
//!
//! Three files in one directory, `~/.config/tether-link` unless told
//! otherwise, each readable by its owner alone:
//!
//! - `link.json`: the link's own device id and Noise static key, the relay
//!   it uses and the token that relay gave it. Written by `pair`.
//! - `devices.json`: each paired device's id, name and three public keys.
//!   Written by `pair` and by `devices revoke`, and by nothing else, so a
//!   revocation is never undone by a process that read the file earlier.
//! - `push-counters.json`: the count of pushes sent to each device. Written
//!   by `serve`.
//! - `unpaired.json`: the devices the relay has said are no longer paired
//!   with this link. Written by `serve`. A device named here keeps its
//!   record in `devices.json`, keys and all, and is not let in until the
//!   relay lists it as a peer again, or it is paired again.
//!
//! No run state is here. What the link shows of a run comes from its trace.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::remote::SigningAlg;
use crate::signing::DeviceKey;

/// The directory the link keeps its files in when not told another:
/// `$TETHER_LINK_DIR`, else `~/.config/tether-link`.
pub fn default_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("TETHER_LINK_DIR").filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .context("HOME is not set; say where to keep the link's files with --config-dir")?;
    Ok(PathBuf::from(home).join(".config").join("tether-link"))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn unhex(text: &str) -> anyhow::Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        bail!("not hex: an odd length or a character that is not a digit");
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).context("not hex"))
        .collect()
}

/// `count` random bytes from the system.
pub(crate) fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(bytes)
}

/// Serde for a byte string kept as hex.
mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&super::hex(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        super::unhex(&text).map_err(serde::de::Error::custom)
    }
}

/// The link itself, as the relay and a phone know it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// `link_` and 16 random bytes in hex. Made once.
    pub device_id: String,
    /// The Noise static key, X25519: 32 bytes each.
    #[serde(with = "hex_bytes")]
    pub static_private_key: Vec<u8>,
    #[serde(with = "hex_bytes")]
    pub static_public_key: Vec<u8>,
    /// The relay this link was last paired through.
    #[serde(default)]
    pub relay_url: String,
    /// From the relay's `Paired` on the first pairing; empty before it.
    #[serde(default)]
    pub link_token: String,
}

/// One paired device: what `PairRequest` said, kept once its code matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    /// The Noise static key the device must show at every handshake.
    #[serde(with = "hex_bytes")]
    pub static_public_key: Vec<u8>,
    /// `ecdsa_p256_sha256` or `ed25519`.
    pub signing_alg: String,
    #[serde(with = "hex_bytes")]
    pub signing_public_key: Vec<u8>,
    /// X25519, for pushes sealed with HPKE.
    #[serde(with = "hex_bytes")]
    pub push_public_key: Vec<u8>,
    /// When the pairing was accepted, RFC 3339.
    pub paired_at: String,
}

/// The word for an algorithm, as in `devices.json` and in `policy.answer`.
pub fn alg_name(alg: SigningAlg) -> Option<&'static str> {
    match alg {
        SigningAlg::EcdsaP256Sha256 => Some("ecdsa_p256_sha256"),
        SigningAlg::Ed25519 => Some("ed25519"),
        SigningAlg::Unknown => None,
    }
}

impl Device {
    pub fn alg(&self) -> SigningAlg {
        match self.signing_alg.as_str() {
            "ecdsa_p256_sha256" => SigningAlg::EcdsaP256Sha256,
            "ed25519" => SigningAlg::Ed25519,
            _ => SigningAlg::Unknown,
        }
    }

    /// The key this device's answers are checked against.
    pub fn key(&self) -> DeviceKey<'_> {
        DeviceKey {
            alg: self.alg(),
            public_key: &self.signing_public_key,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DevicesFile {
    devices: Vec<Device>,
}

/// A device the relay no longer has paired with this link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unpaired {
    /// The `paired_at` of the pairing that is gone. Pairing the device
    /// again makes a new one, which this does not speak of.
    pub paired_at: String,
    /// When the link learnt of it, RFC 3339.
    pub noticed_at: String,
}

/// The link's directory.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

/// Writes `text` to `path` so that only its owner can read it and a reader
/// never sees half of it: a private temporary file, then a rename.
fn write_private(path: &Path, text: &str) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        // `mode` is only for a file that did not exist.
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

impl Store {
    /// The store in `dir`, which is made, private to its owner, if it is
    /// not there.
    pub fn open(dir: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir).with_context(|| format!("cannot make {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("cannot make {} private", dir.display()))?;
        }
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn identity_path(&self) -> PathBuf {
        self.dir.join("link.json")
    }

    pub fn devices_path(&self) -> PathBuf {
        self.dir.join("devices.json")
    }

    fn counters_path(&self) -> PathBuf {
        self.dir.join("push-counters.json")
    }

    fn unpaired_path(&self) -> PathBuf {
        self.dir.join("unpaired.json")
    }

    /// The link's identity, if it has one yet.
    pub fn identity(&self) -> anyhow::Result<Option<Identity>> {
        let path = self.identity_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let identity = serde_json::from_str(&text)
            .with_context(|| format!("{} is not a link identity", path.display()))?;
        Ok(Some(identity))
    }

    /// The link's identity, made now if this is the first time.
    pub fn identity_or_new(&self) -> anyhow::Result<Identity> {
        if let Some(identity) = self.identity()? {
            return Ok(identity);
        }
        let keys = crate::session::generate_static_key()?;
        let identity = Identity {
            device_id: format!("link_{}", hex(&random::<16>()?)),
            static_private_key: keys.private,
            static_public_key: keys.public,
            relay_url: String::new(),
            link_token: String::new(),
        };
        self.save_identity(&identity)?;
        Ok(identity)
    }

    pub fn save_identity(&self, identity: &Identity) -> anyhow::Result<()> {
        write_private(
            &self.identity_path(),
            &serde_json::to_string_pretty(identity)?,
        )
    }

    /// Every paired device. No file is no devices.
    pub fn devices(&self) -> anyhow::Result<Vec<Device>> {
        let path = self.devices_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let file: DevicesFile = serde_json::from_str(&text)
            .with_context(|| format!("{} is not a list of devices", path.display()))?;
        Ok(file.devices)
    }

    fn save_devices(&self, devices: Vec<Device>) -> anyhow::Result<()> {
        let file = DevicesFile { devices };
        write_private(&self.devices_path(), &serde_json::to_string_pretty(&file)?)
    }

    /// Adds a device, in place of any with the same id.
    pub fn add_device(&self, device: Device) -> anyhow::Result<()> {
        let mut devices = self.devices()?;
        devices.retain(|known| known.device_id != device.device_id);
        devices.push(device);
        self.save_devices(devices)
    }

    /// Removes a device. False if there was none with that id.
    pub fn revoke(&self, device_id: &str) -> anyhow::Result<bool> {
        let mut devices = self.devices()?;
        let before = devices.len();
        devices.retain(|known| known.device_id != device_id);
        if devices.len() == before {
            return Ok(false);
        }
        self.save_devices(devices)?;
        Ok(true)
    }

    /// The paired devices the relay has said are unpaired, by device id,
    /// with when the link learnt of it. A device that was revoked, or
    /// paired again since, is not among them.
    pub fn unpaired(&self) -> anyhow::Result<BTreeMap<String, Unpaired>> {
        let marks: BTreeMap<String, Unpaired> = match fs::read_to_string(self.unpaired_path()) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => BTreeMap::new(),
        };
        let devices = self.devices()?;
        Ok(marks
            .into_iter()
            .filter(|(device_id, mark)| {
                devices
                    .iter()
                    .any(|d| d.device_id == *device_id && d.paired_at == mark.paired_at)
            })
            .collect())
    }

    /// Marks a paired device as unpaired at the relay. Its record stays.
    /// False if it was marked already, or is not a paired device.
    pub fn mark_unpaired(&self, device_id: &str, noticed_at: &str) -> anyhow::Result<bool> {
        let Some(device) = self
            .devices()?
            .into_iter()
            .find(|device| device.device_id == device_id)
        else {
            return Ok(false);
        };
        // What is read back is already without the marks of devices that
        // are gone, so the file does not grow.
        let mut marks = self.unpaired()?;
        if marks.contains_key(device_id) {
            return Ok(false);
        }
        let mark = Unpaired {
            paired_at: device.paired_at,
            noticed_at: noticed_at.to_owned(),
        };
        marks.insert(device_id.to_owned(), mark);
        write_private(
            &self.unpaired_path(),
            &serde_json::to_string_pretty(&marks)?,
        )?;
        Ok(true)
    }

    /// Takes the mark off a device: the relay lists it as a peer again.
    /// False if it was not marked.
    pub fn clear_unpaired(&self, device_id: &str) -> anyhow::Result<bool> {
        let mut marks = self.unpaired()?;
        if marks.remove(device_id).is_none() {
            return Ok(false);
        }
        write_private(
            &self.unpaired_path(),
            &serde_json::to_string_pretty(&marks)?,
        )?;
        Ok(true)
    }

    /// The next push counter for `device_id`: one more than the last, kept
    /// across restarts so a phone never sees a number twice.
    pub fn next_push_counter(&self, device_id: &str) -> anyhow::Result<u64> {
        let path = self.counters_path();
        let mut counters: BTreeMap<String, u64> = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => BTreeMap::new(),
        };
        let counter = counters.entry(device_id.to_owned()).or_insert(0);
        *counter += 1;
        let next = *counter;
        write_private(&path, &serde_json::to_string(&counters)?)?;
        Ok(next)
    }

    /// Takes the lock a running `serve` holds, or says one is running. The
    /// lock is let go when the file is dropped.
    pub fn lock(&self) -> anyhow::Result<fs::File> {
        let path = self.dir.join("serve.lock");
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => bail!(
                "a `tether-link serve` is using {}: the relay takes one connection for a \
                 link, so stop it, run this, and start it again",
                self.dir.display()
            ),
            Err(fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("cannot lock {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str) -> Device {
        Device {
            device_id: id.into(),
            name: "A phone".into(),
            platform: "ios".into(),
            static_public_key: vec![1; 32],
            signing_alg: "ed25519".into(),
            signing_public_key: vec![2; 32],
            push_public_key: vec![3; 32],
            paired_at: "2026-12-07T00:00:00Z".into(),
        }
    }

    #[test]
    fn the_identity_is_made_once_and_read_back_the_same() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("link")).expect("open");
        assert!(store.identity().expect("read").is_none());
        let made = store.identity_or_new().expect("make");
        assert!(made.device_id.starts_with("link_"));
        assert_eq!(made.static_private_key.len(), 32);
        assert_eq!(made.static_public_key.len(), 32);
        assert_eq!(store.identity_or_new().expect("again"), made);
    }

    #[test]
    fn devices_are_added_replaced_and_revoked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path()).expect("open");
        assert!(store.devices().expect("none").is_empty());
        store.add_device(device("a")).expect("add");
        store.add_device(device("b")).expect("add");
        let mut renamed = device("a");
        renamed.name = "Renamed".into();
        store.add_device(renamed.clone()).expect("replace");
        let devices = store.devices().expect("devices");
        assert_eq!(devices.len(), 2);
        assert!(devices.contains(&renamed));

        assert!(store.revoke("a").expect("revoke"));
        assert!(!store.revoke("a").expect("already gone"));
        let left = store.devices().expect("devices");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].device_id, "b");
        assert_eq!(left[0].alg(), SigningAlg::Ed25519);
    }

    #[cfg(unix)]
    #[test]
    fn the_files_are_their_owners_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("link")).expect("open");
        store.identity_or_new().expect("identity");
        store.add_device(device("a")).expect("add");
        store.next_push_counter("a").expect("counter");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(store.dir()), 0o700);
        store.mark_unpaired("a", "t").expect("mark");
        for name in [
            "link.json",
            "devices.json",
            "push-counters.json",
            "unpaired.json",
        ] {
            assert_eq!(mode(&store.dir().join(name)), 0o600, "{name}");
        }
    }

    #[test]
    fn the_push_counter_goes_up_per_device_and_survives_a_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path()).expect("open");
        assert_eq!(store.next_push_counter("a").expect("counter"), 1);
        assert_eq!(store.next_push_counter("a").expect("counter"), 2);
        assert_eq!(store.next_push_counter("b").expect("counter"), 1);
        let again = Store::open(dir.path()).expect("open");
        assert_eq!(again.next_push_counter("a").expect("counter"), 3);
    }

    #[test]
    fn an_unpaired_device_keeps_its_record_until_it_is_paired_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path()).expect("open");
        store.add_device(device("a")).expect("add");
        store.add_device(device("b")).expect("add");
        assert!(store.unpaired().expect("none").is_empty());
        assert!(!store.mark_unpaired("nobody", "t").expect("not paired"));

        assert!(store
            .mark_unpaired("a", "2026-12-10T00:00:00Z")
            .expect("mark"));
        assert!(!store.mark_unpaired("a", "later").expect("marked already"));
        let marks = store.unpaired().expect("marks");
        assert_eq!(marks.len(), 1);
        assert_eq!(marks["a"].noticed_at, "2026-12-10T00:00:00Z");
        // The record and its keys are where they were.
        assert_eq!(store.devices().expect("devices").len(), 2);
        assert!(store.devices().expect("devices").contains(&device("a")));

        // The relay lists it again: the mark comes off, and can go back on.
        assert!(store.clear_unpaired("a").expect("clear"));
        assert!(!store.clear_unpaired("a").expect("not marked"));
        assert!(store.unpaired().expect("marks").is_empty());
        assert!(store.devices().expect("devices").contains(&device("a")));
        assert!(store.mark_unpaired("a", "t").expect("mark again"));

        // Paired again: a new pairing, which the old mark says nothing of.
        let mut again = device("a");
        again.paired_at = "2026-12-11T00:00:00Z".into();
        store.add_device(again).expect("pair again");
        assert!(store.unpaired().expect("marks").is_empty());

        // Revoked: gone from both.
        store.mark_unpaired("b", "t").expect("mark");
        assert!(store.revoke("b").expect("revoke"));
        assert!(store.unpaired().expect("marks").is_empty());
    }

    #[test]
    fn a_second_serve_is_told_one_is_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path()).expect("open");
        let held = store.lock().expect("the first");
        let refused = store.lock().expect_err("the second");
        assert!(
            refused.to_string().contains("tether-link serve"),
            "{refused}"
        );
        drop(held);
        store.lock().expect("free again");
    }

    #[test]
    fn hex_goes_both_ways_and_refuses_what_is_not_hex() {
        assert_eq!(hex(&[0, 255, 16]), "00ff10");
        assert_eq!(unhex("00ff10").expect("hex"), [0, 255, 16]);
        assert!(unhex("0").is_err());
        assert!(unhex("zz").is_err());
    }
}
