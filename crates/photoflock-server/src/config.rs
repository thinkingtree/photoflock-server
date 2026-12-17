//! Where the helper reads and writes, and who it is. Every path is checked before anything is written: the photos
//! and the library folder must not contain each other, so no write can land among the photos.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Config {
    /// The photo folder, mounted read-only: only ever opened for reading.
    pub photos: PathBuf,
    /// The library's `.photoflock` folder.
    pub library: PathBuf,
    /// The library's own photos, read-only: a mirror of its cloud folder (Cloud Sync's copy of Dropbox), or the
    /// library's folder on the NAS. Nil: the library's photos aren't indexed. Settled by [`Config::resolve_source`].
    pub library_photos: Option<PathBuf>,
    /// What was asked for `library_photos`, before it's settled.
    pub library_photos_setting: LibraryPhotos,
    /// Other folders of the library's cloud account the phone shows beside the library (Dropbox's `/Camera Uploads`),
    /// indexed into base layers of their own, read entirely through the cloud. Empty: none.
    pub other_folders: Vec<String>,
    /// Whether the Inbox is watched for changes in Dropbox, so a pass over it starts soon after photos arrive rather
    /// than at the next interval (`inbox.rs`). Only with the library in Dropbox and the helper running passes.
    pub watch_inbox: bool,
    /// How many bytes a pass may download from the cloud to read photos no folder on the NAS holds; 0 downloads none.
    pub dropbox_read_bytes: u64,
    /// The helper's own state: its identity and catalog. Never shared.
    pub data: PathBuf,
    /// The name Macs show for the helper.
    pub name: String,
    /// Seconds between passes; nil runs one pass and exits.
    pub interval: Option<u64>,
    /// A fixed clock and identity, for tests that compare output byte for byte.
    pub now: Option<i64>,
    pub device_id: Option<String>,
    /// The zone dates read in when the library's `collection.json` names none.
    pub default_time_zone: String,
    /// The status page's address; nil turns it off.
    pub status: Option<std::net::SocketAddr>,
    /// Names the status page answers to besides IP addresses, `localhost` and `.local` names.
    pub status_hosts: Vec<String>,
    /// The API's address (HTTPS); nil turns it off.
    pub api: Option<std::net::SocketAddr>,
    /// `host:port` devices reach the API at, as published in the device file. Empty: this machine's own addresses
    /// with the API's port, which in a container on a bridge network are Docker's, so set it there.
    pub addresses: Vec<String>,
    /// Whether devices that can read the library may enrol with the key in `connect.json`.
    pub auto_connect: bool,
    /// Seconds between key rotations.
    pub key_rotation: i64,
    /// Seconds the key before a rotation is still accepted.
    pub key_grace: i64,
    /// Whether to advertise the API with Bonjour.
    pub bonjour: bool,
    /// Whether passes make grid thumbnails.
    pub thumbnails: bool,
    /// Previews (`previews.rs`): the NAS's own larger thumbnails, ones the helper makes and keeps, or none.
    pub previews: crate::previews::Mode,
    /// Where the library's `.photoflock` is: the folder at `library`, or Dropbox through its API.
    pub library_source: LibrarySource,
    /// The Dropbox app the helper signs in as (`dropbox::DEFAULT_APP_KEY` unless `PHOTOFLOCK_DROPBOX_APP_KEY` names another).
    pub dropbox_app_key: String,
    /// The library's folder in Dropbox to start with (`/Photos`), until one is chosen on the status page.
    pub dropbox_library: Option<String>,
    /// Dropbox's addresses (tests point them at a server of their own).
    pub dropbox_endpoints: flock_dropbox::Endpoints,
    /// The API over iroh, for devices away from home (`remote.rs`); nil (the default) turns it off.
    pub remote: Option<crate::remote::RemoteConfig>,
}

/// Where the library's `.photoflock` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibrarySource {
    /// The folder mounted at `--library`.
    Folder,
    /// Dropbox, through its API: no library mount at all.
    Dropbox,
    /// The folder when something is mounted at `--library` (or a library is there), else Dropbox: decided once, as
    /// the helper starts ([`Config::resolve_source`]).
    Auto,
}

/// Where the library's own photos are, as asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryPhotos {
    /// The folder that holds `--library` (`/library` for `/library/.photoflock`), when it holds anything besides
    /// hidden names: a mirror of the library mounted there.
    Auto,
    Off,
    At(PathBuf),
}

/// The API's port unless one is given.
pub const API_PORT: u16 = 8788;
pub const KEY_ROTATION: i64 = 24 * 60 * 60;
/// An hour: Cloud Sync and Dropbox can take more than minutes to bring a device the new key.
pub const KEY_GRACE: i64 = 60 * 60;

fn switch(key: &str, value: Option<String>, default: bool) -> Result<bool, String> {
    match value.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => Ok(default),
        Some("on" | "true" | "yes" | "1") => Ok(true),
        Some("off" | "false" | "no" | "0") => Ok(false),
        Some(other) => Err(format!("{key} {other}: on or off")),
    }
}

fn seconds(key: &str, value: Option<String>, default: i64) -> Result<i64, String> {
    value
        .map(|v| v.parse::<i64>().ok().filter(|s| *s >= 0).ok_or(format!("{key}: not a number of seconds")))
        .transpose()
        .map(|v| v.unwrap_or(default))
}

/// A comma-separated list of cloud folders, each from the account's top.
fn folders(list: &str) -> Vec<String> {
    list.split(',').map(str::trim).filter(|f| !f.is_empty()).map(flock_format::browse_index::normal_folder).collect()
}

/// Whole gigabytes as bytes; the default unless given.
fn gigabytes(name: &str, value: Option<&str>) -> Result<u64, String> {
    let gb = value.map(|v| v.trim().parse::<u64>().map_err(|_| format!("{name} {v}: a whole number of gigabytes"))).transpose()?;
    Ok(gb.unwrap_or(DROPBOX_READ_GB).saturating_mul(1 << 30))
}

/// The status page's port unless one is given.
pub const STATUS_PORT: u16 = 8787;

/// The folders indexed beside the library unless others are named.
pub const OTHER_FOLDERS: &[&str] = &["/Camera Uploads"];
/// Gigabytes a pass may download to read photos unless another amount is given.
pub const DROPBOX_READ_GB: u64 = 10;

pub const USAGE: &str = "photoflock-server [--photos DIR] [--library DIR] [--library-photos DIR | --no-library-photos] [--data DIR] [--name NAME] [--interval SECONDS | --once]
                [--other-folders PATH,... | --no-other-folders] [--dropbox-read-gb GB]
                [--status ADDRESS:PORT | --no-status] [--api ADDRESS:PORT | --no-api] [--dropbox]
photoflock-server --health    (exits 0 when the status page answers on this machine)
  Defaults: --photos /photos --library /library/.photoflock --data /data --name \"NAS\" --interval 3600
            --status 0.0.0.0:8787 --api 0.0.0.0:8788.
  Environment: PHOTOFLOCK_NAME, PHOTOFLOCK_INTERVAL, PHOTOFLOCK_STATUS (an address, or \"off\"),
               PHOTOFLOCK_STATUS_HOSTS (names the page answers to besides addresses and .local names), TZ (dates' zone when the library names none),
               PHOTOFLOCK_API (the HTTPS API's address, default 0.0.0.0:8788, or \"off\"),
               PHOTOFLOCK_ADDRESSES (host:port list devices reach the API at; needed on a Docker bridge network),
               PHOTOFLOCK_AUTO_CONNECT (on/off, default on: devices that read the library may connect),
               PHOTOFLOCK_KEY_ROTATION (seconds, default 86400), PHOTOFLOCK_KEY_GRACE (seconds, default 3600),
               PHOTOFLOCK_BONJOUR (on/off, default on), PHOTOFLOCK_THUMBNAILS (on/off, default on),
               PHOTOFLOCK_PREVIEWS (reuse, the default: serve the NAS's own larger thumbnails; generate: make and keep
                 previews; off), PHOTOFLOCK_PREVIEW_SIZE (generate's long edge, default 2048),
               PHOTOFLOCK_PREVIEW_LIMIT_GB (generate's most kept, whole gigabytes; unset: no limit),
               PHOTOFLOCK_LIBRARY (\"dropbox\": the library through Dropbox's API, connected on the status page;
                 \"folder\": the folder mounted at --library; unset: that folder when it holds a library, else Dropbox),
               PHOTOFLOCK_DROPBOX_LIBRARY (the library's folder in Dropbox to start with, e.g. /Photos),
               PHOTOFLOCK_LIBRARY_PHOTOS (the library's own photos, read-only: a mirror of its cloud folder; \"off\", or unset:
                 the folder holding --library when it holds more than hidden names),
               PHOTOFLOCK_OTHER_FOLDERS (Dropbox folders indexed beside the library, comma separated, default /Camera Uploads; \"off\"),
               PHOTOFLOCK_DROPBOX_READ_GB (gigabytes a pass may download to read photos no local folder holds, default 10; 0 for none),
               PHOTOFLOCK_WATCH_INBOX (on/off, default on: with the library in Dropbox, a change in the Inbox starts a pass over it),
               PHOTOFLOCK_DROPBOX_APP_KEY (the Dropbox app the helper signs in as; it has its own by default),
               PHOTOFLOCK_REMOTE (on/off, default off: the API over iroh, for devices away from home),
               PHOTOFLOCK_REMOTE_RELAYS (relay URLs, comma separated, default https://relay.photoflock.app),
               PHOTOFLOCK_REMOTE_PORT (the UDP port, default 8789; 0 for any),
               PHOTOFLOCK_REMOTE_PORTMAP (on/off, default off: ask the router to forward that port; host networking only).";

impl Config {
    pub fn from_args(args: impl Iterator<Item = String>) -> Result<Config, String> {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
        let mut config = Config {
            photos: "/photos".into(),
            library: "/library/.photoflock".into(),
            library_photos: None,
            library_photos_setting: match env("PHOTOFLOCK_LIBRARY_PHOTOS").as_deref() {
                None | Some("" | "auto") => LibraryPhotos::Auto,
                Some("off") => LibraryPhotos::Off,
                Some(path) => LibraryPhotos::At(path.into()),
            },
            other_folders: match env("PHOTOFLOCK_OTHER_FOLDERS").as_deref() {
                Some("off") => vec![],
                Some(list) => folders(list),
                None => OTHER_FOLDERS.iter().map(|f| f.to_string()).collect(),
            },
            watch_inbox: switch("PHOTOFLOCK_WATCH_INBOX", env("PHOTOFLOCK_WATCH_INBOX"), true)?,
            dropbox_read_bytes: gigabytes("PHOTOFLOCK_DROPBOX_READ_GB", env("PHOTOFLOCK_DROPBOX_READ_GB").as_deref())?,
            data: "/data".into(),
            name: env("PHOTOFLOCK_NAME").unwrap_or_else(|| "NAS".into()),
            interval: Some(
                env("PHOTOFLOCK_INTERVAL").map(|v| v.parse().map_err(|_| "PHOTOFLOCK_INTERVAL: not a number")).transpose()?.unwrap_or(3600),
            ),
            now: None,
            device_id: None,
            default_time_zone: env("TZ").unwrap_or_else(|| "UTC".into()),
            status: match env("PHOTOFLOCK_STATUS").as_deref() {
                Some("off") => None,
                Some(address) => Some(address.parse().map_err(|_| format!("PHOTOFLOCK_STATUS {address}: not an address:port"))?),
                None => Some(std::net::SocketAddr::from(([0, 0, 0, 0], STATUS_PORT))),
            },
            status_hosts: env("PHOTOFLOCK_STATUS_HOSTS")
                .map(|v| v.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect())
                .unwrap_or_default(),
            api: match env("PHOTOFLOCK_API").as_deref() {
                Some("off") => None,
                Some(address) => Some(address.parse().map_err(|_| format!("PHOTOFLOCK_API {address}: not an address:port"))?),
                None => Some(std::net::SocketAddr::from(([0, 0, 0, 0], API_PORT))),
            },
            addresses: env("PHOTOFLOCK_ADDRESSES")
                .map(|v| v.split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect())
                .unwrap_or_default(),
            auto_connect: switch("PHOTOFLOCK_AUTO_CONNECT", env("PHOTOFLOCK_AUTO_CONNECT"), true)?,
            key_rotation: seconds("PHOTOFLOCK_KEY_ROTATION", env("PHOTOFLOCK_KEY_ROTATION"), KEY_ROTATION)?,
            key_grace: seconds("PHOTOFLOCK_KEY_GRACE", env("PHOTOFLOCK_KEY_GRACE"), KEY_GRACE)?,
            bonjour: switch("PHOTOFLOCK_BONJOUR", env("PHOTOFLOCK_BONJOUR"), true)?,
            thumbnails: switch("PHOTOFLOCK_THUMBNAILS", env("PHOTOFLOCK_THUMBNAILS"), true)?,
            previews: crate::previews::Mode::parse(
                env("PHOTOFLOCK_PREVIEWS").as_deref(),
                env("PHOTOFLOCK_PREVIEW_SIZE").as_deref(),
                env("PHOTOFLOCK_PREVIEW_LIMIT_GB").as_deref(),
            )?,
            library_source: match env("PHOTOFLOCK_LIBRARY").map(|v| v.to_ascii_lowercase()).as_deref() {
                None | Some("auto") => LibrarySource::Auto,
                Some("dropbox") => LibrarySource::Dropbox,
                Some("folder") => LibrarySource::Folder,
                Some(other) => return Err(format!("PHOTOFLOCK_LIBRARY {other}: dropbox or folder")),
            },
            dropbox_app_key: env("PHOTOFLOCK_DROPBOX_APP_KEY").unwrap_or_else(|| crate::dropbox::DEFAULT_APP_KEY.into()),
            dropbox_library: env("PHOTOFLOCK_DROPBOX_LIBRARY"),
            dropbox_endpoints: flock_dropbox::Endpoints::default(),
            remote: match switch("PHOTOFLOCK_REMOTE", env("PHOTOFLOCK_REMOTE"), false)? {
                false => None,
                true => Some(crate::remote::RemoteConfig {
                    relays: crate::remote::RemoteConfig::parse_relays(env("PHOTOFLOCK_REMOTE_RELAYS").as_deref())?,
                    port: env("PHOTOFLOCK_REMOTE_PORT")
                        .map(|p| p.parse::<u16>().map_err(|_| format!("PHOTOFLOCK_REMOTE_PORT {p}: not a port")))
                        .transpose()?
                        .unwrap_or(crate::remote::REMOTE_PORT),
                    portmap: switch("PHOTOFLOCK_REMOTE_PORTMAP", env("PHOTOFLOCK_REMOTE_PORTMAP"), false)?,
                }),
            },
        };
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--photos" => config.photos = value()?.into(),
                "--library" => {
                    config.library = value()?.into();
                    config.library_source = LibrarySource::Folder;
                }
                "--dropbox" => config.library_source = LibrarySource::Dropbox,
                "--library-photos" => config.library_photos_setting = LibraryPhotos::At(value()?.into()),
                "--no-library-photos" => config.library_photos_setting = LibraryPhotos::Off,
                "--other-folders" => config.other_folders = folders(&value()?),
                "--no-other-folders" => config.other_folders = vec![],
                "--dropbox-read-gb" => config.dropbox_read_bytes = gigabytes("--dropbox-read-gb", Some(&value()?))?,
                "--data" => config.data = value()?.into(),
                "--name" => config.name = value()?,
                "--interval" => config.interval = Some(value()?.parse().map_err(|_| "--interval: not a number")?),
                "--once" => config.interval = None,
                "--now" => config.now = Some(value()?.parse().map_err(|_| "--now: not a number")?),
                "--device-id" => config.device_id = Some(value()?),
                "--status" => config.status = Some(value()?.parse().map_err(|_| "--status: not an address:port")?),
                "--no-status" => config.status = None,
                "--api" => config.api = Some(value()?.parse().map_err(|_| "--api: not an address:port")?),
                "--no-api" => config.api = None,
                "--help" | "-h" => return Err(USAGE.into()),
                other => return Err(format!("unknown argument {other}\n{USAGE}")),
            }
        }
        if config.interval == Some(0) {
            return Err("--interval must be at least 1 second".into());
        }
        if config.key_rotation < 60 {
            return Err("PHOTOFLOCK_KEY_ROTATION must be at least 60 seconds".into());
        }
        if config.key_grace >= config.key_rotation {
            // Else more than one old key would need keeping: the helper keeps only the one before.
            return Err("PHOTOFLOCK_KEY_GRACE must be shorter than PHOTOFLOCK_KEY_ROTATION".into());
        }
        if config.dropbox_library.as_deref().is_some_and(|f| crate::dropbox::normalize_folder(f).is_none()) {
            return Err("PHOTOFLOCK_DROPBOX_LIBRARY: not a Dropbox folder path, such as /Photos".into());
        }
        Ok(config)
    }

    /// Settles `Auto` once: the folder when it holds a library or is a mount point of its own (a library mounted but
    /// not there yet is then the folder's error to report, never a quiet switch to Dropbox), else Dropbox. The image
    /// has an empty `/library/.photoflock` of its own, which is no mount point.
    pub fn resolve_source(&mut self) {
        self.resolve_library_source();
        self.library_photos = match &self.library_photos_setting {
            LibraryPhotos::Off => None,
            LibraryPhotos::At(path) => Some(path.clone()),
            LibraryPhotos::Auto => {
                self.library.parent().filter(|parent| std::fs::read_dir(parent).is_ok_and(crate::scan::holds_more_than_hidden)).map(Path::to_path_buf)
            }
        };
    }

    fn resolve_library_source(&mut self) {
        if self.library_source != LibrarySource::Auto {
            return;
        }
        let mounted = || {
            use std::os::unix::fs::MetadataExt;
            let (Ok(folder), Some(parent)) = (std::fs::metadata(&self.library), self.library.parent()) else { return false };
            std::fs::metadata(parent).is_ok_and(|p| p.dev() != folder.dev())
        };
        self.library_source = if self.library.join(flock_format::library::LIBRARY_PATH).is_file() || mounted() {
            LibrarySource::Folder
        } else {
            LibrarySource::Dropbox
        };
    }

    /// Whether the library is read and written through Dropbox's API (`Auto` counts as Dropbox until resolved).
    pub fn uses_dropbox(&self) -> bool {
        self.library_source != LibrarySource::Folder
    }

    /// Fails unless the folders exist and none is inside another (a library inside the photos, say, would put the
    /// helper's writes among them). With the library in Dropbox, there's no library folder to check.
    pub fn check(&self) -> Result<(), String> {
        let dropbox = self.uses_dropbox();
        let resolve = |path: &Path, what: &str| -> Result<PathBuf, String> {
            let full = path.canonicalize().map_err(|e| format!("{what} {}: {e}", path.display()))?;
            if !full.is_dir() {
                return Err(format!("{what} {} is not a folder", path.display()));
            }
            Ok(full)
        };
        let photos = resolve(&self.photos, "photos")?;
        let data = resolve(&self.data, "data")?;
        let library = if dropbox { None } else { Some(resolve(&self.library, "library")?) };
        let library_photos = self.library_photos.as_deref().map(|p| resolve(p, "library photos")).transpose()?;
        let mut pairs = vec![(&photos, &data, "the photos and the data folder")];
        if let Some(library) = &library {
            pairs.push((&photos, library, "the photos and the library"));
        }
        // The library's photos hold its `.photoflock`, by design: only the Archive and the data folder must stay apart.
        if let Some(library_photos) = &library_photos {
            pairs.push((&photos, library_photos, "the photos and the library's photos"));
            pairs.push((library_photos, &data, "the library's photos and the data folder"));
        }
        for (a, b, what) in pairs {
            if a.starts_with(b) || b.starts_with(a) {
                return Err(format!("{what} overlap ({} and {}): refusing to run", a.display(), b.display()));
            }
        }
        if flock_format::dates::Zone::named(&self.default_time_zone).is_none() {
            return Err(format!("TZ {}: not a time zone name such as Europe/Berlin", self.default_time_zone));
        }
        if library.as_ref().is_some_and(|l| l.file_name().is_none_or(|n| n != ".photoflock")) {
            let library = library.as_ref().expect("checked");
            return Err(format!("library {} is not a .photoflock folder", library.display()));
        }
        Ok(())
    }
}

/// This machine's IPv4 addresses that a device on the LAN could reach, with `port`: not loopback, link-local, or
/// Docker's own interfaces.
pub fn local_addresses(port: u16) -> Vec<String> {
    let mut found = Vec::new();
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut item = list;
        while !item.is_null() {
            let entry = &*item;
            item = entry.ifa_next;
            if entry.ifa_addr.is_null() || (*entry.ifa_addr).sa_family as i32 != libc::AF_INET {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(entry.ifa_name).to_string_lossy();
            if ["docker", "veth", "br-", "lo"].iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let address = &*(entry.ifa_addr as *const libc::sockaddr_in);
            let ip = std::net::Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
            if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                found.push(format!("{ip}:{port}"));
            }
        }
        libc::freeifaddrs(list);
    }
    found.sort();
    found.dedup();
    found
}
