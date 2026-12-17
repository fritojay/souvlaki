#![cfg(platform_mpris)]

#[cfg(not(any(feature = "dbus", feature = "zbus")))]
compile_error!("either feature \"mpris_dbus\" or feature \"mpris_zbus\" are required");

#[cfg(all(feature = "dbus", feature = "zbus"))]
compile_error!("feature \"mpris_dbus\" and feature \"mpris_zbus\" are mutually exclusive");

#[cfg(platform_mpris_zbus)]
mod zbus;

#[cfg(platform_mpris_dbus)]
mod dbus;

/// MPRIS-specific configuration needed to create media controls.
#[derive(Clone, Debug)]
pub struct MprisConfig {
    /// Should follow [the D-Bus spec](https://dbus.freedesktop.org/doc/dbus-specification.html#message-protocol-names-bus).
    pub dbus_name: String,
    /// A friendly name to identify the media player to users.
    /// This should usually match the name found in .desktop files
    /// (eg: "VLC media player").
    pub identity: String,
    /// The basename of an installed .desktop file which complies with the Desktop entry specification, with the ".desktop" extension stripped.
    /// Example: The desktop entry file is "/usr/share/applications/vlc.desktop", and this property contains "vlc"
    pub desktop_entry: String,
}

/// A platform-specific error.
#[derive(thiserror::Error, Debug)]
pub enum MprisError {
    #[error("internal D-Bus error: {0}")]
    #[cfg(platform_mpris_dbus)]
    DbusError(#[from] ::dbus::Error),
    #[error("internal D-Bus error: {0}")]
    #[cfg(platform_mpris_zbus)]
    DbusError(#[from] ::zbus::Error),
    #[error("D-bus service thread not running. Run MediaControls::attach()")]
    ThreadNotRunning,
    // NOTE: For now this error is not very descriptive. For now we can't do much about it
    // since the panic message returned by JoinHandle::join does not implement Debug/Display,
    // thus we cannot print it, though perhaps there is another way. I will leave this error here,
    // to at least be able to catch it, but it is preferable to have this thread *not panic* at all.
    #[error("D-Bus service thread panicked")]
    ThreadPanicked,
    #[error("Couldnt't infer mimetype from cover image bytes. Make sure the image data is valid.")]
    InvalidCoverBytes,
}

/// Definition/reference to cover art for MPRIS platforms.
#[derive(Clone, Debug)]
pub enum MprisCover {
    /// Simply sets the metadata field `mpris:artUrl` to this string.
    /// It depends on the
    Url(String),
    // Even though it only has one option, it is an enum in case
    // we need further expansion in the future.
}

impl MprisCover {
    fn to_url(cover: Option<Self>) -> Option<String> {
        #[allow(clippy::manual_map)]
        match cover {
            Some(MprisCover::Url(cover_url)) => Some(cover_url),
            None => None,
        }
    }

    /// Sets the `mpris:artUrl` field to an Base64-encoded
    /// data URL of the provided image bytes.
    /// Can be inefficient, but it works and is easy to work with,
    /// in case you don't want to save to a file for the URL option.
    #[cfg(feature = "mpris_base64_data_url")]
    pub fn from_bytes(image_data: &[u8]) -> Result<Self, MprisError> {
        use base64::Engine;
        let engine = base64::engine::general_purpose::STANDARD;
        let mimetype = infer::get(image_data).ok_or(MprisError::InvalidCoverBytes)?;
        let mut out = format!("data:{mimetype};base64,");
        engine.encode_string(image_data, &mut out);
        Ok(Self::Url(out))
    }
}

/// Permissions determining which actions can the user take.
/// Souvlaki does not actually enforce any of them, it just
/// displays them on the D-Bus interface.
/// We leave it up to the application code to enforcement.
#[derive(Clone, Debug, PartialEq)]
pub struct MprisPermissions {
    pub can_quit: bool,
    pub can_set_fullscreen: bool,
    pub can_raise: bool,
    pub supported_uri_schemes: Vec<&'static str>,
    pub supported_mime_types: Vec<&'static str>,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_seek: bool,
    pub can_control: bool,
    pub min_rate: f64,
    pub max_rate: f64,
}

impl MprisPermissions {
    pub fn none() -> Self {
        Self {
            can_quit: false,
            can_set_fullscreen: false,
            can_raise: false,
            supported_uri_schemes: vec![],
            supported_mime_types: vec![],
            can_go_next: false,
            can_go_previous: false,
            can_play: false,
            can_pause: false,
            can_seek: false,
            can_control: false,
            min_rate: 1.0,
            max_rate: 1.0,
        }
    }
}

use crate::{MediaControlEvent, MediaControls};
use crate::{MediaMetadata, MediaPlayback, MediaPosition, Repeat};
use std::convert::TryFrom;
use std::time::{Duration, Instant};
use std::{sync::mpsc, thread::JoinHandle};

struct ServiceThreadHandle {
    event_channel: mpsc::Sender<InternalEvent>,
    thread: JoinHandle<Result<(), MprisError>>,
}

#[derive(Clone, Debug)]
pub(crate) enum InternalEvent {
    SetPermissions(Box<MprisPermissions>),
    SetMetadata(Box<MediaMetadata>),
    SetCover(Option<MprisCover>),
    SetPlayback(MediaPlayback),
    SetLoopStatus(Repeat),
    SetRate(f64),
    SetShuffle(bool),
    SetVolume(f64),
    SetFullscreen(bool),
    Kill,
}

#[cfg(platform_mpris_dbus)]
type MetadataDict = ::dbus::arg::PropMap;
#[cfg(platform_mpris_zbus)]
type MetadataDict = std::collections::HashMap<String, ::zbus::zvariant::OwnedValue>;

#[derive(Debug)]
struct ServiceState {
    permissions: MprisPermissions,
    fullscreen: bool,
    playback_status: MediaPlayback,
    playback_set_at: Instant,
    loop_status: Repeat,
    rate: f64,
    shuffle: bool,
    metadata: MediaMetadata,
    metadata_dict: MetadataDict,
    cover_url: Option<String>,
    volume: f64,
}

impl Default for ServiceState {
    fn default() -> Self {
        let metadata = Default::default();
        let metadata_dict = create_metadata_dict(&metadata, &None);

        Self {
            permissions: MprisPermissions::none(),
            fullscreen: false,
            playback_status: MediaPlayback::Stopped,
            playback_set_at: Instant::now(),
            loop_status: Repeat::None,
            rate: 1.0,
            shuffle: false,
            metadata,
            metadata_dict,
            cover_url: None,
            volume: 1.0,
        }
    }
}

impl ServiceState {
    fn set_playback(&mut self, playback: MediaPlayback) {
        self.playback_status = playback;
        self.playback_set_at = Instant::now();
    }

    /// The `Position` property. MPRIS clients read it whenever they like, so while playing
    /// it advances from the last reported progress at the current rate.
    fn position_micros(&self, now: Instant) -> i64 {
        let position = match self.playback_status {
            MediaPlayback::Playing {
                progress: Some(MediaPosition(progress)),
            } => {
                let elapsed = now.saturating_duration_since(self.playback_set_at);
                let advanced = Duration::try_from_secs_f64(elapsed.as_secs_f64() * self.rate)
                    .unwrap_or_default();
                let position = progress.saturating_add(advanced);
                match self.metadata.duration {
                    Some(length) => position.min(length),
                    None => position,
                }
            }
            MediaPlayback::Paused {
                progress: Some(MediaPosition(progress)),
            } => progress,
            _ => Duration::ZERO,
        };
        i64::try_from(position.as_micros()).unwrap_or(i64::MAX)
    }
}

/// A handle to OS media controls.
pub struct Mpris {
    thread: Option<ServiceThreadHandle>,
    config: MprisConfig,
}

impl Mpris {
    pub(in super::super) fn send_internal_event(
        &mut self,
        event: InternalEvent,
    ) -> Result<(), MprisError> {
        let channel = &self
            .thread
            .as_ref()
            .ok_or(MprisError::ThreadNotRunning)?
            .event_channel;
        channel.send(event).map_err(|_| MprisError::ThreadPanicked)
    }
}

impl std::fmt::Debug for Mpris {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Mpris")?;
        Ok(())
    }
}

impl MediaControls for Mpris {
    type Error = MprisError;
    type PlatformConfig = MprisConfig;
    type Cover = MprisCover;
    type Permissions = MprisPermissions;

    fn new(config: Self::PlatformConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            thread: None,
            config,
        })
    }

    fn attach<F>(&mut self, event_handler: F) -> Result<(), Self::Error>
    where
        F: Fn(MediaControlEvent) + Send + 'static,
    {
        self.detach()?;

        let (event_channel, rx) = mpsc::channel();

        #[cfg(platform_mpris_dbus)]
        let thread =
            self::dbus::spawn_thread(event_handler, self.config.clone(), event_channel, rx)?;
        #[cfg(platform_mpris_zbus)]
        let thread =
            self::zbus::spawn_thread(event_handler, self.config.clone(), event_channel, rx)?;

        self.thread = Some(thread);
        Ok(())
    }

    fn detach(&mut self) -> Result<(), Self::Error> {
        if let Some(ServiceThreadHandle {
            event_channel,
            thread,
        }) = self.thread.take()
        {
            event_channel.send(InternalEvent::Kill).ok();
            thread.join().map_err(|_| Self::Error::ThreadPanicked)??;
        }
        Ok(())
    }

    fn set_playback(&mut self, playback: MediaPlayback) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetPlayback(playback))
    }

    fn set_metadata(&mut self, metadata: MediaMetadata) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetMetadata(Box::new(metadata)))
    }

    fn set_cover(&mut self, cover: Option<Self::Cover>) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetCover(cover))
    }

    fn set_repeat(&mut self, repeat: Repeat) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetLoopStatus(repeat))
    }

    fn set_rate(&mut self, rate: f64) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetRate(rate))
    }

    fn set_shuffle(&mut self, shuffle: bool) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetShuffle(shuffle))
    }

    fn set_volume(&mut self, volume: f64) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetVolume(volume))
    }

    fn set_permissions(&mut self, permissions: Self::Permissions) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetPermissions(Box::new(permissions)))
    }

    fn set_fullscreen(&mut self, fullscreen: bool) -> Result<(), Self::Error> {
        self.send_internal_event(InternalEvent::SetFullscreen(fullscreen))
    }
}

// Macro for constructing metadata fields
macro_rules! insert_if_some {
    ($insert:expr, $wrap:path, $($key:literal, $value:expr),* $(,)?) => {
        $(
            if let Some(value) = $value {
                ($insert)($key.to_string(), ($wrap)(value.clone()));
            }
        )*
    };
    // Variant for values that don't need cloning
    ($insert:expr, $wrap:path, no_clone, $($key:literal, $value:expr),* $(,)?) => {
        $(
            if let Some(value) = $value {
                ($insert)($key.to_string(), ($wrap)(value));
            }
        )*
    };
}

macro_rules! build_metadata_dict {
    (
        wrap: $wrap:path,
        trackid_value: $trackid_value:expr,
        metadata: $metadata:expr,
        cover_url: $cover_url:expr,
    ) => {{
        let mut dict = MetadataDict::new();

        let &$crate::MediaMetadata {
            ref title,
            ref album_title,
            ref artists,
            ref album_artists,
            ref genres,
            track_number,
            disc_number,
            ref composers,
            ref lyricists,
            ref lyrics,
            ref comments,
            beats_per_minute,
            user_rating_01,
            auto_rating,
            play_count,
            ref media_url,
            duration,
            ..
        } = $metadata;

        // TODO: Allow setting this track id. Check out #73
        dict.insert("mpris:trackid".to_string(), ($wrap)($trackid_value));

        let mut insert = |k, v| dict.insert(k, v);

        insert_if_some!(
            insert,
            $wrap,
            "mpris:artUrl",
            $cover_url,
            "xesam:title",
            title,
            "xesam:artist",
            artists,
            "xesam:album",
            album_title,
            "xesam:albumArtist",
            album_artists,
            "xesam:genre",
            genres,
            "xesam:composer",
            composers,
            "xesam:lyricist",
            lyricists,
            "xesam:asText",
            lyrics,
            "xesam:comment",
            comments,
            "xesam:url",
            media_url,
        );

        use std::convert::TryFrom;
        insert_if_some!(
            insert,
            $wrap,
            no_clone,
            "mpris:length",
            duration.map(|length| i64::try_from(length.as_micros()).unwrap_or(i64::MAX)),
            "xesam:trackNumber",
            track_number,
            "xesam:discNumber",
            disc_number,
            "xesam:audioBPM",
            beats_per_minute,
            "xesam:userRating",
            user_rating_01,
            "xesam:autoRating",
            auto_rating,
            "xesam:useCount",
            play_count
        );

        #[cfg(feature = "date")]
        {
            let &MediaMetadata {
                ref content_created,
                ref first_played,
                ref last_played,
            } = $metadata;
            // TODO: handle date types
            todo!();
        }

        dict
    }};
}

fn create_metadata_dict(metadata: &MediaMetadata, cover_url: &Option<String>) -> MetadataDict {
    #[cfg(platform_mpris_dbus)]
    {
        use ::dbus::arg::{RefArg, Variant};
        use ::dbus::Path;
        fn make_variant<T: RefArg + 'static>(x: T) -> Variant<Box<dyn RefArg + 'static>> {
            Variant(Box::new(x))
        }

        build_metadata_dict!(
            wrap: make_variant,
            trackid_value: Path::new("/").unwrap(),
            metadata: metadata,
            cover_url: cover_url,
        )
    }

    #[cfg(platform_mpris_zbus)]
    {
        use ::zbus::zvariant::{ObjectPath, Value};
        fn create_value<
            'a,
            T: Into<::zbus::zvariant::Value<'a>> + ::zbus::zvariant::DynamicType,
        >(
            x: T,
        ) -> ::zbus::zvariant::OwnedValue {
            Value::new(x).try_to_owned().unwrap()
        }

        build_metadata_dict!(
            wrap: create_value,
            trackid_value: ObjectPath::try_from("/").unwrap(),
            metadata: metadata,
            cover_url: cover_url,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 1_000_000;

    fn state_with(playback: MediaPlayback) -> ServiceState {
        let mut state = ServiceState::default();
        state.set_playback(playback);
        state
    }

    fn playing_at(secs: u64) -> MediaPlayback {
        MediaPlayback::Playing {
            progress: Some(MediaPosition(Duration::from_secs(secs))),
        }
    }

    fn later(state: &ServiceState, secs: u64) -> Instant {
        state.playback_set_at + Duration::from_secs(secs)
    }

    #[test]
    fn playing_position_advances_with_time() {
        let state = state_with(playing_at(10));
        assert_eq!(state.position_micros(state.playback_set_at), 10 * SECOND);
        assert_eq!(state.position_micros(later(&state, 5)), 15 * SECOND);
    }

    #[test]
    fn playing_position_advances_at_the_rate() {
        let mut state = state_with(playing_at(10));
        state.rate = 2.0;
        assert_eq!(state.position_micros(later(&state, 5)), 20 * SECOND);
    }

    #[test]
    fn playing_position_holds_for_unusable_rates() {
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut state = state_with(playing_at(10));
            state.rate = rate;
            assert_eq!(
                state.position_micros(later(&state, 5)),
                10 * SECOND,
                "{rate}"
            );
        }
    }

    #[test]
    fn playing_position_stops_at_the_track_length() {
        let mut state = state_with(playing_at(10));
        state.metadata.duration = Some(Duration::from_secs(12));
        assert_eq!(state.position_micros(later(&state, 5)), 12 * SECOND);
    }

    #[test]
    fn paused_position_does_not_advance() {
        let state = state_with(MediaPlayback::Paused {
            progress: Some(MediaPosition(Duration::from_secs(10))),
        });
        assert_eq!(state.position_micros(later(&state, 5)), 10 * SECOND);
    }

    #[test]
    fn position_is_zero_without_progress() {
        for playback in [
            MediaPlayback::Stopped,
            MediaPlayback::Playing { progress: None },
            MediaPlayback::Paused { progress: None },
        ] {
            let state = state_with(playback.clone());
            assert_eq!(state.position_micros(later(&state, 5)), 0, "{playback:?}");
        }
    }

    #[test]
    fn position_saturates_instead_of_overflowing() {
        let state = state_with(MediaPlayback::Playing {
            progress: Some(MediaPosition(Duration::MAX)),
        });
        assert_eq!(state.position_micros(later(&state, 5)), i64::MAX);
    }

    #[test]
    fn position_is_not_negative_for_an_earlier_instant() {
        let state = state_with(playing_at(10));
        let earlier = state.playback_set_at - Duration::from_secs(1);
        assert_eq!(state.position_micros(earlier), 10 * SECOND);
    }

    #[test]
    fn play_count_uses_the_xesam_use_count_key() {
        let metadata = MediaMetadata {
            play_count: Some(3),
            ..Default::default()
        };
        let dict = create_metadata_dict(&metadata, &None);
        assert!(dict.contains_key("xesam:useCount"));
        assert!(!dict.contains_key("xesam:playCount"));
    }

    #[cfg(feature = "mpris_base64_data_url")]
    #[test]
    fn cover_bytes_become_a_standard_base64_data_url() {
        use base64::Engine;
        let image = include_bytes!("../../../examples/cover.png");
        let MprisCover::Url(url) = MprisCover::from_bytes(image).unwrap();
        let data = url.strip_prefix("data:image/png;base64,").unwrap();
        let decoded = base64::engine::general_purpose::STANDARD.decode(data);
        assert_eq!(decoded.unwrap(), image);
    }

    #[test]
    fn an_overlong_track_length_saturates() {
        let metadata = MediaMetadata {
            duration: Some(Duration::MAX),
            ..Default::default()
        };
        let dict = create_metadata_dict(&metadata, &None);
        assert!(dict.contains_key("mpris:length"));
    }
}
