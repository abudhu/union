use super::session::Video;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
};
use union_net::{EnrolledPeer, Role, view_only};

const PROFILE: &str = "Desktop.json";
const PEER: &str = "mac.union-peer";
const VIDEO: &str = "Video.json";
const MAX_JSON: u64 = 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub bind: SocketAddrV4,
    pub mac: Ipv4Addr,
    pub pin: String,
}

impl Profile {
    fn verify(&self, path: &Path) -> Result<EnrolledPeer, &'static str> {
        if self.bind.port() == 0
            || !self.bind.ip().is_private()
            || !self.mac.is_private()
            || self.mac == *self.bind.ip()
        {
            return Err("Check both private IPv4 addresses and the Windows port.");
        }
        let pin = self.pin.parse().map_err(|_| "Invalid Mac fingerprint.")?;
        view_only::load_peer(Role::Client, path, pin)
            .map_err(|_| "Cannot verify the Mac certificate against its fingerprint.")
    }
}

// Keep exactly the bytes and destination offered for review, even if the
// selected setup folder or Downloads changes while the dialog is open.
pub(super) struct Import {
    pub profile: Profile,
    pub folder: PathBuf,
    peer: EnrolledPeer,
}

impl Import {
    pub fn read(path: &Path, downloads: &Path) -> Result<Self, &'static str> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err("Choose Union Desktop.json from your setup folder.");
        }
        let profile: Profile = read_json(path).map_err(|_| "Invalid Union desktop profile.")?;
        let peer = profile.verify(&downloads.join(PEER)).map_err(
            |_| "Check the addresses, Downloads\\mac.union-peer and the Mac fingerprint.",
        )?;
        Ok(Self {
            profile,
            folder: path.parent().unwrap().to_owned(),
            peer,
        })
    }
}

pub(super) struct Store {
    pub local: PathBuf,
    _lock: File,
}

impl Store {
    pub fn open(local: PathBuf) -> Result<Self, &'static str> {
        let failed = "Cannot open the local Union folder.";
        fs::create_dir_all(&local).map_err(|_| failed)?;
        let lock = open_regular(&local.join("Desktop.lock"), true).map_err(|_| failed)?;
        lock.try_lock()
            .map_err(|_| "Union is already open. Select its notification area icon.")?;
        Ok(Self { local, _lock: lock })
    }

    pub fn profile(&self) -> Result<Option<Profile>, &'static str> {
        let profile: Profile = match read_json(&self.local.join(PROFILE)) {
            Ok(profile) => profile,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err("Cannot read the saved profile. Import Union Desktop.json again.");
            }
        };
        self.peer(&profile)?;
        Ok(Some(profile))
    }

    pub fn peer(&self, profile: &Profile) -> Result<PathBuf, &'static str> {
        let path = self.local.join(PEER);
        profile
            .verify(&path)
            .map_err(|_| "Cannot verify the saved Mac. Import Union Desktop.json again.")?;
        Ok(path)
    }

    pub fn accept(&self, candidate: &Import) -> Result<(), &'static str> {
        // A partial update fails the pin check on reload.
        let failed = "Cannot save the Mac. Check the local Union folder.";
        save(&self.local, PEER, &candidate.peer.certificate().export()).map_err(|_| failed)?;
        write_json(&self.local, PROFILE, &candidate.profile).map_err(|_| failed)
    }

    pub fn video(&self) -> Result<Video, &'static str> {
        match read_json::<Video>(&self.local.join(VIDEO)) {
            Ok(video) => video.validate(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Video::default()),
            Err(_) => Err("Cannot read the saved video settings."),
        }
    }

    pub fn remember(&self, video: Video) -> Result<(), &'static str> {
        write_json(&self.local, VIDEO, &video.validate()?)
            .map_err(|_| "Cannot save video settings. Sharing is off.")
    }

    // A failed or partial deletion must still be retryable on the next launch.
    pub fn has_saved_files(&self) -> bool {
        [PROFILE, PEER, VIDEO].iter().any(|name| {
            !matches!(fs::symlink_metadata(self.local.join(name)),
                Err(e) if e.kind() == io::ErrorKind::NotFound)
        })
    }

    pub fn forget(&self) -> Result<(), &'static str> {
        let mut result = Ok(());
        for name in [PROFILE, PEER, VIDEO] {
            if let Err(e) = fs::remove_file(self.local.join(name))
                && e.kind() != io::ErrorKind::NotFound
            {
                result = Err(
                    "Could not remove all saved pairing and video files. Check the local Union folder.",
                );
            }
        }
        result
    }
}

fn open_regular(path: &Path, lock: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(lock).create(lock);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        let file = options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        if !lock && !fs::symlink_metadata(path)?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        options.open(path)
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = open_regular(path, false)?;
    let mut bytes = Vec::new();
    file.take(MAX_JSON + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JSON {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn write_json(dir: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    save(dir, name, &serde_json::to_vec(value)?)
}

// Only admitted sessions advance trial history. Return the corresponding
// shared filename after the local report has been published.
pub(super) fn save_report(dir: &Path, connected: bool, bytes: &[u8]) -> io::Result<&'static str> {
    if connected {
        replace(dir, "Last Trial.txt", bytes, Some("Previous Trial.txt"))?;
        Ok("Windows Trial.txt")
    } else {
        save(dir, "Last Listener.txt", bytes)?;
        Ok("Windows Listener.txt")
    }
}

pub(super) fn save(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    replace(dir, name, bytes, None)
}

fn replace(dir: &Path, name: &str, bytes: &[u8], previous: Option<&str>) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    let mut file = File::create_new(&tmp)?;
    let result = file.write_all(bytes);
    drop(file);
    let result = result.and_then(|()| {
        let dest = dir.join(name);
        if let Some(previous) = previous
            && let Err(e) = fs::rename(&dest, dir.join(previous))
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
        fs::rename(&tmp, dest)
    });
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;
    use union_net::Identity;

    pub struct Setup(pub PathBuf);

    impl Setup {
        pub fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("union-{name}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let peer = Identity::generate(Role::Client).unwrap();
            save(&dir, PEER, &peer.public_peer().export()).unwrap();
            let profile = json!({
                "bind": "192.168.1.8:44243", "mac": "192.168.1.9",
                "pin": peer.public_peer().fingerprint().to_string(),
            });
            write_json(&dir, PROFILE, &profile).unwrap();
            Self(dir)
        }

        pub fn store(&self) -> Store {
            Store::open(self.0.join("local")).unwrap()
        }

        pub fn profile(&self) -> PathBuf {
            self.0.join(PROFILE)
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn pinned_copy_survives_removed_downloads_but_not_peer_substitution() {
        let setup = Setup::new("pinned-copy");
        let store = setup.store();
        let imported = Import::read(&setup.profile(), &setup.0).unwrap();
        fs::remove_file(setup.0.join(PEER)).unwrap();
        fs::remove_file(setup.profile()).unwrap();
        store.accept(&imported).unwrap();
        drop(store);
        let store = setup.store();
        let saved = store.profile().unwrap().unwrap();
        assert_eq!(saved.pin, imported.profile.pin);
        let other = Identity::generate(Role::Client).unwrap();
        save(&store.local, PEER, &other.public_peer().export()).unwrap();
        assert!(store.profile().is_err());
        assert!(store.peer(&saved).is_err());
        store.forget().unwrap();
        assert!(store.profile().unwrap().is_none());
        assert!(!store.local.join(PEER).exists());
    }

    #[test]
    fn import_cannot_change_permissions_redirect_files_or_bypass_pair_validation() {
        let setup = Setup::new("bad-profile");
        let store = setup.store();
        let original: serde_json::Value = read_json(&setup.profile()).unwrap();
        for (key, value) in [
            ("bind", "0.0.0.0:44243"),
            ("bind", "10.1.1.1:0"),
            ("mac", "192.168.1.8"),
            ("mac", "8.8.8.8"),
            ("pin", "ab"),
            ("clipboard", "both"),
            ("codec", "hevc"),
            ("mbps", "12"),
            ("fps", "30"),
            ("host", "other.exe"),
            ("reports", "other folder"),
        ] {
            let mut input = original.clone();
            input[key] = value.into();
            write_json(&setup.0, PROFILE, &input).unwrap();
            assert!(Import::read(&setup.profile(), &setup.0).is_err(), "{key}");
        }
        write_json(&setup.0, PROFILE, &original).unwrap();
        let other = Identity::generate(Role::Client).unwrap();
        save(&setup.0, PEER, &other.public_peer().export()).unwrap();
        assert!(Import::read(&setup.profile(), &setup.0).is_err());
        assert!(store.profile().unwrap().is_none());
    }

    #[test]
    fn invalid_saved_choices_or_grants_are_never_restored() {
        let setup = Setup::new("saved-video");
        let store = setup.store();
        for input in [
            json!({"codec":"h264","fps":60,"mbps":24,"clipboard":true}),
            json!({"codec":"h264","fps":60,"mbps":40}),
            json!({"codec":"hevc","fps":90,"mbps":16}),
        ] {
            write_json(&store.local, VIDEO, &input).unwrap();
            assert!(store.video().is_err());
        }
    }
}
