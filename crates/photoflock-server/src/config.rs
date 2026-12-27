//! Where the helper reads and writes, and who it is. Every path is checked before anything is written: the photos
//! and the library folder must not contain each other, so no write can land among the photos.

use crate::inboxes::InboxSetting;
use crate::platform::{Mount, Mounted};
use flock_format::json::{Json, ObjectBuilder};
use flock_format::library::HelperKind;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Config {
    /// The Archive's folder, mounted read-only: only ever opened for reading. Nil: no Archive (`PHOTOFLOCK_PHOTOS=off`),
    /// and the helper serves only the library's own photos.
    pub photos: Option<PathBuf>,
    /// The library's `.photoflock` folder.
    pub library: PathBuf,
    /// The library's own photos, read-only: a mirror of its cloud folder (Cloud Sync's copy of Dropbox), or the
    /// library's folder on the NAS or the Mac. Nil: the library's photos aren't indexed. Settled by
    /// [`Config::resolve_source`]. Served by the API only when the library is a folder on disk ([`Config::served`]).
    pub library_photos: Option<PathBuf>,
    /// What was asked for `library_photos`, before it's settled.
    pub library_photos_setting: LibraryPhotos,
    /// Other folders of the library's cloud account the phone shows beside the library (Dropbox's `/Camera Uploads`),
    /// indexed into base layers of their own, read entirely through the cloud. Empty: none.
    pub other_folders: Vec<String>,
    /// The Inboxes served (`inboxes.rs`): the Macs' own where the helper reaches them, and a folder on its disks.
    pub inbox: InboxSetting,
    /// Whether the Inbox is watched for changes in Dropbox, so a pass over it starts soon after photos arrive rather
    /// than at the next interval (`inbox.rs`). Only with the library in Dropbox and the helper running passes.
    pub watch_inbox: bool,
    /// How many bytes a pass may download from the cloud to read photos no folder on the NAS holds; 0 downloads none.
    pub dropbox_read_bytes: u64,
    /// The `ffmpeg` that makes videos' thumbnails off a Mac (`crate::ffmpeg`), if there is one.
    pub ffmpeg: Option<PathBuf>,
    /// The helper's own state: its identity and catalog. Never shared.
    pub data: PathBuf,
    /// The name Macs show for the helper.
    pub name: String,
    /// What it runs on, as its device file says (`PHOTOFLOCK_DEVICE_KIND`): this system's kind unless told otherwise.
    pub device_kind: HelperKind,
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
    /// Settled as neither: a folder is mounted without a library in it, and a Dropbox connection is there from before.
    /// Nothing is read from or written to either until `PHOTOFLOCK_LIBRARY` says ([`UNDECIDED`]).
    Undecided,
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
/// What the page and the log say while the helper can't tell where the library is.
pub const UNDECIDED: &str = "can't tell whether the library is in the folder mounted for it, where there's no library yet, or in Dropbox, which this helper was connected to: nothing is written to either. Set PHOTOFLOCK_LIBRARY to \"folder\" or \"dropbox\", then start the helper again (in Docker, recreate the container)";
/// What each pass says meanwhile.
pub const UNDECIDED_NOTE: &str = "nothing written: see \"Where is the library?\" on the status page";
/// The file in `/data` that keeps where the library is, with what was mounted for it then ([`Config::keep_source`]).
const SOURCE_FILE: &str = "library-source.json";

/// What [`SOURCE_FILE`] keeps.
struct KeptSource {
    source: LibrarySource,
    /// Nil when nothing was mounted from the disk around it: it says nothing of a mount that is.
    mounted: Option<Mounted>,
}
/// Gigabytes a pass may download to read photos unless another amount is given.
pub const DROPBOX_READ_GB: u64 = 10;

pub const USAGE: &str = "photoflock-server [--photos DIR | --no-photos] [--library DIR] [--library-photos DIR | --no-library-photos] [--data DIR] [--name NAME] [--interval SECONDS | --once]
                [--other-folders PATH,... | --no-other-folders] [--inbox DIR | --no-inbox] [--dropbox-read-gb GB]
                [--status ADDRESS:PORT | --no-status] [--api ADDRESS:PORT | --no-api] [--dropbox]
photoflock-server --config FILE   (settings as KEY=value lines, read after the environment; also PHOTOFLOCK_CONFIG)
photoflock-server --health    (exits 0 when the status page answers on this machine)
  Defaults: --photos /photos --library /library/.photoflock --data /data --name \"NAS\" --interval 3600
            --status 0.0.0.0:8787 --api 0.0.0.0:8788.
  On Windows: the photo folder is named or none, the library is Dropbox's unless one is named,
            --data %ProgramData%\\PhotoFlock\\Server, and settings are also read from settings.conf there.
photoflock-server service install | uninstall | start | stop    (Windows: the PhotoFlock Server service; as administrator)
  Environment: PHOTOFLOCK_PHOTOS, PHOTOFLOCK_LIBRARY_FOLDER, PHOTOFLOCK_DATA (as --photos, --library and --data; ~/ is the
                 home folder; PHOTOFLOCK_PHOTOS=off: no Archive, the library's photos only), PHOTOFLOCK_DEVICE_KIND (nas, mac or windows: what its device file says it runs on; this machine's by default),
               PHOTOFLOCK_NAME, PHOTOFLOCK_INTERVAL, PHOTOFLOCK_STATUS (an address, or \"off\"),
               PHOTOFLOCK_STATUS_HOSTS (names the page answers to besides addresses and .local names), TZ (dates' zone when the library names none),
               PHOTOFLOCK_API (the HTTPS API's address, default 0.0.0.0:8788, or \"off\"),
               PHOTOFLOCK_ADDRESSES (host:port list devices reach the API at; needed on a Docker bridge network),
               PHOTOFLOCK_AUTO_CONNECT (on/off, default on: devices that read the library may connect),
               PHOTOFLOCK_KEY_ROTATION (seconds, default 86400), PHOTOFLOCK_KEY_GRACE (seconds, default 3600),
               PHOTOFLOCK_BONJOUR (on/off, default on), PHOTOFLOCK_THUMBNAILS (on/off, default on),
               PHOTOFLOCK_PREVIEWS (reuse, the default on a NAS: serve the NAS's own larger thumbnails; generate, the
                 default on a Mac: make and keep previews; off), PHOTOFLOCK_PREVIEW_SIZE (generate's long edge, default 2048),
               PHOTOFLOCK_PREVIEW_LIMIT_GB (generate's most kept, whole gigabytes; unset: no limit),
               PHOTOFLOCK_LIBRARY (\"dropbox\": the library through Dropbox's API, connected on the status page;
                 \"folder\": the folder mounted at --library; unset: that folder when it holds a library or is mounted, else Dropbox,
                 and neither when it can't tell: the status page says so),
               PHOTOFLOCK_DROPBOX_LIBRARY (the library's folder in Dropbox to start with, e.g. /Photos),
               PHOTOFLOCK_LIBRARY_PHOTOS (the library's own photos, read-only: a mirror of its cloud folder, or the library's
                 own folder, which the API serves with its .photoflock when the library is a folder; \"off\", or unset:
                 the folder holding --library when it holds more than hidden names),
               PHOTOFLOCK_OTHER_FOLDERS (Dropbox folders indexed beside the library, comma separated, default /Camera Uploads; \"off\"),
               PHOTOFLOCK_INBOX (a folder on this machine that new photos arrive in, served as an Inbox; unset: the Macs' own
                 Inboxes in the library's Dropbox account, those other folders or allowed on the status page; \"off\": none),
               PHOTOFLOCK_DROPBOX_READ_GB (gigabytes a pass may download to read photos no local folder holds, default 10; 0 for none),
               PHOTOFLOCK_WATCH_INBOX (on/off, default on: with the library in Dropbox, a change in the Inbox starts a pass over it),
               PHOTOFLOCK_DROPBOX_APP_KEY (the Dropbox app the helper signs in as; it has its own by default),
               PHOTOFLOCK_REMOTE (on/off, default off: the API over iroh, for devices away from home),
               PHOTOFLOCK_REMOTE_RELAYS (relay URLs, comma separated, default https://relay.photoflock.app),
               PHOTOFLOCK_REMOTE_PORT (the UDP port, default 8789; 0 for any),
               PHOTOFLOCK_REMOTE_PORTMAP (on/off, default off: ask the router to forward that port; host networking only).";

/// A settings file (`--config FILE` or `PHOTOFLOCK_CONFIG`): `KEY=value` lines with the environment's names
/// (`PHOTOFLOCK_…` or `TZ`), a value in one pair of matching quotes taken without them, `#` comments and blank lines
/// skipped. The Mac app writes one for its login agent, whose environment is fixed in the app's bundle. A variable set
/// in the environment wins over the file's.
pub fn read_settings_file(path: &Path) -> Result<HashMap<String, String>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("settings file {}: {e}", path.display()))?;
    let mut settings = HashMap::new();
    // Windows editors may start the file with a byte-order mark, and end lines with CR LF (`lines` takes both).
    for (number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = || format!("settings file {} line {}", path.display(), number + 1);
        let (key, value) = line.split_once('=').ok_or_else(|| format!("{}: not KEY=value", at()))?;
        let key = key.trim();
        if !(key.starts_with("PHOTOFLOCK_") || key == "TZ") {
            return Err(format!("{}: {key} is not a setting (PHOTOFLOCK_… or TZ)", at()));
        }
        let value = value.trim();
        let unquoted = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q)).unwrap_or(value);
        settings.insert(key.to_string(), unquoted.to_string());
    }
    Ok(settings)
}

/// The folder for the server's own state unless `--data` or `PHOTOFLOCK_DATA` names another: `/data` (the container's
/// volume), or on Windows `%ProgramData%\PhotoFlock\Server`, where a service keeps machine-wide state.
pub fn default_data() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from).join("PhotoFlock").join("Server")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/data")
    }
}

/// The settings file read when neither `--config` nor `PHOTOFLOCK_CONFIG` names one, if it's there: on Windows
/// `settings.conf` in the default data folder, so the service (which has no environment of its own to set) and the
/// console read the same settings. None elsewhere.
pub fn default_settings_file() -> Option<PathBuf> {
    cfg!(windows).then(|| default_data().join("settings.conf"))
}

/// `path` with a leading `~/` made the home folder (`HOME`, or on Windows `USERPROFILE` without it): launchd passes
/// a login agent's arguments as written, and a settings file has no shell to expand it.
pub fn expand_home(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| if cfg!(windows) { std::env::var_os("USERPROFILE") } else { None });
    match (path.strip_prefix("~/").or_else(|| if cfg!(windows) { path.strip_prefix("~\\") } else { None }), home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// The flags that take a value: the next argument is that value, never a flag.
const VALUE_FLAGS: &[&str] = &[
    "--config",
    "--photos",
    "--library",
    "--library-photos",
    "--other-folders",
    "--inbox",
    "--dropbox-read-gb",
    "--data",
    "--name",
    "--interval",
    "--now",
    "--device-id",
    "--status",
    "--api",
];

impl Config {
    pub fn from_args(args: impl Iterator<Item = String>) -> Result<Config, String> {
        Config::from_args_and(args, &|key| std::env::var(key).ok())
    }

    /// As `from_args`, reading the environment through `environment` (tests give their own).
    pub fn from_args_and(args: impl Iterator<Item = String>, environment: &dyn Fn(&str) -> Option<String>) -> Result<Config, String> {
        let args: Vec<String> = args.collect();
        // The settings file first, so every setting below reads the environment, then the file. Found as a flag, not
        // as another flag's value.
        let mut file = None;
        let mut index = 0;
        while index < args.len() {
            if args[index] == "--config" {
                file = Some(args.get(index + 1).ok_or("--config needs a value")?.clone());
            }
            index += if VALUE_FLAGS.contains(&args[index].as_str()) { 2 } else { 1 };
        }
        let file = file.or_else(|| environment("PHOTOFLOCK_CONFIG").filter(|v| !v.is_empty()));
        let file = match file {
            Some(f) => read_settings_file(&expand_home(&f))?,
            // Not in this crate's own tests, which mustn't read a server installed on the machine running them.
            None => match default_settings_file().filter(|f| !cfg!(test) && f.is_file()) {
                Some(f) => read_settings_file(&f)?,
                None => HashMap::new(),
            },
        };
        let env = |key: &str| environment(key).filter(|v| !v.is_empty()).or_else(|| file.get(key).filter(|v| !v.is_empty()).cloned());
        let device_kind = match env("PHOTOFLOCK_DEVICE_KIND") {
            None => crate::platform::default_kind(),
            Some(kind) => HelperKind::parse(&kind.to_ascii_lowercase()).ok_or(format!("PHOTOFLOCK_DEVICE_KIND {kind}: nas, mac or windows"))?,
        };
        let library_folder = env("PHOTOFLOCK_LIBRARY_FOLDER").map(|f| expand_home(&f));
        let mut inbox = env("PHOTOFLOCK_INBOX");
        let mut config = Config {
            // On Windows nothing is mounted for the server: no photo folder unless one is named.
            photos: match env("PHOTOFLOCK_PHOTOS").as_deref() {
                Some("off") => None,
                Some(folder) => Some(expand_home(folder)),
                None if cfg!(windows) => None,
                None => Some("/photos".into()),
            },
            library: library_folder.clone().unwrap_or("/library/.photoflock".into()),
            device_kind,
            library_photos: None,
            library_photos_setting: match env("PHOTOFLOCK_LIBRARY_PHOTOS").as_deref() {
                None | Some("" | "auto") => LibraryPhotos::Auto,
                Some("off") => LibraryPhotos::Off,
                Some(path) => LibraryPhotos::At(expand_home(path)),
            },
            other_folders: match env("PHOTOFLOCK_OTHER_FOLDERS").as_deref() {
                Some("off") => vec![],
                Some(list) => folders(list),
                None => OTHER_FOLDERS.iter().map(|f| f.to_string()).collect(),
            },
            inbox: InboxSetting::Auto,
            watch_inbox: switch("PHOTOFLOCK_WATCH_INBOX", env("PHOTOFLOCK_WATCH_INBOX"), true)?,
            dropbox_read_bytes: gigabytes("PHOTOFLOCK_DROPBOX_READ_GB", env("PHOTOFLOCK_DROPBOX_READ_GB").as_deref())?,
            ffmpeg: crate::ffmpeg::configured(env("PHOTOFLOCK_FFMPEG").as_deref()),
            data: env("PHOTOFLOCK_DATA").map_or_else(default_data, |f| expand_home(&f)),
            name: env("PHOTOFLOCK_NAME").unwrap_or_else(|| match device_kind {
                HelperKind::Nas => "NAS".into(),
                HelperKind::Mac => "Mac".into(),
                HelperKind::Windows => "PC".into(),
            }),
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
            // Where the system makes pictures there are no NAS thumbnails to reuse: previews are made unless told otherwise.
            previews: crate::previews::Mode::parse(
                env("PHOTOFLOCK_PREVIEWS").or(crate::platform::GENERATES_PREVIEWS.then(|| "generate".into())).as_deref(),
                env("PHOTOFLOCK_PREVIEW_SIZE").as_deref(),
                env("PHOTOFLOCK_PREVIEW_LIMIT_GB").as_deref(),
            )?,
            library_source: match env("PHOTOFLOCK_LIBRARY").map(|v| v.to_ascii_lowercase()).as_deref() {
                // A library folder named is the folder's, as `--library` makes it.
                None | Some("auto") if library_folder.is_some() => LibrarySource::Folder,
                // Nor a library folder, unless named (`C:\library`, which any user may make, is never looked at).
                None | Some("auto") if cfg!(windows) => LibrarySource::Dropbox,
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
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--config" => drop(value()?),
                "--photos" => config.photos = Some(expand_home(&value()?)),
                "--no-photos" => config.photos = None,
                "--library" => {
                    config.library = expand_home(&value()?);
                    config.library_source = LibrarySource::Folder;
                }
                "--dropbox" => config.library_source = LibrarySource::Dropbox,
                "--library-photos" => config.library_photos_setting = LibraryPhotos::At(expand_home(&value()?)),
                "--no-library-photos" => config.library_photos_setting = LibraryPhotos::Off,
                "--other-folders" => config.other_folders = folders(&value()?),
                "--no-other-folders" => config.other_folders = vec![],
                "--inbox" => inbox = Some(value()?),
                "--no-inbox" => inbox = Some("off".into()),
                "--dropbox-read-gb" => config.dropbox_read_bytes = gigabytes("--dropbox-read-gb", Some(&value()?))?,
                "--data" => config.data = expand_home(&value()?),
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
        config.inbox = match inbox.as_deref() {
            // Told to index no other folder, before there was an Inbox to serve: that still holds.
            None if config.other_folders.is_empty() => InboxSetting::Off,
            None | Some("auto") => InboxSetting::Auto,
            Some("off") => InboxSetting::Off,
            Some(path) => InboxSetting::At(expand_home(path)),
        };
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

    /// Settles where the library is, and its photos, once.
    pub fn resolve_source(&mut self) {
        self.library_photos = match &self.library_photos_setting {
            LibraryPhotos::Off => None,
            LibraryPhotos::At(path) => Some(path.clone()),
            LibraryPhotos::Auto => {
                self.library.parent().filter(|parent| std::fs::read_dir(parent).is_ok_and(crate::scan::holds_more_than_hidden)).map(Path::to_path_buf)
            }
        };
        if self.library_source == LibrarySource::Auto {
            self.library_source = self.found_source(&crate::platform::mount_at(&self.library));
        }
    }

    /// `Auto` settled: the folder when it holds a library or something is mounted there (a library mounted but not there
    /// yet is then the folder's error to report, never a quiet switch to Dropbox), else Dropbox. The image has an empty
    /// `/library/.photoflock` of its own, which is no mount.
    ///
    /// Helpers up to 0.17 didn't see a mount from the same disk as the folder around it, and took Dropbox. One that works
    /// with Dropbox so goes on, as does whatever was kept for the same mount; where a connection was only left behind by
    /// another library, neither is guessed at.
    fn found_source(&self, mount: &Mount) -> LibrarySource {
        if self.library.join(flock_format::library::LIBRARY_PATH).is_file() {
            return LibrarySource::Folder;
        }
        let mounted = match mount {
            Mount::None => return LibrarySource::Dropbox,
            Mount::OtherDisk => return LibrarySource::Folder,
            Mount::SameDisk(mounted) => mounted,
        };
        let connected = self.data.join(crate::dropbox::CONNECTION_FILE).exists();
        let named = self.dropbox_library.is_some();
        let kept = self.kept_source();
        let before = kept.as_ref().and_then(|k| Some((k.source, k.mounted.as_ref()?)));
        match before {
            Some((LibrarySource::Folder, at)) if at == mounted => LibrarySource::Folder,
            Some((LibrarySource::Dropbox, at)) if at == mounted && (connected || named) => LibrarySource::Dropbox,
            _ if named => LibrarySource::Dropbox,
            _ if !connected => LibrarySource::Folder,
            // The same folder on a disk named anew, with the same photos beside it.
            Some((LibrarySource::Dropbox, at)) if at.folder == mounted.folder && self.paired_with_dropbox() => LibrarySource::Dropbox,
            // From a helper that kept nothing (0.17 or before).
            None if kept.is_none() && self.paired_with_dropbox() => LibrarySource::Dropbox,
            _ => LibrarySource::Undecided,
        }
    }

    /// Keeps where the library is, once settled, with what's mounted for it, before anything is read or written: the same
    /// mount means the same at every later start. Undecided changes nothing kept.
    pub(crate) fn keep_source(&self) -> Result<(), String> {
        self.keep_source_with(crate::platform::mount_at(&self.library))
    }

    fn keep_source_with(&self, mount: Mount) -> Result<(), String> {
        let source = match self.library_source {
            LibrarySource::Folder => "folder",
            LibrarySource::Dropbox => "dropbox",
            LibrarySource::Auto | LibrarySource::Undecided => return Ok(()),
        };
        let kept = self.kept_source();
        let mounted = match mount {
            Mount::SameDisk(mounted) => Some(mounted),
            Mount::None | Mount::OtherDisk => None,
        };
        let known = match (&kept, &mounted) {
            (Some(kept), Some(_)) => kept.source == self.library_source && kept.mounted == mounted,
            // Kept only to say that this helper keeps it; what was kept for a mount that's away for now stays.
            (Some(_), None) => true,
            (None, _) => false,
        };
        if known {
            return Ok(());
        }
        let path = self.data.join(SOURCE_FILE);
        let json = ObjectBuilder::new()
            .set("source", source)
            .maybe("folder", mounted.as_ref().map(|m| m.folder.as_str()))
            .maybe("disk", mounted.as_ref().map(|m| m.disk.as_str()))
            .build();
        crate::write_private(&path, json.to_pretty().as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Where the library was last, and what was mounted for it; nil when no helper has kept it. A file that can't be read
    /// says only that one did.
    fn kept_source(&self) -> Option<KeptSource> {
        let data = match std::fs::read(self.data.join(SOURCE_FILE)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            data => data.unwrap_or_default(),
        };
        let json = Json::parse(&data).ok();
        let text = |key: &str| json.as_ref()?.get(key)?.as_str().map(String::from);
        let source = match text("source").as_deref() {
            Some("folder") => LibrarySource::Folder,
            Some("dropbox") => LibrarySource::Dropbox,
            _ => LibrarySource::Undecided,
        };
        Some(KeptSource { source, mounted: text("folder").zip(text("disk")).map(|(folder, disk)| Mounted { folder, disk }) })
    }

    /// Whether the photos here are ones the last pass paired with a library in Dropbox, which only such a library's does.
    fn paired_with_dropbox(&self) -> bool {
        let Some(photos) = &self.library_photos else { return false };
        let catalog = self.data.join(crate::catalog_file(flock_protocol::Folder::Library));
        let here = |path: &str, size: i64, modified_ns: i64, inode: i64| {
            std::fs::metadata(photos.join(path)).is_ok_and(|now| {
                now.len() as i64 == size && (crate::photos::file_number(&now) == inode || crate::photos::modified_ns(&now) == modified_ns)
            })
        };
        crate::catalog::Catalog::open_reader(&catalog).is_ok_and(|catalog| catalog.any_paired(here).unwrap_or(false))
    }

    /// The Inbox on this machine's disks, when one is named.
    pub fn inbox_folder(&self) -> Option<&Path> {
        match &self.inbox {
            InboxSetting::At(path) => Some(path),
            _ => None,
        }
    }

    /// Whether the Inbox named can be read now: there, on this machine's disks, and apart from every folder the helper
    /// writes to or serves as another. Asked by each pass, since an Inbox that isn't there now (a disk not mounted yet)
    /// doesn't keep the helper from serving the rest.
    pub fn check_inbox(&self) -> Result<(), String> {
        let Some(folder) = self.inbox_folder() else { return Ok(()) };
        let inbox = folder.canonicalize().map_err(|e| format!("{}: {e}", folder.display()))?;
        if !inbox.is_dir() {
            return Err(format!("{} is not a folder", folder.display()));
        }
        if !crate::platform::on_local_disk(&inbox).map_err(|e| format!("can't tell whether {} is on this machine's disks: {e}", folder.display()))? {
            return Err(format!("{} is on a network share: a server serves only folders on its own disks", folder.display()));
        }
        let library = (!self.uses_dropbox()).then_some(self.library.as_path());
        let others = [
            (self.photos.as_deref(), "the photos"),
            (self.library_photos.as_deref(), "the library's photos"),
            (library, "the library"),
            (Some(self.data.as_path()), "the data folder"),
        ];
        for (other, what) in others {
            let Some(other) = other.and_then(|path| path.canonicalize().ok()) else { continue };
            if other.starts_with(&inbox) || inbox.starts_with(&other) {
                return Err(format!("the Inbox and {what} overlap ({} and {})", inbox.display(), other.display()));
            }
        }
        Ok(())
    }

    /// The folders the API serves and passes make thumbnails and previews for: the Archive, and the library's own
    /// photos, from the folder on disk or, for a library in Dropbox, its mirror here. A device that can't reach the
    /// library's storage reads it all through the helper.
    pub fn served(&self) -> crate::photos::Roots {
        crate::photos::Roots::new([
            (flock_protocol::Folder::Archive, self.photos.clone()),
            (flock_protocol::Folder::Library, self.library_photos.clone()),
            (flock_protocol::Folder::Inbox, self.inbox_folder().map(Path::to_path_buf)),
        ])
    }

    /// The library's `.photoflock` the API serves beside its photos: the library's own, or the mirror's copy of it for
    /// a library in Dropbox (the helper writes through Dropbox's API, so the mirror catches up with its writes too).
    pub fn served_library_data(&self) -> Option<PathBuf> {
        let photos = self.library_photos.as_ref()?;
        Some(if self.uses_dropbox() { photos.join(flock_format::library::SHARED_FOLDER) } else { self.library.clone() })
    }

    /// Whether the library counts as Dropbox's rather than the folder's (`Auto` until resolved, and `Undecided`, which
    /// reads and writes neither but serves only what's certain to be the library's, as a mirror of Dropbox's is).
    pub fn uses_dropbox(&self) -> bool {
        self.library_source != LibrarySource::Folder
    }

    /// What a pass says while there's no library to write to.
    pub fn no_library(&self) -> &'static str {
        match self.library_source {
            LibrarySource::Undecided => UNDECIDED_NOTE,
            _ => crate::NOT_CONNECTED,
        }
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
        if self.photos.is_none() && self.library_photos.is_none() {
            let file = default_settings_file().map_or_else(|| "the settings".into(), |f| f.display().to_string());
            return Err(format!("no photo folder: set PHOTOFLOCK_PHOTOS or PHOTOFLOCK_LIBRARY_PHOTOS in {file}"));
        }
        let photos = self.photos.as_deref().map(|p| resolve(p, "photos")).transpose()?;
        let data = resolve(&self.data, "data")?;
        let library = if dropbox { None } else { Some(resolve(&self.library, "library")?) };
        let library_photos = self.library_photos.as_deref().map(|p| resolve(p, "library photos")).transpose()?;
        let mut pairs = vec![];
        if let Some(photos) = &photos {
            pairs.push((photos, &data, "the photos and the data folder"));
            if let Some(library) = &library {
                pairs.push((photos, library, "the photos and the library"));
            }
            if let Some(library_photos) = &library_photos {
                pairs.push((photos, library_photos, "the photos and the library's photos"));
            }
        }
        // The library's photos hold its `.photoflock`, by design: only the Archive and the data folder must stay apart.
        if let Some(library_photos) = &library_photos {
            pairs.push((library_photos, &data, "the library's photos and the data folder"));
        }
        // A server serves only its own disks: a folder on a network share is its NAS's to serve.
        for (folder, what) in [(photos.as_ref(), "photos"), (library_photos.as_ref(), "library photos")] {
            let Some(folder) = folder else { continue };
            if !crate::platform::on_local_disk(folder).map_err(|e| format!("{what}: can't tell whether it's on this machine's disks: {e}"))? {
                return Err(format!(
                    "{what} {} is on a network share: a server serves only folders on its own disks (the NAS's server serves this one)",
                    folder.display()
                ));
            }
        }
        for (a, b, what) in pairs {
            if a.starts_with(b) || b.starts_with(a) {
                return Err(format!("{what} overlap ({} and {}): refusing to run", a.display(), b.display()));
            }
        }
        if flock_format::dates::Zone::named(&self.default_time_zone).is_none() {
            return Err(format!("TZ {}: not a time zone name such as America/New_York", self.default_time_zone));
        }
        if library.as_ref().is_some_and(|l| l.file_name().is_none_or(|n| n != flock_format::library::SHARED_FOLDER)) {
            let library = library.as_ref().expect("checked");
            return Err(format!("library {} is not a .photoflock folder", library.display()));
        }
        Ok(())
    }
}

/// This machine's IPv4 addresses that a device on the LAN could reach, with `port`: not loopback, link-local, or
/// Docker's own interfaces (on Windows, Hyper-V's and WSL's `vEthernet` adapters).
#[cfg(windows)]
pub fn local_addresses(port: u16) -> Vec<String> {
    let mut found: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback() && !i.name.starts_with("vEthernet"))
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(ip) if !ip.is_link_local() && !ip.is_unspecified() => Some(format!("{ip}:{port}")),
            _ => None,
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// This machine's IPv4 addresses that a device on the LAN could reach, with `port`: not loopback, link-local, or
/// Docker's own interfaces.
#[cfg(unix)]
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

#[cfg(test)]
mod tests {
    use super::*;

    fn with_file(name: &str, text: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("photoflock-config-{name}-{}", std::process::id()));
        std::fs::write(&path, text).unwrap();
        path
    }

    fn parse(args: &[&str], environment: &[(&str, &str)]) -> Result<Config, String> {
        let environment: HashMap<String, String> = environment.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_args_and(args.iter().map(|a| a.to_string()), &|key| environment.get(key).cloned())
    }

    #[test]
    fn a_settings_file_sets_what_the_environment_doesnt() {
        let file = with_file(
            "mac",
            "# written by the Mac app\nPHOTOFLOCK_DEVICE_KIND=mac\nPHOTOFLOCK_PHOTOS=~/Pictures/Archive\n\nPHOTOFLOCK_LIBRARY_FOLDER=/Users/x/Dropbox/Photos/.photoflock\nPHOTOFLOCK_DATA=/tmp/data\nPHOTOFLOCK_NAME=\"Mac mini\"\nPHOTOFLOCK_STATUS=127.0.0.1:8787\nPHOTOFLOCK_PREVIEWS=generate\n",
        );
        let config = parse(&["--config", file.to_str().unwrap(), "--once"], &[("PHOTOFLOCK_STATUS", "off")]).unwrap();
        assert_eq!(config.device_kind, HelperKind::Mac);
        assert_eq!(config.photos, Some(expand_home("~/").join("Pictures/Archive")));
        assert_eq!(config.library, PathBuf::from("/Users/x/Dropbox/Photos/.photoflock"));
        assert_eq!(config.library_source, LibrarySource::Folder, "a library folder named is the folder's");
        assert_eq!(config.data, PathBuf::from("/tmp/data"));
        assert_eq!(config.name, "Mac mini", "quotes taken off");
        assert_eq!(config.status, None, "the environment wins over the file");
        assert_eq!(config.previews.as_str(), "generate");
        assert_eq!(config.interval, None);
        // From the environment's PHOTOFLOCK_CONFIG too; a flag still wins over both.
        let config = parse(&["--name", "Studio"], &[("PHOTOFLOCK_CONFIG", file.to_str().unwrap())]).unwrap();
        assert_eq!((config.name.as_str(), config.device_kind), ("Studio", HelperKind::Mac));
        std::fs::remove_file(file).unwrap();
    }

    /// A server's folders: `/library` with a photo in it, its `.photoflock`, and `/data`.
    struct Folders(PathBuf);

    impl Folders {
        fn new(name: &str) -> Folders {
            let root = std::env::temp_dir().join(format!("photoflock-source-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for folder in ["library/.photoflock", "data"] {
                std::fs::create_dir_all(root.join(folder)).unwrap();
            }
            std::fs::write(root.join("library/a.jpg"), b"photo").unwrap();
            Folders(root)
        }

        fn connected(self) -> Folders {
            std::fs::write(self.0.join("data").join(crate::dropbox::CONNECTION_FILE), b"{}").unwrap();
            self
        }

        fn with_library(self) -> Folders {
            std::fs::write(self.0.join("library/.photoflock").join(flock_format::library::LIBRARY_PATH), b"{}").unwrap();
            self
        }

        /// Read by 0.17 with its library in Dropbox: the photo is paired with Dropbox's, and nothing else is kept.
        fn paired(self) -> Folders {
            let catalog = crate::catalog::Catalog::open(&self.0.join("data/library.sqlite")).unwrap();
            let meta = std::fs::metadata(self.0.join("library/a.jpg")).unwrap();
            let known = crate::catalog::Known {
                path: "a.jpg".into(),
                size: meta.len() as i64,
                modified_ns: 1,
                inode: crate::photos::file_number(&meta),
                sidecar: String::new(),
                hashes: flock_format::hashes::ContentHashes { sha256: [1; 32], dropbox: [2; 32] },
                facts: Default::default(),
            };
            catalog.record(&known, 1).unwrap();
            catalog.set_cloud_stamps(&[("a.jpg".into(), [1; 32], 1)], 1).unwrap();
            self
        }

        /// Another photo in place of the one read.
        fn with_other_photos(self) -> Folders {
            std::fs::write(self.0.join("library/a.jpg"), b"another photo").unwrap();
            self
        }

        fn config(&self) -> Config {
            let mut config = parse(&["--data", self.0.join("data").to_str().unwrap()], &[]).unwrap();
            // As in a container, where the folder is found, not named (on Windows it's named, or it's Dropbox).
            config.library = self.0.join("library/.photoflock");
            config.library_source = LibrarySource::Auto;
            config.photos = None;
            config.resolve_source();
            config
        }

        fn found(&self, mount: Mount) -> LibrarySource {
            self.config().found_source(&mount)
        }

        /// A start with `library` mounted from the same disk, as the helper opens: settled (unless `set`), then kept.
        fn start(&self, library: &str, set: Option<LibrarySource>) -> LibrarySource {
            let mut config = self.config();
            config.library_source = set.unwrap_or_else(|| config.found_source(&same(library)));
            config.keep_source_with(same(library)).unwrap();
            config.library_source
        }

        /// A pass that can't reach Dropbox, with `source` settled.
        fn pass(&self, source: LibrarySource) -> crate::Report {
            let mut config = self.config();
            config.library_source = source;
            config.previews = crate::previews::Mode::Off;
            // The connection is put aside meanwhile: a pass that has none to write through is the same, and asks nobody.
            let (connection, aside) = (self.0.join("data").join(crate::dropbox::CONNECTION_FILE), self.0.join("aside.json"));
            if source == Dropbox {
                std::fs::rename(&connection, &aside).unwrap();
            }
            let report = crate::Helper::open(config).unwrap().pass().unwrap();
            if source == Dropbox {
                std::fs::rename(&aside, &connection).unwrap();
            }
            report
        }

        fn disconnect(&self) {
            std::fs::remove_file(self.0.join("data").join(crate::dropbox::CONNECTION_FILE)).unwrap();
        }
    }

    impl Drop for Folders {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn same(library: &str) -> Mount {
        on_disk(library, "/dev/a")
    }

    fn on_disk(library: &str, disk: &str) -> Mount {
        Mount::SameDisk(Mounted { folder: library.into(), disk: disk.into() })
    }

    fn mounts() -> [Mount; 3] {
        [Mount::None, Mount::OtherDisk, same("a")]
    }

    use LibrarySource::{Dropbox, Folder, Undecided};

    #[test]
    fn a_folder_that_holds_a_library_is_the_library() {
        let (new, connected) = (Folders::new("holds").with_library(), Folders::new("holds-connected").connected().paired().with_library());
        assert_eq!(mounts().map(|m| new.found(m)), [Folder; 3]);
        assert_eq!(mounts().map(|m| connected.found(m)), [Folder; 3]);
    }

    #[test]
    fn without_a_library_yet_a_mount_says_where_it_is() {
        let new = Folders::new("new");
        assert_eq!(mounts().map(|m| new.found(m)), [Dropbox, Folder, Folder]);
        // A connection left from before: Dropbox and the folder as ever, but neither on one disk.
        let connected = Folders::new("left").connected();
        assert_eq!(mounts().map(|m| connected.found(m)), [Dropbox, Folder, Undecided]);
        // A folder in Dropbox named in the settings says Dropbox.
        let mut config = connected.config();
        config.dropbox_library = Some("/Photos".into());
        assert_eq!(config.found_source(&same("a")), Dropbox);
    }

    #[test]
    fn a_dropbox_library_from_before_goes_on_through_an_outage() {
        let folders = Folders::new("mirror").connected().paired();
        assert_eq!(folders.start("a", None), Dropbox);
        // Dropbox can't be reached: nothing is paired any more.
        folders.pass(Dropbox);
        assert!(!folders.config().paired_with_dropbox());
        assert_eq!(folders.start("a", None), Dropbox);
        // Photos moved, or not read at all, say nothing against it.
        let folders = folders.with_other_photos();
        assert_eq!(folders.start("a", None), Dropbox);
    }

    #[test]
    fn another_folder_never_becomes_the_dropbox_library_connected_before() {
        for kept in [false, true] {
            let folders = Folders::new(if kept { "other-kept" } else { "other" }).connected().paired();
            if kept {
                assert_eq!(folders.start("a", None), Dropbox);
            }
            let folders = folders.with_other_photos();
            // However often it starts, and whatever its passes read.
            for _ in 0..3 {
                assert_eq!(folders.start("b", None), Undecided, "kept: {kept}");
                folders.pass(Undecided);
            }
            // The first folder again is what it was, where that was kept.
            assert_eq!(folders.found(same("a")), if kept { Dropbox } else { Undecided });
            // Told once that it's the folder, it stays so without the setting, before there's a library in it.
            folders.start("b", Some(Folder));
            folders.pass(Folder);
            assert_eq!(folders.start("b", None), Folder, "kept: {kept}");
        }
    }

    #[test]
    fn a_mirror_of_dropbox_says_nothing_of_a_folder_mounted_later() {
        // This helper ran with Dropbox and only the photos mounted, and paired them.
        let folders = Folders::new("later").connected().paired();
        let mut config = folders.config();
        config.library_source = Dropbox;
        config.keep_source_with(Mount::None).unwrap();
        assert_eq!(folders.start("a", None), Undecided);
        // Kept for a mount, it outlasts a start without that mount.
        folders.start("a", Some(Dropbox));
        config.keep_source_with(Mount::None).unwrap();
        assert_eq!(folders.start("a", None), Dropbox);
    }

    #[test]
    fn a_disk_named_anew_keeps_its_library() {
        let folders = Folders::new("renamed").connected().paired();
        assert_eq!(folders.start("a", None), Dropbox);
        assert_eq!(folders.found(on_disk("a", "/dev/b")), Dropbox);
        // The same path on a disk with other photos isn't it.
        assert_eq!(folders.with_other_photos().found(on_disk("a", "/dev/b")), Undecided);
    }

    #[test]
    fn a_kept_source_that_cant_be_read_is_not_guessed_past() {
        let folders = Folders::new("unreadable").connected().paired();
        std::fs::write(folders.0.join("data").join(SOURCE_FILE), b"{").unwrap();
        assert_eq!(folders.found(same("a")), Undecided);
    }

    #[test]
    fn a_folder_pass_leaves_nothing_paired() {
        let folders = Folders::new("stale").connected().paired();
        folders.pass(Folder);
        assert!(!folders.config().paired_with_dropbox());
    }

    #[test]
    fn a_disconnected_dropbox_library_gives_way_to_the_folder() {
        let folders = Folders::new("disconnected").connected().paired();
        assert_eq!(folders.start("a", None), Dropbox);
        folders.disconnect();
        assert_eq!(folders.start("a", None), Folder);
        // Not connected yet, but told to use Dropbox's folder by name.
        let mut config = folders.config();
        config.library_source = Dropbox;
        config.keep_source_with(same("a")).unwrap();
        config.dropbox_library = Some("/Photos".into());
        assert_eq!(config.found_source(&same("a")), Dropbox);
    }

    #[test]
    fn undecided_writes_to_neither_library() {
        let folders = Folders::new("undecided").connected();
        let report = folders.pass(Undecided);
        assert_eq!(report.library.and_then(|l| l.note).as_deref(), Some(UNDECIDED_NOTE));
        assert_eq!(std::fs::read_dir(folders.0.join("library/.photoflock")).unwrap().count(), 0);
        assert_eq!(std::fs::read(folders.0.join("data").join(crate::dropbox::CONNECTION_FILE)).unwrap(), b"{}", "the connection is kept");
        assert!(!folders.0.join("data").join(SOURCE_FILE).exists(), "nothing is kept of what isn't known");
    }

    #[test]
    fn the_platform_decides_the_defaults() {
        let config = parse(&[], &[]).unwrap();
        assert_eq!(config.device_kind, crate::platform::default_kind());
        let previews = if crate::platform::GENERATES_PREVIEWS { "generate" } else { "reuse" };
        assert_eq!(config.previews.as_str(), previews);
        let nas = parse(&[], &[("PHOTOFLOCK_DEVICE_KIND", "nas")]).unwrap();
        assert_eq!((nas.device_kind, nas.name.as_str()), (HelperKind::Nas, "NAS"));
        let mac = parse(&[], &[("PHOTOFLOCK_DEVICE_KIND", "MAC")]).unwrap();
        assert_eq!((mac.device_kind, mac.name.as_str()), (HelperKind::Mac, "Mac"));
        let windows = parse(&[], &[("PHOTOFLOCK_DEVICE_KIND", "windows")]).unwrap();
        assert_eq!((windows.device_kind, windows.name.as_str()), (HelperKind::Windows, "PC"));
    }

    #[test]
    fn bad_settings_are_refused() {
        assert!(parse(&[], &[("PHOTOFLOCK_DEVICE_KIND", "toaster")]).is_err());
        let broken = with_file("broken", "no equals sign\n");
        assert!(parse(&["--config", broken.to_str().unwrap()], &[]).is_err());
        let typo = with_file("typo", "PHOTFLOCK_NAME=x\n");
        assert!(parse(&["--config", typo.to_str().unwrap()], &[]).is_err());
        assert!(parse(&["--config"], &[]).is_err());
        assert!(parse(&["--config", "/nonexistent/settings"], &[]).is_err());
        let _ = (std::fs::remove_file(broken), std::fs::remove_file(typo));
    }

    #[test]
    fn a_config_flag_is_only_one_given_as_a_flag() {
        // `--config` as another flag's value is that value, not a settings file to read.
        let config = parse(&["--name", "--config"], &[]).unwrap();
        assert_eq!(config.name, "--config");
    }

    #[test]
    fn flags_take_the_home_folder_too() {
        let config = parse(&["--photos", "~/Archive", "--data", "~/data"], &[]).unwrap();
        // As `expand_home` finds it: `HOME`, or on Windows `USERPROFILE` where `HOME` isn't set.
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap();
        assert_eq!((config.photos, config.data), (Some(home.join("Archive")), home.join("data")));
    }

    #[test]
    fn reading_no_other_folder_serves_no_inbox_unless_one_is_named() {
        let inbox = |args: &[&str], environment: &[(&str, &str)]| parse(args, environment).unwrap().inbox;
        assert_eq!(inbox(&[], &[]), InboxSetting::Auto);
        assert_eq!(inbox(&["--no-other-folders"], &[]), InboxSetting::Off);
        assert_eq!(inbox(&[], &[("PHOTOFLOCK_OTHER_FOLDERS", "off")]), InboxSetting::Off);
        assert_eq!(inbox(&["--other-folders", "/Phone"], &[("PHOTOFLOCK_OTHER_FOLDERS", "off")]), InboxSetting::Auto);
        assert_eq!(inbox(&["--no-other-folders"], &[("PHOTOFLOCK_INBOX", "/inbox")]), InboxSetting::At("/inbox".into()));
        assert_eq!(inbox(&["--no-inbox"], &[("PHOTOFLOCK_INBOX", "/inbox")]), InboxSetting::Off);
        assert_eq!(inbox(&["--inbox", "/new"], &[]), InboxSetting::At("/new".into()));
    }

    #[test]
    fn every_flag_that_takes_a_value_is_listed_as_one() {
        // The pre-pass that finds `--config` skips each listed flag's value: a flag left off the list would let its
        // value be read as `--config`.
        // Each match arm runs from its `"--flag" =>` line to the next arm's, so an arm spread over several lines counts.
        let source = include_str!("config.rs");
        let mut arms: Vec<(&str, String)> = Vec::new();
        for line in source.lines() {
            let flag = line.trim().strip_prefix("\"--").and_then(|rest| rest.split_once('"')).filter(|(_, after)| after.contains("=>"));
            match flag {
                Some((name, _)) => arms.push((&line.trim()[1..name.len() + 3], line.to_string())),
                // Another arm (`other =>`) ends the last flag's.
                None if line.contains("=>") => arms.push(("", String::new())),
                None => {
                    if let Some((_, text)) = arms.last_mut() {
                        text.push_str(line);
                    }
                }
            }
        }
        let arms: Vec<&str> = arms.iter().filter(|(flag, text)| !flag.is_empty() && text.contains("value()")).map(|(flag, _)| *flag).collect();
        assert!(arms.contains(&"--library"), "{arms:?}");
        assert!(arms.len() >= 10, "{arms:?}");
        for flag in arms {
            assert!(VALUE_FLAGS.contains(&flag), "{flag} takes a value but isn't in VALUE_FLAGS");
        }
    }
}
