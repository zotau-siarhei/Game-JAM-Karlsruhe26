use crate::{
    AudioPlayer, Decodable, DefaultSpatialScale, GlobalVolume, PlaybackMode, PlaybackSettings,
    SpatialAudioSink, SpatialListener,
};
use bevy_asset::{Asset, Assets};
use bevy_ecs::{prelude::*, system::SystemParam};
use bevy_math::Vec3;
use bevy_transform::prelude::GlobalTransform;
use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player, Source, SpatialPlayer};
#[cfg(not(target_arch = "wasm32"))]
use tracing::info;
use tracing::warn;
#[cfg(not(target_arch = "wasm32"))]
use alloc::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use core::sync::atomic::{AtomicBool, Ordering};

use crate::{AudioSink, AudioSinkPlayback};

/// Used internally to play audio on the current "audio device"
///
/// Space Guard: the stream follows the system default output device. When the device is lost
/// (headphones disconnected) or the default device changes (headphones reconnected), the stream is
/// reopened by [`follow_output_device`].
#[derive(Resource)]
pub(crate) struct AudioOutput {
    stream: Option<MixerDeviceSink>,
    /// Device the stream is open on.
    #[cfg(not(target_arch = "wasm32"))]
    device: Option<rodio::cpal::DeviceId>,
    /// Set by the stream error callback when the device is gone.
    #[cfg(not(target_arch = "wasm32"))]
    lost: Arc<AtomicBool>,
    /// When the device was last checked.
    #[cfg(not(target_arch = "wasm32"))]
    checked: std::time::Instant,
    /// The stream was closed for the background: reopen it on the first frame back, without
    /// waiting for the next device check.
    #[cfg(not(target_arch = "wasm32"))]
    reopen: bool,
}

impl Default for AudioOutput {
    #[cfg(target_arch = "wasm32")]
    fn default() -> Self {
        let stream = DeviceSinkBuilder::open_default_sink()
            .inspect_err(|_err| {
                warn!("No audio device found.");
            })
            .map(|mut s| {
                s.log_on_drop(false);
                s
            })
            .ok();
        Self { stream }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn default() -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let (stream, device) = open_default(&lost);
        if stream.is_none() {
            warn!("No audio device found.");
        }
        Self {
            stream,
            device,
            lost,
            checked: std::time::Instant::now(),
            reopen: false,
        }
    }
}

/// Space Guard: stream errors are logged at most once per this interval.
#[cfg(not(target_arch = "wasm32"))]
const ERROR_LOG_EVERY: core::time::Duration = core::time::Duration::from_secs(5);

/// Space Guard: the stream error log of one stream. A broken ALSA stream (Bluetooth headphones
/// after a hiccup) reports `alsa::poll() returned POLLERR` in a tight loop, tens of thousands of times
/// a second; a log line per report wrote 5.5 GB in 12 minutes, filled the disk, and writes to the
/// full disk stalled the game for seconds. Repeats are counted and reported with the next line.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct ErrorLog {
    last: Option<std::time::Instant>,
    repeated: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl ErrorLog {
    fn report(&mut self, err: &rodio::cpal::StreamError) {
        let now = std::time::Instant::now();
        if self.last.is_some_and(|last| now.duration_since(last) < ERROR_LOG_EVERY) {
            self.repeated += 1;
            return;
        }
        if self.repeated > 0 {
            warn!("audio stream error: {err} (errors since the last report: {})", self.repeated);
        } else {
            warn!("audio stream error: {err}");
        }
        self.last = Some(now);
        self.repeated = 0;
    }
}

/// Opens the default output device; the error callback raises `lost` when the stream is broken.
///
/// Space Guard: the returned id is the system default device, also when a fallback opened: a change
/// of the default is what `follow_output_device` watches for.
#[cfg(not(target_arch = "wasm32"))]
fn open_default(lost: &Arc<AtomicBool>) -> (Option<MixerDeviceSink>, Option<rodio::cpal::DeviceId>) {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};

    lost.store(false, Ordering::Relaxed);
    let Some(device) = rodio::cpal::default_host().default_output_device() else {
        return (None, None);
    };
    let id = device.id().ok();
    let flag = lost.clone();
    // One log for the stream whichever attempt opens it: the callback is cloned into every attempt.
    let log = Arc::new(std::sync::Mutex::new(ErrorLog::default()));
    let on_error = move |err: rodio::cpal::StreamError| {
        // Any error but an underrun means a broken stream: `follow_output_device`
        // reopens it. ALSA never recovers from `POLLERR` by itself: the sound was gone
        // until a restart, and the error loop kept a core busy.
        if !matches!(err, rodio::cpal::StreamError::BufferUnderrun) {
            flag.store(true, Ordering::Relaxed);
        }
        if let Ok(mut log) = log.lock() {
            log.report(&err);
        }
    };
    let open = move || {
        DeviceSinkBuilder::from_device(device)
            .and_then(|builder| builder.with_error_callback(on_error.clone()).open_stream())
            .or_else(|first| {
                // As rodio's `open_default_sink`, but with our callback: rodio's default one
                // neither raises `lost` nor limits the log, and a broken fallback stream would
                // stay silent and flood the log.
                let Ok(devices) = rodio::cpal::default_host().output_devices() else {
                    return Err(first);
                };
                devices
                    .filter(|device| {
                        device
                            .description()
                            .is_ok_and(|description| description.driver().is_some_and(|driver| driver != "null"))
                    })
                    .find_map(|device| {
                        DeviceSinkBuilder::from_device(device)
                            .ok()?
                            .with_error_callback(on_error.clone())
                            .open_sink_or_fallback()
                            .ok()
                    })
                    .ok_or(first)
            })
    };
    // A stream that fails to start is closed inside rodio, and on Android `ndk` 0.9 panics if that
    // close fails too (see `close_stream`): the open is guarded the same way.
    let stream = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(open)) {
        Ok(stream) => stream.ok(),
        Err(_) => {
            warn!("Audio output failed to open: the stream panicked on close.");
            None
        }
    }
    .map(|mut s| {
        s.log_on_drop(false);
        s
    });
    (stream, id)
}

/// Space Guard: the stream is closed through `close_stream` also when the resource goes (app exit).
#[cfg(not(target_arch = "wasm32"))]
impl Drop for AudioOutput {
    fn drop(&mut self) {
        close_stream(self.stream.take());
    }
}

/// Space Guard: while `true`, the output stream is closed. A mobile game sets it when it goes to the
/// background: a paused sink still leaves the device stream running and mixing silence (on Android
/// the AAudio stream keeps the audio path awake). Looping sounds restart when the stream reopens,
/// other playing sounds stop, as on a device change.
#[derive(Resource, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioOutputSuspended(pub bool);

/// How often the default output device is checked.
#[cfg(not(target_arch = "wasm32"))]
const DEVICE_CHECK: core::time::Duration = core::time::Duration::from_secs(1);

/// Space Guard: reopens the output when the device is lost or the system default device changes.
/// Looping sounds restart on the new device; other playing sounds stop and are cleaned up as finished.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn follow_output_device(
    mut audio_output: ResMut<AudioOutput>,
    suspended: Res<AudioOutputSuspended>,
    mut commands: Commands,
    sinks: Query<(
        Entity,
        &PlaybackSettings,
        Option<&AudioSink>,
        Option<&SpatialAudioSink>,
    )>,
) {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};

    if suspended.0 {
        if close_stream(audio_output.stream.take()) {
            release_sinks(&mut commands, &sinks);
            audio_output.reopen = true;
            info!("Audio output closed while the app is in the background.");
        }
        return;
    }
    // A failed reopen waits for the next check too: no device probing every frame.
    if !core::mem::take(&mut audio_output.reopen) && audio_output.checked.elapsed() < DEVICE_CHECK {
        return;
    }
    audio_output.checked = std::time::Instant::now();
    let lost = audio_output.lost.load(Ordering::Relaxed);
    let current = rodio::cpal::default_host()
        .default_output_device()
        .and_then(|device| device.id().ok());
    let changed = current != audio_output.device;
    if !lost && !changed && audio_output.stream.is_some() {
        return;
    }
    if current.is_none() && audio_output.stream.is_none() {
        return;
    }
    // The old stream goes first: some backends refuse a second stream on the same device. Its
    // sinks go with it, also when no device opens now: looping sounds wait for the next stream,
    // the others stop instead of keeping a dead sink until a later reopen.
    if close_stream(audio_output.stream.take()) {
        release_sinks(&mut commands, &sinks);
    }
    let flag = audio_output.lost.clone();
    let (stream, device) = open_default(&flag);
    audio_output.device = device;
    let Some(_) = stream else {
        warn!("Audio output lost, no device to reopen on.");
        return;
    };
    audio_output.stream = stream;
    info!("Audio output reopened on the current default device.");
}

/// Space Guard: closes the stream; `true` if there was one. `ndk` 0.9 closes an AAudio stream with
/// `unwrap()` in `Drop`, so an error from the system on close (old Android audio stacks) would be a panic
/// that ends the game; here it only costs a warning.
#[cfg(not(target_arch = "wasm32"))]
fn close_stream(stream: Option<MixerDeviceSink>) -> bool {
    let had = stream.is_some();
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(stream))).is_err() {
        warn!("Audio output closed with an error.");
    }
    had
}

/// Sinks of a closed stream: looping sounds lose their sink and are queued again for the next
/// stream; the others stop. A stopped sink of a closed stream never reports `empty()` (rodio counts
/// a sound as finished only when the mixer pulls its end), so despawn and remove modes are applied
/// here instead of by `cleanup_finished_audio`.
#[cfg(not(target_arch = "wasm32"))]
fn release_sinks(
    commands: &mut Commands,
    sinks: &Query<(
        Entity,
        &PlaybackSettings,
        Option<&AudioSink>,
        Option<&SpatialAudioSink>,
    )>,
) {
    for (entity, settings, sink, spatial) in sinks {
        if sink.is_none() && spatial.is_none() {
            continue;
        }
        match settings.mode {
            PlaybackMode::Loop => {
                commands.entity(entity).try_remove::<(AudioSink, SpatialAudioSink)>();
                continue;
            }
            PlaybackMode::Despawn => {
                commands.entity(entity).try_despawn();
                continue;
            }
            PlaybackMode::Remove => {
                // As `cleanup_finished_audio` does for a finished sound: the player goes too.
                commands.entity(entity).try_remove::<(
                    AudioPlayer<crate::AudioSource>,
                    AudioSink,
                    SpatialAudioSink,
                    PlaybackSettings,
                    PlaybackRemoveMarker,
                )>();
            }
            PlaybackMode::Once => {}
        }
        if let Some(sink) = sink {
            sink.stop();
        }
        if let Some(spatial) = spatial {
            spatial.stop();
        }
    }
}

/// Marker for internal use, to despawn entities when playback finishes.
#[derive(Component, Default)]
pub struct PlaybackDespawnMarker;

/// Marker for internal use, to remove audio components when playback finishes.
#[derive(Component, Default)]
pub struct PlaybackRemoveMarker;

#[derive(SystemParam)]
pub(crate) struct EarPositions<'w, 's> {
    pub(crate) query: Query<'w, 's, (Entity, &'static GlobalTransform, &'static SpatialListener)>,
}

impl<'w, 's> EarPositions<'w, 's> {
    /// Gets a set of transformed ear positions.
    ///
    /// If there are no listeners, use the default values. If a user has added multiple
    /// listeners for whatever reason, we will return the first value.
    pub(crate) fn get(&self) -> (Vec3, Vec3) {
        let (left_ear, right_ear) = self
            .query
            .iter()
            .next()
            .map(|(_, transform, settings)| {
                (
                    transform.transform_point(settings.left_ear_offset),
                    transform.transform_point(settings.right_ear_offset),
                )
            })
            .unwrap_or_else(|| {
                let settings = SpatialListener::default();
                (settings.left_ear_offset, settings.right_ear_offset)
            });

        (left_ear, right_ear)
    }

    pub(crate) fn multiple_listeners(&self) -> bool {
        self.query.iter().len() > 1
    }
}

/// Plays "queued" audio through the [`AudioOutput`] resource.
///
/// "Queued" audio is any audio entity (with an [`AudioPlayer`] component) that does not have an
/// [`AudioSink`]/[`SpatialAudioSink`] component.
///
/// This system detects such entities, checks if their source asset
/// data is available, and creates/inserts the sink.
pub(crate) fn play_queued_audio_system<Source: Asset + Decodable>(
    audio_output: Res<AudioOutput>,
    audio_sources: Res<Assets<Source>>,
    global_volume: Res<GlobalVolume>,
    query_nonplaying: Query<
        (
            Entity,
            &AudioPlayer<Source>,
            &PlaybackSettings,
            Option<&GlobalTransform>,
        ),
        (Without<AudioSink>, Without<SpatialAudioSink>),
    >,
    ear_positions: EarPositions,
    default_spatial_scale: Res<DefaultSpatialScale>,
    mut commands: Commands,
) where
    f32: rodio::cpal::FromSample<rodio::Sample>,
{
    let Some(stream) = audio_output.stream.as_ref() else {
        // audio output unavailable; cannot play sound
        return;
    };
    let mixer = stream.mixer();

    for (entity, source_handle, settings, maybe_emitter_transform) in &query_nonplaying {
        let Some(audio_source) = audio_sources.get(&source_handle.0) else {
            continue;
        };
        // audio data is available (has loaded), begin playback and insert sink component
        if settings.spatial {
            let (left_ear, right_ear) = ear_positions.get();

            // We can only use one `SpatialListener`. If there are more than that, then
            // the user may have made a mistake.
            if ear_positions.multiple_listeners() {
                warn!(
                    "Multiple SpatialListeners found. Using {}.",
                    ear_positions.query.iter().next().unwrap().0
                );
            }

            let scale = settings.spatial_scale.unwrap_or(default_spatial_scale.0).0;

            let emitter_translation = if let Some(emitter_transform) = maybe_emitter_transform {
                (emitter_transform.translation() * scale).into()
            } else {
                warn!("Spatial AudioPlayer with no GlobalTransform component. Using zero.");
                Vec3::ZERO.into()
            };

            let sink = SpatialPlayer::connect_new(
                mixer,
                emitter_translation,
                (left_ear * scale).into(),
                (right_ear * scale).into(),
            );

            let decoder = audio_source.decoder();

            match settings.mode {
                PlaybackMode::Loop => match (settings.start_position, settings.duration) {
                    // custom start position and duration
                    (Some(start_position), Some(duration)) => sink.append(
                        decoder
                            .skip_duration(start_position)
                            .take_duration(duration)
                            .repeat_infinite(),
                    ),

                    // custom start position
                    (Some(start_position), None) => {
                        sink.append(decoder.skip_duration(start_position).repeat_infinite());
                    }

                    // custom duration
                    (None, Some(duration)) => {
                        sink.append(decoder.take_duration(duration).repeat_infinite());
                    }

                    // full clip
                    (None, None) => sink.append(decoder.repeat_infinite()),
                },
                PlaybackMode::Once | PlaybackMode::Despawn | PlaybackMode::Remove => {
                    match (settings.start_position, settings.duration) {
                        (Some(start_position), Some(duration)) => sink.append(
                            decoder
                                .skip_duration(start_position)
                                .take_duration(duration),
                        ),

                        (Some(start_position), None) => {
                            sink.append(decoder.skip_duration(start_position));
                        }

                        (None, Some(duration)) => sink.append(decoder.take_duration(duration)),

                        (None, None) => sink.append(decoder),
                    }
                }
            }

            let mut sink = SpatialAudioSink::new(sink);

            if settings.muted {
                sink.mute();
            }

            sink.set_speed(settings.speed);
            sink.set_volume(settings.volume * global_volume.volume);

            if settings.paused {
                sink.pause();
            }

            match settings.mode {
                PlaybackMode::Loop | PlaybackMode::Once => commands.entity(entity).insert(sink),
                PlaybackMode::Despawn => commands
                    .entity(entity)
                    // PERF: insert as bundle to reduce archetype moves
                    .insert((sink, PlaybackDespawnMarker)),
                PlaybackMode::Remove => commands
                    .entity(entity)
                    // PERF: insert as bundle to reduce archetype moves
                    .insert((sink, PlaybackRemoveMarker)),
            };
        } else {
            let sink = Player::connect_new(mixer);
            let decoder = audio_source.decoder();

            match settings.mode {
                PlaybackMode::Loop => match (settings.start_position, settings.duration) {
                    // custom start position and duration
                    (Some(start_position), Some(duration)) => sink.append(
                        decoder
                            .skip_duration(start_position)
                            .take_duration(duration)
                            .repeat_infinite(),
                    ),

                    // custom start position
                    (Some(start_position), None) => {
                        sink.append(decoder.skip_duration(start_position).repeat_infinite());
                    }

                    // custom duration
                    (None, Some(duration)) => {
                        sink.append(decoder.take_duration(duration).repeat_infinite());
                    }

                    // full clip
                    (None, None) => sink.append(decoder.repeat_infinite()),
                },
                PlaybackMode::Once | PlaybackMode::Despawn | PlaybackMode::Remove => {
                    match (settings.start_position, settings.duration) {
                        (Some(start_position), Some(duration)) => sink.append(
                            decoder
                                .skip_duration(start_position)
                                .take_duration(duration),
                        ),

                        (Some(start_position), None) => {
                            sink.append(decoder.skip_duration(start_position));
                        }

                        (None, Some(duration)) => sink.append(decoder.take_duration(duration)),

                        (None, None) => sink.append(decoder),
                    }
                }
            }

            let mut sink = AudioSink::new(sink);

            if settings.muted {
                sink.mute();
            }

            sink.set_speed(settings.speed);
            sink.set_volume(settings.volume * global_volume.volume);

            if settings.paused {
                sink.pause();
            }

            match settings.mode {
                PlaybackMode::Loop | PlaybackMode::Once => commands.entity(entity).insert(sink),
                PlaybackMode::Despawn => commands
                    .entity(entity)
                    // PERF: insert as bundle to reduce archetype moves
                    .insert((sink, PlaybackDespawnMarker)),
                PlaybackMode::Remove => commands
                    .entity(entity)
                    // PERF: insert as bundle to reduce archetype moves
                    .insert((sink, PlaybackRemoveMarker)),
            };
        }
    }
}

pub(crate) fn cleanup_finished_audio<T: Decodable + Asset>(
    mut commands: Commands,
    query_nonspatial_remove: Query<
        (Entity, &AudioSink),
        (With<PlaybackRemoveMarker>, With<AudioPlayer<T>>),
    >,
    query_spatial_remove: Query<
        (Entity, &SpatialAudioSink),
        (With<PlaybackRemoveMarker>, With<AudioPlayer<T>>),
    >,
) {
    commands.despawn_all_where::<
        AnyOf<(&AudioSink, &SpatialAudioSink)>,
        (With<PlaybackDespawnMarker>, With<AudioPlayer<T>>)
    >(
        |(sink, spatial)|
            sink.is_some_and(AudioSinkPlayback::empty) || spatial.is_some_and(AudioSinkPlayback::empty)
    );

    for (entity, sink) in &query_nonspatial_remove {
        if sink.sink.empty() {
            commands.entity(entity).remove::<(
                AudioPlayer<T>,
                AudioSink,
                PlaybackSettings,
                PlaybackRemoveMarker,
            )>();
        }
    }
    for (entity, sink) in &query_spatial_remove {
        if sink.sink.empty() {
            commands.entity(entity).remove::<(
                AudioPlayer<T>,
                SpatialAudioSink,
                PlaybackSettings,
                PlaybackRemoveMarker,
            )>();
        }
    }
}

/// Run Condition to only play audio if the audio output is available
pub(crate) fn audio_output_available(audio_output: Res<AudioOutput>) -> bool {
    audio_output.stream.is_some()
}

/// Updates spatial audio sinks when emitter positions change.
pub(crate) fn update_emitter_positions(
    mut emitters: Query<
        (&GlobalTransform, &SpatialAudioSink, &PlaybackSettings),
        Or<(Changed<GlobalTransform>, Changed<PlaybackSettings>)>,
    >,
    default_spatial_scale: Res<DefaultSpatialScale>,
) {
    for (transform, sink, settings) in emitters.iter_mut() {
        let scale = settings.spatial_scale.unwrap_or(default_spatial_scale.0).0;

        let translation = transform.translation() * scale;
        sink.set_emitter_position(translation);
    }
}

/// Updates spatial audio sink ear positions when spatial listeners change.
pub(crate) fn update_listener_positions(
    mut emitters: Query<(&SpatialAudioSink, &PlaybackSettings)>,
    changed_listener: Query<
        (),
        (
            Or<(
                Changed<SpatialListener>,
                Changed<GlobalTransform>,
                Changed<PlaybackSettings>,
            )>,
            With<SpatialListener>,
        ),
    >,
    ear_positions: EarPositions,
    default_spatial_scale: Res<DefaultSpatialScale>,
) {
    if !default_spatial_scale.is_changed() && changed_listener.is_empty() {
        return;
    }

    let (left_ear, right_ear) = ear_positions.get();

    for (sink, settings) in emitters.iter_mut() {
        let scale = settings.spatial_scale.unwrap_or(default_spatial_scale.0).0;

        sink.set_ears_position(left_ear * scale, right_ear * scale);
    }
}
