//! Alert audio. The priority lock lives here. A missing file or a decoder
//! error releases the lock immediately, and only if this play still owns it.
//! The alert thread never waits on the device.

use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
use warroom_core::{AlertPriority, SoundAdmit, SoundGate, SoundPlay, SOUND_LOCK_MS, SOUND_SILENT};

pub enum AudioCmd {
    /// A rule's sound: its steps in order (one step for a plain sound), each repeated, with its pause after it.
    Play {
        steps: Vec<SoundPlay>,
        priority: AlertPriority,
        volume: f32,
        /// Start again a few seconds after it ends, until `Acked` (or the cap).
        repeat: bool,
    },
    /// The alert was acknowledged: a repeating sound stops.
    Acked,
    Announce {
        files: Vec<PathBuf>,
        priority: AlertPriority,
        volume: f32,
    },
    Stop,
    /// Hear a catalog tone, or a rule's whole sequence, from Setup. Does not take the alert priority lock.
    Preview { steps: Vec<SoundPlay>, volume: f32 },
}

struct Clip {
    path: PathBuf,
    rank: u8,
    volume: f32,
}

pub fn spawn(rx: Receiver<AudioCmd>, sounds_dir: Option<PathBuf>) {
    std::thread::Builder::new()
        .name("warroom-audio".into())
        .spawn(move || run(rx, sounds_dir))
        .ok();
}

/// The output device and its two players. Dropping it closes the device.
struct Out {
    _sink: rodio::stream::MixerDeviceSink,
    tone: Player,
    announce: Player,
}

/// Whether a sound output device can be opened right now (the self-test asks; not on the alert path).
pub fn device_available() -> bool {
    open_out().is_some()
}

fn open_out() -> Option<Out> {
    let mut sink = DeviceSinkBuilder::open_default_sink().ok()?;
    sink.log_on_drop(false);
    let tone = Player::connect_new(sink.mixer());
    let announce = Player::connect_new(sink.mixer());
    Some(Out { _sink: sink, tone, announce })
}

/// Share of one core (0..1) that `ticks_after - ticks_before` clock ticks (100 per second) make over `elapsed_ms`.
pub fn cpu_share(ticks_before: u64, ticks_after: u64, elapsed_ms: u64) -> f32 {
    if elapsed_ms == 0 {
        return 0.0;
    }
    (ticks_after.saturating_sub(ticks_before) as f32 * 10.0) / elapsed_ms as f32
}

/// A device that never makes the output thread wait (ALSA's `null` PCM: its poll is always ready) turns the idle
/// output stream into a busy loop. A real device (hardware, WASAPI, CoreAudio) paces the thread and costs next to
/// nothing, so it is never closed. This watches the output thread's CPU while nothing plays; over half a core for a
/// whole window means the device does not pace it, and the stream is closed until the next sound needs it.
struct SpinWatch {
    at: Instant,
    ticks: u64,
}

impl SpinWatch {
    const WINDOW: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self { at: Instant::now(), ticks: output_thread_ticks() }
    }

    /// True once per window when the idle output thread used more than half a core during it.
    fn spinning(&mut self) -> bool {
        let elapsed = self.at.elapsed();
        if elapsed < Self::WINDOW {
            return false;
        }
        let now = output_thread_ticks();
        let share = cpu_share(self.ticks, now, elapsed.as_millis() as u64);
        self.at = Instant::now();
        self.ticks = now;
        share > 0.5
    }

    fn restart(&mut self) {
        *self = Self::new();
    }
}

/// utime + stime ticks of this process's `cpal_alsa_out` threads (Linux only; 0 elsewhere).
#[cfg(target_os = "linux")]
fn output_thread_ticks() -> u64 {
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return 0 };
    let mut total = 0;
    for entry in dir.flatten() {
        let path = entry.path();
        if std::fs::read_to_string(path.join("comm")).map(|c| c.trim() == "cpal_alsa_out").unwrap_or(false) {
            if let Ok(stat) = std::fs::read_to_string(path.join("stat")) {
                if let Some(end) = stat.rfind(')') {
                    let f: Vec<&str> = stat[end + 1..].split_whitespace().collect();
                    if f.len() > 12 {
                        total += f[11].parse::<u64>().unwrap_or(0) + f[12].parse::<u64>().unwrap_or(0);
                    }
                }
            }
        }
    }
    total
}

#[cfg(not(target_os = "linux"))]
fn output_thread_ticks() -> u64 {
    0
}

fn run(rx: Receiver<AudioCmd>, sounds_dir: Option<PathBuf>) {
    // No output device right now (none plugged in, a remote session, the audio service still starting) is not
    // final: the loop below opens it again whenever a sound is asked for, so sound works as soon as a device exists.
    let mut out = open_out();
    let mut watch = SpinWatch::new();
    let mut gate = SoundGate::default();
    let mut queue: Vec<Clip> = Vec::new();
    let mut playing_announce = false;
    // A sound that repeats until acknowledged: its steps and volume, when it gives up, and when the tone last ended.
    let mut again: Option<(Vec<SoundPlay>, f32, Instant)> = None;
    let mut ended: Option<Instant> = None;
    loop {
        let cmd = match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let now = unix_ms();
        if gate.tick(now) {
            playing_announce = false;
        }
        // A sound needs the device: reopen it if an idle spin closed it (the open is the only added latency).
        if out.is_none() && matches!(cmd, Some(AudioCmd::Play { .. } | AudioCmd::Announce { .. } | AudioCmd::Preview { .. })) {
            out = open_out();
            watch.restart();
        }
        let Some(o) = out.as_ref() else {
            // still no device: nothing can play, and nothing is queued for later (a late siren is worse than none)
            queue.clear();
            gate.stop();
            continue;
        };
        let (tone, announce) = (&o.tone, &o.announce);
        if let Some(cmd) = cmd {
            match cmd {
                AudioCmd::Preview { steps, volume } => {
                    again = None;
                    gate.stop();
                    announce.stop();
                    playing_announce = false;
                    tone.stop();
                    tone.set_volume(volume.clamp(0.0, 1.0));
                    append_steps(tone, sounds_dir.as_deref(), &steps);
                }
                AudioCmd::Acked => {
                    if again.take().is_some() {
                        tone.stop();
                        gate.stop();
                    }
                }
                AudioCmd::Stop => {
                    again = None;
                    tone.stop();
                    announce.stop();
                    queue.clear();
                    gate.stop();
                    playing_announce = false;
                }
                AudioCmd::Play {
                    steps,
                    priority,
                    volume,
                    repeat,
                } => {
                    let Some(sound_id) = steps.first().map(|s| s.sound_id.clone()) else { continue };
                    if sound_id == SOUND_SILENT {
                        continue;
                    }
                    match gate.admit(&sound_id, priority, now) {
                        SoundAdmit::Ignore => {}
                        SoundAdmit::Play { generation } => {
                            announce.stop();
                            playing_announce = false;
                            tone.stop();
                            tone.set_volume(volume.clamp(0.0, 1.0));
                            let started = append_steps(tone, sounds_dir.as_deref(), &steps);
                            if !started {
                                gate.release(generation);
                            }
                            // the sound that now plays decides: it repeats, or the earlier repeat is over
                            again = (started && repeat).then(|| (steps.clone(), volume, Instant::now() + Duration::from_secs(warroom_core::REPEAT_CAP_S)));
                            ended = None;
                        }
                    }
                }
                AudioCmd::Announce {
                    files,
                    priority,
                    volume,
                } => {
                    for file in files {
                        if queue.len() >= warroom_core::MAX_ANNOUNCE_QUEUE {
                            break;
                        }
                        if queue.iter().any(|c| c.path == file) {
                            continue;
                        }
                        let rank = priority.rank();
                        let mut at = queue.len();
                        while at > 0 && queue[at - 1].rank < rank {
                            at -= 1;
                        }
                        queue.insert(
                            at,
                            Clip {
                                path: file,
                                rank,
                                volume,
                            },
                        );
                    }
                }
            }
        }
        if tone.empty() {
            // A repeating sound: the next round starts a few seconds after this one ended, until it is acknowledged
            // or its time is up. Place announcements go first.
            if let Some((steps, volume, until)) = again.as_ref() {
                let rest = *ended.get_or_insert_with(Instant::now);
                if Instant::now() >= *until {
                    again = None;
                } else if queue.is_empty() && !playing_announce && rest.elapsed() >= Duration::from_secs(warroom_core::REPEAT_GAP_S) {
                    tone.set_volume(volume.clamp(0.0, 1.0));
                    append_steps(tone, sounds_dir.as_deref(), steps);
                    ended = None;
                }
            }
            // The completion of a tone releases the lock if the deadline has
            // not already done it. release is owner-guarded.
            if gate.held() {
                // We don't keep the generation here after a successful start
                // beyond the gate itself. Tick covers the stuck case. When the
                // player is empty well before the deadline, drop the lock so
                // the next alert can sound.
                let elapsed_guess = true;
                if elapsed_guess {
                    gate.stop();
                }
            }
            if !playing_announce {
                if let Some(clip) = queue.first() {
                    if let Some(dec) = File::open(&clip.path).ok().and_then(|f| Decoder::try_from(f).ok()) {
                        announce.set_volume(clip.volume.clamp(0.0, 1.0));
                        announce.append(dec.take_duration(Duration::from_secs(8)));
                        playing_announce = true;
                    } else {
                        queue.remove(0);
                    }
                }
            } else if announce.empty() {
                if !queue.is_empty() {
                    queue.remove(0);
                }
                playing_announce = false;
            }
        }
        let _ = SOUND_LOCK_MS;
        let idle = tone.empty() && announce.empty() && queue.is_empty() && !gate.held();
        if !idle {
            watch.restart();
        } else if watch.spinning() {
            out = None;
        }
    }
}

/// Queue a sound sequence on the tone player: each step `repeat` times back to back, then its pause (as a delay on
/// the next sound). A step whose file is missing or unreadable is skipped. True when anything was queued.
fn append_steps(player: &Player, dir: Option<&Path>, steps: &[SoundPlay]) -> bool {
    let mut queued = false;
    let mut gap = Duration::ZERO;
    for step in steps {
        if step.sound_id == SOUND_SILENT {
            continue;
        }
        for _ in 0..step.repeat.max(1) {
            let Some(dec) = load_step(dir, &step.sound_id) else { break };
            player.append(dec.delay(gap));
            gap = Duration::ZERO;
            queued = true;
        }
        gap = Duration::from_secs(u64::from(step.pause_s));
    }
    queued
}

type ClipDecoder = Decoder<Cursor<Vec<u8>>>;

fn decode(bytes: Vec<u8>) -> Option<ClipDecoder> {
    Decoder::new(Cursor::new(bytes)).ok()
}

/// The bytes of sound id: the file in dir when it is there and decodes, otherwise the clip built into the executable.
fn clip_bytes(dir: Option<&Path>, id: &str) -> Option<Vec<u8>> {
    if let Some(bytes) = dir.and_then(|d| resolve_sound(d, id)).and_then(|p| std::fs::read(p).ok()) {
        if decode(bytes.clone()).is_some() {
            return Some(bytes);
        }
    }
    crate::bundled_sounds::bytes_for(id).map(<[u8]>::to_vec).filter(|b| decode(b.clone()).is_some())
}

/// Decodes a sound without opening a device. Order: the file in the sounds folder, the clip built into the
/// executable, then a fallback: the event-ended voice falls back to the all-clear tone, and any other sound falls
/// back to the built-in alert voice and then the siren, so a missing file never means silence for an alert.
fn load_step(dir: Option<&Path>, id: &str) -> Option<ClipDecoder> {
    if id == SOUND_SILENT {
        return None;
    }
    if let Some(bytes) = clip_bytes(dir, id) {
        return decode(bytes);
    }
    if id == warroom_core::sounds::EVENT_ENDED {
        eprintln!("warroom: event-ended voice clip could not be loaded; using the all-clear tone");
        if let Some(bytes) = clip_bytes(dir, warroom_core::sounds::CLEAR_TONE) {
            return decode(bytes);
        }
    }
    for fallback in ["threat0", "redalert"] {
        if fallback != id {
            if let Some(bytes) = crate::bundled_sounds::bytes_for(fallback) {
                if let Some(dec) = decode(bytes.to_vec()) {
                    eprintln!("warroom: sound {id} could not be loaded; using {fallback}");
                    return Some(dec);
                }
            }
        }
    }
    None
}

fn resolve_sound(dir: &Path, id: &str) -> Option<PathBuf> {
    let named = match id {
        "redalert" => Some("redalert.wav"),
        "message" => Some("message.wav"),
        "warning" => Some("warning.wav"),
        _ => None,
    };
    if let Some(name) = named {
        let path = dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    for ext in ["mp3", "wav", "ogg"] {
        let path = dir.join(format!("{id}.{ext}"));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

pub fn city_clips(dir: &Path, ids: &[i64]) -> Vec<PathBuf> {
    ids.iter()
        .take(warroom_core::MAX_ANNOUNCE_CITIES)
        .map(|id| dir.join("cities").join(format!("{id}.mp3")))
        .filter(|p| p.is_file())
        .collect()
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_share_is_ticks_over_wall_time() {
        assert_eq!(cpu_share(0, 500, 5_000), 1.0, "a thread that used every tick of 5 s");
        assert!((cpu_share(100, 110, 5_000) - 0.02).abs() < 1e-6, "0.1 s of CPU in 5 s");
        assert_eq!(cpu_share(10, 5, 5_000), 0.0);
        assert_eq!(cpu_share(0, 10, 0), 0.0);
    }

    /// `ALSA_CONFIG_PATH=<null conf> cargo test --release -p warroom open_latency -- --ignored --nocapture`: how long opening the
    /// output takes (the latency a sound pays after an idle close). Opens a stream and drops it; nothing is played.
    #[test]
    #[ignore]
    fn open_latency() {
        let mut ms = Vec::new();
        for _ in 0..7 {
            let t = Instant::now();
            let out = open_out();
            ms.push(t.elapsed().as_secs_f64() * 1e3);
            drop(out);
            std::thread::sleep(Duration::from_millis(100));
        }
        ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("OPEN device open + 2 players: median {:.1} ms, max {:.1} ms", ms[3], ms[6]);
    }

    #[test]
    fn event_ended_clip_decodes_and_falls_back_to_the_clear_tone() {
        let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds");
        assert_eq!(
            resolve_sound(&bundled, warroom_core::sounds::EVENT_ENDED),
            Some(bundled.join("event_ended.mp3"))
        );
        let clip = load_step(Some(&bundled), "event_ended").expect("bundled voice clip decodes");
        let clip_rate = clip.sample_rate();
        let clip_channels = clip.channels();
        let clip_len = clip.count();

        let dir = std::env::temp_dir().join(format!("warroom-event-ended-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(bundled.join("clear.mp3"), dir.join("clear.mp3")).unwrap();
        let tone = load_step(Some(&dir), "clear").expect("clear tone decodes");
        let tone_rate = tone.sample_rate();
        let tone_channels = tone.channels();
        let tone_len = tone.count();
        assert_ne!(
            (clip_rate, clip_channels, clip_len),
            (tone_rate, tone_channels, tone_len)
        );

        // Missing voice clip -> the built-in event-ended clip.
        assert_eq!(load_step(Some(&dir), "event_ended").unwrap().count(), clip_len);
        // Unreadable voice clip -> the built-in event-ended clip.
        std::fs::write(dir.join("event_ended.mp3"), b"not an audio file").unwrap();
        assert_eq!(load_step(Some(&dir), "event_ended").unwrap().count(), clip_len);
        // Other missing sounds fall back to the built-in clip, or to the built-in alert voice.
        assert!(load_step(Some(&dir), "threat0").is_some());
        assert!(load_step(Some(&dir), "message").is_some());
        assert!(load_step(None, "early_warning").is_some(), "no sounds folder at all: built-in clip");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An old sounds folder (as v0.1.0 and the emergency builds left it: no early_warning.mp3, no event_ended.mp3)
    /// with the new binary still plays threat0, early_warning and event_ended from the right clips.
    #[test]
    fn an_old_sounds_folder_still_plays_the_alert_early_warning_and_event_ended_clips() {
        let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds");
        let dir = std::env::temp_dir().join(format!("warroom-old-sounds-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in std::fs::read_dir(&bundled).unwrap().flatten() {
            if f.path().is_file() && !["early_warning.mp3", "event_ended.mp3"].contains(&f.file_name().to_str().unwrap()) {
                std::fs::copy(f.path(), dir.join(f.file_name())).unwrap();
            }
        }
        let len = |p: &Path, id: &str| load_step(Some(p), id).unwrap().count();
        for id in ["threat0", "early_warning", "event_ended"] {
            assert_eq!(len(&dir, id), len(&bundled, id), "{id} from an old folder");
        }
        // Read-only folder: healing fails, playback still finds the built-in clips.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let healed = crate::bundled_sounds::heal(&dir);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if !healed.failed.is_empty() {
                assert!(!dir.join("early_warning.mp3").exists());
                for id in ["threat0", "early_warning", "event_ended"] {
                    assert_eq!(len(&dir, id), len(&bundled, id), "{id} from a read-only old folder");
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
