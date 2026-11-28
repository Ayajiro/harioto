//! 應用程式狀態與按鍵處理。

use crate::{
    audio::{AudioEvent, AudioPlayer},
    cache, cover,
    lang::{t, tf},
    loudness::{self, Measurement},
    store::Library,
    theme::Theme,
    youtube::{self, Video},
};
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    widgets::ListState,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc::UnboundedSender;

const SEEK_STEP_MS: u32 = 5_000;
const VOLUME_STEP: f32 = 0.05;
/// 狀態訊息停留多久，之後換回電台種子資訊。
const STATUS_HOLD: Duration = Duration::from_secs(8);
const SEARCH_LIMIT: usize = 30;
const RADIO_LIMIT: usize = 100;
/// 超過這個長度就先攔下來確認，通常是合輯或直播而不是單曲。
/// `--max-minutes` 改得動，給 0 就完全不攔。
pub const DEFAULT_MAX_MINUTES: u32 = 20;
/// 自動接續時最多連續跳過幾首過長的曲目。
const MAX_AUTO_SKIP: usize = 10;

pub enum Msg {
    Key(KeyEvent),
    Audio(AudioEvent),
    Results {
        title: String,
        tracks: Vec<Video>,
    },
    Radio {
        title: String,
        tracks: Vec<Video>,
        /// 真：目前這首繼續放完，電台接在後面。
        continue_current: bool,
        /// 這個電台的種子。
        seed: Video,
    },
    Ready {
        video_id: String,
        path: PathBuf,
    },
    /// 種子的風格標籤查回來了。
    SeedTags {
        video_id: String,
        tags: Vec<String>,
    },
    /// 背景抓好並解開了一首的縮圖。
    Cover {
        video_id: String,
        image: Box<cover::Image>,
    },
    /// 背景量測完一首的響度。
    Loudness {
        video_id: String,
        measurement: Measurement,
    },
    /// 外部程式透過控制通道送進來的指令，處理完要回覆。
    Control {
        control: crate::control::Control,
        reply: tokio::sync::oneshot::Sender<serde_json::Value>,
    },
    Error(String),
    /// 背景問到 crates.io 上有比這份新的版本。
    Update(String),
    /// 多媒體鍵或控制中心按下來的指令。沒有人在等回覆。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Media(crate::control::Control),
    Tick,
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    Browse,
    Search,
    NewPlaylist,
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Focus {
    Playlists,
    Tracks,
}

/// 目前右欄顯示的是搜尋結果還是某份歌單。
#[derive(Clone)]
pub enum View {
    Search,
    Playlist(String),
}

pub struct NowPlaying {
    pub video: Video,
    position_ms: u32,
    marked_at: Instant,
    pub paused: bool,
    pub buffering: bool,
}

impl NowPlaying {
    pub fn position_ms(&self) -> u32 {
        if self.paused || self.buffering {
            return self.position_ms;
        }
        let elapsed = self.marked_at.elapsed().as_millis() as u32;
        self.position_ms
            .saturating_add(elapsed)
            .min(self.video.duration_ms.max(1))
    }
}

pub struct App {
    pub audio: AudioPlayer,
    pub tx: UnboundedSender<Msg>,
    pub should_quit: bool,
    pub mode: Mode,
    pub focus: Focus,
    pub input: String,
    pub library: Library,
    pub playlist_state: ListState,
    pub tracks: Vec<Video>,
    pub track_state: ListState,
    pub track_title: String,
    pub view: View,
    pub now: Option<NowPlaying>,
    pub status: String,
    playing_index: Option<usize>,
    /// 已經提示過一次、等待再按一次確認的曲目。
    pending_confirm: Option<usize>,
    /// 響度平衡是否生效。
    pub normalize: bool,
    /// 已知的響度量測結果，開機時從檔案讀回來。
    loudness: HashMap<String, Measurement>,
    /// 目前電台的種子，點播與搜尋結果沒有種子。
    seed: Option<Video>,
    /// 種子的風格標籤，查得到才有。
    seed_tags: Vec<String>,
    /// 狀態訊息寫進來的時間，過一陣子就換成種子資訊。
    status_at: Instant,
    /// 目前的配色與框線。
    pub theme: Theme,
    /// `--theme` 指定的內建主題，重讀設定檔時仍然優先。
    theme_preset: Option<String>,
    /// `--lang` 指定的語言，設定檔沒寫時用它。
    lang_flag: Option<String>,
    /// 主題檔上次讀到的修改時間，用來察覺外部改動。
    theme_mtime: Option<SystemTime>,
    /// 目前這首的縮圖，解開之後放著重複使用。
    cover: Option<cover::Image>,
    /// 喇叭裡正在響的是哪一首。換曲時 `now` 會先變，這個要等檔案真的接上去才變，
    /// 增益跟著它走，才不會在緩衝那幾秒改到上一首的音量。
    audible: Option<String>,
    /// 使用者要不要看縮圖。設定檔給初值，按鍵臨時改。
    pub cover_on: bool,
    /// 畫面替縮圖留的位置，由版面決定，沒有就是這次不畫。
    pub cover_rect: Option<Rect>,
    /// 已經畫上去的是哪一首、畫在哪裡，用來判斷要不要重送。
    cover_shown: Option<(String, Rect)>,
    /// 超過幾毫秒就算過長。0 表示不設上限，由 `--max-minutes` 決定。
    max_track_ms: u32,
    /// 多媒體鍵的把手，同時負責讓系統的「播放中」跟上。
    media: crate::media::Keys,
    /// 上次把播放進度寫進 session.json 的時間。
    last_session_save: Instant,
}

/// 命令列給的啟動選項。分開傳會讓參數列長到 clippy 出聲，所以一起帶進來。
pub struct Startup {
    /// 啟動時要顯示的提醒，目前只有 yt-dlp 過舊這一句。
    pub note: Option<String>,
    /// `--theme` 指定的內建主題。
    pub theme_preset: Option<String>,
    /// `--lang` 指定的介面語言。
    pub lang_flag: Option<String>,
    /// `--max-minutes` 指定的過長門檻，沒給就用 `DEFAULT_MAX_MINUTES`。
    pub max_minutes: Option<u32>,
}

impl App {
    pub fn new(mut audio: AudioPlayer, tx: UnboundedSender<Msg>, startup: Startup) -> Self {
        let Startup {
            note,
            theme_preset,
            lang_flag,
            max_minutes,
        } = startup;
        audio.set_volume(0.5);
        let theme = crate::theme::load(theme_preset.as_deref());
        crate::lang::choose(
            lang_flag.as_deref(),
            theme.lang.map(crate::lang::Lang::name),
        );
        let media = crate::media::connect(tx.clone());
        let library = Library::load();
        let mut playlist_state = ListState::default();
        if !library.playlists.is_empty() {
            playlist_state.select(Some(0));
        }

        let has_startup_note = note.is_some();
        let mut app = Self {
            audio,
            tx,
            should_quit: false,
            mode: Mode::Browse,
            focus: Focus::Tracks,
            input: String::new(),
            library,
            playlist_state,
            tracks: Vec::new(),
            track_state: ListState::default(),
            track_title: t!("搜尋結果", "Search results", "検索結果").into(),
            view: View::Search,
            now: None,
            status: note.unwrap_or_else(|| {
                tf!(
                    "按 / 搜尋，按 r 開電台（快取 {:.0} MB）",
                    "Press / to search, r for a radio (cache {:.0} MB)",
                    "/ で検索、r でラジオ（キャッシュ {:.0} MB）",
                    cache::size_bytes() as f64 / 1_048_576.0
                )
            }),
            playing_index: None,
            pending_confirm: None,
            normalize: true,
            loudness: loudness::load(),
            seed: None,
            seed_tags: Vec::new(),
            status_at: Instant::now(),
            audible: None,
            cover_on: theme.cover,
            theme,
            theme_mtime: crate::theme::mtime(),
            theme_preset,
            lang_flag,
            cover: None,
            cover_rect: None,
            cover_shown: None,
            // 分鐘乘出來可能溢位，所以用飽和乘法：大到離譜的值等同不設上限。
            max_track_ms: max_minutes
                .unwrap_or(DEFAULT_MAX_MINUTES)
                .saturating_mul(60_000),
            media,
            last_session_save: Instant::now(),
        };
        app.restore_session(has_startup_note);
        app
    }

    /// 啟動時從 session.json 恢復上次的播放清單與曲目進度，並保持暫停不自動出聲。
    fn restore_session(&mut self, has_startup_note: bool) {
        let Some(session) = crate::store::load_session() else {
            return;
        };
        self.audio
            .set_volume(session.volume.min(100) as f32 / 100.0);
        self.normalize = session.normalize;
        if session.tracks.is_empty() {
            return;
        }
        self.track_title = session.list_title;
        self.tracks = session.tracks;
        self.remember_seed(session.seed);
        let index = session.index.unwrap_or(0).min(self.tracks.len() - 1);
        self.track_state.select(Some(index));
        self.play_at(index, session.position_ms, true, false);
        if !has_startup_note {
            self.set_status(
                t!(
                    "已恢復上次進度（暫停中，按空白鍵繼續）",
                    "Restored last session (paused, press Space to resume)",
                    "前回の続きを復元しました（一時停止中、Space で再開）"
                )
                .into(),
            );
        }
    }

    /// 把目前的播放清單、種子、曲目位置與設定存進 session.json。
    pub fn save_session(&self) {
        if self.tracks.is_empty() {
            return;
        }
        let index = self.playing_index.or_else(|| self.track_state.selected());
        let position_ms = self.now.as_ref().map(|n| n.position_ms()).unwrap_or(0);
        let session = crate::store::Session {
            list_title: self.track_title.clone(),
            tracks: self.tracks.clone(),
            seed: self.seed.clone(),
            index,
            position_ms,
            volume: self.volume_percent().min(100) as u8,
            normalize: self.normalize,
        };
        crate::store::save_session(&session);
    }

    /// 開關縮圖。終端機畫不出圖時說明原因，免得按了沒反應。
    fn toggle_cover(&mut self) {
        if !cover::supported() {
            self.set_status(
                t!(
                    "這個終端機畫不出圖，沒有縮圖可以開",
                    "This terminal draws no images, so there is no cover to show",
                    "この端末は画像を表示できないため、サムネイルは出せません"
                )
                .into(),
            );
            return;
        }
        self.cover_on = !self.cover_on;
        let text = if self.cover_on {
            t!("縮圖：開", "Cover art on", "サムネイル：オン")
        } else {
            t!("縮圖：關", "Cover art off", "サムネイル：オフ")
        };
        self.set_status(text.into());
    }

    /// 把縮圖畫到版面留好的位置。每畫完一幀呼叫一次，位置或曲目沒變就什麼都不做。
    pub fn sync_cover(&mut self) {
        if !cover::supported() {
            return;
        }
        let Some(rect) = self.cover_rect else {
            if self.cover_shown.take().is_some() {
                cover::clear();
            }
            return;
        };
        let (Some(image), Some(now)) = (self.cover.as_ref(), self.now.as_ref()) else {
            return;
        };
        let key = (now.video.id.clone(), rect);
        if self.cover_shown.as_ref() == Some(&key) {
            return;
        }
        match cover::place(image, rect) {
            Ok(()) => self.cover_shown = Some(key),
            Err(e) => log::warn!("could not draw the cover: {e}"),
        }
    }

    /// 換曲時把上一張收掉，並在背景抓新的一張。
    fn load_cover(&mut self, video_id: String) {
        if !cover::supported() {
            return;
        }
        self.cover = None;
        if self.cover_shown.take().is_some() {
            cover::clear();
        }
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let path = match cover::ensure(&video_id).await {
                Ok(path) => path,
                Err(e) => {
                    log::warn!("could not fetch the cover for {video_id}: {e}");
                    return;
                }
            };
            match tokio::task::spawn_blocking(move || cover::decode(&path)).await {
                Ok(Ok(image)) => {
                    let _ = tx.send(Msg::Cover {
                        video_id,
                        image: Box::new(image),
                    });
                }
                Ok(Err(e)) => log::warn!("could not decode the cover for {video_id}: {e}"),
                Err(e) => log::warn!("decoding the cover for {video_id} was interrupted: {e}"),
            }
        });
    }

    /// 寫狀態訊息，並記下時間：訊息擺一陣子之後換成電台種子資訊。
    fn set_status(&mut self, text: String) {
        self.status = text;
        self.status_at = Instant::now();
    }

    /// 記住這份清單的電台種子，並在背景查它的風格標籤。
    fn remember_seed(&mut self, seed: Option<Video>) {
        self.seed_tags.clear();
        self.seed = seed.clone();
        let Some(seed) = seed else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            match youtube::tags(&seed.id, &seed.title, &seed.channel).await {
                Ok(tags) if !tags.is_empty() => {
                    let _ = tx.send(Msg::SeedTags {
                        video_id: seed.id,
                        tags,
                    });
                }
                Ok(_) => {}
                Err(e) => log::warn!("could not look up the seed tags: {e}"),
            }
        });
    }

    /// 響度平衡的狀態描述，開關與控制通道共用。
    fn normalize_status(&self) -> String {
        if !self.normalize {
            t!(
                "響度平衡：關",
                "Loudness balance off",
                "ラウドネス調整：オフ"
            )
            .into()
        } else if self.gain_ready() {
            tf!(
                "響度平衡：開（這首 {:+.1} dB）",
                "Loudness balance on ({:+.1} dB on this one)",
                "ラウドネス調整：オン（この曲 {:+.1} dB）",
                self.gain_db()
            )
        } else {
            t!(
                "響度平衡：開（這首還在量）",
                "Loudness balance on (still measuring this one)",
                "ラウドネス調整：オン（この曲は測定中）"
            )
            .into()
        }
    }

    /// 狀態列左側要顯示的字。訊息擺幾秒就讓位給按鍵提示，平常這一行只有提示。
    pub fn context_line(&self) -> String {
        if self.status_at.elapsed() < STATUS_HOLD {
            return self.status.clone();
        }
        String::new()
    }

    /// 主題檔被改過就重讀，讓調色不必重開播放器。
    fn refresh_theme(&mut self) {
        let mtime = crate::theme::mtime();
        if mtime == self.theme_mtime {
            return;
        }
        self.theme_mtime = mtime;
        self.theme = crate::theme::load(self.theme_preset.as_deref());
        // 設定檔是這件事的主張，重讀之後按鍵的臨時改動就讓位。
        self.cover_on = self.theme.cover;
        crate::lang::choose(
            self.lang_flag.as_deref(),
            self.theme.lang.map(crate::lang::Lang::name),
        );
        self.status = t!(
            "已套用新的主題設定",
            "Theme file reloaded",
            "テーマ設定を読み込みました"
        )
        .into();
    }

    pub fn volume_percent(&self) -> u16 {
        (self.audio.volume() * 100.0).round() as u16
    }

    // ---------- 查詢 ----------

    fn run_search(&mut self) {
        let query = self.input.trim().to_string();
        if query.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        self.status = tf!(
            "正在搜尋「{query}」…",
            "Searching for \"{query}\"…",
            "「{query}」を検索中…"
        );
        tokio::spawn(async move {
            let msg = match youtube::search(&query, SEARCH_LIMIT).await {
                Ok(tracks) => Msg::Results {
                    title: tf!("搜尋：{query}", "Search: {query}", "検索：{query}"),
                    tracks,
                },
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(msg);
        });
    }

    /// 以目前播放中的曲目為種子開電台，沒有在播就用右欄選取的那首。
    ///
    /// 正在播的那首會留在清單第一位並繼續播完，電台接在它後面。
    fn start_radio(&mut self) {
        let playing = self.now.as_ref().map(|n| n.video.clone());
        let seed = playing.clone().or_else(|| {
            self.track_state
                .selected()
                .and_then(|i| self.tracks.get(i).cloned())
        });

        let Some(seed) = seed else {
            self.status = t!(
                "請先選一首曲目，或先播一首再開電台",
                "Select a track, or play one, before starting a radio",
                "曲を選ぶか再生してから、ラジオを始めてください"
            )
            .into();
            return;
        };

        // 已經在播種子的話就不要重新載入，讓它放完。
        let continue_current = playing.map(|p| p.id == seed.id).unwrap_or(false);

        let tx = self.tx.clone();
        let title = tf!("電台：{}", "Radio: {}", "ラジオ：{}", seed.title);
        self.status = tf!(
            "正在建立電台：{}…",
            "Building a radio from {}…",
            "{} からラジオを作成中…",
            seed.title
        );
        tokio::spawn(async move {
            // 種子固定排在第一位、並寫進種子紀錄，都在 api 層處理。
            let msg = match crate::api::radio_with_seed(&seed, RADIO_LIMIT).await {
                Ok(tracks) => Msg::Radio {
                    title,
                    tracks,
                    continue_current,
                    seed,
                },
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(msg);
        });
    }

    fn open_selected_playlist(&mut self) {
        let Some(index) = self.playlist_state.selected() else {
            return;
        };
        let Some(playlist) = self.library.playlists.get(index) else {
            return;
        };
        self.track_title = playlist.name.clone();
        self.tracks = playlist.tracks.clone();
        self.view = View::Playlist(playlist.name.clone());
        self.playing_index = None;
        self.track_state.select(if self.tracks.is_empty() {
            None
        } else {
            Some(0)
        });
        self.focus = Focus::Tracks;
        self.status = tf!(
            "清單共 {} 首",
            "{} tracks in the list",
            "リストは {} 曲",
            self.tracks.len()
        );
        self.save_session();
    }

    // ---------- 控制通道 ----------

    /// 目前狀態，回給控制通道的呼叫端。
    pub fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "playing": self.now.as_ref().map(|n| serde_json::json!({
                "id": n.video.id,
                "url": crate::youtube::watch_url(&n.video.id),
                "title": n.video.title,
                "channel": n.video.channel,
                "duration_ms": n.video.duration_ms,
                "position_ms": n.position_ms(),
                "paused": n.paused,
                "buffering": n.buffering,
            })),
            "list": self.track_title,
            "queue_len": self.tracks.len(),
            "index": self.playing_index,
            "volume": self.volume_percent(),
            "normalize": self.normalize,
            "seed": self.seed.as_ref().map(|seed| serde_json::json!({
                "id": seed.id,
                "title": seed.title,
                "channel": seed.channel,
                "tags": self.seed_tags,
            })),
            "gain_db": (self.gain_db() * 10.0).round() / 10.0,
        })
    }

    /// 擋掉長度未知或過長的項目，回傳留下來的清單與被擋掉的數量。
    fn playable_only(tracks: Vec<Video>, max_track_ms: u32) -> (Vec<Video>, usize) {
        let total = tracks.len();
        let kept: Vec<Video> = tracks
            .into_iter()
            .filter(|v| Self::too_long_reason(v, max_track_ms).is_none())
            .collect();
        let dropped = total - kept.len();
        (kept, dropped)
    }

    fn control(&mut self, control: crate::control::Control) -> serde_json::Value {
        use crate::control::Control;

        let note: Option<String> = None;

        let action = match control {
            Control::Status => return self.status_json(),
            Control::Toggle => {
                self.toggle_pause();
                "toggle"
            }
            Control::Pause => {
                if self.now.as_ref().is_some_and(|n| !n.paused) {
                    self.toggle_pause();
                }
                "pause"
            }
            Control::Resume => {
                if self.now.as_ref().is_some_and(|n| n.paused) {
                    self.toggle_pause();
                }
                "resume"
            }
            Control::Next => {
                self.play_offset(1);
                "next"
            }
            Control::Prev => {
                self.play_offset(-1);
                "prev"
            }
            Control::Stop => {
                self.audio.stop();
                self.audible = None;
                self.now = None;
                self.status = t!(
                    "已停止（來自控制通道）",
                    "Stopped (via control)",
                    "停止しました（コントロール経由）"
                )
                .into();
                "stop"
            }
            Control::Remove(target) => {
                let index = match target.as_deref() {
                    None | Some("") => self.playing_index,
                    Some(id) => self.tracks.iter().position(|track| track.id == id),
                };
                if index.is_none() {
                    return serde_json::json!({ "error": "that track is not in the current list" });
                }
                self.drop_from_queue(index);
                "remove"
            }
            Control::Select {
                target,
                fallback,
                paused,
                position_ms,
            } => {
                let trimmed = target.trim();
                let found = if trimmed.is_empty() {
                    self.playing_index.or_else(|| self.track_state.selected())
                } else {
                    let wanted_id = youtube::extract_id(trimmed);
                    let lower = trimmed.to_lowercase();
                    self.tracks
                        .iter()
                        .position(|t| wanted_id.as_deref() == Some(t.id.as_str()))
                        .or_else(|| {
                            trimmed
                                .parse::<usize>()
                                .ok()
                                .filter(|&n| n >= 1 && n <= self.tracks.len())
                                .map(|n| n - 1)
                        })
                        .or_else(|| {
                            self.tracks.iter().position(|t| {
                                t.title.to_lowercase().contains(&lower)
                                    || t.channel.to_lowercase().contains(&lower)
                            })
                        })
                };

                let index = match (found, fallback) {
                    (Some(idx), _) => idx,
                    (None, Some(video)) => {
                        if let Some(reason) = Self::too_long_reason(&video, self.max_track_ms) {
                            return serde_json::json!({ "error": reason });
                        }
                        self.tracks.push(video);
                        self.tracks.len() - 1
                    }
                    (None, None) => {
                        return serde_json::json!({
                            "not_found": true,
                            "error": "that track is not in the current list",
                        });
                    }
                };

                self.focus = Focus::Tracks;
                self.pending_confirm = None;
                self.track_state.select(Some(index));
                self.play_at(index, position_ms, paused, !paused);
                "select"
            }
            Control::Normalize(wanted) => {
                self.normalize = wanted.unwrap_or(!self.normalize);
                self.apply_gain();
                self.status = self.normalize_status();
                self.status_at = Instant::now();
                "normalize"
            }
            Control::Volume(level) => {
                self.audio.set_volume(level as f32 / 100.0);
                self.status = tf!(
                    "音量 {level}%（來自控制通道）",
                    "Volume {level}% (via control)",
                    "音量 {level}%（コントロール経由）"
                );
                "volume"
            }
            Control::Replace {
                title,
                tracks,
                start,
                seed,
                paused,
                position_ms,
            } => {
                let target_id = tracks.get(start).map(|t| t.id.clone());
                let (tracks, dropped) = Self::playable_only(tracks, self.max_track_ms);
                if tracks.is_empty() {
                    return serde_json::json!({ "error": "nothing in that list can be played" });
                }
                let start = target_id
                    .as_deref()
                    .and_then(|id| tracks.iter().position(|t| t.id == id))
                    .unwrap_or_else(|| start.min(tracks.len() - 1));
                self.track_title = title;
                self.tracks = tracks;
                self.view = View::Search;
                self.focus = Focus::Tracks;
                self.pending_confirm = None;
                self.track_state.select(Some(start));
                self.remember_seed(seed);
                self.play_at(start, position_ms, paused, !paused);
                self.status = if dropped > 0 {
                    tf!(
                        "清單共 {} 首（略過 {dropped} 首過長項目）",
                        "{} tracks in the list ({dropped} too long, skipped)",
                        "リストは {} 曲（長すぎる {dropped} 曲は除外）",
                        self.tracks.len()
                    )
                } else {
                    tf!(
                        "清單共 {} 首",
                        "{} tracks in the list",
                        "リストは {} 曲",
                        self.tracks.len()
                    )
                };
                "replace"
            }
            Control::Queue(tracks) => {
                let (tracks, dropped) = Self::playable_only(tracks, self.max_track_ms);
                if tracks.is_empty() {
                    return serde_json::json!({ "error": "nothing to queue" });
                }
                let added = tracks.len();
                self.tracks.extend(tracks);
                self.status = if dropped > 0 {
                    tf!(
                        "已排入 {added} 首（略過 {dropped} 首過長項目）",
                        "Queued {added} tracks ({dropped} too long, skipped)",
                        "{added} 曲を追加（長すぎる {dropped} 曲は除外）"
                    )
                } else {
                    tf!(
                        "已排入 {added} 首",
                        "Queued {added} tracks",
                        "{added} 曲を追加しました"
                    )
                };
                "queue"
            }
        };

        self.save_session();
        let mut answer = self.status_json();
        if let Some(object) = answer.as_object_mut() {
            object.insert("action".into(), serde_json::Value::from(action));
            if let Some(note) = note {
                object.insert("note".into(), serde_json::Value::from(note));
            }
        }
        answer
    }

    /// 把右欄的內容換成歌單在檔案裡的現況，選取與播放位置盡量留在原處。
    fn sync_open_playlist(&mut self) {
        let View::Playlist(name) = self.view.clone() else {
            return;
        };
        let Some(playlist) = self.library.find(&name) else {
            // 歌單被別的行程刪掉了，右欄留著目前內容，只改提示。
            self.status = tf!(
                "歌單「{name}」已經不在檔案裡",
                "The playlist \"{name}\" is gone from the file",
                "プレイリスト「{name}」はファイルから消えています"
            );
            return;
        };

        let playing_id = self.now.as_ref().map(|n| n.video.id.clone());
        let selected_id = self
            .track_state
            .selected()
            .and_then(|i| self.tracks.get(i))
            .map(|t| t.id.clone());

        self.tracks = playlist.tracks.clone();
        self.track_title = playlist.name.clone();

        self.playing_index = playing_id
            .as_ref()
            .and_then(|id| self.tracks.iter().position(|t| &t.id == id));

        let next_selection = selected_id
            .as_ref()
            .and_then(|id| self.tracks.iter().position(|t| &t.id == id))
            .or(if self.tracks.is_empty() {
                None
            } else {
                Some(0)
            });
        self.track_state.select(next_selection);
        self.pending_confirm = None;
    }

    /// 檔案被別的行程改過就重讀，左欄立刻反映，開著的歌單也跟著更新。
    fn refresh_library(&mut self) {
        if !self.library.reload_if_changed() {
            return;
        }

        if self.library.playlists.is_empty() {
            self.playlist_state.select(None);
        } else {
            let index = self
                .playlist_state
                .selected()
                .unwrap_or(0)
                .min(self.library.playlists.len() - 1);
            self.playlist_state.select(Some(index));
        }

        if matches!(self.view, View::Playlist(_)) {
            self.sync_open_playlist();
        }
        log::info!("the playlist file changed on disk and was reloaded");
    }

    // ---------- 歌單編輯 ----------

    fn add_to_playlist(&mut self) {
        let (Some(track_index), Some(playlist_index)) =
            (self.track_state.selected(), self.playlist_state.selected())
        else {
            self.status = t!(
                "請先選好左欄的歌單與右欄的曲目",
                "Select a playlist on the left and a track on the right first",
                "左のプレイリストと右の曲を選んでください"
            )
            .into();
            return;
        };
        let Some(track) = self.tracks.get(track_index).cloned() else {
            return;
        };
        let Some(name) = self
            .library
            .playlists
            .get(playlist_index)
            .map(|p| p.name.clone())
        else {
            return;
        };

        let already = self
            .library
            .playlists
            .get(playlist_index)
            .map(|p| p.tracks.iter().any(|t| t.id == track.id))
            .unwrap_or(false);
        if already {
            self.status = tf!(
                "「{}」已經在這份歌單裡",
                "\"{}\" is already in this playlist",
                "「{}」はすでにこのプレイリストにあります",
                track.title
            );
            return;
        }

        let target = name.clone();
        let video = track.clone();
        // 先重讀檔案再寫回，命令列或 MCP 期間加進去的曲目不會被蓋掉。
        let result = self
            .library
            .mutate(move |lib| lib.add_track(&target, video).map(|_| ()));
        match result {
            Ok(()) => {
                self.status = tf!(
                    "已加入「{name}」：{}",
                    "Added to \"{name}\": {}",
                    "「{name}」に追加：{}",
                    track.title
                );
                self.sync_open_playlist();
            }
            Err(e) => self.status = e.to_string(),
        }
    }

    /// `d` 的入口：歌單檢視從歌單刪掉，電台或搜尋結果則從目前的清單拿掉。
    fn remove_selected(&mut self) {
        match self.view {
            View::Playlist(_) => self.remove_from_playlist(),
            View::Search => {
                let index = self.track_state.selected();
                self.drop_from_queue(index);
            }
        }
    }

    /// 從目前清單拿掉一首。正在播的那首被拿掉時，原位就是下一首，直接接著播。
    fn drop_from_queue(&mut self, index: Option<usize>) {
        let Some(index) = index else {
            self.set_status(t!("沒有選到曲目", "No track selected", "曲が選ばれていません").into());
            return;
        };
        let Some(track) = self.tracks.get(index).cloned() else {
            return;
        };
        self.tracks.remove(index);

        match self.playing_index {
            Some(current) if current == index => {
                if index < self.tracks.len() {
                    self.play_index(index);
                } else {
                    self.audio.stop();
                    self.audible = None;
                    self.now = None;
                    self.playing_index = None;
                }
            }
            Some(current) if current > index => self.playing_index = Some(current - 1),
            _ => {}
        }

        if self.tracks.is_empty() {
            self.track_state.select(None);
        } else {
            self.track_state
                .select(Some(index.min(self.tracks.len() - 1)));
        }
        self.set_status(tf!(
            "已從清單移除：{}",
            "Dropped from the list: {}",
            "リストから削除：{}",
            track.title
        ));
        self.save_session();
    }

    fn remove_from_playlist(&mut self) {
        let View::Playlist(name) = self.view.clone() else {
            self.status = t!(
                "只有在歌單檢視裡才能移除曲目",
                "Tracks can only be removed while a playlist is open",
                "プレイリストを開いているときだけ削除できます"
            )
            .into();
            return;
        };
        let Some(track_index) = self.track_state.selected() else {
            return;
        };
        let Some(track) = self.tracks.get(track_index).cloned() else {
            return;
        };

        let target = name.clone();
        let video_id = track.id.clone();
        let result = self
            .library
            .mutate(move |lib| lib.remove_track(&target, &video_id).map(|_| ()));
        match result {
            Ok(()) => {
                self.tracks.remove(track_index);
                if self.tracks.is_empty() {
                    self.track_state.select(None);
                } else {
                    self.track_state
                        .select(Some(track_index.min(self.tracks.len() - 1)));
                }
                self.status = tf!("已移除：{}", "Removed: {}", "削除：{}", track.title);
            }
            Err(e) => self.status = e.to_string(),
        }
    }

    fn create_playlist(&mut self) {
        let name = self.input.trim().to_string();
        if name.is_empty() {
            return;
        }
        let target = name.clone();
        let result = self.library.mutate(move |lib| {
            lib.create(&target);
            Ok(())
        });
        match result {
            Ok(()) => {
                self.status = tf!(
                    "已建立歌單「{name}」",
                    "Created the playlist \"{name}\"",
                    "プレイリスト「{name}」を作成しました"
                );
                let index = self
                    .library
                    .playlists
                    .iter()
                    .position(|p| p.name == name)
                    .unwrap_or_else(|| self.library.playlists.len().saturating_sub(1));
                self.playlist_state.select(Some(index));
            }
            Err(e) => self.status = e.to_string(),
        }
    }

    // ---------- 播放 ----------

    /// 判斷這首是不是長到不像單曲，回傳攔下來的理由。
    fn too_long_reason(video: &Video, max_track_ms: u32) -> Option<String> {
        if video.duration_ms == 0 {
            return Some(
                t!(
                    "長度未知，可能是直播",
                    "Unknown length, probably a livestream",
                    "長さ不明、ライブ配信かもしれません"
                )
                .into(),
            );
        }
        if max_track_ms > 0 && video.duration_ms > max_track_ms {
            return Some(tf!(
                "長度 {}，可能是合輯或直播",
                "Runs {}, probably a compilation or a livestream",
                "長さ {}、ミックスかライブ配信かもしれません",
                format_duration(video.duration_ms)
            ));
        }
        None
    }

    /// 使用者主動要播某一首。過長的曲目會先提示，再按一次同一首才真的播。
    fn request_play(&mut self, index: usize) {
        let Some(video) = self.tracks.get(index).cloned() else {
            return;
        };
        if let Some(reason) = Self::too_long_reason(&video, self.max_track_ms)
            && self.pending_confirm != Some(index)
        {
            self.pending_confirm = Some(index);
            self.status = tf!(
                "{reason}。再按一次 Enter 確認播放。",
                "{reason}. Press Enter again to play it anyway.",
                "{reason}。もう一度 Enter で再生します。"
            );
            return;
        }
        self.pending_confirm = None;
        self.play_index(index);
    }

    fn play_index(&mut self, index: usize) {
        self.play_at(index, 0, false, true);
    }

    fn play_at(&mut self, index: usize, position_ms: u32, paused: bool, record_history: bool) {
        let Some(video) = self.tracks.get(index).cloned() else {
            return;
        };
        if paused {
            self.audio.stop();
        }
        self.playing_index = Some(index);
        if record_history {
            crate::history::record(crate::history::Kind::History, &video);
        }
        let clamped_pos = if video.duration_ms > 0 {
            position_ms.min(video.duration_ms.saturating_sub(1))
        } else {
            position_ms
        };
        self.now = Some(NowPlaying {
            video: video.clone(),
            position_ms: clamped_pos,
            marked_at: Instant::now(),
            paused,
            buffering: true,
        });
        // 增益要等新的檔案真的接上去才改。這時候上一首可能還在響，
        // 先換增益會讓它突然變大或變小。
        self.load_cover(video.id.clone());
        self.save_session();
        self.last_session_save = Instant::now();

        let tx = self.tx.clone();
        let id = video.id.clone();
        tokio::spawn(async move {
            let msg = match cache::ensure(&id).await {
                Ok(path) => Msg::Ready { video_id: id, path },
                Err(e) => Msg::Error(e.to_string()),
            };
            let _ = tx.send(msg);
        });
    }

    /// 背景把下一首也先抓下來，換曲時就不必等待。抓完順便量響度，
    /// 這樣輪到它播的時候增益已經備妥，不會在開頭調整音量。
    fn prefetch_next(&self) {
        let Some(current) = self.playing_index else {
            return;
        };
        let Some(next) = self.tracks.get(current + 1) else {
            return;
        };
        let id = next.id.clone();
        let known = self.loudness.contains_key(&id);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let Ok(path) = cache::ensure(&id).await else {
                return;
            };
            if !known {
                spawn_measure(tx, id, path);
            }
        });
    }

    /// 依正在響的那一首的量測結果設定增益。沒量過、或平衡關掉時回到原音量。
    fn apply_gain(&mut self) {
        let factor = if self.normalize {
            self.audible
                .as_ref()
                .and_then(|id| self.loudness.get(id))
                .map(|m| m.gain_factor())
                .unwrap_or(1.0)
        } else {
            1.0
        };
        self.audio.set_gain(factor);
    }

    /// 目前套用的增益，單位 dB。
    pub fn gain_db(&self) -> f64 {
        20.0 * (self.audio.gain() as f64).log10()
    }

    /// 正在響的這一首有沒有量測結果可用。
    pub fn gain_ready(&self) -> bool {
        self.audible
            .as_ref()
            .is_some_and(|id| self.loudness.contains_key(id))
    }

    fn toggle_normalize(&mut self) {
        self.normalize = !self.normalize;
        self.apply_gain();
        let text = self.normalize_status();
        self.set_status(text);
        self.save_session();
    }

    /// 往前或往後換曲。自動接續時會跳過過長的曲目，避免卡在數小時的合輯上。
    fn play_offset(&mut self, offset: isize) {
        let Some(current) = self.playing_index else {
            return;
        };
        let mut candidate = current as isize;
        let mut skipped = 0usize;

        loop {
            candidate += offset;
            if candidate < 0 || candidate as usize >= self.tracks.len() {
                self.status = t!(
                    "清單已經到底了",
                    "That is the end of the list",
                    "リストの最後です"
                )
                .into();
                return;
            }
            let index = candidate as usize;
            let Some(video) = self.tracks.get(index) else {
                return;
            };
            if Self::too_long_reason(video, self.max_track_ms).is_none() {
                if skipped > 0 {
                    log::info!("autoplay skipped {skipped} items that were too long");
                }
                self.play_index(index);
                return;
            }
            skipped += 1;
            if skipped >= MAX_AUTO_SKIP {
                self.status = tf!(
                    "連續 {skipped} 首都過長，已停止自動接續",
                    "{skipped} long items in a row, autoplay stopped",
                    "長い項目が {skipped} 曲続いたので自動再生を止めました"
                );
                return;
            }
        }
    }

    fn toggle_pause(&mut self) {
        let Some(now) = self.now.as_mut() else {
            return;
        };
        if now.paused {
            now.paused = false;
            now.marked_at = Instant::now();
            if !now.buffering {
                self.audio.play();
            }
        } else {
            now.position_ms = now.position_ms();
            now.paused = true;
            if !now.buffering {
                self.audio.pause();
            }
        }
        self.save_session();
    }

    fn seek_by(&mut self, delta_ms: i64) {
        let Some(now) = self.now.as_mut() else {
            return;
        };
        if now.buffering {
            return;
        }
        let target = (now.position_ms() as i64 + delta_ms).clamp(0, now.video.duration_ms as i64);
        now.position_ms = target as u32;
        now.marked_at = Instant::now();
        self.audio.seek(target as u32);
        self.save_session();
    }

    fn change_volume(&mut self, up: bool) {
        let next = if up {
            self.audio.volume() + VOLUME_STEP
        } else {
            self.audio.volume() - VOLUME_STEP
        };
        self.audio.set_volume(next);
        self.status = tf!("音量 {}%", "Volume {}%", "音量 {}%", self.volume_percent());
        self.save_session();
    }

    // ---------- 清單移動 ----------

    fn move_selection(&mut self, delta: isize) {
        let (len, state) = match self.focus {
            Focus::Playlists => (self.library.playlists.len(), &mut self.playlist_state),
            Focus::Tracks => (self.tracks.len(), &mut self.track_state),
        };
        if len == 0 {
            return;
        }
        let current = state.selected().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, len as isize - 1);
        state.select(Some(next as usize));
        self.pending_confirm = None;
    }

    fn jump_selection(&mut self, to_end: bool) {
        let (len, state) = match self.focus {
            Focus::Playlists => (self.library.playlists.len(), &mut self.playlist_state),
            Focus::Tracks => (self.tracks.len(), &mut self.track_state),
        };
        if len == 0 {
            return;
        }
        state.select(Some(if to_end { len - 1 } else { 0 }));
    }

    // ---------- 訊息處理 ----------

    pub fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Tick => {
                self.refresh_library();
                self.refresh_theme();
            }
            Msg::Control { control, reply } => {
                let answer = self.control(control);
                let _ = reply.send(answer);
            }
            Msg::Key(key) => self.handle_key(key),
            Msg::Audio(event) => self.handle_audio(event),
            Msg::Results { title, tracks } => {
                self.status = tf!(
                    "找到 {} 筆",
                    "Found {} results",
                    "{} 件見つかりました",
                    tracks.len()
                );
                self.track_title = title;
                self.tracks = tracks;
                self.view = View::Search;
                self.playing_index = None;
                self.track_state.select(if self.tracks.is_empty() {
                    None
                } else {
                    Some(0)
                });
                self.focus = Focus::Tracks;
                self.save_session();
            }
            Msg::Radio {
                title,
                tracks,
                continue_current,
                seed,
            } => {
                if tracks.len() < 2 {
                    self.status = t!(
                        "電台沒有回傳其他曲目",
                        "The radio came back with nothing else",
                        "ラジオは他の曲を返しませんでした"
                    )
                    .into();
                    return;
                }
                self.set_status(tf!(
                    "電台接著還有 {} 首",
                    "{} more tracks on the radio",
                    "ラジオの続きは {} 曲",
                    tracks.len() - 1
                ));
                self.remember_seed(Some(seed));
                self.track_title = title;
                self.tracks = tracks;
                self.view = View::Search;
                self.track_state.select(Some(0));
                self.focus = Focus::Tracks;

                if continue_current {
                    // 這首已經在放了，只要把它對應到新清單的第一位，放完自然接下一首。
                    self.playing_index = Some(0);
                    self.prefetch_next();
                    self.save_session();
                } else {
                    self.play_index(0);
                }
            }
            Msg::Ready { video_id, path } => {
                let path_for_measure = path.clone();
                let matches_current = self
                    .now
                    .as_ref()
                    .map(|n| n.video.id == video_id)
                    .unwrap_or(false);
                if !matches_current {
                    return;
                }
                let (position_ms, paused) = if let Some(now) = self.now.as_mut() {
                    now.buffering = false;
                    now.marked_at = Instant::now();
                    (now.position_ms, now.paused)
                } else {
                    (0, false)
                };
                // 從這一刻起喇叭裡換成這一首，增益先備好再載入。
                self.audible = Some(video_id.clone());
                self.apply_gain();
                self.audio.load_at(path, position_ms, paused);
                if !self.loudness.contains_key(&video_id) {
                    spawn_measure(self.tx.clone(), video_id, path_for_measure);
                }
                self.prefetch_next();
            }
            Msg::SeedTags { video_id, tags } => {
                if self.seed.as_ref().is_some_and(|seed| seed.id == video_id) {
                    self.seed_tags = tags;
                }
            }
            Msg::Loudness {
                video_id,
                measurement,
            } => {
                log::info!(
                    "{video_id}: {:.1} LUFS, true peak {:.2} dBTP, gain {:+.1} dB",
                    measurement.lufs,
                    measurement.peak_dbtp,
                    measurement.gain_db()
                );
                self.loudness.insert(video_id.clone(), measurement);
                if self.audible.as_deref() == Some(video_id.as_str()) {
                    self.apply_gain();
                }
            }
            Msg::Cover { video_id, image } => {
                if self
                    .now
                    .as_ref()
                    .is_some_and(|now| now.video.id == video_id)
                {
                    self.cover = Some(*image);
                }
            }
            Msg::Error(text) => {
                self.status = tf!("錯誤：{text}", "Error: {text}", "エラー：{text}");
                if let Some(now) = self.now.as_mut() {
                    now.buffering = false;
                }
            }
            // 和 yt-dlp 過舊的提醒一樣，這一句帶著要照打的指令，所以不翻譯。
            Msg::Update(note) => self.status = note,
            // 多媒體鍵走的是控制通道那一套動作，只是不必回話。
            Msg::Media(control) => {
                self.control(control);
            }
        }

        // 每則訊息處理完就讓系統的「播放中」跟上。重複的狀態不會真的送出去。
        let Self { media, now, .. } = self;
        media.publish(now.as_ref());
    }

    fn handle_audio(&mut self, event: AudioEvent) {
        match event {
            AudioEvent::Position(position_ms) => {
                if let Some(now) = self.now.as_mut() {
                    now.position_ms = position_ms;
                    now.marked_at = Instant::now();
                    now.paused = false;
                }
                if self.last_session_save.elapsed() >= Duration::from_secs(5) {
                    self.save_session();
                    self.last_session_save = Instant::now();
                }
            }
            AudioEvent::Ended => {
                log::info!("track finished, moving to the next one");
                self.play_offset(1);
            }
            AudioEvent::Error(text) => {
                self.status = tf!(
                    "播放錯誤：{text}",
                    "Playback error: {text}",
                    "再生エラー：{text}"
                )
            }
            AudioEvent::OutputChanged(device) => {
                // 音訊執行緒已經把這一首停在原處了，這裡只負責讓畫面跟上。
                if let Some(now) = self.now.as_mut()
                    && !now.paused
                {
                    now.position_ms = now.position_ms();
                    now.paused = true;
                }
                self.status = match device {
                    Some(device) => tf!(
                        "輸出改成 {device}，已暫停",
                        "The output moved to {device}; paused",
                        "出力が {device} に変わったので一時停止しました"
                    ),
                    None => t!(
                        "輸出裝置換了，已暫停",
                        "The audio output changed; paused",
                        "出力デバイスが変わったので一時停止しました"
                    )
                    .to_string(),
                };
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return;
        }

        if self.mode != Mode::Browse {
            match key.code {
                KeyCode::Esc => {
                    self.mode = Mode::Browse;
                    self.status =
                        t!("已取消輸入", "Input cancelled", "入力を取り消しました").into();
                }
                KeyCode::Enter => {
                    let mode = self.mode;
                    self.mode = Mode::Browse;
                    match mode {
                        Mode::Search => self.run_search(),
                        Mode::NewPlaylist => self.create_playlist(),
                        Mode::Browse => {}
                    }
                }
                KeyCode::Backspace => {
                    self.input.pop();
                }
                KeyCode::Char(c) => self.input.push(c),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Char('/') => {
                self.mode = Mode::Search;
                self.input.clear();
                self.status = t!(
                    "輸入關鍵字後按 Enter 搜尋",
                    "Type a query and press Enter to search",
                    "キーワードを入力して Enter で検索"
                )
                .into();
            }
            KeyCode::Char('N') => {
                self.mode = Mode::NewPlaylist;
                self.input.clear();
                self.status = t!(
                    "輸入新歌單名稱後按 Enter",
                    "Type a name for the playlist and press Enter",
                    "新しいプレイリスト名を入力して Enter"
                )
                .into();
            }
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Playlists => Focus::Tracks,
                    Focus::Tracks => Focus::Playlists,
                };
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::Home => self.jump_selection(false),
            KeyCode::End => self.jump_selection(true),
            KeyCode::Enter => match self.focus {
                Focus::Playlists => self.open_selected_playlist(),
                Focus::Tracks => {
                    if let Some(index) = self.track_state.selected() {
                        self.request_play(index);
                    }
                }
            },
            KeyCode::Char(' ') => self.toggle_pause(),
            KeyCode::Char('n') => self.play_offset(1),
            KeyCode::Char('b') => self.play_offset(-1),
            KeyCode::Right => self.seek_by(SEEK_STEP_MS as i64),
            KeyCode::Left => self.seek_by(-(SEEK_STEP_MS as i64)),
            KeyCode::Char('g') => self.toggle_normalize(),
            KeyCode::Char('i') => self.toggle_cover(),
            KeyCode::Char('+') | KeyCode::Char('=') => self.change_volume(true),
            KeyCode::Char('-') => self.change_volume(false),
            KeyCode::Char('r') => self.start_radio(),
            KeyCode::Char('a') => self.add_to_playlist(),
            KeyCode::Char('d') => self.remove_selected(),
            KeyCode::Char('s') => {
                self.audio.stop();
                self.audible = None;
                self.now = None;
                self.status = t!("已停止", "Stopped", "停止しました").into();
                self.save_session();
            }
            _ => {}
        }
    }
}

/// 毫秒轉成 m:ss。
pub fn format_duration(ms: u32) -> String {
    let total = Duration::from_millis(ms as u64).as_secs();
    format!("{}:{:02}", total / 60, total % 60)
}

/// 在背景量一首的響度，量完寫檔並回報。量測會卡住執行緒，所以放在 blocking 池。
fn spawn_measure(tx: UnboundedSender<Msg>, video_id: String, path: PathBuf) {
    tokio::task::spawn_blocking(move || match loudness::measure(&path) {
        Ok(measurement) => {
            loudness::save(&video_id, measurement);
            let _ = tx.send(Msg::Loudness {
                video_id,
                measurement,
            });
        }
        Err(e) => log::warn!("could not measure the loudness of {video_id}: {e}"),
    });
}

#[cfg(test)]
mod length_tests {
    use super::*;

    fn video(minutes: u32) -> Video {
        Video {
            id: format!("v{minutes}"),
            title: format!("{minutes} 分鐘"),
            channel: "測試頻道".into(),
            duration_ms: minutes * 60_000,
        }
    }

    #[test]
    fn the_default_limit_is_twenty_minutes() {
        let limit = DEFAULT_MAX_MINUTES * 60_000;
        assert!(App::too_long_reason(&video(19), limit).is_none());
        assert!(App::too_long_reason(&video(20), limit).is_none());
        assert!(App::too_long_reason(&video(21), limit).is_some());
    }

    #[test]
    fn a_raised_limit_lets_longer_items_through() {
        let limit = 90 * 60_000;
        assert!(App::too_long_reason(&video(60), limit).is_none());
        assert!(App::too_long_reason(&video(91), limit).is_some());
    }

    #[test]
    fn zero_drops_the_limit_but_still_catches_livestreams() {
        assert!(App::too_long_reason(&video(600), 0).is_none());

        // 長度為 0 代表 yt-dlp 說不出長度，通常是直播。這條和分鐘數無關。
        let mut live = video(5);
        live.duration_ms = 0;
        assert!(App::too_long_reason(&live, 0).is_some());
    }

    #[test]
    fn filtering_reports_how_many_were_dropped() {
        let tracks = vec![video(5), video(30), video(10), video(45)];
        let (kept, dropped) = App::playable_only(tracks.clone(), 20 * 60_000);
        assert_eq!(kept.len(), 2);
        assert_eq!(dropped, 2);

        let (kept, dropped) = App::playable_only(tracks, 0);
        assert_eq!(kept.len(), 4);
        assert_eq!(dropped, 0);
    }
}
