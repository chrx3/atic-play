//! The media panel of the system: what is playing, and the buttons and media keys that drive it.
//!
//! On Windows this is the SMTC (`SystemMediaTransportControls`), reached through the window it
//! belongs to (`ISystemMediaTransportControlsInterop::GetForWindow`), which is what makes the
//! panel, the lock screen and the play/pause key of a headset point at this app.
//!
//! The buttons arrive on a COM thread, so they only travel to the app through a channel: the
//! shell drains it on its tick and calls the model from there. On macOS the same is done with
//! `MPNowPlayingInfoCenter` and `MPRemoteCommandCenter`; elsewhere the type stays empty, so the
//! rest of the app does not care.
//!
//! Nothing here starts or stops sound by itself: it only reports, and forwards presses.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use play_provider::Track;

/// How often the position is pushed to the panel: it interpolates between updates, and a write
/// per tick would keep the UI thread busy for nothing.
const TIMELINE_EVERY: Duration = Duration::from_secs(5);

/// A button pressed in the media panel, a media key the system routed to us, or a jump to a
/// position asked for on the panel's timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCommand {
    Play,
    Pause,
    /// The system sent one key that plays or pauses (the play/pause key on a Mac keyboard).
    Toggle,
    Next,
    Previous,
    Stop,
    Seek(Duration),
}

/// What the media panel should say the app is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelState {
    Stopped,
    Paused,
    Playing,
}

/// What the panel should show.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Now {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub thumbnail: Option<String>,
    /// The cover on disk, for the system panel (macOS needs a file, not a URL).
    pub artwork: Option<std::path::PathBuf>,
    pub playing: bool,
    pub position: Duration,
    pub duration: Duration,
}

impl Now {
    /// Builds it from the current track, when there is one.
    pub fn of(track: Option<&Track>, playing: bool, position: Duration, duration: Duration) -> Now {
        match track {
            Some(track) => Now {
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone().unwrap_or_default(),
                thumbnail: track.thumbnail.clone(),
                artwork: None,
                playing,
                position,
                duration,
            },
            None => Now {
                title: String::new(),
                artist: String::new(),
                album: String::new(),
                thumbnail: None,
                artwork: None,
                playing: false,
                position: Duration::ZERO,
                duration: Duration::ZERO,
            },
        }
    }

    fn same_track(&self, other: &Now) -> bool {
        self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.thumbnail == other.thumbnail
            && self.artwork == other.artwork
            && self.duration == other.duration
    }

    /// Stopped when there is no song at all: that is what the panel shows as "nothing".
    pub fn state(&self) -> PanelState {
        if self.title.is_empty() {
            PanelState::Stopped
        } else if self.playing {
            PanelState::Playing
        } else {
            PanelState::Paused
        }
    }
}

/// The address the Windows panel is given for a cover: a web address or a `file://` URI as they
/// are, and an absolute path (the local library may hand one over) as a `file://` URI. Anything
/// else is no cover.
pub fn cover_uri(thumbnail: &str) -> Option<String> {
    let lower = thumbnail.get(..8).unwrap_or(thumbnail).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file://") {
        return Some(thumbnail.to_string());
    }
    let path = std::path::Path::new(thumbnail);
    path.is_absolute().then(|| play_local::file_uri(path))
}

pub struct MediaControls {
    sender: Sender<MediaCommand>,
    receiver: Receiver<MediaCommand>,
    /// What was pushed last, so the same title is not written again every tick.
    last: Option<Now>,
    last_timeline: Option<Instant>,
    #[cfg(target_os = "windows")]
    attached: Option<windows_smtc::Controls>,
    #[cfg(target_os = "macos")]
    attached: Option<mac_media::Controls>,
}

impl MediaControls {
    pub fn new() -> Self {
        let (sender, receiver) = channel();
        Self {
            sender,
            receiver,
            last: None,
            last_timeline: None,
            #[cfg(target_os = "windows")]
            attached: None,
            #[cfg(target_os = "macos")]
            attached: None,
        }
    }

    /// The buttons pressed since the last call, to be run on the UI thread.
    pub fn drain(&self) -> Vec<MediaCommand> {
        let mut commands = Vec::new();
        while let Ok(command) = self.receiver.try_recv() {
            commands.push(command);
        }
        commands
    }

    /// Ties the panel to the window. `hwnd` is the raw window handle, in logical pixels' world:
    /// the same one the icon uses.
    ///
    /// Called on the UI thread, after the window exists. A failure is logged and the app keeps
    /// working; it just has no media panel.
    pub fn attach(&mut self, hwnd: isize) {
        #[cfg(target_os = "windows")]
        {
            if self.attached.is_some() {
                return;
            }
            match windows_smtc::Controls::attach(hwnd, self.sender.clone()) {
                Ok(controls) => {
                    log::info!("media panel: connected to the window");
                    self.attached = Some(controls);
                }
                Err(err) => log::warn!("media panel: could not connect: {err}"),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let _ = hwnd;
            if self.attached.is_some() {
                return;
            }
            match mac_media::Controls::attach(self.sender.clone()) {
                Ok(controls) => {
                    log::info!("media panel: connected to the system");
                    self.attached = Some(controls);
                }
                Err(err) => log::warn!("media panel: could not connect: {err}"),
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = hwnd;
            log::info!("media panel: not implemented on this system yet");
        }
    }

    pub fn attached(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.attached.is_some()
        }
        #[cfg(target_os = "macos")]
        {
            self.attached.is_some()
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            false
        }
    }

    /// Reports what is playing. Only what changed reaches the system, and the position at most
    /// every [`TIMELINE_EVERY`].
    pub fn update(&mut self, now: &Now) {
        let same_track = self.last.as_ref().is_some_and(|last| last.same_track(now));
        let same_state = self
            .last
            .as_ref()
            .is_some_and(|last| last.state() == now.state());
        let timeline_due = self
            .last_timeline
            .is_none_or(|pushed| pushed.elapsed() >= TIMELINE_EVERY);
        if same_track && same_state && !timeline_due {
            return;
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(controls) = &self.attached {
                if let Err(err) = controls.update(now, !same_track, !same_state) {
                    log::debug!("media panel: could not update: {err}");
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(controls) = &self.attached {
                let _ = (same_track, same_state);
                controls.update(now);
            }
        }
        self.last = Some(now.clone());
        self.last_timeline = Some(Instant::now());
    }

    /// Forgets what was pushed, so the next [`MediaControls::update`] writes everything again.
    pub fn invalidate(&mut self) {
        self.last = None;
        self.last_timeline = None;
    }
}

impl Default for MediaControls {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------- Windows

#[cfg(target_os = "windows")]
mod windows_smtc {
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
    use windows::Media::{
        MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        SystemMediaTransportControls, SystemMediaTransportControlsButton,
        SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsTimelineProperties,
    };
    use windows::Storage::Streams::RandomAccessStreamReference;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
    use windows::core::{HSTRING, Result as WinResult};

    use super::{MediaCommand, Now, PanelState};

    fn ticks(time: Duration) -> TimeSpan {
        TimeSpan {
            Duration: (time.as_nanos() / 100) as i64,
        }
    }

    fn from_ticks(time: TimeSpan) -> Duration {
        Duration::from_nanos((time.Duration.max(0) as u64).saturating_mul(100))
    }

    pub struct Controls {
        controls: SystemMediaTransportControls,
        button_token: i64,
        seek_token: Option<i64>,
    }

    /// The cover file as an `NSImage`, if it can be read.
    fn image_from_file(path: &std::path::Path) -> Option<Retained<objc2_app_kit::NSImage>> {
        use objc2::AnyThread as _;
        use objc2_app_kit::NSImage;

        let path = path.to_str()?;
        let name = NSString::from_str(path);
        NSImage::initWithContentsOfFile(NSImage::alloc(), &name)
    }

    impl Controls {
        /// `GetForWindow` hands the window's own controller. COM is already initialized on this
        /// thread: GPUI calls `OleInitialize` when the app starts.
        pub fn attach(hwnd: isize, sender: Sender<MediaCommand>) -> WinResult<Self> {
            let interop: ISystemMediaTransportControlsInterop = windows::core::factory::<
                SystemMediaTransportControls,
                ISystemMediaTransportControlsInterop,
            >()?;
            let controls: SystemMediaTransportControls =
                unsafe { interop.GetForWindow(HWND(hwnd as *mut core::ffi::c_void))? };

            controls.SetIsEnabled(true)?;
            controls.SetIsPlayEnabled(true)?;
            controls.SetIsPauseEnabled(true)?;
            controls.SetIsNextEnabled(true)?;
            controls.SetIsPreviousEnabled(true)?;
            controls.SetIsStopEnabled(true)?;
            controls.SetIsRecordEnabled(false)?;
            controls.SetIsFastForwardEnabled(false)?;
            controls.SetIsRewindEnabled(false)?;

            let button_sender = sender.clone();
            let handler = TypedEventHandler::new(
                move |_: windows::core::Ref<SystemMediaTransportControls>,
                      args: windows::core::Ref<
                    SystemMediaTransportControlsButtonPressedEventArgs,
                >| {
                    let Some(args) = args.as_ref() else {
                        return Ok(());
                    };
                    let button = args.Button()?;
                    let command = if button == SystemMediaTransportControlsButton::Play {
                        Some(MediaCommand::Play)
                    } else if button == SystemMediaTransportControlsButton::Pause {
                        Some(MediaCommand::Pause)
                    } else if button == SystemMediaTransportControlsButton::Stop {
                        Some(MediaCommand::Stop)
                    } else if button == SystemMediaTransportControlsButton::Next {
                        Some(MediaCommand::Next)
                    } else if button == SystemMediaTransportControlsButton::Previous {
                        Some(MediaCommand::Previous)
                    } else {
                        None
                    };
                    if let Some(command) = command {
                        // A closed receiver just means the app is closing.
                        let _ = button_sender.send(command);
                    }
                    Ok(())
                },
            );
            let button_token = controls.ButtonPressed(&handler)?;

            // The panel's timeline can ask to jump somewhere in the song; the app follows.
            let seek_handler = TypedEventHandler::new(
                move |_: windows::core::Ref<SystemMediaTransportControls>,
                      args: windows::core::Ref<PlaybackPositionChangeRequestedEventArgs>| {
                    if let Some(args) = args.as_ref() {
                        let position = args.RequestedPlaybackPosition()?;
                        let _ = sender.send(MediaCommand::Seek(from_ticks(position)));
                    }
                    Ok(())
                },
            );
            let seek_token = controls.PlaybackPositionChangeRequested(&seek_handler).ok();

            Ok(Self {
                controls,
                button_token,
                seek_token,
            })
        }

        /// Writes the metadata (when the song changed) and the state (when it played or paused).
        pub fn update(&self, now: &Now, track_changed: bool, state_changed: bool) -> WinResult<()> {
            if state_changed {
                let status = match now.state() {
                    PanelState::Playing => MediaPlaybackStatus::Playing,
                    PanelState::Paused => MediaPlaybackStatus::Paused,
                    PanelState::Stopped => MediaPlaybackStatus::Stopped,
                };
                self.controls.SetPlaybackStatus(status)?;
            }

            if track_changed {
                let updater = self.controls.DisplayUpdater()?;
                updater.SetType(MediaPlaybackType::Music)?;
                let music = updater.MusicProperties()?;
                music.SetTitle(&HSTRING::from(now.title.as_str()))?;
                music.SetArtist(&HSTRING::from(now.artist.as_str()))?;
                music.SetAlbumArtist(&HSTRING::from(now.artist.as_str()))?;
                music.SetAlbumTitle(&HSTRING::from(now.album.as_str()))?;

                let thumbnail = now.thumbnail.as_deref().and_then(super::cover_uri).and_then(|url| {
                    // A cover that cannot be read is not a reason to fail the whole update.
                    let uri = Uri::CreateUri(&HSTRING::from(url.as_str())).ok()?;
                    RandomAccessStreamReference::CreateFromUri(&uri).ok()
                });
                if let Some(thumbnail) = thumbnail {
                    let _ = updater.SetThumbnail(&thumbnail);
                }
                updater.Update()?;
            }

            if track_changed || state_changed {
                let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
                timeline.SetStartTime(ticks(Duration::ZERO))?;
                timeline.SetMinSeekTime(ticks(Duration::ZERO))?;
                timeline.SetMaxSeekTime(ticks(now.duration))?;
                timeline.SetEndTime(ticks(now.duration))?;
                timeline.SetPosition(ticks(now.position.min(now.duration)))?;
                self.controls.UpdateTimelineProperties(&timeline)?;
            }

            Ok(())
        }
    }

    impl Drop for Controls {
        fn drop(&mut self) {
            let _ = self.controls.RemoveButtonPressed(self.button_token);
            if let Some(token) = self.seek_token {
                let _ = self.controls.RemovePlaybackPositionChangeRequested(token);
            }
            let _ = self.controls.SetIsEnabled(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now(title: &str, playing: bool) -> Now {
        Now {
            title: title.into(),
            artist: "Artist".into(),
            album: "Album".into(),
            thumbnail: Some("https://example.test/cover.jpg".into()),
            artwork: None,
            playing,
            position: Duration::from_secs(30),
            duration: Duration::from_secs(200),
        }
    }

    #[test]
    fn the_panel_accepts_web_and_file_covers() {
        assert_eq!(cover_uri("https://example.test/c.jpg").as_deref(), Some("https://example.test/c.jpg"));
        assert_eq!(cover_uri("HTTP://example.test/c.jpg").as_deref(), Some("HTTP://example.test/c.jpg"));
        assert_eq!(cover_uri("file:///music/a%20b.jpg").as_deref(), Some("file:///music/a%20b.jpg"));
        let path = std::env::temp_dir().join("a b.jpg");
        assert_eq!(cover_uri(&path.to_string_lossy()), Some(play_local::file_uri(&path)));
        assert_eq!(cover_uri("cover.jpg"), None);
        assert_eq!(cover_uri(""), None);
    }

    #[test]
    fn a_new_song_is_a_different_track_and_a_pause_is_not() {
        let first = now("One", true);
        assert!(first.same_track(&now("One", false)));
        assert!(!first.same_track(&now("Two", true)));
        assert!(now("One", true).same_track(&first));
    }

    #[test]
    fn a_track_builds_the_panel_text_and_an_empty_queue_does_not() {
        let track = Track {
            id: "abc".into(),
            title: "Glass Tide".into(),
            artist: "Nova Reyes".into(),
            album: Some("Midnight Lagoon".into()),
            album_id: None,
            duration: Some(Duration::from_secs(222)),
            thumbnail: Some("https://example.test/art.jpg".into()),
            ..Track::default()
        };
        let shown = Now::of(
            Some(&track),
            true,
            Duration::from_secs(12),
            Duration::from_secs(222),
        );
        assert_eq!(shown.title, "Glass Tide");
        assert_eq!(shown.album, "Midnight Lagoon");
        assert!(shown.playing);
        let empty = Now::of(None, false, Duration::ZERO, Duration::ZERO);
        assert!(empty.title.is_empty());
        assert!(!empty.playing);
    }

    #[test]
    fn the_panel_state_follows_the_song() {
        assert_eq!(
            Now::of(None, true, Duration::ZERO, Duration::ZERO).state(),
            PanelState::Stopped
        );
        assert_eq!(now("One", false).state(), PanelState::Paused);
        assert_eq!(now("One", true).state(), PanelState::Playing);
    }

    #[test]
    fn the_channel_carries_the_buttons() {
        let controls = MediaControls::new();
        controls.sender.send(MediaCommand::Next).unwrap();
        controls.sender.send(MediaCommand::Play).unwrap();
        assert_eq!(
            controls.drain(),
            vec![MediaCommand::Next, MediaCommand::Play]
        );
        assert!(controls.drain().is_empty());
        assert!(!controls.attached());
    }
}

// ---------------------------------------------------------------- macOS

/// The media panel of macOS: `MPNowPlayingInfoCenter` (what "Ahora suena", the lock screen and
/// Control Center show) and `MPRemoteCommandCenter` (the media keys and the panel's buttons).
///
/// It is called on the UI thread, which is also the main thread: the handlers that the system
/// installs only send into the channel the app already drains, so nothing touches the model from
/// another thread.
#[cfg(target_os = "macos")]
mod mac_media {
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    use super::{MediaCommand, Now};

    /// The values of `MPNowPlayingPlaybackState` this app uses.
    const PLAYING: isize = 1;
    const PAUSED: isize = 2;
    const STOPPED: isize = 3;

    /// `MPRemoteCommandHandlerStatus`.
    const SUCCESS: isize = 0;
    const FAILED: isize = 200;

    // Keys of the now playing dictionary. The MediaPlayer framework exports them as
    // `NSString * const` globals.
    #[link(name = "MediaPlayer", kind = "framework")]
    unsafe extern "C" {
        static MPMediaItemPropertyTitle: *mut AnyObject;
        static MPMediaItemPropertyArtist: *mut AnyObject;
        static MPMediaItemPropertyAlbumArtist: *mut AnyObject;
        static MPMediaItemPropertyAlbumTitle: *mut AnyObject;
        static MPMediaItemPropertyPlaybackDuration: *mut AnyObject;
        static MPMediaItemPropertyArtwork: *mut AnyObject;
        static MPNowPlayingInfoPropertyElapsedPlaybackTime: *mut AnyObject;
        static MPNowPlayingInfoPropertyPlaybackRate: *mut AnyObject;
        static MPNowPlayingInfoPropertyMediaType: *mut AnyObject;
    }

    pub struct Controls {
        /// (command, target) pairs: the targets have to be removed when the panel goes away.
        handlers: Vec<(Retained<AnyObject>, Retained<AnyObject>)>,
        /// While a song plays, the app asks macOS not to idle-sleep: a music player that puts
        /// the Mac to sleep is not a music player.
        activity: std::sync::Mutex<
            Option<Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>>,
        >,
    }

    /// The cover file as an `NSImage`, if it can be read.
    fn image_from_file(path: &std::path::Path) -> Option<Retained<objc2_app_kit::NSImage>> {
        use objc2::AnyThread as _;
        use objc2_app_kit::NSImage;

        let path = path.to_str()?;
        let name = NSString::from_str(path);
        NSImage::initWithContentsOfFile(NSImage::alloc(), &name)
    }

    impl Controls {
        /// Registers the app with the system media panel.
        pub fn attach(sender: Sender<MediaCommand>) -> Result<Self, String> {
            let mut controls = Controls {
                handlers: Vec::new(),
                activity: std::sync::Mutex::new(None),
            };
            // SAFETY: messaging classes of the MediaPlayer framework, which the process links.
            unsafe {
                let center: *mut AnyObject = msg_send![class!(MPRemoteCommandCenter), sharedCommandCenter];
                if center.is_null() {
                    return Err("MPRemoteCommandCenter is not available".into());
                }

                let play: *mut AnyObject = msg_send![center, playCommand];
                controls.add(play, &sender, MediaCommand::Play)?;
                let pause: *mut AnyObject = msg_send![center, pauseCommand];
                controls.add(pause, &sender, MediaCommand::Pause)?;
                // The play/pause key of a Mac keyboard sends this one command.
                let toggle: *mut AnyObject = msg_send![center, togglePlayPauseCommand];
                controls.add(toggle, &sender, MediaCommand::Toggle)?;
                let next: *mut AnyObject = msg_send![center, nextTrackCommand];
                controls.add(next, &sender, MediaCommand::Next)?;
                let previous: *mut AnyObject = msg_send![center, previousTrackCommand];
                controls.add(previous, &sender, MediaCommand::Previous)?;
                let stop: *mut AnyObject = msg_send![center, stopCommand];
                controls.add(stop, &sender, MediaCommand::Stop)?;
                controls.add_seek(center, &sender)?;
            }
            Ok(controls)
        }

        /// Installs one handler that sends `message` on every press.
        unsafe fn add(
            &mut self,
            command: *mut AnyObject,
            sender: &Sender<MediaCommand>,
            message: MediaCommand,
        ) -> Result<(), String> {
            if command.is_null() {
                return Err("the system has no such media command".into());
            }
            let command = unsafe { Retained::retain(command) }
                .ok_or("could not retain a media command")?;
            let sender = sender.clone();
            let handler = RcBlock::new(move |_event: *mut AnyObject| -> isize {
                if sender.send(message).is_ok() {
                    SUCCESS
                } else {
                    FAILED
                }
            });
            // SAFETY: the command takes the block and copies it.
            let target: *mut AnyObject = msg_send![
                &*command,
                addTargetWithHandler: RcBlock::as_ptr(&handler) as *mut AnyObject
            ];
            let target = unsafe { Retained::retain(target) }
                .ok_or("could not retain a media target")?;
            self.handlers.push((command, target));
            Ok(())
        }

        /// The panel's timeline: the system sends the second the user dropped the thumb on.
        unsafe fn add_seek(
            &mut self,
            center: *mut AnyObject,
            sender: &Sender<MediaCommand>,
        ) -> Result<(), String> {
            let command: *mut AnyObject = msg_send![center, changePlaybackPositionCommand];
            if command.is_null() {
                return Err("the system has no seek media command".into());
            }
            let command = unsafe { Retained::retain(command) }
                .ok_or("could not retain the seek command")?;
            let sender = sender.clone();
            let handler = RcBlock::new(move |event: *mut AnyObject| -> isize {
                if event.is_null() {
                    return FAILED;
                }
                // SAFETY: the system hands a valid event to the handler.
                let seconds: f64 = unsafe { msg_send![&*event, positionTime] };
                let position = Duration::from_secs_f64(seconds.max(0.0));
                if sender.send(MediaCommand::Seek(position)).is_ok() {
                    SUCCESS
                } else {
                    FAILED
                }
            });
            let target: *mut AnyObject = msg_send![
                &*command,
                addTargetWithHandler: RcBlock::as_ptr(&handler) as *mut AnyObject
            ];
            let target = unsafe { Retained::retain(target) }
                .ok_or("could not retain a media target")?;
            self.handlers.push((command, target));
            Ok(())
        }

        /// Writes what the panel should show. The system interpolates the position between
        /// updates from the elapsed time and the rate.
        pub fn update(&self, now: &Now) {
            // SAFETY: messaging classes of the MediaPlayer framework.
            unsafe {
                let center: *mut AnyObject =
                    msg_send![class!(MPNowPlayingInfoCenter), defaultCenter];
                if center.is_null() {
                    return;
                }

                if now.title.is_empty() {
                    let _: () = msg_send![center, setNowPlayingInfo: std::ptr::null_mut::<AnyObject>()];
                    let _: () = msg_send![center, setPlaybackState: STOPPED];
                    return;
                }

                let dictionary: *mut AnyObject =
                    msg_send![class!(NSMutableDictionary), dictionary];
                let set = |key: *mut AnyObject, value: *mut AnyObject| {
                    let _: () = msg_send![dictionary, setObject: value, forKey: key];
                };

                let title = NSString::from_str(&now.title);
                set(MPMediaItemPropertyTitle, Retained::as_ptr(&title) as *mut AnyObject);
                if !now.artist.is_empty() {
                    let artist = NSString::from_str(&now.artist);
                    let pointer = Retained::as_ptr(&artist) as *mut AnyObject;
                    set(MPMediaItemPropertyArtist, pointer);
                    // The panel shows the album artist too, and for a player it is the artist.
                    set(MPMediaItemPropertyAlbumArtist, pointer);
                }
                if !now.album.is_empty() {
                    let album = NSString::from_str(&now.album);
                    set(
                        MPMediaItemPropertyAlbumTitle,
                        Retained::as_ptr(&album) as *mut AnyObject,
                    );
                }
                if let Some(path) = &now.artwork
                    && let Some(image) = image_from_file(path)
                {
                    // MPMediaItemArtwork wants the image now: it is already on disk.
                    let artwork: *mut AnyObject =
                        msg_send![class!(MPMediaItemArtwork), alloc];
                    let artwork: *mut AnyObject = msg_send![artwork, initWithImage: &*image];
                    if !artwork.is_null() {
                        set(MPMediaItemPropertyArtwork, artwork);
                    }
                }

                let duration: *mut AnyObject = msg_send![
                    class!(NSNumber),
                    numberWithDouble: now.duration.as_secs_f64()
                ];
                set(MPMediaItemPropertyPlaybackDuration, duration);
                let elapsed: *mut AnyObject = msg_send![
                    class!(NSNumber),
                    numberWithDouble: now.position.as_secs_f64()
                ];
                set(MPNowPlayingInfoPropertyElapsedPlaybackTime, elapsed);
                let rate: *mut AnyObject = msg_send![
                    class!(NSNumber),
                    numberWithDouble: if now.playing { 1.0_f64 } else { 0.0_f64 }
                ];
                set(MPNowPlayingInfoPropertyPlaybackRate, rate);

                // MPNowPlayingInfoMediaTypeAudio: the panel keeps its audio icon and controls.
                let media_type: *mut AnyObject = msg_send![
                    class!(NSNumber),
                    numberWithInteger: 1isize
                ];
                set(MPNowPlayingInfoPropertyMediaType, media_type);

                let _: () = msg_send![center, setNowPlayingInfo: dictionary];
                let state = if now.playing { PLAYING } else { PAUSED };
                let _: () = msg_send![center, setPlaybackState: state];
            }
            self.keep_awake(now.playing);
        }

        /// Asks macOS not to idle-sleep while a song plays, and lets it sleep again when it
        /// stops.
        fn keep_awake(&self, playing: bool) {
            use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

            let mut activity = self
                .activity
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            match (playing, activity.is_some()) {
                (true, false) => {
                    let reason = NSString::from_str("Atic Play is playing music");
                    let token = NSProcessInfo::processInfo()
                        .beginActivityWithOptions_reason(NSActivityOptions::UserInitiated, &reason);
                    *activity = Some(token);
                }
                (false, true) => {
                    let Some(token) = activity.take() else {
                        return;
                    };
                    // SAFETY: the token came from `beginActivityWithOptions_reason`.
                    unsafe {
                        NSProcessInfo::processInfo().endActivity(&token);
                    }
                }
                _ => {}
            }
        }
    }

    impl Drop for Controls {
        fn drop(&mut self) {
            // SAFETY: the same classes and commands we already used.
            unsafe {
                self.keep_awake(false);
                let center: *mut AnyObject =
                    msg_send![class!(MPNowPlayingInfoCenter), defaultCenter];
                if !center.is_null() {
                    let _: () =
                        msg_send![center, setNowPlayingInfo: std::ptr::null_mut::<AnyObject>()];
                    let _: () = msg_send![center, setPlaybackState: STOPPED];
                }
                for (command, target) in &self.handlers {
                    let _: () = msg_send![
                        &**command,
                        removeTarget: Retained::as_ptr(target) as *mut AnyObject
                    ];
                }
            }
        }
    }
}
