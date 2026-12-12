//! An optional add-on that gives openDJ a YouTube and a SoundCloud source
//! in its rail (see [`kind`]), through yt-dlp (<https://github.com/yt-dlp/yt-dlp>): a last
//! resort for tracks that can't be bought, such as edits, bootlegs and
//! out-of-print records.
//!
//! The add-on fetches the official yt-dlp build for this computer and keeps
//! it current (see [`tool`]). yt-dlp runs as a separate program; openDJ
//! never links it.
//!
//! It isn't part of openDJ: see this repository's README. What is
//! downloaded, and whether the DJ has the right to it, is up to the DJ.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use opendj_plugins::source::{
    DownloadUpdate, Found, Progress, QueryKind, SearchSource, Snapshot, SourceInfo, SourceQuery,
    StatusPage, StatusSection,
};
use opendj_plugins::{Manifest, Plugin, PluginConfig, PluginError, Setting, SettingKind};

pub mod browse;
pub mod deno;
pub mod download;
pub mod health;
pub mod kind;
pub mod premium;
pub mod preview;
pub mod search;
pub mod signin;
pub mod tags;
pub mod tool;

#[cfg(all(test, unix))]
mod testutil;

use deno::Deno;
use download::Downloads;
use health::Health;
pub use kind::Kind;
use search::{Shared, Site};
use tool::{State, Tool};

/// One search: a yt-dlp per site.
struct Search {
    sites: Vec<(Site, Shared)>,
    /// A playlist's songs, each looked up on YouTube.
    songs: bool,
}

pub struct YtDlp {
    kind: Kind,
    tool: Tool,
    /// The add-on's own folder in openDJ's config.
    dir: PathBuf,
    update: bool,
    searches: HashMap<String, Search>,
    next: u64,
    downloads: Downloads,
    preview: Option<preview::Preview>,
    /// The site of the result being heard.
    preview_site: Option<Site>,
    deno: Deno,
    /// Whether to fetch Deno for full YouTube support.
    use_deno: bool,
    health: Health,
    /// Whether to use the browser's sign-in ("Use my browser's sign-in").
    use_signin: bool,
    /// The browser to read it from: one named in older settings, else the
    /// default browser.
    browser: Option<String>,
    signin: signin::SignIn,
    /// Whether the next sign-in check may open the sign-in page or Full
    /// Disk Access: only after the DJ switches the sign-in on in this run,
    /// never at launch, when they didn't just ask for it.
    signin_asked: bool,
    /// Whether settings came in before (the first time is at launch).
    configured: bool,
    /// Whether a sign-in was handed to downloads, to take back when off.
    handed: std::cell::Cell<bool>,
    /// SoundCloud: the DJ's profile page, whose likes and sets are listed.
    profile: Option<String>,
}

impl YtDlp {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            tool: Tool::default(),
            dir: std::env::temp_dir().join("opendj-ytdlp"),
            update: true,
            searches: HashMap::new(),
            next: 0,
            downloads: Downloads::default(),
            preview: None,
            preview_site: None,
            deno: Deno::default(),
            use_deno: true,
            health: Health::default(),
            use_signin: false,
            browser: None,
            signin: signin::SignIn::default(),
            signin_asked: false,
            configured: false,
            handed: std::cell::Cell::new(false),
            profile: None,
        }
    }

    /// A line on how yt-dlp stands, for Settings and the panel: a broken
    /// site first.
    fn line(&self) -> String {
        let state = self.tool.state();
        let version = match &state {
            State::Ready(r) => r.version.as_str(),
            _ => "",
        };
        let line = self.health.line(version).unwrap_or_else(|| line(&state));
        match self.signin_line() {
            Some(s) => format!("{line} · {s}"),
            None => line,
        }
    }

    /// How the browser sign-in stands, when it's on.
    fn signin_line(&self) -> Option<String> {
        if !self.use_signin {
            return None;
        }
        if self.browser.is_none() {
            return Some(
                "Couldn't tell your default browser: set OPENDJ_YTDLP_BROWSER (safari, \
                 chrome, firefox…)"
                    .into(),
            );
        }
        self.signin.state().line(self.kind)
    }

    /// Starts looking for the browser sign-in once yt-dlp is there, and
    /// hands what's found to downloads and lists.
    fn sync_signin(&self) {
        if self.use_signin && self.signin.state() == signin::State::Off {
            if let (Some(program), Some(browser)) = (self.tool.program(), &self.browser) {
                self.signin.start(
                    program,
                    browser.clone(),
                    self.kind,
                    self.dir.clone(),
                    self.signin_asked,
                );
            }
        }
        // Only a source using the sign-in touches it, so one switched off
        // never clears another's.
        if self.use_signin || self.handed.get() {
            premium::set(self.signin.state().browser().map(str::to_string));
            self.handed.set(self.use_signin);
        }
    }

    /// Why the DJ's lists can't be listed yet, if they can't.
    fn browse_missing(&self) -> Option<String> {
        let name = self.kind.info().name;
        match self.kind {
            Kind::YouTube if self.signin.state().browser().is_none() => Some(format!(
                "To list your playlists, switch on Use my browser's sign-in in Settings › \
                 {name}."
            )),
            Kind::SoundCloud if self.profile.is_none() => Some(format!(
                "To list your likes and sets, fill in your SoundCloud profile in Settings › \
                 {name}."
            )),
            _ => None,
        }
    }

    /// What listing the DJ's lists brings.
    fn lists_line(&self) -> String {
        match self.kind {
            Kind::YouTube => "Your Liked Music, liked videos, Watch Later and playlists".into(),
            Kind::SoundCloud => "Your likes and sets".into(),
        }
    }

    /// Gives every later yt-dlp run Deno, once it's there, and the browser
    /// sign-in to downloads and lists.
    fn pass_deno(&self) {
        self.sync_signin();
        tool::set_extra_args(self.deno.args());
    }

    /// A failure on `site`: when it looks like the site broke yt-dlp, says
    /// so and looks for a newer yt-dlp now.
    fn failed(&mut self, site: Site, error: &str) {
        if self.health.failed(site, error) && self.update {
            self.tool.check_now(&self.dir);
        }
    }
}

/// A line on how yt-dlp stands.
pub fn line(state: &State) -> String {
    match state {
        State::Idle => "Getting ready…".into(),
        State::Fetching => "Downloading yt-dlp (about 35 MB)…".into(),
        State::Failed(why) => format!("yt-dlp isn't available: {why}"),
        State::Ready(r) if r.own => format!("Using your own yt-dlp {}", r.version),
        State::Ready(r) => match &r.update_error {
            Some(why) => format!("yt-dlp {} · update failed: {why}", r.version),
            None => format!("yt-dlp {} · ready", r.version),
        },
    }
}

/// A line on Deno.
pub fn deno_line(state: &deno::State) -> String {
    match state {
        deno::State::Off => "Off: some YouTube videos may fail".into(),
        deno::State::Fetching => "Downloading (about 45 MB)…".into(),
        deno::State::Ready(_) => "Ready".into(),
        deno::State::Failed(why) => format!("Not available: {why}"),
    }
}

/// The add-on's page in its panel: which yt-dlp it runs, with Deno, and
/// what seems broken.
pub fn page(
    state: &State,
    deno: &deno::State,
    broken: Option<String>,
    now: SystemTime,
) -> StatusPage {
    let mut rows = Vec::new();
    if let State::Ready(r) = state {
        rows.push(("Version".to_string(), r.version.clone()));
        rows.push((
            "Updates".to_string(),
            if r.own {
                "Your own yt-dlp (OPENDJ_YTDLP_BIN): not updated".to_string()
            } else {
                match r.checked {
                    Some(t) => format!("Daily · last checked {}", ago(t, now)),
                    None => "Daily · not checked yet".to_string(),
                }
            },
        ));
        rows.push(("Program".to_string(), r.path.display().to_string()));
    }
    rows.push(("Deno (full YouTube)".to_string(), deno_line(deno)));
    StatusPage {
        title: "yt-dlp".into(),
        line: match state {
            State::Ready(_) if broken.is_some() => "Site broken, update pending".into(),
            State::Ready(r) => r.version.clone(),
            State::Fetching => "Downloading…".into(),
            State::Failed(_) => "Not available".into(),
            State::Idle => String::new(),
        },
        note: broken.unwrap_or_else(|| line(state)),
        sections: vec![StatusSection {
            heading: String::new(),
            rows,
        }],
    }
}

/// What a search's sites have found so far: YouTube's first, then
/// SoundCloud's.
fn snapshot(sites: &[(Site, Shared)]) -> Snapshot {
    let mut items = Vec::new();
    let mut counts = Vec::new();
    let mut errors = Vec::new();
    let mut done = true;
    for (site, shared) in sites {
        let r = shared.lock().unwrap();
        items.extend(r.items.iter().cloned());
        done &= r.done;
        if let Some(e) = &r.error {
            errors.push(format!("{} failed: {e}", site.name()));
        } else if r.done {
            counts.push(format!("{} on {}", r.items.len(), site.name()));
        }
    }
    let note = counts
        .into_iter()
        .chain(errors)
        .collect::<Vec<_>>()
        .join(" · ");
    // A pasted playlist is listed by its name.
    let title = sites
        .first()
        .map(|(_, s)| s.lock().unwrap().title.clone())
        .unwrap_or_default();
    Snapshot {
        items,
        done,
        note,
        title,
    }
}

/// A playlist's songs looked up so far: "18 of 22 found".
fn songs_snapshot(shared: &Shared) -> Snapshot {
    let r = shared.lock().unwrap();
    let mut groups: Vec<&str> = r.items.iter().map(|f| f.group.as_str()).collect();
    groups.dedup();
    let note = if r.done {
        format!("{} of {} found", groups.len(), r.songs)
    } else {
        format!("{} of {} looked up", r.looked_up, r.songs)
    };
    Snapshot {
        items: r.items.clone(),
        done: r.done,
        note,
        title: String::new(),
    }
}

/// "3 h ago", "just now".
pub fn ago(then: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(then).map(|d| d.as_secs()).unwrap_or(0);
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

impl Plugin for YtDlp {
    fn manifest(&self) -> &Manifest {
        self.kind.manifest()
    }
    fn source(&mut self) -> Option<&mut dyn SearchSource> {
        Some(self)
    }
    fn settings(&self) -> Vec<Setting> {
        let kind = self.kind;
        let name = kind.site_name();
        let folder = kind.info().name;
        let plan = kind.plan();
        let mut settings = vec![
            Setting::new("", SettingKind::Note, "", &self.line()),
            Setting::new(
                "signin",
                SettingKind::Switch(false),
                "Use my browser's sign-in",
                &format!(
                    "Uses your {name} sign-in from your default browser: lists your own \
                     {name} lists, and downloads at 256 kbps with {plan}. Your password never \
                     reaches openDJ. Downloading signed in is against {name}'s terms."
                ),
            ),
        ];
        if kind == Kind::SoundCloud {
            settings.push(Setting::new(
                "profile",
                SettingKind::Text,
                "Your SoundCloud profile",
                "soundcloud.com/yourname, to list your likes and sets.",
            ));
        }
        settings.push(Setting::new(
            "update",
            SettingKind::Switch(true),
            "Keep yt-dlp up to date",
            "Checks daily. Sites change often, and an old yt-dlp stops working.",
        ));
        if kind.wants_deno() {
            settings.push(Setting::new(
                "deno",
                SettingKind::Switch(true),
                "Full YouTube support",
                "Fetches Deno (45 MB), which yt-dlp needs for some videos.",
            ));
        }
        settings.push(Setting::new(
            // openDJ's `source::DOWNLOAD_FOLDER`.
            "download_folder",
            SettingKind::Folder,
            "Download folder",
            &format!("Default: Downloaded/{folder} in your music folder."),
        ));
        settings.push(Setting::new(
            "about",
            SettingKind::Note,
            "About these downloads",
            &format!("Lossy (128 kbps, 256 with {plan}). Buy a proper copy when you can."),
        ));
        settings
    }
    fn configure(&mut self, config: &PluginConfig) {
        if let Some(dir) = &config.dir {
            self.dir = dir.clone();
        }
        self.update = config.is_on("update", true);
        self.use_deno = self.kind.wants_deno() && config.is_on("deno", true);
        // A browser typed in the field older versions had still counts.
        let named = premium::browser(config.get("premium_browser"))
            .ok()
            .flatten();
        let use_signin = config.is_on("signin", false) || named.is_some();
        let browser = named.or_else(|| signin::default_browser().map(str::to_string));
        if use_signin != self.use_signin || browser != self.browser || !use_signin {
            self.signin.off();
        }
        // Switched on now, not already on at launch.
        self.signin_asked = signin_asked(
            self.signin_asked,
            self.configured,
            self.use_signin,
            use_signin,
        );
        self.configured = true;
        self.use_signin = use_signin;
        self.browser = browser;
        self.profile = browse::profile(config.get("profile"));
        self.tool.ensure(&self.dir, self.update);
        self.deno.ensure(&self.dir, self.use_deno, self.update);
        self.pass_deno();
    }
}

/// Whether the sign-in check may open pages: the sign-in is on, and was
/// switched on after launch (settings came in before, with it off), or
/// already counted as asked for.
fn signin_asked(asked: bool, configured: bool, was_on: bool, on: bool) -> bool {
    on && (asked || (configured && !was_on))
}

impl SearchSource for YtDlp {
    fn info(&self) -> SourceInfo {
        self.kind.info()
    }

    fn sites(&self) -> &'static [&'static str] {
        // Links from these, anywhere in openDJ, can be sent here.
        self.kind.hosts()
    }

    fn describe(&self, query: &SourceQuery) -> Vec<String> {
        let text = query.text.trim();
        if !query.songs.is_empty() {
            let n = query.songs.len().min(search::MAX_SONGS);
            let site = self.kind.searched()[0].name();
            return vec![format!("Each of the {n} songs of {text}, on {site}")];
        }
        if query.kind == QueryKind::Playlist && !opendj_plugins::is_web_url(text) {
            return vec![match self.browse_missing() {
                Some(why) => why,
                None if text.is_empty() => self.lists_line(),
                None => format!("Your lists called {text}"),
            }];
        }
        if text.is_empty() {
            return Vec::new();
        }
        if opendj_plugins::is_web_url(text) {
            return match search::link_site(text).filter(|&s| self.kind.owns(s)) {
                Some(site) => vec![format!(
                    "{} link: the track, or every track of the playlist",
                    site.name()
                )],
                None => vec![self.kind.other_link().to_string()],
            };
        }
        self.kind
            .searched()
            .iter()
            .map(|site| format!("{}: {text}", site.name()))
            .collect()
    }

    fn start(&mut self, query: &SourceQuery) -> Result<String, PluginError> {
        // Also a chance to pick up a day-old yt-dlp's update.
        self.tool.ensure(&self.dir, self.update);
        self.pass_deno();
        let text = query.text.trim();
        if query.kind == QueryKind::Playlist
            && query.songs.is_empty()
            && !opendj_plugins::is_web_url(text)
        {
            if let Some(why) = self.browse_missing() {
                return Err(PluginError::Network(why));
            }
            let program = self
                .tool
                .program()
                .ok_or_else(|| PluginError::Network(self.line()))?;
            let lists = browse::spawn(&program, self.kind, self.profile.as_deref(), text);
            self.next += 1;
            let id = self.next.to_string();
            self.searches.insert(
                id.clone(),
                Search {
                    sites: vec![(self.kind.searched()[0], lists)],
                    songs: false,
                },
            );
            return Ok(id);
        }
        let link = opendj_plugins::is_web_url(text) && query.songs.is_empty();
        let site = search::link_site(text).filter(|&s| self.kind.owns(s));
        if link && site.is_none() {
            return Err(PluginError::Network(self.kind.other_link().into()));
        }
        let Some(program) = self.tool.program() else {
            return Err(PluginError::Network(self.line()));
        };
        let search = if !query.songs.is_empty() {
            Search {
                sites: vec![(
                    self.kind.searched()[0],
                    search::spawn_songs(
                        &program,
                        self.kind.searched()[0],
                        &query.songs,
                        &query.skip,
                    ),
                )],
                songs: true,
            }
        } else if let (true, Some(site)) = (link, site) {
            Search {
                sites: vec![(site, search::spawn_link(&program, site, text))],
                songs: false,
            }
        } else {
            Search {
                sites: self
                    .kind
                    .searched()
                    .iter()
                    .map(|&site| (site, search::spawn(&program, site, text)))
                    .collect(),
                songs: false,
            }
        };
        self.next += 1;
        let id = self.next.to_string();
        self.searches.insert(id.clone(), search);
        Ok(id)
    }

    fn results(&mut self, id: &str) -> Result<Snapshot, PluginError> {
        let search = self
            .searches
            .get(id)
            .ok_or_else(|| PluginError::Network("This search ended; search again.".into()))?;
        let snap = if search.songs {
            songs_snapshot(&search.sites[0].1)
        } else {
            snapshot(&search.sites)
        };
        // How each site did, for spotting one that broke yt-dlp.
        let outcomes: Vec<(Site, bool, Option<String>)> = search
            .sites
            .iter()
            .map(|(site, s)| {
                let r = s.lock().unwrap();
                (*site, !r.items.is_empty(), r.error.clone())
            })
            .collect();
        for (site, found, error) in outcomes {
            if found {
                self.health.worked(site);
            } else if let Some(e) = error {
                self.failed(site, &e);
            }
        }
        Ok(snap)
    }

    fn stop(&mut self, id: &str) {
        if let Some(search) = self.searches.remove(id) {
            for (_, s) in &search.sites {
                search::kill(s);
            }
        }
    }

    fn open_folder(&mut self, _id: &str, folder: &Found) -> Result<Vec<Found>, PluginError> {
        let Some(url) = browse::url(&folder.key) else {
            return Ok(folder.tracks.clone());
        };
        let program = self
            .tool
            .program()
            .ok_or_else(|| PluginError::Network(self.line()))?;
        self.pass_deno();
        browse::open(&program, self.kind.searched()[0], url).map_err(PluginError::Network)
    }

    fn download(&mut self, id: &str, items: &[Found], dir: &Path) -> Result<(), PluginError> {
        let (lists, tracks): (Vec<&Found>, Vec<&Found>) =
            items.iter().partition(|f| browse::url(&f.key).is_some());
        let tracks: Vec<Found> = tracks.into_iter().cloned().collect();
        self.downloads
            .add(&tracks, dir)
            .map_err(PluginError::Network)?;
        for list in lists {
            let inside = if list.tracks.is_empty() {
                self.open_folder(id, list)?
            } else {
                list.tracks.clone()
            };
            self.downloads
                .add_folder(&list.key, &list.title, &inside, dir)
                .map_err(PluginError::Network)?;
        }
        self.pass_deno();
        self.downloads.pump(self.tool.program().as_deref());
        Ok(())
    }

    fn progress(&mut self) -> Vec<DownloadUpdate> {
        // Downloads asked for while yt-dlp was still arriving start now.
        self.pass_deno();
        self.downloads.pump(self.tool.program().as_deref());
        let updates = self.downloads.progress();
        for u in &updates {
            let Some((site, _)) = download::source(&u.key) else {
                continue;
            };
            match &u.progress {
                Progress::Done(_) => self.health.worked(site),
                Progress::Failed(why) => self.failed(site, why),
                _ => {}
            }
        }
        updates
    }

    fn notes(&mut self) -> Vec<(String, String)> {
        self.downloads.notes()
    }

    fn cancel(&mut self, key: &str) -> Result<(), PluginError> {
        self.downloads.cancel(key).map_err(PluginError::Network)
    }

    fn retry(&mut self, key: &str) -> Result<(), PluginError> {
        self.downloads.retry(key).map_err(PluginError::Network)?;
        self.downloads.pump(self.tool.program().as_deref());
        Ok(())
    }

    fn previews(&self) -> bool {
        true
    }

    fn preview(&mut self, _id: &str, item: &Found) -> Result<(), PluginError> {
        self.stop_preview();
        let program = self
            .tool
            .program()
            .ok_or_else(|| PluginError::Network(self.line()))?;
        self.pass_deno();
        let p = preview::Preview::start(&program, &item.key, &self.dir.join("preview"))
            .map_err(PluginError::Network)?;
        self.preview = Some(p);
        self.preview_site = download::source(&item.key).map(|(site, _)| site);
        Ok(())
    }

    fn preview_file(&mut self) -> Result<Option<PathBuf>, PluginError> {
        let result = match self.preview.as_mut() {
            Some(p) => p.file(),
            None => Ok(None),
        };
        if let Some(site) = self.preview_site {
            match &result {
                Ok(Some(_)) => self.health.worked(site),
                Err(why) => self.failed(site, why),
                Ok(None) => {}
            }
        }
        result.map_err(PluginError::Network)
    }

    fn stop_preview(&mut self) {
        if let Some(p) = self.preview.take() {
            p.stop();
        }
    }

    fn status(&mut self) -> Option<StatusPage> {
        self.pass_deno();
        let state = self.tool.state();
        let broken = match &state {
            State::Ready(r) => self.health.line(&r.version),
            _ => None,
        };
        let mut page = page(&state, &self.deno.state(), broken, SystemTime::now());
        if !self.kind.wants_deno() {
            page.sections[0]
                .rows
                .retain(|(label, _)| !label.starts_with("Deno"));
        }
        page.sections[0].rows.push((
            "Sign-in".to_string(),
            self.signin_line()
                .unwrap_or_else(|| "Off: downloads at 128 kbps".into()),
        ));
        Some(page)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn signin_opens_pages_only_when_switched_on_after_launch() {
        // At launch, already on: no pages open by themselves.
        assert!(!signin_asked(false, false, false, true));
        // Switched on later in the run: they may.
        assert!(signin_asked(false, true, false, true));
        // Settings saved again while on: still asked for.
        assert!(signin_asked(true, true, true, true));
        // Saved again while on, but on since launch: not.
        assert!(!signin_asked(false, true, true, true));
        // Off: never.
        assert!(!signin_asked(true, true, true, false));
    }

    use super::*;
    use std::time::Duration;
    use tool::Ready;

    fn ready(own: bool, update_error: Option<&str>) -> State {
        State::Ready(Ready {
            path: PathBuf::from("/x/bin/yt-dlp_macos"),
            version: "2025.11.12".into(),
            own,
            checked: Some(SystemTime::UNIX_EPOCH),
            update_error: update_error.map(str::to_string),
        })
    }

    #[test]
    fn says_how_yt_dlp_stands() {
        assert_eq!(line(&ready(false, None)), "yt-dlp 2025.11.12 · ready");
        assert_eq!(line(&ready(true, None)), "Using your own yt-dlp 2025.11.12");
        assert_eq!(
            line(&ready(false, Some("offline"))),
            "yt-dlp 2025.11.12 · update failed: offline"
        );
        assert!(line(&State::Failed("no build".into())).contains("no build"));
    }

    #[test]
    fn page_lists_version_and_updates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(7200);
        let p = page(&ready(false, None), &deno::State::Off, None, now);
        assert_eq!(p.line, "2025.11.12");
        let rows = &p.sections[0].rows;
        assert_eq!(rows[0], ("Version".into(), "2025.11.12".into()));
        assert_eq!(rows[1].1, "Daily · last checked 2 h ago");
        let own = page(&ready(true, None), &deno::State::Off, None, now);
        assert!(own.sections[0].rows[1].1.contains("not updated"));
    }

    #[test]
    fn says_how_the_sign_in_stands() {
        let mut y = YtDlp::new(Kind::YouTube);
        assert_eq!(y.signin_line(), None);
        y.use_signin = true;
        y.browser = None;
        assert!(y.signin_line().unwrap().contains("default browser"));
        y.browser = Some("safari".into());
        y.signin.set(signin::State::SignedIn("safari".into()));
        assert!(y.line().ends_with("Signed in to YouTube through Safari"));
    }

    #[test]
    fn says_how_long_ago() {
        let t = SystemTime::UNIX_EPOCH;
        assert_eq!(ago(t, t + Duration::from_secs(5)), "just now");
        assert_eq!(ago(t, t + Duration::from_secs(600)), "10 min ago");
        assert_eq!(ago(t, t + Duration::from_secs(3 * 86_400)), "3 days ago");
    }

    #[test]
    fn describes_a_search() {
        let y = YtDlp::new(Kind::YouTube);
        let q = SourceQuery {
            text: "Bonobo - Kerala".into(),
            ..Default::default()
        };
        assert_eq!(y.describe(&q), vec!["YouTube: Bonobo - Kerala"]);
        assert!(y.describe(&SourceQuery::default()).is_empty());
        let link = SourceQuery {
            text: "https://www.youtube.com/watch?v=x".into(),
            ..Default::default()
        };
        assert_eq!(
            y.describe(&link),
            vec!["YouTube link: the track, or every track of the playlist"]
        );
        let other = SourceQuery {
            text: "https://example.com/x".into(),
            ..Default::default()
        };
        assert_eq!(y.describe(&other), vec![Kind::YouTube.other_link()]);
        let soundcloud_link = SourceQuery {
            text: "https://soundcloud.com/a/b".into(),
            ..Default::default()
        };
        assert_eq!(
            y.describe(&soundcloud_link),
            vec![Kind::YouTube.other_link()]
        );
        let songs = SourceQuery {
            text: "Friday".into(),
            songs: vec!["A - B".into(), "C - D".into()],
            ..Default::default()
        };
        assert_eq!(
            y.describe(&songs),
            vec!["Each of the 2 songs of Friday, on YouTube"]
        );
        let sc = YtDlp::new(Kind::SoundCloud);
        assert_eq!(sc.describe(&q), vec!["SoundCloud: Bonobo - Kerala"]);
        let ht = SourceQuery {
            text: "https://hearthis.at/dj/mix/".into(),
            ..Default::default()
        };
        assert_eq!(
            sc.describe(&ht),
            vec!["hearthis.at link: the track, or every track of the playlist"]
        );
        assert_eq!(
            sc.describe(&songs),
            vec!["Each of the 2 songs of Friday, on SoundCloud"]
        );
    }

    #[test]
    fn describes_browsing() {
        let lists = SourceQuery {
            kind: QueryKind::Playlist,
            ..Default::default()
        };
        let mut yt = YtDlp::new(Kind::YouTube);
        assert!(yt.describe(&lists)[0].contains("Use my browser's sign-in"));
        assert!(yt.start(&lists).is_err());
        yt.signin.set(signin::State::SignedIn("safari".into()));
        assert!(yt.describe(&lists)[0].starts_with("Your Liked Music"));
        let mut sc = YtDlp::new(Kind::SoundCloud);
        assert!(sc.describe(&lists)[0].contains("SoundCloud profile"));
        sc.profile = browse::profile("dj-x");
        assert_eq!(sc.describe(&lists), vec!["Your likes and sets"]);
        let named = SourceQuery {
            text: "edits".into(),
            kind: QueryKind::Playlist,
            ..Default::default()
        };
        assert_eq!(sc.describe(&named), vec!["Your lists called edits"]);
    }

    #[test]
    fn soundcloud_has_no_deno_setting() {
        let keys = |k| {
            YtDlp::new(k)
                .settings()
                .iter()
                .map(|s| s.key)
                .collect::<Vec<_>>()
        };
        assert!(keys(Kind::YouTube).contains(&"deno"));
        assert!(!keys(Kind::SoundCloud).contains(&"deno"));
    }

    #[test]
    fn puts_both_sites_together() {
        use opendj_plugins::source::Found;
        let site = |items: usize, done: bool, error: Option<&str>| -> Shared {
            let s: Shared = Default::default();
            {
                let mut r = s.lock().unwrap();
                r.items = (0..items)
                    .map(|i| Found {
                        key: i.to_string(),
                        ..Default::default()
                    })
                    .collect();
                r.done = done;
                r.error = error.map(str::to_string);
            }
            s
        };
        let snap = snapshot(&[
            (Site::YouTube, site(3, true, None)),
            (Site::SoundCloud, site(1, false, None)),
        ]);
        assert_eq!(snap.items.len(), 4);
        assert!(!snap.done);
        assert_eq!(snap.note, "3 on YouTube");
        let snap = snapshot(&[
            (Site::YouTube, site(0, true, Some("bot check"))),
            (Site::SoundCloud, site(2, true, None)),
        ]);
        assert!(snap.done);
        assert_eq!(snap.note, "2 on SoundCloud · YouTube failed: bot check");
    }

    #[test]
    fn counts_songs_found() {
        use opendj_plugins::source::Found;
        let s: Shared = Default::default();
        {
            let mut r = s.lock().unwrap();
            r.songs = 3;
            r.looked_up = 2;
            let f = |g: &str| Found {
                group: g.into(),
                ..Default::default()
            };
            r.items = vec![f("1. A – B"), f("1. A – B"), f("2. C – D")];
        }
        assert_eq!(songs_snapshot(&s).note, "2 of 3 looked up");
        {
            let mut r = s.lock().unwrap();
            r.looked_up = 3;
            r.done = true;
        }
        let snap = songs_snapshot(&s);
        assert!(snap.done);
        assert_eq!(snap.note, "2 of 3 found");
        assert_eq!(snap.items.len(), 3);
    }
}
