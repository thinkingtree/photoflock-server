//! The library through Dropbox's API: connecting the account from the status page, choosing the library's folder,
//! and keeping the connection in `/data/dropbox.json` (readable by the helper's user only).
//!
//! **Connecting.** The NAS has no browser, so the page asks the helper for Dropbox's sign-in address (`begin`), the
//! person opens it, allows the helper, and pastes back the code Dropbox shows them (`finish`). PKCE ties the code to
//! the verifier the helper made: a code seen by anyone else is no use without it. The helper keeps the refresh token
//! it gets; access tokens are made from it as they're needed and never stored.
//!
//! **The app.** The helper signs in as its own Dropbox app ("PhotoFlock NAS Helper", key below, overridable with
//! `PHOTOFLOCK_DROPBOX_APP_KEY`), not the iPhone's, which stays read-only. The library sits in the person's own folders
//! (`/Photos`), so the app has Full Dropbox access; what the helper may change is limited in code instead
//! (`library::writable`), beneath every writer.
//!
//! **Choosing the library.** The folder that holds the library's `.photoflock` (`/Photos`, say), checked by finding
//! its `library.json` before it's taken. `PHOTOFLOCK_DROPBOX_LIBRARY` gives one to start with.
//!
//! The refresh token is never logged, shown on the page, or put in an answer.

use crate::library::Library;
use flock_dropbox::client::{exchange_code, Client, Endpoints};
use flock_dropbox::{DropboxStore, Pkce};
use flock_format::json::{Json, ObjectBuilder};
use flock_format::library::LIBRARY_PATH;
use flock_store::{Clock, Store};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// The helper's own Dropbox app ("PhotoFlock NAS Helper"): its key is public, and PKCE needs no secret.
pub const DEFAULT_APP_KEY: &str = "avg4ktc1ly4ymm6";
/// The file in `/data` that keeps the connection, there only while there's one.
pub const CONNECTION_FILE: &str = "dropbox.json";
/// How long a sign-in begun on the page waits for its code.
pub const PENDING_FOR: i64 = 15 * 60;

/// What `/data/dropbox.json` keeps.
#[derive(Clone)]
struct Saved {
    app_key: String,
    refresh_token: String,
    account_id: String,
    account_name: String,
    email: Option<String>,
    connected_at: i64,
    /// The library's folder in Dropbox (`/Photos`); "" for Dropbox's top level. Nil until chosen.
    folder: Option<String>,
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the refresh token.
        f.debug_struct("Saved").field("account_id", &self.account_id).field("folder", &self.folder).finish_non_exhaustive()
    }
}

impl Saved {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("appKey", self.app_key.as_str())
            .set("refreshToken", self.refresh_token.as_str())
            .set("accountID", self.account_id.as_str())
            .set("accountName", self.account_name.as_str())
            .maybe("email", self.email.as_deref())
            .set("connectedAt", self.connected_at)
            .maybe("library", self.folder.as_deref())
            .build()
    }

    fn from_json(json: &Json) -> Option<Saved> {
        let text = |key: &str| json.get(key).and_then(Json::as_str).map(String::from);
        Some(Saved {
            app_key: text("appKey")?,
            refresh_token: text("refreshToken")?,
            account_id: text("accountID").unwrap_or_default(),
            account_name: text("accountName").unwrap_or_default(),
            email: text("email"),
            connected_at: json.get("connectedAt").and_then(Json::as_i64).unwrap_or(0),
            folder: text("library"),
        })
    }
}

#[derive(Default)]
struct State {
    saved: Option<Saved>,
    /// A sign-in begun on the page: its verifier and when it began.
    pending: Option<(Pkce, i64)>,
    client: Option<Arc<Client>>,
    /// What's wrong now, for the page: the saved connection's app isn't this one, the folder isn't a library…
    problem: Option<String>,
    /// Counts connections made and ended: a check of a folder that took a while counts only if it's unchanged.
    generation: u64,
    /// Counts folders chosen on the page: a retry of the folder saved before counts only if none was chosen since.
    choices: u64,
}

pub struct Link {
    app_key: String,
    endpoints: Endpoints,
    path: PathBuf,
    library: Arc<Library>,
    clock: Clock,
    /// `PHOTOFLOCK_DROPBOX_LIBRARY`: the folder to try until one is chosen.
    initial_folder: Option<String>,
    /// Held only to read or change `State`, never across a call to Dropbox: the status page reads it every few
    /// seconds.
    state: Mutex<State>,
}

/// `/Photos/`, `Photos`, `/Photos/.photoflock` → `/Photos`; `/` or `/.photoflock` → "" (Dropbox's top level). Nil for
/// anything with `.`, `..` or empty components.
pub fn normalize_folder(text: &str) -> Option<String> {
    let mut components: Vec<&str> = text.trim().trim_matches('/').split('/').collect();
    if components == [""] {
        components.clear();
    }
    if components.last() == Some(&flock_format::library::SHARED_FOLDER) {
        components.pop();
    }
    if components.iter().any(|c| c.is_empty() || *c == "." || *c == ".." || c.contains(['\\', '\0'])) {
        return None;
    }
    Some(components.iter().map(|c| format!("/{c}")).collect())
}

fn root_of(folder: &str) -> String {
    format!("{folder}/.photoflock")
}

/// What a refused refresh token says on the page.
const REFUSED: &str = "Dropbox refused the helper's access (revoked, or the app disconnected): connect Dropbox again";

impl Link {
    /// Reads `/data/dropbox.json`; nothing is asked of Dropbox here, so a helper starts the same with it down. The
    /// library is put in place by [`retry`](Self::retry), which runs before each pass and every minute. Fails only
    /// when the file is there and can't be read: a connection is never dropped by accident.
    pub fn open(
        app_key: &str,
        endpoints: Endpoints,
        data: &std::path::Path,
        library: Arc<Library>,
        initial_folder: Option<&str>,
        clock: Clock,
    ) -> Result<Link, String> {
        let path = data.join(CONNECTION_FILE);
        let saved = match std::fs::read(&path) {
            Ok(bytes) => {
                let json = Json::parse(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                Some(Saved::from_json(&json).ok_or(format!("{}: not a Dropbox connection", path.display()))?)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let link = Link {
            app_key: app_key.into(),
            endpoints,
            path,
            library,
            clock,
            initial_folder: initial_folder.and_then(normalize_folder),
            state: Mutex::new(State::default()),
        };
        {
            let mut state = link.lock();
            state.saved = saved;
            link.reset(&mut state);
        }
        Ok(link)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        crate::db::lock(&self.state)
    }

    /// After the saved connection changed: a client for it (no call made), and no library until one is checked.
    fn reset(&self, state: &mut State) {
        state.generation += 1;
        state.client = None;
        state.problem = None;
        self.library.install(None);
        let Some(saved) = state.saved.clone() else { return };
        if saved.app_key != self.app_key {
            state.problem = Some("connected with another Dropbox app than this helper uses: connect Dropbox again".into());
            return;
        }
        state.client = Some(Arc::new(Client::new(self.endpoints.clone(), &self.app_key, &saved.refresh_token)));
    }

    /// Checks `folder` holds a library: the store for it. Calls Dropbox, so never under the state lock.
    fn check_folder(client: &Arc<Client>, folder: &str) -> Result<DropboxStore, String> {
        let root = root_of(folder);
        let marker = format!("{root}/{LIBRARY_PATH}");
        match client.metadata(&marker) {
            Ok(Some(meta)) if !meta.folder => {}
            Ok(_) => {
                return Err(format!("no PhotoFlock library in Dropbox at {} ({marker} isn't there)", if folder.is_empty() { "/" } else { folder }))
            }
            Err(e) => return Err(e.to_string()),
        }
        DropboxStore::new(client.clone(), &root).map_err(|e| e.to_string())
    }

    /// Checks `folder` and, when nothing changed meanwhile, makes it the library in use (and the one saved). A
    /// retry passes the folder choices it saw (`choices`): a folder chosen on the page since wins over it.
    fn use_folder(&self, client: Arc<Client>, generation: u64, choices: Option<u64>, folder: &str) -> Result<(), String> {
        let checked = Self::check_folder(&client, folder);
        let mut state = self.lock();
        if state.generation != generation || choices.is_some_and(|c| c != state.choices) {
            return Err("the Dropbox connection changed meanwhile: try again".into());
        }
        // A retry only fills an empty library: one put in place meanwhile (a folder chosen on the page) stays.
        if choices.is_some() && self.library.is_ready() {
            return Ok(());
        }
        let store = match checked {
            Ok(store) => store,
            Err(e) => {
                if client.is_refused() {
                    state.problem = Some(REFUSED.into());
                }
                return Err(e);
            }
        };
        if let Some(saved) = state.saved.as_mut() {
            if saved.folder.as_deref() != Some(folder) {
                saved.folder = Some(folder.to_string());
                let saved = saved.clone();
                self.save(&saved)?;
            }
        }
        self.library.install(Some(Arc::new(store) as Arc<dyn Store>));
        state.problem = None;
        Ok(())
    }

    /// Puts the library in place when it isn't (Dropbox was down as the helper started, say), and takes it away when
    /// Dropbox has refused the token since. Called before each pass and every minute.
    pub fn retry(&self) {
        let (client, generation, folder) = {
            let mut state = self.lock();
            let Some(client) = state.client.clone() else { return };
            if client.is_refused() {
                if self.library.is_ready() {
                    self.library.install(None);
                }
                state.problem = Some(REFUSED.into());
                return;
            }
            if self.library.is_ready() {
                return;
            }
            let folder = state.saved.as_ref().and_then(|s| s.folder.clone()).or_else(|| self.initial_folder.clone());
            let Some(folder) = folder else { return };
            (client, (state.generation, state.choices), folder)
        };
        let (generation, choices) = generation;
        if let Err(e) = self.use_folder(client, generation, Some(choices), &folder) {
            let mut state = self.lock();
            if state.generation == generation && state.choices == choices && state.problem.is_none() && !self.library.is_ready() {
                state.problem = Some(e);
            }
        }
    }

    fn save(&self, saved: &Saved) -> Result<(), String> {
        crate::write_private(&self.path, saved.to_json().to_pretty().as_bytes()).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Begins a sign-in: Dropbox's page for the person to open. Replaces one begun before.
    pub fn begin(&self) -> Result<String, String> {
        let pkce = Pkce::new(crate::random_bytes()?);
        let url = pkce.authorize_url(&self.endpoints, &self.app_key);
        self.lock().pending = Some((pkce, (self.clock)()));
        Ok(url)
    }

    /// Finishes the sign-in with the code the person pasted: keeps the connection and, when the account's library
    /// folder is known, starts using it.
    pub fn finish(&self, code: &str) -> Result<(), String> {
        let code = code.trim();
        if code.is_empty() || code.len() > 512 || !code.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("that isn't a code Dropbox shows".into());
        }
        let (pkce, began) = self.lock().pending.clone().ok_or("no sign-in is waiting for a code: begin again")?;
        if (self.clock)() - began > PENDING_FOR {
            self.lock().pending = None;
            return Err("the sign-in waited too long for its code: begin again".into());
        }
        let agent = flock_dropbox::client::agent();
        let (refresh_token, account_id) = exchange_code(&agent, &self.endpoints, &self.app_key, code, &pkce.verifier).map_err(|e| match e {
            flock_dropbox::Error::Unauthorized(why) => {
                format!("Dropbox didn't take the code ({why}): it works once and for a few minutes, so begin again")
            }
            other => format!("Dropbox didn't take the code: {other}"),
        })?;
        let client = Client::new(self.endpoints.clone(), &self.app_key, &refresh_token);
        let (account_name, email) = client.account().unwrap_or_default();
        {
            let mut state = self.lock();
            // The same account keeps the library it had; another starts with none chosen.
            let folder = state.saved.as_ref().filter(|s| s.account_id == account_id).and_then(|s| s.folder.clone());
            let saved = Saved { app_key: self.app_key.clone(), refresh_token, account_id, account_name, email, connected_at: (self.clock)(), folder };
            self.save(&saved)?;
            state.saved = Some(saved);
            state.pending = None;
            self.reset(&mut state);
        }
        self.retry();
        Ok(())
    }

    /// Makes the library the one in `folder` (`/Photos`), once it's found there.
    pub fn choose(&self, folder: &str) -> Result<(), String> {
        let folder = normalize_folder(folder).ok_or("not a Dropbox folder path, such as /Photos")?;
        let (client, generation) = {
            let mut state = self.lock();
            let client = state.client.clone().ok_or("connect Dropbox first")?;
            // A retry of the folder before, still checking, no longer counts.
            state.choices += 1;
            (client, state.generation)
        };
        self.use_folder(client, generation, None, &folder)
    }

    /// Ends the connection: `/data/dropbox.json` removed, the library left with nothing behind it, and the token
    /// given back to Dropbox (if it answers).
    pub fn disconnect(&self) -> Result<(), String> {
        let client = {
            let mut state = self.lock();
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", self.path.display())),
                _ => {}
            }
            let client = state.client.take();
            state.saved = None;
            state.pending = None;
            self.reset(&mut state);
            client
        };
        if let Some(client) = client {
            let _ = client.revoke();
        }
        Ok(())
    }

    /// The client to watch the library's account with, while it's connected, not refused, and the library is in
    /// place; with the connection's generation, which changes when it's connected again or ended (a watch started
    /// with another stops).
    pub fn watch_client(&self) -> Option<(Arc<Client>, u64)> {
        let state = self.lock();
        let client = state.client.clone().filter(|c| !c.is_refused() && self.library.is_ready())?;
        Some((client, state.generation))
    }

    /// The account and the folder in it. None while not connected.
    fn name(state: &State, initial_folder: Option<&str>) -> Option<String> {
        let saved = state.saved.as_ref()?;
        let folder = saved.folder.as_deref().or(initial_folder).unwrap_or_default();
        Some(format!("{}:{}", saved.account_id, flock_format::paths::file_key(folder)))
    }

    /// Which library it is, and the storage it's read through when it can be: both of one moment.
    pub fn pinned(&self) -> (Option<String>, Option<Arc<dyn Store>>) {
        let state = self.lock();
        (Self::name(&state, self.initial_folder.as_deref()), self.library.pinned())
    }

    /// For the status page: who's connected and which library, never a token. Never waits on Dropbox.
    pub fn snapshot(&self) -> Json {
        let state = self.lock();
        let saved = state.saved.as_ref();
        let pending = state.pending.as_ref().is_some_and(|(_, began)| (self.clock)() - began <= PENDING_FOR);
        let refused = state.client.as_ref().is_some_and(|c| c.is_refused());
        ObjectBuilder::new()
            .set("kind", "dropbox")
            .set("connected", state.client.is_some() && !refused)
            .set("ready", self.library.is_ready())
            .maybe("account", saved.map(|s| s.account_name.as_str()))
            .maybe("email", saved.and_then(|s| s.email.as_deref()))
            .maybe("connectedAt", saved.map(|s| s.connected_at))
            .maybe("folder", saved.and_then(|s| s.folder.as_deref()).map(|f| if f.is_empty() { "/" } else { f }))
            .set("awaitingCode", pending)
            .maybe("problem", if refused { Some(REFUSED) } else { state.problem.as_deref() })
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_normalized() {
        assert_eq!(normalize_folder("/Photos").as_deref(), Some("/Photos"));
        assert_eq!(normalize_folder(" Photos/ ").as_deref(), Some("/Photos"));
        assert_eq!(normalize_folder("/Photos/.photoflock").as_deref(), Some("/Photos"));
        assert_eq!(normalize_folder("/Family/Photos 2020/").as_deref(), Some("/Family/Photos 2020"));
        assert_eq!(normalize_folder("/").as_deref(), Some(""));
        assert_eq!(normalize_folder("/.photoflock").as_deref(), Some(""));
        assert_eq!(normalize_folder(".photoflock").as_deref(), Some(""));
        assert_eq!(normalize_folder("/Photos.photoflock").as_deref(), Some("/Photos.photoflock"));
        for bad in ["/a/../b", "/a//b", "/./a", "/a\\b"] {
            assert_eq!(normalize_folder(bad), None, "{bad}");
        }
    }
}
