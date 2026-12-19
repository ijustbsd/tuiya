use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{Event as TermEvent, EventStream, KeyCode, KeyEvent, KeyModifiers};
use rand::Rng;
use ratatui::DefaultTerminal;
use ratatui::widgets::TableState;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

use crate::api::models::{SearchPage, Track, WaveBatch, WaveChoices, WaveSettings};
use crate::api::wave::{self, Event, FeedbackQueue, WaveOrigin, WaveSession};
use crate::api::{ChangeReason, Client, playback_report};
use crate::audio::Audio;
use crate::cache;
use crate::config::{Config, Preferences};
use crate::settings::{Action, Settings};
use crate::stream::TrackSource;
use crate::ui;
use crate::wave_settings::{Action as WaveSettingsAction, WaveSettingsDialog};

/// Poll audio and media controls even when the screen is unchanged.
const AUDIO_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How many tracks before the end of the queue we ask the wave for more.
const WAVE_REFILL_MARGIN: usize = 2;
/// How many results before the end of the list we fetch the next search page.
const SEARCH_REFILL_MARGIN: usize = 5;
const SEEK_STEP: i64 = 5;
const VOLUME_STEP: f32 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Wave,
    Likes,
    Search,
}

/// Which part of the main screen receives navigation keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Sidebar,
    Content,
}

/// The responsive layout selected by the renderer for the current terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Wide,
    Compact,
    Minimal,
}

#[derive(Debug, Clone)]
pub struct SidebarState {
    pub selected: usize,
    pub wide_visible: bool,
    pub overlay_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
    expires_at: Option<Instant>,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            selected: 0,
            wide_visible: true,
            overlay_open: false,
        }
    }
}

impl SidebarState {
    fn move_selection(&mut self, delta: isize) {
        self.selected = (self.selected as isize + delta).clamp(0, 2) as usize;
    }

    fn selected_view(&self) -> View {
        match self.selected {
            0 => View::Wave,
            1 => View::Likes,
            _ => View::Search,
        }
    }
}

// Playback queues still use this name internally. Keeping the alias makes the
// view migration independent from the audio and media-control code.
pub type Tab = View;

/// A track list with a separate cursor (what is highlighted) and current
/// entry (what is playing) — they move independently so you can browse
/// while something plays.
#[derive(Debug)]
pub struct Queue {
    pub tracks: Vec<Track>,
    pub cursor: usize,
    pub playing: Option<usize>,
    /// What to show instead of an empty list: "Loading…" or a reason.
    pub placeholder: String,
    /// Kept between frames, otherwise the list jumps around when scrolling.
    pub state: TableState,
}

impl Default for Queue {
    fn default() -> Self {
        Queue {
            tracks: Vec::new(),
            cursor: 0,
            playing: None,
            placeholder: "Loading…".to_string(),
            state: TableState::default(),
        }
    }
}

impl Queue {
    fn move_cursor(&mut self, delta: isize) {
        if self.tracks.is_empty() {
            return;
        }
        let last = self.tracks.len() - 1;
        let next = self.cursor as isize + delta;
        self.cursor = next.clamp(0, last as isize) as usize;
    }
}

/// What is playing right now.
#[derive(Debug, Clone)]
pub struct Playing {
    pub tab: Tab,
    pub index: usize,
    pub track: Track,
    pub epoch: u64,
    /// Set on actual playback, not when a new track is selected or loaded paused.
    pub started_at: Option<String>,
}

/// Results from background tasks land here.
pub enum Message {
    Wave {
        generation: u64,
        result: Result<WaveBatch>,
    },
    WaveChoices(Result<WaveChoices>),
    Likes(Result<(Vec<Track>, HashSet<String>)>),
    Search {
        generation: u64,
        result: Result<SearchPage>,
    },
    Ready {
        epoch: u64,
        source: TrackSource,
    },
    Failed {
        epoch: u64,
        error: String,
    },
    LikeChanged {
        track_id: String,
        liked: bool,
    },
    Notice(String),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Media(crate::media::Event),
}

pub struct App {
    api: Arc<Client>,
    audio: Audio,
    cache_dir: PathBuf,
    cache_limit: u64,

    pub view: View,
    pub focus: Focus,
    pub layout_mode: LayoutMode,
    pub sidebar: SidebarState,
    pub wave: Queue,
    pub likes: Queue,
    pub search: Queue,
    pub search_input: String,
    pub search_editing: bool,
    /// The query that produced the current results — the input can differ.
    pub search_query: String,
    pub liked: HashSet<String>,
    pub playing: Option<Playing>,
    pub notice: Option<Notice>,
    pub shuffle: bool,
    pub volume: f32,
    pub loading_track: bool,
    pub wave_settings: Option<WaveSettings>,
    pub wave_choices: Option<WaveChoices>,
    pub wave_settings_dialog: Option<WaveSettingsDialog>,
    pub help_open: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pause_on_load: bool,
    /// Preferences last saved through the settings dialog.
    preferences: Preferences,
    pub settings: Option<Settings>,

    wave_session: Option<Arc<WaveSession>>,
    wave_started: bool,
    wave_last_played: Option<usize>,
    wave_requested: bool,
    wave_feedbacks: Arc<FeedbackQueue>,
    play_reports: tokio::task::JoinSet<()>,
    wave_generation: u64,
    /// The wave ran dry: play as soon as the next batch arrives.
    wave_autoplay_pending: bool,

    search_next_page: u32,
    search_last_page: bool,
    search_requested: bool,
    search_generation: u64,

    epoch: u64,
    should_quit: bool,
    tx: mpsc::UnboundedSender<Message>,
    rx: mpsc::UnboundedReceiver<Message>,
}

impl App {
    pub fn new(
        api: Arc<Client>,
        audio: Audio,
        cache_dir: PathBuf,
        preferences: Preferences,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let volume = audio.state().volume;
        App {
            api,
            audio,
            cache_dir,
            cache_limit: preferences.cache_limit_mb.saturating_mul(1024 * 1024),
            view: View::Wave,
            focus: Focus::Content,
            layout_mode: LayoutMode::Wide,
            sidebar: SidebarState::default(),
            wave: Queue::default(),
            likes: Queue::default(),
            search: Queue {
                placeholder: "Type a query and press Enter".to_string(),
                ..Queue::default()
            },
            search_input: String::new(),
            search_editing: false,
            liked: HashSet::new(),
            playing: None,
            notice: Some(Notice {
                kind: NoticeKind::Info,
                text: "Starting the wave…".to_string(),
                expires_at: None,
            }),
            shuffle: false,
            volume,
            loading_track: false,
            wave_settings: None,
            wave_choices: None,
            wave_settings_dialog: None,
            help_open: false,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            pause_on_load: false,
            preferences,
            settings: None,
            wave_session: None,
            wave_started: false,
            wave_last_played: None,
            wave_requested: false,
            wave_feedbacks: Arc::default(),
            play_reports: Default::default(),
            wave_generation: 0,
            wave_autoplay_pending: false,
            search_query: String::new(),
            search_next_page: 0,
            search_last_page: false,
            search_requested: false,
            search_generation: 0,
            epoch: 0,
            should_quit: false,
            tx,
            rx,
        }
    }

    fn set_notice(&mut self, kind: NoticeKind, text: impl Into<String>) {
        let expires_at = match kind {
            NoticeKind::Info | NoticeKind::Success => Some(Instant::now() + Duration::from_secs(3)),
            NoticeKind::Error => None,
        };
        self.notice = Some(Notice {
            kind,
            text: text.into(),
            expires_at,
        });
    }

    fn expire_notice(&mut self) {
        if self
            .notice
            .as_ref()
            .and_then(|notice| notice.expires_at)
            .is_some_and(|expires_at| Instant::now() >= expires_at)
        {
            self.notice = None;
        }
    }

    pub async fn run(mut self, mut terminal: DefaultTerminal) -> Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let media = match crate::media::Session::new(self.tx.clone()) {
            Ok(media) => Some(media),
            Err(error) => {
                self.set_notice(
                    NoticeKind::Error,
                    format!("System media controls unavailable: {error:#}"),
                );
                None
            }
        };
        self.load_likes();
        self.load_wave_choices();
        self.start_wave(false);

        let mut ticker = tokio::time::interval(AUDIO_POLL_INTERVAL);
        let mut events = EventStream::new();
        let mut renderer = ui::Renderer::default();

        while !self.should_quit {
            let force_redraw = tokio::select! {
                _ = ticker.tick() => {
                    self.expire_notice();
                    self.poll_audio();
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if let Some(media) = &media {
                        media.update(&self);
                    }
                    false
                }
                Some(Ok(event)) = events.next() => {
                    match event {
                        TermEvent::Key(key) => self.on_key(key),
                        TermEvent::Resize(_, _) => {}
                        _ => continue,
                    }
                    true
                }
                Some(message) = self.rx.recv() => {
                    self.on_message(message);
                    true
                },
            };
            renderer.draw(&mut terminal, &mut self, force_redraw)?;
        }

        self.finish_playing(ChangeReason::OtherTrack);
        self.audio.stop();
        // Give the last track a chance to reach the server without trapping
        // the user in the terminal if the connection has gone away.
        tokio::time::timeout(Duration::from_secs(3), async {
            if !self.wave_feedbacks.is_empty() {
                self.wave_feedbacks
                    .send(async |sessions| self.api.flush_wave(sessions).await)
                    .await?;
            }
            while self.play_reports.join_next().await.is_some() {}
            Ok(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("timed out sending final playback reports"))?
    }

    // --- Background loading -----------------------------------------------

    fn load_likes(&self) {
        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = async {
                let ids = api.liked_track_ids().await?;
                let liked: HashSet<String> = ids.iter().cloned().collect();
                let tracks = api.tracks_meta(&ids).await?;
                Ok((tracks, liked))
            }
            .await;
            let _ = tx.send(Message::Likes(result));
        });
    }

    fn load_wave_choices(&self) {
        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        let current = self.wave_settings.clone().unwrap_or_default();
        tokio::spawn(async move {
            let _ = tx.send(Message::WaveChoices(api.wave_choices(&current).await));
        });
    }

    fn start_wave(&mut self, autoplay: bool) {
        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        let generation = self.wave_generation;
        let settings = self.wave_settings.clone();
        let feedbacks = Arc::clone(&self.wave_feedbacks);
        self.wave_requested = true;
        self.wave_autoplay_pending = autoplay;
        tokio::spawn(async move {
            let _ = tx.send(Message::Wave {
                generation,
                result: feedbacks
                    .send(async |sessions| api.start_wave(settings.as_ref(), sessions).await)
                    .await,
            });
        });
    }

    /// The ordinary web queue ends at the first unplayed recommendation after
    /// the current/last played entry, not at the end of the prefetched list.
    fn rotor_queue(&self, current: usize) -> Vec<String> {
        let end = self
            .wave_last_played
            .unwrap_or(current)
            .max(current)
            .saturating_add(2)
            .min(self.wave.tracks.len());
        let mut ids: Vec<_> = self.wave.tracks[..end]
            .iter()
            .rev()
            .filter(|t| !t.is_ugc())
            .take(100)
            .map(Track::radio_id)
            .collect();
        ids.reverse();
        ids
    }

    fn request_more_wave(&mut self, current: usize) {
        if self.wave_requested {
            return;
        }
        let queue = self.rotor_queue(current);
        let Some(session) = self.wave_session.clone() else {
            return;
        };
        self.wave_requested = true;

        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        let generation = self.wave_generation;
        let feedbacks = Arc::clone(&self.wave_feedbacks);
        tokio::spawn(async move {
            let _ = tx.send(Message::Wave {
                generation,
                result: feedbacks
                    .send(async |sessions| {
                        api.wave_tracks(&session.session_id, &queue, sessions).await
                    })
                    .await,
            });
        });
    }

    /// Fetch the next page of the current query. A new query resets the
    /// results and starts from page zero; paging just appends.
    fn run_search(&mut self) {
        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        let generation = self.search_generation;
        let query = self.search_query.clone();
        let page = self.search_next_page;
        self.search_requested = true;
        tokio::spawn(async move {
            let _ = tx.send(Message::Search {
                generation,
                result: api.search(&query, page).await,
            });
        });
    }

    fn submit_search(&mut self) {
        self.search_editing = false;
        let query = self.search_input.trim().to_string();
        if query.is_empty() || (query == self.search_query && !self.search.tracks.is_empty()) {
            return;
        }
        self.search_query = query;
        self.search_generation += 1;
        self.search = Queue {
            placeholder: "Searching…".to_string(),
            ..Queue::default()
        };
        self.search_next_page = 0;
        self.search_last_page = false;
        self.run_search();
    }

    fn request_more_search(&mut self) {
        if self.search_requested || self.search_last_page || self.search_query.is_empty() {
            return;
        }
        self.run_search();
    }

    /// Browsing near the end of the results pulls in the next page.
    fn maybe_extend_search(&mut self) {
        if self.view == View::Search
            && self.search.cursor + SEARCH_REFILL_MARGIN >= self.search.tracks.len()
        {
            self.request_more_search();
        }
    }

    /// Open a track and report that it is ready to play.
    ///
    /// With streaming on this comes back after a fraction of the file, so the
    /// gap between pressing a key and hearing sound stays under a second.
    fn fetch_track(&self, track_id: String, epoch: u64) {
        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        let cache_dir = self.cache_dir.clone();
        let streaming = self.preferences.streaming;
        tokio::spawn(async move {
            match cache::open_track(api, cache_dir, &track_id, streaming).await {
                Ok(source) => {
                    let _ = tx.send(Message::Ready { epoch, source });
                }
                Err(e) => {
                    let _ = tx.send(Message::Failed {
                        epoch,
                        error: format!("{e:#}"),
                    });
                }
            }
        });
    }

    /// Quietly pull the next track into the cache while this one plays.
    fn prefetch(&self, tab: Tab, index: usize) {
        let queue = self.queue(tab);
        let Some(track) = queue.tracks.get(index + 1) else {
            return;
        };
        let track_id = track.id.clone();
        let api = Arc::clone(&self.api);
        let cache_dir = self.cache_dir.clone();
        tokio::spawn(async move {
            let _ = cache::ensure_track(&api, &cache_dir, &track_id).await;
        });
    }

    // --- Playback ---------------------------------------------------------

    pub fn queue(&self, tab: Tab) -> &Queue {
        match tab {
            Tab::Wave => &self.wave,
            Tab::Likes => &self.likes,
            Tab::Search => &self.search,
        }
    }

    pub fn queue_mut(&mut self, tab: Tab) -> &mut Queue {
        match tab {
            Tab::Wave => &mut self.wave,
            Tab::Likes => &mut self.likes,
            Tab::Search => &mut self.search,
        }
    }

    /// The nearest playable track at or after `start`.
    ///
    /// The wave only moves forward while fixed lists wrap around, hence the
    /// two branches. Note this iterates rather than recurses: a run of
    /// unavailable tracks must not pile up the stack.
    fn next_available(&self, tab: Tab, start: usize) -> Option<usize> {
        let tracks = &self.queue(tab).tracks;
        let len = tracks.len();
        if len == 0 {
            return None;
        }
        match tab {
            Tab::Wave => (start..len).find(|&i| tracks[i].available),
            Tab::Likes | Tab::Search => (0..len)
                .map(|offset| (start + offset) % len)
                .find(|&i| tracks[i].available),
        }
    }

    fn play_index(&mut self, tab: Tab, index: usize) {
        let Some(index) = self.next_available(tab, index) else {
            self.set_notice(NoticeKind::Info, "No playable tracks left");
            return;
        };
        let Some(track) = self.queue(tab).tracks.get(index).cloned() else {
            return;
        };

        let leaving_wave =
            self.playing.as_ref().is_some_and(|p| p.tab == Tab::Wave) && tab != Tab::Wave;
        self.finish_playing(ChangeReason::OtherTrack);
        if leaving_wave {
            self.flush_wave();
        }
        self.wave_autoplay_pending = false;
        self.epoch += 1;
        let epoch = self.epoch;

        // There must be exactly one ▶ marker — clear the other tabs'.
        self.wave.playing = None;
        self.likes.playing = None;
        self.search.playing = None;
        self.queue_mut(tab).playing = Some(index);
        self.loading_track = true;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.pause_on_load = false;
        }
        self.set_notice(NoticeKind::Info, format!("Loading \"{}\"…", track.label()));
        self.playing = Some(Playing {
            tab,
            index,
            track: track.clone(),
            epoch,
            started_at: None,
        });

        self.fetch_track(track.id, epoch);

        if tab == Tab::Search && index + SEARCH_REFILL_MARGIN >= self.search.tracks.len() {
            self.request_more_search();
        }
    }

    /// Move to the track after `index` on the `tab` tab.
    fn advance(&mut self, tab: Tab, index: usize) {
        match tab {
            Tab::Wave => match self.next_available(Tab::Wave, index + 1) {
                Some(next) => {
                    if index + WAVE_REFILL_MARGIN >= self.wave.tracks.len() {
                        self.request_more_wave(index);
                    }
                    self.play_index(Tab::Wave, next);
                }
                None => {
                    // The audio keeps reporting `ended` until a new track
                    // starts; drop the finished track so poll_audio does not
                    // re-report it on every tick while the refill is in flight.
                    self.playing = None;
                    self.wave.playing = None;
                    self.loading_track = false;
                    self.audio.stop();
                    self.wave_autoplay_pending = true;
                    self.set_notice(NoticeKind::Info, "The wave is picking the next tracks…");
                    self.request_more_wave(index);
                }
            },
            Tab::Likes | Tab::Search => {
                let queue = self.queue(tab);
                if queue.tracks.is_empty() {
                    return;
                }
                let next = if tab == Tab::Likes && self.shuffle {
                    rand::rng().random_range(0..queue.tracks.len())
                } else {
                    (index + 1) % queue.tracks.len()
                };
                self.play_index(tab, next);
            }
        }
    }

    fn flush_wave(&self) {
        if self.wave_feedbacks.is_empty() {
            return;
        }
        let feedbacks = Arc::clone(&self.wave_feedbacks);
        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Err(error) = feedbacks
                .send(async |sessions| api.flush_wave(sessions).await)
                .await
            {
                let _ = tx.send(Message::Notice(format!("Wave feedback pending: {error:#}")));
            }
        });
    }

    /// Consume the outgoing play once, whether changed by the decoder, the
    /// keyboard or system controls. Merely loading a track is not a play.
    fn finish_playing(&mut self, reason: ChangeReason) {
        let Some(playing) = self.playing.take() else {
            return;
        };
        let Some(started_at) = playing.started_at else {
            return;
        };
        let track = playing.track;
        let audio = self.audio.state();
        let played = audio.played.as_secs_f64();
        let length = track.duration.as_secs_f64();
        let play = playback_report(
            &track,
            started_at,
            played,
            audio.position.as_secs_f64(),
            reason,
        );
        if let Some(origin) = &track.wave_origin
            && !track.is_ugc()
        {
            let track_id = track.radio_id();
            let event = if reason == ChangeReason::Finish {
                Event::TrackFinished {
                    track_id,
                    total_played_seconds: played,
                    track_length_seconds: (length > 0.0).then_some(length),
                }
            } else {
                Event::Skip {
                    track_id,
                    total_played_seconds: played,
                }
            };
            self.wave_feedbacks.push(origin, event);
        }
        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        while self.play_reports.try_join_next().is_some() {}
        self.play_reports.spawn(async move {
            if let Err(error) = api.play(&play).await {
                let _ = tx.send(Message::Notice(format!("Playback history: {error:#}")));
            }
        });
    }

    fn next_track(&mut self, skipped: bool) {
        let Some(playing) = self.playing.as_ref() else {
            return;
        };
        let (tab, index) = (playing.tab, playing.index);
        self.finish_playing(if skipped {
            ChangeReason::Skip
        } else {
            ChangeReason::Finish
        });
        self.advance(tab, index);
    }

    fn previous_track(&mut self) {
        let Some(playing) = self.playing.clone() else {
            return;
        };
        if playing.index == 0 {
            self.set_notice(NoticeKind::Info, "This is the first track in the queue");
            return;
        }
        self.finish_playing(ChangeReason::BackSkip);
        self.play_index(playing.tab, playing.index - 1);
    }

    fn wave_track_started(&mut self, track: &Track, index: usize) {
        if let Some(origin) = &track.wave_origin {
            self.wave_last_played = Some(self.wave_last_played.unwrap_or(index).max(index));
            if !self.wave_started {
                self.wave_feedbacks
                    .push(origin, Event::RadioStarted { from: wave::FROM });
                self.wave_started = true;
            }
            if !track.is_ugc() {
                self.wave_feedbacks.push(
                    origin,
                    Event::TrackStarted {
                        track_id: track.radio_id(),
                    },
                );
            }
        }
    }

    /// Once per tick, check whether the track ended on its own.
    fn poll_audio(&mut self) {
        let state = self.audio.state();
        self.volume = state.volume;

        let Some(playing) = self.playing.clone() else {
            return;
        };
        if state.epoch != playing.epoch {
            return;
        }

        if let Some(notice) = self.audio.take_notice() {
            self.set_notice(NoticeKind::Info, notice);
        }

        if let Some(error) = state.error {
            self.set_notice(
                NoticeKind::Error,
                format!("Cannot play \"{}\": {error}", playing.track.label()),
            );
            self.loading_track = false;
            // One broken file is no reason to stop everything.
            self.advance(playing.tab, playing.index);
            return;
        }

        if (state.loaded || state.ended) && playing.started_at.is_none() {
            self.loading_track = false;
            if state.paused {
                return;
            }
            self.notice = None;
            if let Some(current) = self.playing.as_mut() {
                current.started_at = Some(wave::timestamp());
            }
            self.wave_track_started(&playing.track, playing.index);
            self.prefetch(playing.tab, playing.index);

            let directory = self.cache_dir.clone();
            let limit = self.cache_limit;
            let keep = playing.track.id.clone();
            let events = self.tx.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(error) = cache::prune(&directory, limit, Some(keep.as_str())) {
                    let _ = events.send(Message::Notice(format!("Cannot trim the cache: {error}")));
                }
            });
        }

        if state.ended {
            self.next_track(false);
        }
    }

    // --- Messages from background tasks -----------------------------------

    fn on_message(&mut self, message: Message) {
        match message {
            Message::Wave {
                generation,
                result: Ok(batch),
            } if generation == self.wave_generation => {
                self.wave_requested = false;
                if self
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.kind == NoticeKind::Info)
                {
                    self.notice = None;
                }
                if let Some(id) = batch.session_id
                    && self
                        .wave_session
                        .as_ref()
                        .is_none_or(|s| s.session_id != id)
                {
                    self.wave_session = Some(Arc::new(WaveSession {
                        session_id: id,
                        seeds: self.wave_settings.clone().unwrap_or_default().seeds,
                    }));
                    self.wave_started = false;
                }
                let origin = self.wave_session.as_ref().map(|session| {
                    Arc::new(WaveOrigin {
                        session: Arc::clone(session),
                        batch_id: batch.batch_id,
                    })
                });
                let was_empty = self.wave.tracks.is_empty();
                let resume_from = self.wave.tracks.len();
                self.wave
                    .tracks
                    .extend(batch.tracks.into_iter().map(|mut track| {
                        track.wave_origin = origin.clone();
                        track
                    }));

                if self.wave_autoplay_pending && !self.wave.tracks.is_empty() {
                    self.wave_autoplay_pending = false;
                    let start = if was_empty { 0 } else { resume_from };
                    if was_empty {
                        self.wave.cursor = 0;
                    }
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let paused = self.pause_on_load;
                    self.play_index(Tab::Wave, start);
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    {
                        self.pause_on_load = paused;
                    }
                }
            }
            Message::Wave {
                generation,
                result: Err(e),
            } if generation == self.wave_generation => {
                self.wave_requested = false;
                let reason = format!("{e:#}");
                if self.wave.tracks.is_empty() {
                    self.wave.placeholder = format!("The wave is not answering: {reason}");
                }
                self.set_notice(
                    NoticeKind::Error,
                    format!("The wave is not answering: {reason}"),
                );
            }
            Message::Wave { .. } => {}
            Message::WaveChoices(Ok(choices)) => {
                if self.wave_settings.is_none() {
                    self.wave_settings = Some(WaveSettings::default());
                }
                self.wave_choices = Some(choices);
            }
            // Tuning is optional. A failure leaves the default Wave available
            // without exposing an incomplete settings dialog.
            Message::WaveChoices(Err(_)) => {}
            Message::Likes(Ok((tracks, liked))) => {
                self.likes.tracks = tracks;
                self.liked = liked;
                self.likes.placeholder = "Nothing liked yet".to_string();
                self.set_notice(
                    NoticeKind::Success,
                    format!("{} liked tracks", self.likes.tracks.len()),
                );
            }
            Message::Likes(Err(e)) => {
                let reason = format!("{e:#}");
                self.likes.placeholder = format!("Liked tracks failed to load: {reason}");
                self.set_notice(
                    NoticeKind::Error,
                    format!("Liked tracks failed to load: {reason}"),
                );
            }
            Message::Search {
                generation,
                result: Ok(page),
            } if generation == self.search_generation => {
                self.search_requested = false;
                self.search_next_page += 1;
                self.search_last_page = page.last_page;
                self.search.tracks.extend(page.tracks);
                if self.search.tracks.is_empty() && self.search_last_page {
                    self.search.placeholder = "Nothing found".to_string();
                }
            }
            Message::Search {
                generation,
                result: Err(e),
            } if generation == self.search_generation => {
                self.search_requested = false;
                let reason = format!("{e:#}");
                if self.search.tracks.is_empty() {
                    self.search.placeholder = format!("Search failed: {reason}");
                }
                self.set_notice(NoticeKind::Error, format!("Search failed: {reason}"));
            }
            Message::Search { .. } => {}
            Message::Ready { epoch, source } => {
                if let Some(playing) = self.playing.as_ref()
                    && playing.epoch == epoch
                {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let paused = self.pause_on_load;
                    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                    let paused = false;
                    self.audio
                        .play(source, epoch, playing.track.duration, paused);
                }
            }
            Message::Failed { epoch, error } => {
                let stale = self.playing.as_ref().is_none_or(|p| p.epoch != epoch);
                if stale {
                    return;
                }
                self.loading_track = false;
                self.set_notice(NoticeKind::Error, format!("Track download failed: {error}"));
                // A single failed track must not stall the wave.
                if let Some(playing) = self.playing.clone() {
                    self.advance(playing.tab, playing.index);
                }
            }
            Message::LikeChanged { track_id, liked } => {
                if liked {
                    self.liked.insert(track_id);
                    self.set_notice(NoticeKind::Success, "Liked");
                } else {
                    self.liked.remove(&track_id);
                    self.set_notice(NoticeKind::Success, "Like removed");
                }
            }
            Message::Notice(text) => self.set_notice(NoticeKind::Error, text),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Message::Media(event) => self.on_media(event),
        }
    }

    // --- Keyboard ---------------------------------------------------------

    fn on_key(&mut self, key: KeyEvent) {
        if !key.kind.is_press() {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        if self.help_open {
            if matches!(
                key.code,
                KeyCode::Char('?') | KeyCode::F(1) | KeyCode::Char('q') | KeyCode::Esc
            ) {
                self.help_open = false;
            }
            return;
        }

        if let Some(settings) = &mut self.settings {
            match settings.on_key(key) {
                Action::Cancel => self.settings = None,
                Action::Save => self.save_settings(),
                Action::None => {}
            }
            return;
        }

        if let Some(dialog) = &mut self.wave_settings_dialog {
            match dialog.on_key(key) {
                WaveSettingsAction::Cancel => self.wave_settings_dialog = None,
                WaveSettingsAction::Apply => self.apply_wave_settings(),
                WaveSettingsAction::None => {}
            }
            return;
        }

        if self.search_editing {
            match key.code {
                KeyCode::Esc => self.search_editing = false,
                KeyCode::Enter => self.submit_search(),
                KeyCode::Backspace => {
                    self.search_input.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.search_input.push(c);
                }
                _ => {}
            }
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('b') {
            self.toggle_sidebar();
            return;
        }

        if self.focus == Focus::Sidebar {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    self.sidebar.move_selection(1);
                    return;
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.sidebar.move_selection(-1);
                    return;
                }
                KeyCode::Enter => {
                    let tab = self.sidebar.selected_view();
                    self.activate_tab(tab);
                    self.focus = Focus::Content;
                    self.sidebar.overlay_open = false;
                    return;
                }
                KeyCode::Esc if self.layout_mode != LayoutMode::Wide => {
                    self.sidebar.overlay_open = false;
                    self.focus = Focus::Content;
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Char('?') | KeyCode::F(1) => self.help_open = true,
            KeyCode::Char('o') => {
                let mut preferences = self.preferences.clone();
                preferences.volume = self.volume;
                self.settings = Some(Settings::new(preferences));
            }
            KeyCode::Char('w') if self.view == View::Wave => {
                if let (Some(settings), Some(choices)) = (&self.wave_settings, &self.wave_choices) {
                    self.wave_settings_dialog =
                        Some(WaveSettingsDialog::new(settings.clone(), choices.clone()));
                }
            }
            KeyCode::Char('R') if self.view == View::Wave && self.wave_is_custom() => {
                self.reset_wave_settings();
            }
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Tab | KeyCode::BackTab => self.toggle_focus(),
            KeyCode::Char('1') => self.activate_tab(Tab::Wave),
            KeyCode::Char('2') => self.activate_tab(Tab::Likes),
            KeyCode::Char('3') => self.activate_tab(Tab::Search),
            KeyCode::Char('/') if self.view == View::Search => self.search_editing = true,
            KeyCode::Char('j') | KeyCode::Down => {
                self.queue_mut(self.view).move_cursor(1);
                self.maybe_extend_search();
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.queue_mut(self.view).move_cursor(-1);
                self.maybe_extend_search();
            }
            KeyCode::PageDown => {
                self.queue_mut(self.view).move_cursor(10);
                self.maybe_extend_search();
            }
            KeyCode::PageUp => {
                self.queue_mut(self.view).move_cursor(-10);
                self.maybe_extend_search();
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.queue_mut(self.view).cursor = 0;
                self.maybe_extend_search();
            }
            KeyCode::End | KeyCode::Char('G') => {
                let queue = self.queue_mut(self.view);
                queue.cursor = queue.tracks.len().saturating_sub(1);
                self.maybe_extend_search();
            }
            KeyCode::Enter => {
                let (tab, index) = (self.view, self.queue(self.view).cursor);
                self.play_index(tab, index);
            }
            KeyCode::Char(' ') => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    self.pause_on_load = !self.pause_on_load;
                    self.audio.set_paused(self.pause_on_load);
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                self.audio.toggle_pause();
            }
            KeyCode::Char('n') => self.next_track(true),
            KeyCode::Char('b') => self.previous_track(),
            KeyCode::Right => self.audio.seek_by(SEEK_STEP as f64),
            KeyCode::Left => self.audio.seek_by(-SEEK_STEP as f64),
            KeyCode::Char('+') | KeyCode::Char('=') => self.nudge_volume(VOLUME_STEP),
            KeyCode::Char('-') | KeyCode::Char('_') => self.nudge_volume(-VOLUME_STEP),
            KeyCode::Char('l') => self.toggle_like(),
            KeyCode::Char('s') => {
                self.shuffle = !self.shuffle;
                let message = if self.shuffle {
                    "Shuffling liked tracks"
                } else {
                    "Playing liked tracks in order"
                };
                self.set_notice(NoticeKind::Info, message);
            }
            KeyCode::Char('r') => {
                self.set_notice(NoticeKind::Info, "Refreshing liked tracks…");
                self.likes.placeholder = "Loading…".to_string();
                self.load_likes();
            }
            _ => {}
        }
    }

    fn save_settings(&mut self) {
        let values = self.settings.as_ref().expect("settings are open").values();
        let result = values.and_then(|values| {
            Config::save_preferences(&values)?;
            Ok(values)
        });
        let values = match result {
            Ok(values) => values,
            Err(error) => {
                self.settings.as_mut().expect("settings are open").error =
                    Some(format!("{error:#}"));
                return;
            }
        };
        let quality_changed = self.preferences.quality != values.quality;
        Arc::make_mut(&mut self.api).set_quality(&values.quality);
        self.cache_limit = values.cache_limit_mb * 1024 * 1024;
        self.volume = values.volume;
        self.audio.set_volume(values.volume);
        self.preferences = values;
        self.settings = None;
        self.set_notice(NoticeKind::Success, "Settings saved");
        if quality_changed && let Some(playing) = &self.playing {
            self.prefetch(playing.tab, playing.index);
        }
        let directory = self.cache_dir.clone();
        let limit = self.cache_limit;
        let keep = self.playing.as_ref().map(|p| p.track.id.clone());
        let events = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = cache::prune(&directory, limit, keep.as_deref()) {
                let _ = events.send(Message::Notice(format!("Cannot trim the cache: {error}")));
            }
        });
    }

    fn apply_wave_settings(&mut self) {
        let settings = self
            .wave_settings_dialog
            .take()
            .expect("Wave settings are open")
            .selected_settings();
        if self.wave_settings.as_ref() == Some(&settings) {
            self.set_notice(NoticeKind::Info, "Wave settings unchanged");
            return;
        }
        self.restart_wave_with(settings);
    }

    fn reset_wave_settings(&mut self) {
        self.restart_wave_with(WaveSettings::default());
    }

    fn restart_wave_with(&mut self, settings: WaveSettings) {
        let autoplay = self
            .playing
            .as_ref()
            .is_some_and(|playing| playing.tab == Tab::Wave);
        if autoplay {
            self.finish_playing(ChangeReason::OtherTrack);
            self.audio.stop();
            self.loading_track = false;
        }
        self.wave_settings = Some(settings);
        self.wave_choices = None;
        self.wave_generation += 1;
        self.wave = Queue::default();
        self.wave_session = None;
        self.wave_started = false;
        self.wave_last_played = None;
        self.wave_requested = false;
        self.set_notice(NoticeKind::Info, "Starting a new Wave session…");
        self.start_wave(autoplay);
        self.load_wave_choices();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn on_media(&mut self, event: crate::media::Event) {
        use crate::media::Event;
        match event {
            Event::Play => {
                self.pause_on_load = false;
                if self.playing.is_some() {
                    self.audio.set_paused(false);
                } else {
                    self.play_index(self.view, self.queue(self.view).cursor);
                }
            }
            Event::Pause => {
                self.pause_on_load = true;
                self.audio.set_paused(true);
            }
            Event::Toggle => {
                if self.playing.is_some() {
                    self.pause_on_load = !self.pause_on_load;
                    self.audio.set_paused(self.pause_on_load);
                } else {
                    self.play_index(self.view, self.queue(self.view).cursor);
                }
            }
            Event::Next | Event::Previous => {
                let paused = self.pause_on_load;
                if event == Event::Next {
                    self.next_track(true);
                } else {
                    self.previous_track();
                }
                self.pause_on_load = paused;
                self.audio.set_paused(paused);
            }
            Event::Stop => {
                self.finish_playing(ChangeReason::OtherTrack);
                self.flush_wave();
                self.audio.stop();
                self.wave.playing = None;
                self.likes.playing = None;
                self.search.playing = None;
                self.loading_track = false;
                self.pause_on_load = false;
                self.wave_autoplay_pending = false;
                self.notice = None;
            }
            #[cfg(target_os = "linux")]
            Event::SeekBy(seconds) => self.audio.seek_by(seconds),
            Event::SeekTo { epoch, position } => {
                if self.playing.as_ref().is_some_and(|playing| {
                    playing.epoch == epoch && position <= playing.track.duration
                }) && self.audio.state().epoch == epoch
                {
                    self.audio.seek_to(position);
                }
            }
            #[cfg(target_os = "linux")]
            Event::SetVolume(volume) => {
                if volume.is_finite() {
                    self.volume = volume.clamp(0.0, 2.0) as f32;
                    self.audio.set_volume(self.volume);
                }
            }
            #[cfg(target_os = "linux")]
            Event::Quit => self.should_quit = true,
        }
    }

    fn activate_tab(&mut self, tab: Tab) {
        self.view = tab;
        self.sidebar.selected = match tab {
            Tab::Wave => 0,
            Tab::Likes => 1,
            Tab::Search => 2,
        };
        if tab == Tab::Search && self.search_input.is_empty() {
            self.search_editing = true;
        }
        if self.layout_mode != LayoutMode::Wide {
            self.sidebar.overlay_open = false;
        }
    }

    fn toggle_focus(&mut self) {
        match self.layout_mode {
            LayoutMode::Wide if self.sidebar.wide_visible => {
                self.focus = match self.focus {
                    Focus::Sidebar => Focus::Content,
                    Focus::Content => Focus::Sidebar,
                };
            }
            LayoutMode::Wide => self.focus = Focus::Content,
            LayoutMode::Compact | LayoutMode::Minimal => {
                if self.focus == Focus::Sidebar {
                    self.sidebar.overlay_open = false;
                    self.focus = Focus::Content;
                } else {
                    self.sidebar.overlay_open = true;
                    self.focus = Focus::Sidebar;
                }
            }
        }
    }

    fn toggle_sidebar(&mut self) {
        match self.layout_mode {
            LayoutMode::Wide => {
                self.sidebar.wide_visible = !self.sidebar.wide_visible;
                if !self.sidebar.wide_visible {
                    self.focus = Focus::Content;
                }
            }
            LayoutMode::Compact | LayoutMode::Minimal => {
                self.sidebar.overlay_open = !self.sidebar.overlay_open;
                self.focus = if self.sidebar.overlay_open {
                    Focus::Sidebar
                } else {
                    Focus::Content
                };
            }
        }
    }

    fn nudge_volume(&mut self, delta: f32) {
        self.volume = (self.volume + delta).clamp(0.0, 2.0);
        self.audio.set_volume(self.volume);
    }

    /// Likes the playing track, or the highlighted one if nothing plays.
    fn toggle_like(&mut self) {
        let track = self.playing.as_ref().map(|p| p.track.clone()).or_else(|| {
            self.queue(self.view)
                .tracks
                .get(self.queue(self.view).cursor)
                .cloned()
        });

        let Some(track) = track else { return };
        let liked = self.liked.contains(&track.id);

        let api = Arc::clone(&self.api);
        let tx = self.tx.clone();
        let track_id = track.id.clone();
        tokio::spawn(async move {
            let result = if liked {
                api.unlike(&track_id).await
            } else {
                api.like(&track_id).await
            };
            let message = match result {
                Ok(()) => Message::LikeChanged {
                    track_id,
                    liked: !liked,
                },
                Err(e) => Message::Notice(format!("Like failed: {e:#}")),
            };
            let _ = tx.send(message);
        });
    }

    // --- For the UI -------------------------------------------------------

    pub fn audio_state(&self) -> crate::audio::AudioState {
        self.audio.state()
    }

    pub fn is_liked(&self, track_id: &str) -> bool {
        self.liked.contains(track_id)
    }

    pub fn wave_is_custom(&self) -> bool {
        self.wave_settings
            .as_ref()
            .is_some_and(|settings| !settings.is_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    mod wave_http;

    fn test_app() -> App {
        App::new(
            Arc::new(Client::for_test()),
            Audio::for_test(0.8),
            PathBuf::new(),
            Preferences {
                quality: "high".into(),
                cache_limit_mb: 128,
                streaming: true,
                volume: 0.8,
            },
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    struct Screen {
        terminal: Terminal<TestBackend>,
        renderer: ui::Renderer,
    }

    impl Screen {
        fn new() -> Self {
            Self {
                terminal: Terminal::new(TestBackend::new(120, 30)).unwrap(),
                renderer: ui::Renderer::default(),
            }
        }

        fn draw(&mut self, app: &mut App, force: bool) -> bool {
            let before = self.terminal.get_frame().count();
            self.renderer.draw(&mut self.terminal, app, force).unwrap();
            self.terminal.get_frame().count() != before
        }

        fn tick(&mut self, app: &mut App) -> bool {
            app.expire_notice();
            app.poll_audio();
            self.draw(app, false)
        }

        fn row(&self, y: usize) -> String {
            let buffer = self.terminal.backend().buffer();
            let width = buffer.area().width as usize;
            buffer.content()[y * width..][..width]
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        }
    }

    fn playing_app() -> App {
        let mut app = test_app();
        app.notice = None;
        app.playing = Some(Playing {
            tab: Tab::Wave,
            index: 0,
            track: wave_track(1),
            epoch: 0,
            started_at: Some(wave::timestamp()),
        });
        app
    }

    #[test]
    fn idle_ticks_only_draw_on_track_or_loading_changes() {
        let mut screen = Screen::new();
        let mut app = playing_app();
        let playing = app.playing.take();
        assert!(screen.tick(&mut app));
        assert!(!screen.tick(&mut app));

        app.playing = playing;
        app.loading_track = true;
        assert!(screen.tick(&mut app));
        assert!(!screen.tick(&mut app));
        app.loading_track = false;
        assert!(screen.tick(&mut app));
        app.playing.as_mut().unwrap().epoch += 1;
        assert!(screen.tick(&mut app));
        app.playing = None;
        assert!(screen.tick(&mut app));
        assert!(!screen.tick(&mut app));
    }

    #[test]
    fn ticks_pick_up_delayed_pause_seek_and_notices_after_forced_draws() {
        let mut screen = Screen::new();
        let mut app = playing_app();
        assert!(screen.tick(&mut app));
        app.on_key(key(KeyCode::Char(' ')));
        assert!(screen.draw(&mut app, true));
        app.audio.update_for_test(|a| a.paused = true);
        assert!(screen.tick(&mut app));
        assert!(!screen.tick(&mut app));

        app.on_key(key(KeyCode::Right));
        assert!(screen.draw(&mut app, true));
        app.audio
            .update_for_test(|a| a.position = Duration::from_secs(5));
        assert!(screen.tick(&mut app));
        assert!(!screen.tick(&mut app));

        app.on_message(Message::Notice("Seek refused".into()));
        assert!(screen.draw(&mut app, true));
        assert!(!screen.tick(&mut app));
        app.audio
            .update_for_test(|a| a.notice = Some("Seek refused".into()));
        assert!(screen.tick(&mut app)); // Same text, different kind.
        app.set_notice(NoticeKind::Info, "Try again");
        assert!(screen.tick(&mut app));
        app.notice.as_mut().unwrap().expires_at = None;
        assert!(!screen.tick(&mut app));
        app.notice.as_mut().unwrap().expires_at = Some(Instant::now());
        assert!(screen.tick(&mut app));
        assert!(!screen.tick(&mut app));
    }

    #[test]
    fn progress_redraws_on_cell_and_second_boundaries_at_the_last_rendered_width() {
        let mut screen = Screen::new();
        let mut app = playing_app();
        // A 60-second track has 69 bar cells with the sidebar, 96 without it.
        for (ms, redraw) in [
            (0, true),
            (430, false),
            (440, true),
            (999, false),
            (1000, true),
        ] {
            app.audio.update_for_test(|a| {
                a.position = Duration::from_millis(ms);
                a.played = a.position;
                a.seek_serial += 1;
            });
            assert_eq!(screen.tick(&mut app), redraw, "{ms}ms");
        }
        app.on_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(screen.draw(&mut app, true));
        assert!(!screen.tick(&mut app));
        app.audio
            .update_for_test(|a| a.position = Duration::from_millis(1400));
        assert!(!screen.tick(&mut app));
        screen.terminal.backend_mut().resize(60, 18);
        assert!(screen.draw(&mut app, true));
        assert!(!screen.tick(&mut app));
        app.audio
            .update_for_test(|a| a.position = Duration::from_millis(1600));
        assert!(!screen.tick(&mut app));
    }

    #[test]
    fn progress_clamps_position_and_handles_a_bar_narrower_than_the_suffix() {
        let mut screen = Screen::new();
        let mut app = playing_app();
        app.audio
            .update_for_test(|a| a.position = Duration::from_secs(60));
        assert!(screen.tick(&mut app));
        app.audio
            .update_for_test(|a| a.position = Duration::from_secs(61));
        assert!(!screen.tick(&mut app));

        screen.terminal.backend_mut().resize(1, 10);
        assert!(screen.draw(&mut app, true));
        app.playing.as_mut().unwrap().track.duration = Duration::ZERO;
        assert!(screen.tick(&mut app));
        app.audio.update_for_test(|a| a.position = Duration::ZERO);
        assert!(!screen.tick(&mut app));
    }

    #[test]
    fn full_screen_dialogs_hide_ticks_until_closed() {
        let mut screen = Screen::new();
        screen.terminal.backend_mut().resize(60, 17);
        let mut app = playing_app();
        app.wave_settings = Some(WaveSettings::default());
        app.wave_choices = Some(WaveChoices {
            options: vec![WaveSettings::default()],
        });

        for (shortcut, second) in [('?', 1), ('o', 2), ('w', 3)] {
            app.on_key(key(KeyCode::Char(shortcut)));
            assert!(screen.draw(&mut app, true));
            app.audio
                .update_for_test(|a| a.position = Duration::from_secs(second));
            assert!(!screen.tick(&mut app));
            app.on_message(Message::Notice("Temporary".into()));
            assert!(screen.draw(&mut app, true));
            app.notice.as_mut().unwrap().expires_at = Some(Instant::now());
            assert!(!screen.tick(&mut app));
            assert!(app.notice.is_none());

            app.on_key(key(KeyCode::Esc));
            assert!(screen.draw(&mut app, true));
            assert!(screen.row(15).contains(&format!("00:0{second} / 01:00")));
            assert!(!screen.row(16).contains("Temporary"));
            assert!(!screen.tick(&mut app));
        }
    }

    #[test]
    fn partial_dialogs_keep_exposed_footer_and_progress_current() {
        let mut screen = Screen::new();
        let mut app = playing_app();
        screen.terminal.backend_mut().resize(60, 18);
        app.on_key(key(KeyCode::Char('o')));
        assert!(screen.draw(&mut app, true));
        app.audio
            .update_for_test(|a| a.notice = Some("Seek refused".into()));
        assert!(screen.tick(&mut app));
        assert!(screen.row(17).contains("Seek refused"));

        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('?')));
        assert!(screen.draw(&mut app, true));
        app.audio
            .update_for_test(|a| a.position = Duration::from_secs(1));
        assert!(!screen.tick(&mut app));
        screen.terminal.backend_mut().resize(60, 30);
        assert!(screen.draw(&mut app, true));
        assert!(screen.row(28).contains("00:01 / 01:00"));
        app.audio
            .update_for_test(|a| a.position = Duration::from_secs(2));
        assert!(screen.tick(&mut app));
        assert!(screen.row(28).contains("00:02 / 01:00"));
    }

    #[test]
    fn sidebar_selection_is_bounded_and_maps_to_views() {
        let mut sidebar = SidebarState::default();
        assert_eq!(sidebar.selected_view(), View::Wave);
        sidebar.move_selection(-1);
        assert_eq!(sidebar.selected, 0);
        sidebar.move_selection(1);
        assert_eq!(sidebar.selected_view(), View::Likes);
        sidebar.move_selection(1);
        assert_eq!(sidebar.selected_view(), View::Search);
        sidebar.move_selection(1);
        assert_eq!(sidebar.selected, 2);
    }

    #[test]
    fn search_view_captures_a_query_until_it_is_submitted() {
        let mut app = test_app();
        app.on_key(key(KeyCode::Char('3')));
        assert_eq!(app.view, View::Search);
        assert!(app.search_editing);

        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.search_input, "da");
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.search_input, "d");

        // Global shortcuts stay out of the input while editing.
        app.on_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.search_input, "dq");

        app.on_key(key(KeyCode::Esc));
        assert!(!app.search_editing);
        app.on_key(key(KeyCode::Char('/')));
        assert!(app.search_editing);
    }

    #[test]
    fn an_empty_query_is_not_submitted() {
        let mut app = test_app();
        app.on_key(key(KeyCode::Char('3')));
        app.on_key(key(KeyCode::Enter));
        assert!(!app.search_editing);
        assert!(!app.search_requested);
    }

    // A reactor is needed because submit_search spawns the request.
    #[tokio::test]
    async fn submitting_a_query_replaces_the_previous_results() {
        let mut app = test_app();
        app.on_key(key(KeyCode::Char('3')));
        for code in [KeyCode::Char('5'), KeyCode::Char('0')] {
            app.on_key(key(code));
        }
        app.on_key(key(KeyCode::Enter));
        assert!(!app.search_editing);
        assert!(app.search_requested);
        assert_eq!(app.search_query, "50");
        assert_eq!(app.search.placeholder, "Searching…");

        let generation = app.search_generation;
        app.on_message(Message::Search {
            generation,
            result: Ok(SearchPage {
                tracks: vec![Track {
                    id: "1".into(),
                    album_id: None,
                    wave_origin: None,
                    title: "Track".into(),
                    artists: String::new(),
                    duration: Duration::from_secs(60),
                    available: true,
                }],
                last_page: true,
            }),
        });
        assert!(!app.search_requested);
        assert_eq!(app.search.tracks.len(), 1);
        assert!(app.search_last_page);

        // A response from before the query changed arrives too late.
        app.on_key(key(KeyCode::Char('/')));
        app.on_key(key(KeyCode::Char('c')));
        app.on_key(key(KeyCode::Enter));
        app.on_message(Message::Search {
            generation,
            result: Ok(SearchPage {
                tracks: vec![],
                last_page: true,
            }),
        });
        assert!(app.search.tracks.is_empty());
        assert!(!app.search_last_page);
    }

    #[test]
    fn wide_sidebar_focuses_and_opens_a_view() {
        let mut app = test_app();
        app.layout_mode = LayoutMode::Wide;
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Sidebar);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.view, View::Likes);
        assert_eq!(app.focus, Focus::Content);
    }

    #[test]
    fn compact_navigation_uses_an_overlay_and_shortcuts_stay_direct() {
        let mut app = test_app();
        app.layout_mode = LayoutMode::Compact;
        app.on_key(key(KeyCode::Tab));
        assert!(app.sidebar.overlay_open);
        assert_eq!(app.focus, Focus::Sidebar);
        app.on_key(key(KeyCode::Esc));
        assert!(!app.sidebar.overlay_open);
        assert_eq!(app.focus, Focus::Content);

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.view, View::Likes);
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.view, View::Wave);
    }

    fn wave_track(id: usize) -> Track {
        Track {
            id: id.to_string(),
            album_id: Some("7".into()),
            wave_origin: None,
            title: "Track".into(),
            artists: String::new(),
            duration: Duration::from_secs(60),
            available: true,
        }
    }

    #[tokio::test]
    async fn skipping_wave_tracks_preserves_the_queue_and_refills_only_near_the_end() {
        let mut app = test_app();
        app.on_message(Message::Wave {
            generation: 0,
            result: Ok(WaveBatch {
                session_id: Some("session".into()),
                batch_id: Some("A".into()),
                tracks: (1..=4).map(wave_track).collect(),
            }),
        });
        app.play_index(Tab::Wave, 0);
        app.wave.cursor = 3;
        for index in 1..=3 {
            app.on_key(key(KeyCode::Char('n')));
            assert_eq!(app.wave.playing, Some(index));
            assert_eq!(app.wave.cursor, 3);
            assert_eq!(app.wave_requested, index == 3);
            assert_eq!(
                app.wave
                    .tracks
                    .iter()
                    .map(|t| t.id.as_str())
                    .collect::<Vec<_>>(),
                ["1", "2", "3", "4"]
            );
        }
        app.on_message(Message::Wave {
            generation: 0,
            result: Ok(WaveBatch {
                session_id: None,
                batch_id: Some("B".into()),
                tracks: vec![wave_track(5)],
            }),
        });
        assert_eq!(app.wave.playing, Some(3));
        assert_eq!(
            app.wave
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2", "3", "4", "5"]
        );
    }

    #[test]
    fn rotor_queue_ends_at_playback_frontier_and_keeps_at_most_100_non_ugc_ids() {
        let mut app = test_app();
        app.wave.tracks = (0..120).map(wave_track).collect();
        app.wave.tracks[103].id = "eaf13cbe-a6bc-4107-82cf-7f60d5484d2f".into();
        app.wave_last_played = Some(104);
        app.wave.cursor = 119;
        // Moving back does not erase the part of the Wave already reached.
        let ids = app.rotor_queue(1);
        assert_eq!(ids.len(), 100);
        assert_eq!(ids.first().unwrap(), "5:7");
        assert_eq!(ids.last().unwrap(), "105:7");
        assert_eq!(app.rotor_queue(119).last().unwrap(), "119:7");
    }

    // A reactor is needed because next_track spawns the play report.
    #[tokio::test]
    async fn exhausted_wave_clears_the_finished_track_once() {
        let mut app = test_app();
        let track = Track {
            id: "1".into(),
            album_id: None,
            wave_origin: Some(Arc::new(WaveOrigin {
                session: Arc::new(WaveSession {
                    session_id: "s".into(),
                    seeds: vec![],
                }),
                batch_id: Some("A".into()),
            })),
            title: "Track".into(),
            artists: String::new(),
            duration: Duration::from_secs(60),
            available: true,
        };
        app.wave.tracks = vec![track.clone()];
        app.wave.playing = Some(0);
        app.playing = Some(Playing {
            tab: Tab::Wave,
            index: 0,
            track,
            epoch: 1,
            // A track that played to the end was reported when it started.
            started_at: Some(wave::timestamp()),
        });

        let mut screen = Screen::new();
        assert!(screen.tick(&mut app));
        assert!(screen.row(2).contains('▶'));
        app.audio.update_for_test(|a| {
            a.epoch = 1;
            a.ended = true;
            a.loaded = false;
        });
        assert!(screen.tick(&mut app));
        assert!(app.playing.is_none());
        assert!(app.wave.playing.is_none());
        assert!(!screen.row(2).contains('▶'));
        assert!(screen.row(26).contains("Nothing playing"));
        assert!(app.wave_autoplay_pending);
        assert!(!app.wave_feedbacks.is_empty());

        // The audio keeps reporting `ended`; it must not be handled again.
        assert!(!screen.tick(&mut app));
        assert_eq!(app.play_reports.len(), 1);
        app.wave_feedbacks
            .send(async |sessions| {
                let payload = serde_json::to_value(sessions)?;
                let events = payload[0]["feedbacks"].as_array().unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0]["event"]["type"], "trackFinished");
                Ok(())
            })
            .await
            .unwrap();
    }

    #[test]
    fn help_captures_input_until_it_is_closed() {
        let mut app = test_app();
        app.on_key(key(KeyCode::Char('?')));
        assert!(app.help_open);
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.view, View::Wave);
        app.on_key(key(KeyCode::Esc));
        assert!(!app.help_open);
    }
}
