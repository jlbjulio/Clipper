//! User settings, stored as readable `key = value` lines in %APPDATA%\Clipper\config.ini.

use std::path::PathBuf;
use std::{env, fs, io};

pub const MOD_ALT: u32 = 1;
pub const MOD_CONTROL: u32 = 2;
pub const MOD_SHIFT: u32 = 4;
pub const MOD_WIN: u32 = 8;

/// A global shortcut as Windows registers it: modifier bits plus a virtual-key code.
/// `vk == 0` means "not assigned".
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Hotkey {
    pub mods: u32,
    pub vk: u32,
}

const MODS: [(u32, &str); 4] = [
    (MOD_CONTROL, "Ctrl"),
    (MOD_ALT, "Alt"),
    (MOD_SHIFT, "Shift"),
    (MOD_WIN, "Win"),
];

fn key_name(vk: u32) -> Option<String> {
    Some(match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x2C => "PrintScreen".into(),
        0x13 => "Pause".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x91 => "ScrollLock".into(),
        _ => return None,
    })
}

impl Hotkey {
    pub const NONE: Hotkey = Hotkey { mods: 0, vk: 0 };

    pub fn is_set(self) -> bool {
        self.vk != 0
    }

    pub fn label(self) -> String {
        if !self.is_set() {
            return "None".into();
        }
        let mut parts: Vec<String> = MODS
            .iter()
            .filter(|(bit, _)| self.mods & bit != 0)
            .map(|(_, n)| n.to_string())
            .collect();
        parts.push(key_name(self.vk).unwrap_or_else(|| format!("0x{:02X}", self.vk)));
        parts.join("+")
    }

    pub fn parse(text: &str) -> Option<Hotkey> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("none") || text.is_empty() {
            return Some(Hotkey::NONE);
        }
        let mut key = Hotkey::NONE;
        for part in text.split('+').map(str::trim) {
            if let Some((bit, _)) = MODS.iter().find(|(_, n)| n.eq_ignore_ascii_case(part)) {
                key.mods |= bit;
            } else if let Some(hex) = part.strip_prefix("0x") {
                key.vk = u32::from_str_radix(hex, 16).ok()?;
            } else {
                key.vk = (1..=0xFE)
                    .find(|&vk| key_name(vk).is_some_and(|n| n.eq_ignore_ascii_case(part)))?;
            }
        }
        key.is_set().then_some(key)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quality {
    Low,
    Medium,
    High,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::Low, Quality::Medium, Quality::High];

    /// Bits per second for H.264: about 15 Mbps at 1080p60 for Medium, scaled by pixel rate.
    pub fn bitrate(self, width: u32, height: u32, fps: u32) -> u32 {
        let bits_per_pixel = match self {
            Quality::Low => 0.035,
            Quality::Medium => 0.12,
            Quality::High => 0.2,
        };
        (width as f64 * height as f64 * fps as f64 * bits_per_pixel).clamp(1e6, 100e6) as u32
    }

    fn key(self) -> &'static str {
        match self {
            Quality::Low => "low",
            Quality::Medium => "medium",
            Quality::High => "high",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub const ALL: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Av1];

    fn key(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
        }
    }
}

/// What "system audio" records: every program, or only the game being recorded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AudioSource {
    All,
    Game,
}

impl AudioSource {
    pub const ALL: [AudioSource; 2] = [AudioSource::All, AudioSource::Game];

    fn key(self) -> &'static str {
        match self {
            AudioSource::All => "all",
            AudioSource::Game => "game",
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Config {
    pub clip_secs: u32,
    pub fps: u32,
    pub quality: Quality,
    /// Target bitrate in kbps, overriding `quality`; 0 uses the quality preset.
    pub bitrate_kbps: u32,
    pub cursor: bool,
    pub system_audio: bool,
    pub mic: bool,
    /// Playback device to record by name; empty picks automatically.
    pub system_device: String,
    /// Microphone by name; empty uses the Windows default.
    pub mic_device: String,
    /// Record the desktop while no game is open; off records games only.
    pub record_desktop: bool,
    /// Programs the user added as games, for those detection misses.
    pub extra_games: Vec<PathBuf>,
    /// Programs the user marked as not games, even when detection says they are.
    pub ignored_games: Vec<PathBuf>,
    /// Record the monitor holding the focused window; otherwise always `monitor`.
    pub follow_focus: bool,
    /// Device name (\\.\DISPLAY1) of the fixed or fallback monitor; empty means the primary one.
    pub monitor: String,
    /// GPU used to capture and encode; empty lets Windows pick (the one driving the main display).
    pub gpu: String,
    pub clip_key: Hotkey,
    pub shot_key: Hotkey,
    pub pause_key: Hotkey,
    pub clips_dir: PathBuf,
    pub shots_dir: PathBuf,
    pub notify: bool,
    pub autostart: bool,
    pub codec: Codec,
    pub audio_source: AudioSource,
    /// Game and microphone on tracks of their own besides the mix.
    pub separate_tracks: bool,
    /// The game's name in clip and screenshot file names.
    pub name_by_game: bool,
    /// A subfolder per game inside the clips and screenshots folders.
    pub folder_per_game: bool,
    /// Tone-map an HDR screen to SDR so clips look right everywhere.
    pub hdr_tonemap: bool,
    pub update_check: bool,
}

pub const CLIP_LENGTHS: [u32; 7] = [15, 30, 60, 90, 120, 300, 600];
pub const FRAME_RATES: [u32; 2] = [30, 60];
/// Accepted custom bitrates in kbps.
pub const BITRATES: std::ops::RangeInclusive<u32> = 1_000..=100_000;

/// Videos\Captures, where Windows' own Game Bar saves clips and screenshots. The Videos folder
/// comes from Windows, so it follows a library moved to OneDrive or another drive.
fn captures() -> PathBuf {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_Videos)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default()).join("Videos")
        })
        .join("Captures")
}

/// A folder Windows knows by id (Videos, Downloads...), wherever the user moved it.
pub fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }
        .ok()
        .and_then(|p| {
            let path = unsafe { p.to_string() }.ok();
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _)) };
            path
        })
        .map(PathBuf::from)
}

/// True when `path` is inside `dir`, ignoring case as Windows does.
pub fn is_inside(path: &std::path::Path, dir: &std::path::Path) -> bool {
    let dir = dir.to_string_lossy().trim_end_matches('\\').to_lowercase() + "\\";
    path.to_string_lossy().to_lowercase().starts_with(&dir)
}

/// Paths separated by `|`, which Windows never allows in a path.
fn path_list(value: &str) -> Vec<PathBuf> {
    value
        .split('|')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn path_text(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join("|")
}

impl Default for Config {
    fn default() -> Self {
        Self {
            clip_secs: 30,
            fps: 60,
            quality: Quality::Medium,
            bitrate_kbps: 0,
            cursor: true,
            system_audio: true,
            mic: true,
            system_device: String::new(),
            mic_device: String::new(),
            record_desktop: false,
            extra_games: Vec::new(),
            ignored_games: Vec::new(),
            follow_focus: true,
            monitor: String::new(),
            gpu: String::new(),
            clip_key: Hotkey {
                mods: MOD_ALT,
                vk: 0x47,
            }, // Alt+G
            shot_key: Hotkey {
                mods: MOD_ALT,
                vk: 0x70,
            }, // Alt+F1
            pause_key: Hotkey {
                mods: MOD_ALT,
                vk: 0x78,
            }, // Alt+F9
            clips_dir: captures(),
            shots_dir: captures(),
            notify: true,
            autostart: true,
            codec: Codec::H264,
            audio_source: AudioSource::All,
            separate_tracks: false,
            name_by_game: true,
            folder_per_game: false,
            hdr_tonemap: true,
            update_check: false,
        }
    }
}

pub fn dir() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join("Clipper")
}

fn path() -> PathBuf {
    dir().join("config.ini")
}

impl Config {
    /// Reads the saved settings; missing or unreadable values keep their defaults.
    pub fn load() -> Config {
        fs::read_to_string(path())
            .map(|t| Config::parse(&t))
            .unwrap_or_default()
    }

    pub fn parse(text: &str) -> Config {
        let mut c = Config::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let flag = || match value {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
            match key.trim() {
                "clip_seconds" => {
                    c.clip_secs = value
                        .parse()
                        .ok()
                        .filter(|v| (5..=600).contains(v))
                        .unwrap_or(c.clip_secs)
                }
                "fps" => {
                    c.fps = value
                        .parse()
                        .ok()
                        .filter(|v| FRAME_RATES.contains(v))
                        .unwrap_or(c.fps)
                }
                "quality" => {
                    c.quality = Quality::ALL
                        .into_iter()
                        .find(|q| q.key() == value)
                        .unwrap_or(c.quality)
                }
                "bitrate_kbps" => {
                    c.bitrate_kbps = value
                        .parse()
                        .ok()
                        .filter(|v| *v == 0 || BITRATES.contains(v))
                        .unwrap_or(c.bitrate_kbps)
                }
                "cursor" => c.cursor = flag().unwrap_or(c.cursor),
                "system_audio" => c.system_audio = flag().unwrap_or(c.system_audio),
                "microphone" => c.mic = flag().unwrap_or(c.mic),
                "system_audio_device" => c.system_device = value.to_string(),
                "microphone_device" => c.mic_device = value.to_string(),
                "record_desktop" => c.record_desktop = flag().unwrap_or(c.record_desktop),
                "extra_games" => c.extra_games = path_list(value),
                "ignored_games" => c.ignored_games = path_list(value),
                "follow_focus" => c.follow_focus = flag().unwrap_or(c.follow_focus),
                "monitor" => c.monitor = value.to_string(),
                "gpu" => c.gpu = value.to_string(),
                "clip_hotkey" => c.clip_key = Hotkey::parse(value).unwrap_or(c.clip_key),
                "screenshot_hotkey" => c.shot_key = Hotkey::parse(value).unwrap_or(c.shot_key),
                "pause_hotkey" => c.pause_key = Hotkey::parse(value).unwrap_or(c.pause_key),
                "clips_folder" if !value.is_empty() => c.clips_dir = value.into(),
                "screenshots_folder" if !value.is_empty() => c.shots_dir = value.into(),
                "notifications" => c.notify = flag().unwrap_or(c.notify),
                "start_with_windows" => c.autostart = flag().unwrap_or(c.autostart),
                "codec" => {
                    c.codec = Codec::ALL
                        .into_iter()
                        .find(|k| k.key() == value)
                        .unwrap_or(c.codec)
                }
                "audio_source" => {
                    c.audio_source = AudioSource::ALL
                        .into_iter()
                        .find(|k| k.key() == value)
                        .unwrap_or(c.audio_source)
                }
                "separate_tracks" => c.separate_tracks = flag().unwrap_or(c.separate_tracks),
                "name_by_game" => c.name_by_game = flag().unwrap_or(c.name_by_game),
                "folder_per_game" => c.folder_per_game = flag().unwrap_or(c.folder_per_game),
                "hdr_tonemap" => c.hdr_tonemap = flag().unwrap_or(c.hdr_tonemap),
                "update_check" => c.update_check = flag().unwrap_or(c.update_check),
                _ => {}
            }
        }
        c
    }

    pub fn to_text(&self) -> String {
        format!(
            "# Clipper settings. Edit here or from the tray icon > Settings.\n\
             clip_seconds = {}\nfps = {}\nquality = {}\nbitrate_kbps = {}\ncursor = {}\n\
             system_audio = {}\nmicrophone = {}\nsystem_audio_device = {}\nmicrophone_device = {}\n\
             record_desktop = {}\nextra_games = {}\nignored_games = {}\n\
             follow_focus = {}\nmonitor = {}\ngpu = {}\n\
             clip_hotkey = {}\nscreenshot_hotkey = {}\npause_hotkey = {}\n\
             clips_folder = {}\nscreenshots_folder = {}\n\
             notifications = {}\nstart_with_windows = {}\n\
             codec = {}\naudio_source = {}\nseparate_tracks = {}\n\
             name_by_game = {}\nfolder_per_game = {}\nhdr_tonemap = {}\nupdate_check = {}\n",
            self.clip_secs,
            self.fps,
            self.quality.key(),
            self.bitrate_kbps,
            self.cursor,
            self.system_audio,
            self.mic,
            self.system_device,
            self.mic_device,
            self.record_desktop,
            path_text(&self.extra_games),
            path_text(&self.ignored_games),
            self.follow_focus,
            self.monitor,
            self.gpu,
            self.clip_key.label(),
            self.shot_key.label(),
            self.pause_key.label(),
            self.clips_dir.display(),
            self.shots_dir.display(),
            self.notify,
            self.autostart,
            self.codec.key(),
            self.audio_source.key(),
            self.separate_tracks,
            self.name_by_game,
            self.folder_per_game,
            self.hdr_tonemap,
            self.update_check,
        )
    }

    /// True when two actions share a shortcut: only one of them could ever fire.
    pub fn duplicate_keys(&self) -> bool {
        let keys = [self.clip_key, self.shot_key, self.pause_key];
        keys.iter()
            .enumerate()
            .any(|(i, k)| k.is_set() && keys[..i].contains(k))
    }

    pub fn save(&self) -> io::Result<()> {
        fs::create_dir_all(dir())?;
        // Write then rename so a crash never leaves a half-written file behind.
        let tmp = path().with_extension("tmp");
        fs::write(&tmp, self.to_text())?;
        fs::rename(tmp, path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_field() {
        let c = Config {
            clip_secs: 90,
            fps: 30,
            quality: Quality::High,
            bitrate_kbps: 16_000,
            cursor: false,
            system_audio: false,
            mic: false,
            system_device: "SteelSeries Sonar - Gaming (SteelSeries Sonar Virtual Audio Device)"
                .into(),
            mic_device: "Microphone (Blue Snowball)".into(),
            record_desktop: true,
            extra_games: vec![
                r"D:\Games\Some Private Server\wow.exe".into(),
                r"C:\itch\tiny game\game.exe".into(),
            ],
            ignored_games: vec![
                r"C:\Program Files\Some Launcher\launcher.exe".into(),
                r"D:\Tools\benchmark.exe".into(),
            ],
            follow_focus: false,
            monitor: r"\\.\DISPLAY2".into(),
            gpu: "NVIDIA GeForce RTX 3050 Laptop GPU".into(),
            clip_key: Hotkey {
                mods: MOD_CONTROL | MOD_SHIFT,
                vk: 0x43,
            },
            shot_key: Hotkey::NONE,
            pause_key: Hotkey {
                mods: MOD_WIN,
                vk: 0x2C,
            },
            clips_dir: r"D:\Clips".into(),
            shots_dir: r"D:\Shots".into(),
            notify: false,
            autostart: false,
            codec: Codec::Av1,
            audio_source: AudioSource::Game,
            separate_tracks: true,
            name_by_game: false,
            folder_per_game: true,
            hdr_tonemap: false,
            update_check: true,
        };
        assert_eq!(Config::parse(&c.to_text()), c);
        let hevc = Config {
            codec: Codec::Hevc,
            ..Config::default()
        };
        assert_eq!(Config::parse(&hevc.to_text()).codec, Codec::Hevc);
    }

    #[test]
    fn bad_values_fall_back_to_defaults() {
        let c = Config::parse(
            "fps = 75\nclip_seconds = -3\nquality = ultra\nclip_hotkey = Alt+Banana\ncursor = maybe\n\
             bitrate_kbps = 50\nrecord_desktop = sometimes\ncodec = vp9\naudio_source = mic\n\
             separate_tracks = 1\nname_by_game = yes\nfolder_per_game = no\nhdr_tonemap = on\n\
             update_check = daily\nclip_seconds = 601",
        );
        assert_eq!(c, Config::default());
    }

    #[test]
    fn new_settings_default_to_todays_behavior() {
        let c = Config::parse("");
        assert_eq!(
            (c.codec, c.audio_source, c.separate_tracks),
            (Codec::H264, AudioSource::All, false)
        );
        assert_eq!(
            (
                c.name_by_game,
                c.folder_per_game,
                c.hdr_tonemap,
                c.update_check
            ),
            (true, false, true, false)
        );
        // Buffers up to ten minutes are accepted.
        assert_eq!(Config::parse("clip_seconds = 600").clip_secs, 600);
    }

    #[test]
    fn ignored_games_skip_empty_entries_and_default_to_none() {
        assert!(Config::parse("").ignored_games.is_empty());
        let c = Config::parse(r"ignored_games = C:\a\one.exe| |D:\b two\two.exe|");
        assert_eq!(
            c.ignored_games,
            vec![
                PathBuf::from(r"C:\a\one.exe"),
                PathBuf::from(r"D:\b two\two.exe")
            ]
        );
        // An empty list is written as an empty value and reads back empty.
        assert!(
            Config::parse(&Config::default().to_text())
                .ignored_games
                .is_empty()
        );
    }

    #[test]
    fn inside_a_folder_ignores_case_and_partial_names() {
        let dl = std::path::Path::new(r"C:\Users\Ana\Downloads");
        assert!(is_inside(
            std::path::Path::new(r"c:\users\ana\downloads\clipper.exe"),
            dl
        ));
        assert!(is_inside(
            std::path::Path::new(r"C:\Users\Ana\Downloads\x\clipper.exe"),
            std::path::Path::new(r"C:\Users\Ana\Downloads\")
        ));
        assert!(!is_inside(
            std::path::Path::new(r"C:\Users\Ana\Downloads2\clipper.exe"),
            dl
        ));
    }

    #[test]
    fn one_shortcut_for_two_actions_is_a_duplicate() {
        let mut c = Config::default();
        assert!(!c.duplicate_keys());
        c.pause_key = c.clip_key;
        assert!(c.duplicate_keys());
        // Unassigned shortcuts never clash.
        c.clip_key = Hotkey::NONE;
        c.pause_key = Hotkey::NONE;
        assert!(!c.duplicate_keys());
    }

    #[test]
    fn hotkey_labels_parse_back() {
        for text in [
            "Alt+F10",
            "Ctrl+Shift+S",
            "Win+PrintScreen",
            "Ctrl+Alt+Num5",
            "None",
        ] {
            assert_eq!(Hotkey::parse(text).unwrap().label(), text);
        }
        assert_eq!(
            Hotkey::parse("alt + f10"),
            Some(Hotkey {
                mods: MOD_ALT,
                vk: 0x79
            })
        );
        assert_eq!(Hotkey::parse("Alt"), None);
    }

    #[test]
    fn medium_quality_is_about_15_mbps_at_1080p60() {
        let b = Quality::Medium.bitrate(1920, 1080, 60);
        assert!((14_000_000..16_000_000).contains(&b), "{b}");
        assert!(
            Quality::Low.bitrate(1920, 1080, 60) < b && b < Quality::High.bitrate(1920, 1080, 60)
        );
    }
}
