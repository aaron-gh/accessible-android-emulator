//! The bridge between AAE's Rust core and its native host apps.
//!
//! UniFFI generates Swift bindings from this file (C# and Kotlin later), so the
//! Mac app calls the core as an ordinary Swift library. Everything here is
//! coarse-grained: one call per user action, with progress reported as
//! sentences ready to show or announce.
//!
//! Async calls run on a tokio runtime owned by this crate, so the host
//! language's own async machinery never needs to know about tokio.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use aae_core::adb::Adb;
use aae_core::apk::ServiceKind;
use aae_core::audio::AudioPlayer;
use aae_core::catalog::{self, Catalogue, InstallProgress};
use aae_core::control::Controller;
use aae_core::device::{Device, DeviceStore, Profile, human_size};
use aae_core::emulator::{self, StartOptions};
use aae_core::gestures::{self, Gesture};
use aae_core::logcat::{self, LogStream};
use aae_core::provision::{self, ProvisionOptions};
use aae_core::sdk::{Sdk, image_kind};
use aae_core::setup;
use aae_core::{inspector, tts};
use aae_core::keyboard_layouts::{self, Layout};
use aae_core::{keys, lifecycle};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;

uniffi::setup_scaffolding!();

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("aae-core")
            .enable_all()
            .build()
            .expect("the tokio runtime could not start")
    })
}

/// Runs a future on AAE's runtime and waits for it from any async context.
async fn on_runtime<T: Send + 'static>(
    future: impl Future<Output = Result<T, AaeError>> + Send + 'static,
) -> Result<T, AaeError> {
    runtime()
        .spawn(future)
        .await
        .map_err(|e| AaeError::Failed {
            message: e.to_string(),
        })?
}

/// Every error, as a message written to be read aloud.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum AaeError {
    #[error("{message}")]
    Failed { message: String },
}

impl From<aae_core::Error> for AaeError {
    fn from(e: aae_core::Error) -> Self {
        AaeError::Failed {
            message: e.to_string(),
        }
    }
}

/// Receives progress sentences during long operations.
#[uniffi::export(with_foreign)]
pub trait ProgressListener: Send + Sync {
    fn progress(&self, message: String);
}

/// Speaks for a device's screen reader, for the speech bridge. Called on
/// AAE's runtime: hand the work to the main thread.
#[uniffi::export(with_foreign)]
pub trait SpeechBridgeListener: Send + Sync {
    /// Speak this, then call `Session::speech_finished` with its id, also
    /// when it's stopped. `language` is such as "en-US"; `rate` and `pitch`
    /// are Android's, 100 being normal.
    fn speak(&self, id: u64, text: String, language: String, rate: u32, pitch: u32);
    /// Stop speaking at once.
    fn stop(&self);
}

/// A device, as the host app lists it.
#[derive(uniffi::Record, Clone)]
pub struct DeviceInfo {
    /// The emulator's name for it. Stable; use it to refer to the device.
    pub id: String,
    /// The name the user chose.
    pub name: String,
    /// Such as "Android 16 (API 36)".
    pub android: String,
    /// Such as "With Google Play".
    pub kind: String,
    /// Such as "Phone".
    pub profile: String,
    pub running: bool,
    /// The screen reader's package, if one is set up.
    pub screen_reader: Option<String>,
    /// The user chose to go without a screen reader; don't offer one again.
    pub screen_reader_declined: bool,
    /// The speech log is recording what the screen reader says.
    pub speech_log: bool,
    /// Backtalk runs on this device's Android version (8.0 and later).
    pub backtalk_supported: bool,
    /// How loud AAE plays it on the Mac, from 0 to 1.
    pub volume: f32,
    /// The computer's output it plays through, by name; None is the default.
    pub audio_output: Option<String>,
    /// Speech bridge on.
    pub speech_bridge: bool,
    /// Which run of the emulator it is, while running: it changes when the
    /// device is stopped and started again, by any of AAE's programs, so an
    /// app can tell its connection is to one that's gone.
    pub instance: Option<String>,
}

impl DeviceInfo {
    fn from_device(device: &Device) -> Self {
        DeviceInfo {
            id: device.id.clone(),
            name: device.meta.name.clone(),
            android: device.android(),
            kind: image_kind(&device.meta.tag).to_string(),
            profile: if device.meta.kind == aae_core::device::DeviceKind::Googlebook {
                "Laptop".to_string()
            } else {
                device.meta.profile.describe().to_string()
            },
            running: emulator::running(device).is_ok(),
            instance: emulator::running(device).ok().map(|r| instance(&r)),
            screen_reader: device
                .meta
                .screen_reader
                .as_deref()
                .and_then(|c| c.split('/').next())
                .map(String::from),
            screen_reader_declined: device.meta.screen_reader_declined,
            speech_log: device.meta.speech_log_on(),
            backtalk_supported: device.meta.api >= aae_core::screenreader::BACKTALK_MIN_API,
            volume: device.meta.playback_volume.unwrap_or(1.0),
            audio_output: device.meta.audio_output.clone(),
            speech_bridge: device.meta.speech_bridge,
        }
    }
}

/// Names a run of the emulator, by its process and gRPC port.
fn instance(runtime: &aae_core::device::RuntimeInfo) -> String {
    format!("{} {}", runtime.pid, runtime.grpc_port)
}

/// An Android version installed on this computer.
#[derive(uniffi::Record, Clone)]
pub struct ImageInfo {
    /// Pass this to `create_device`.
    pub sysdir: String,
    pub api: u32,
    /// Which release, as "37.0", "36.1" or a preview's "37.2-beta3".
    pub release: String,
    /// Such as "Android 16 (API 36), With Google Play".
    pub description: String,
    /// "Watch" or "TV" for Wear OS and TV versions; empty for the rest.
    pub form: String,
}

/// An installed Android version, with what it costs and who uses it.
#[derive(uniffi::Record, Clone)]
pub struct InstalledImageInfo {
    /// Pass this to `remove_image`.
    pub sysdir: String,
    /// Such as "Android 16 (API 36), With Google Play".
    pub description: String,
    /// Its disk space, in words.
    pub size: String,
    /// AAE's devices made from it. It can't be deleted while there are any.
    pub devices: Vec<String>,
    /// Other emulator devices, such as Android Studio's, that use it.
    pub other_devices: Vec<String>,
}

/// An Android version AAE can create devices from: installed, or downloadable.
#[derive(uniffi::Record, Clone)]
pub struct VersionInfo {
    /// The SDK's name for it, such as
    /// `system-images;android-36.1;google_apis;arm64-v8a`. Pass it to
    /// `licence_to_accept` and `install_version`.
    pub id: String,
    pub api: u32,
    /// A preview of an upcoming release, rather than a finished one.
    pub preview: bool,
    /// The image type's tag, such as "google_apis".
    pub tag: String,
    /// Such as "Android 15 (API 35), With Google services".
    pub description: String,
    pub installed: bool,
    /// The download size in words, such as "1.7 gigabytes". Empty when installed.
    pub size: String,
    /// Pass this to `create_device` when installed. Empty when not.
    pub sysdir: String,
    /// "Watch" or "TV" for Wear OS and TV versions, whose devices are always
    /// that, whatever size is chosen; empty for the rest.
    pub form: String,
}

/// What `VersionInfo::form` says for an image's tag.
fn form(tag: &str) -> String {
    Profile::for_image(tag).map_or(String::new(), |p| p.describe().to_string())
}

/// A licence the user has to accept before a download.
#[derive(uniffi::Record, Clone)]
pub struct LicenceInfo {
    pub id: String,
    pub text: String,
}

/// One of the SDK tools AAE downloads.
#[derive(uniffi::Record, Clone)]
pub struct ToolInfo {
    /// Such as "Android Emulator".
    pub name: String,
    pub revision: String,
    /// Download size, in words.
    pub size: String,
}

/// What setting up the Android SDK still needs.
#[derive(uniffi::Record, Clone)]
pub struct SetupStatus {
    pub sdk_path: String,
    /// True for AAE's own SDK folder, false for one shared with Android Studio.
    pub own_sdk: bool,
    /// Why this computer can't run the emulator, if it can't.
    pub virtualisation_problem: Option<String>,
    /// Tools to download before AAE can work.
    pub missing: Vec<ToolInfo>,
    /// Tools AAE installed that have newer versions available.
    pub updates: Vec<ToolInfo>,
    /// Installed tools AAE didn't install, such as Android Studio's, which
    /// AAE leaves to whatever installed them.
    pub managed_elsewhere: Vec<String>,
    /// The download size of the missing tools, in words.
    pub missing_size: String,
    /// What's below AAE's minimum about this computer, if anything.
    pub performance_warning: Option<String>,
}

/// Receives download progress.
#[uniffi::export(with_foreign)]
pub trait DownloadListener: Send + Sync {
    /// The percentage downloaded, from 0 to 100.
    fn downloaded(&self, percent: u32);
    /// A stage after the download, in words, such as "Checking the download."
    fn stage(&self, message: String);
}

/// Where a screen reader comes from.
#[derive(uniffi::Enum, Clone)]
pub enum ScreenReaderSource {
    /// Backtalk's latest development build, downloaded from its project.
    Backtalk,
    /// An APK on this computer.
    Apk { path: String },
}

/// One row of the accessibility inspector: a window or an element.
#[derive(uniffi::Record, Clone)]
pub struct InspectorRow {
    pub index: u32,
    /// The row this one is inside, or none for a window.
    pub parent: Option<u32>,
    /// How the row reads, such as "Send, button, disabled".
    pub summary: String,
    /// Every property, one per line.
    pub details: Vec<String>,
}

/// An accessibility problem found on the screen.
#[derive(uniffi::Record, Clone)]
pub struct IssueInfo {
    /// An error, rather than a warning.
    pub error: bool,
    pub message: String,
    pub element: String,
    pub id: Option<String>,
}

/// The screen's accessibility tree and the problems found in it.
#[derive(uniffi::Record, Clone)]
pub struct Inspection {
    /// Windows and elements, each after the row it's inside.
    pub rows: Vec<InspectorRow>,
    pub issues: Vec<IssueInfo>,
    /// The tree as indented text, for copying.
    pub text: String,
    /// The tree as JSON, with every property, for saving.
    pub json: String,
    /// The tree and its problems as a web page, for saving.
    pub html: String,
}

/// One thing the screen reader said.
#[derive(uniffi::Record, Clone)]
pub struct UtteranceInfo {
    /// When, in milliseconds since 1970.
    pub time: u64,
    /// The time as a local clock time, such as "17:42:06.250".
    pub clock: String,
    pub text: String,
}

/// What kind of special part an app has.
#[derive(uniffi::Enum, Clone, Copy)]
pub enum AppPartKind {
    AccessibilityService,
    Keyboard,
    NotificationListener,
    DeviceAdministrator,
}

/// A part of an app that needs the user's say before it runs.
#[derive(uniffi::Record, Clone)]
pub struct AppPartInfo {
    pub kind: AppPartKind,
    /// `package/class`.
    pub component: String,
    /// The class name without its package.
    pub name: String,
    /// In words, such as "an accessibility service".
    pub kind_description: String,
    /// What the user chose before on this device; None if not asked yet.
    pub choice: Option<bool>,
}

impl From<provision::AppPart> for AppPartInfo {
    fn from(part: provision::AppPart) -> Self {
        AppPartInfo {
            kind: match part.kind {
                ServiceKind::Accessibility => AppPartKind::AccessibilityService,
                ServiceKind::InputMethod => AppPartKind::Keyboard,
                ServiceKind::NotificationListener => AppPartKind::NotificationListener,
                ServiceKind::DeviceAdmin => AppPartKind::DeviceAdministrator,
            },
            kind_description: part.kind.describe().to_string(),
            component: part.component,
            name: part.name,
            choice: part.choice,
        }
    }
}

impl From<AppPartInfo> for provision::AppPart {
    fn from(part: AppPartInfo) -> Self {
        provision::AppPart {
            kind: match part.kind {
                AppPartKind::AccessibilityService => ServiceKind::Accessibility,
                AppPartKind::Keyboard => ServiceKind::InputMethod,
                AppPartKind::NotificationListener => ServiceKind::NotificationListener,
                AppPartKind::DeviceAdministrator => ServiceKind::DeviceAdmin,
            },
            component: part.component,
            name: part.name,
            choice: part.choice,
        }
    }
}

/// Whether to turn on an app part.
#[derive(uniffi::Record, Clone)]
pub struct AppChoice {
    pub part: AppPartInfo,
    pub on: bool,
}

/// An installed app and its special parts.
#[derive(uniffi::Record, Clone)]
pub struct InstallResult {
    pub package: String,
    pub parts: Vec<AppPartInfo>,
}

/// A text extra for an intent.
#[derive(uniffi::Record, Clone)]
pub struct IntentExtra {
    pub key: String,
    pub value: String,
}

/// An intent to send.
#[derive(uniffi::Record, Clone)]
pub struct IntentInfo {
    pub action: Option<String>,
    pub data: Option<String>,
    /// An app's package, or `package/class` for one of its screens or receivers.
    pub target: Option<String>,
    pub extras: Vec<IntentExtra>,
    pub broadcast: bool,
}

/// An installed accessibility service.
#[derive(uniffi::Record, Clone)]
pub struct ServiceInfo {
    /// As `package/class`.
    pub component: String,
    pub label: String,
    pub description: String,
    pub screen_reader: bool,
    pub on: bool,
    /// The device's screen reader, as AAE keeps it.
    pub current_screen_reader: bool,
}

/// An installed app.
#[derive(uniffi::Record, Clone)]
pub struct AppInfo {
    pub package: String,
    /// The name people see.
    pub label: String,
    pub version: String,
    pub system: bool,
    pub enabled: bool,
    pub launchable: bool,
}

/// A permission an app asks the user for.
#[derive(uniffi::Record, Clone)]
pub struct PermissionInfo {
    pub name: String,
    /// In words, such as "take pictures and videos".
    pub label: String,
    pub granted: bool,
}

/// A kind of special access.
#[derive(uniffi::Enum, Clone, Copy)]
pub enum AccessKind {
    Battery,
    Overlay,
    Usage,
    WriteSettings,
}

impl From<aae_core::apps::Access> for AccessKind {
    fn from(a: aae_core::apps::Access) -> Self {
        use aae_core::apps::Access;
        match a {
            Access::Battery => AccessKind::Battery,
            Access::Overlay => AccessKind::Overlay,
            Access::Usage => AccessKind::Usage,
            Access::WriteSettings => AccessKind::WriteSettings,
        }
    }
}

impl From<AccessKind> for aae_core::apps::Access {
    fn from(a: AccessKind) -> Self {
        use aae_core::apps::Access;
        match a {
            AccessKind::Battery => Access::Battery,
            AccessKind::Overlay => Access::Overlay,
            AccessKind::Usage => Access::Usage,
            AccessKind::WriteSettings => Access::WriteSettings,
        }
    }
}

/// Special access an app has or hasn't.
#[derive(uniffi::Record, Clone)]
pub struct AccessInfo {
    pub kind: AccessKind,
    /// In words, such as "Unrestricted battery use".
    pub name: String,
    pub allowed: bool,
}

/// An app's permissions and special access.
#[derive(uniffi::Record, Clone)]
pub struct AppPermissions {
    pub permissions: Vec<PermissionInfo>,
    pub access: Vec<AccessInfo>,
}

/// A saved snapshot of a device.
#[derive(uniffi::Record, Clone)]
pub struct SnapshotInfo {
    pub id: String,
    pub name: String,
    pub notes: String,
    /// When it was taken, such as "6 Oct 2026, 20:41".
    pub taken: Option<String>,
    /// Its size, in words.
    pub size: String,
    /// The device started from it, or it was the last one restored.
    pub loaded: bool,
    /// False when this emulator won't restore it.
    pub compatible: bool,
}

/// Changes to the screen, for following it.
#[derive(uniffi::Record, Clone, Copy)]
pub struct ScreenChanges {
    /// Counts up with every change.
    pub count: u64,
    /// How long the screen has been still, in milliseconds.
    pub quiet_ms: u64,
}

/// The device's network.
#[derive(uniffi::Record, Clone)]
pub struct NetworkInfo {
    pub airplane: bool,
    pub wifi: bool,
    pub data: bool,
    /// The speed's name, such as "edge", or none if it was set elsewhere.
    pub speed: Option<String>,
    /// All of it in words.
    pub description: String,
}

/// A network speed to choose: its name for `set_network_speed`, and in words.
#[derive(uniffi::Record, Clone)]
pub struct NetworkSpeedInfo {
    pub name: String,
    pub description: String,
}

/// The speeds a device's network can be set to, fastest first.
#[uniffi::export]
pub fn network_speeds() -> Vec<NetworkSpeedInfo> {
    aae_core::network::Speed::ALL
        .iter()
        .map(|s| NetworkSpeedInfo {
            name: s.name().into(),
            description: s.describe().into(),
        })
        .collect()
}

/// One of a setting's choices.
#[derive(uniffi::Record, Clone)]
pub struct SettingChoice {
    pub value: String,
    pub label: String,
}

/// A language, display or accessibility setting, with its value now.
#[derive(uniffi::Record, Clone)]
pub struct DeviceSettingInfo {
    /// Its name for `change_device_setting`, such as "font-size".
    pub name: String,
    pub label: String,
    /// Its choices. The value now is added if it isn't one of them, such as
    /// a language set in Android's settings.
    pub choices: Vec<SettingChoice>,
    pub value: String,
}

/// What new devices start with, in words: the settings chosen for them, or
/// that they keep Android's own.
#[uniffi::export]
pub fn new_device_settings_description() -> String {
    describe_new_device_settings()
}

fn describe_new_device_settings() -> String {
    use aae_core::device_settings as settings;
    let chosen = settings::for_new_devices();
    if chosen.is_empty() {
        return "New devices start with Android's own display and language settings.".into();
    }
    let parts: Vec<String> = chosen
        .iter()
        .map(|(name, value)| {
            let label = settings::setting(name).map_or(name.as_str(), |s| s.label);
            format!("{label}: {}", settings::label_of(name, value))
        })
        .collect();
    format!("New devices start with {}.", parts.join("; "))
}

/// New devices start with Android's own display and language settings again.
#[uniffi::export]
pub fn forget_new_device_settings() -> Result<String, AaeError> {
    aae_core::device_settings::set_for_new_devices(&[])?;
    Ok(describe_new_device_settings())
}

/// The computer's audio outputs, by name, for choosing which a device plays
/// through.
#[uniffi::export]
pub fn audio_outputs() -> Vec<String> {
    aae_core::audio::output_names()
}

/// A device's hardware: memory and storage in megabytes, processor cores,
/// and the screen's size in pixels and density in dots per inch.
#[derive(uniffi::Record, Clone)]
pub struct HardwareInfo {
    pub memory_mb: u32,
    pub cores: u32,
    pub storage_mb: u32,
    pub width: u32,
    pub height: u32,
    pub density: u32,
    /// Software graphics instead of the computer's graphics adapter.
    pub software_graphics: bool,
}

/// Memory, cores and storage for a new device. None keeps AAE's default.
#[derive(uniffi::Record, Clone, Default)]
pub struct HardwareChoice {
    pub memory_mb: Option<u32>,
    pub cores: Option<u32>,
    pub storage_mb: Option<u32>,
}

impl From<HardwareChoice> for aae_core::hardware::Choice {
    fn from(c: HardwareChoice) -> Self {
        aae_core::hardware::Choice {
            memory_mb: c.memory_mb,
            cores: c.cores,
            storage_mb: c.storage_mb,
        }
    }
}

impl From<aae_core::hardware::Choice> for HardwareChoice {
    fn from(c: aae_core::hardware::Choice) -> Self {
        HardwareChoice {
            memory_mb: c.memory_mb,
            cores: c.cores,
            storage_mb: c.storage_mb,
        }
    }
}

impl From<aae_core::hardware::Hardware> for HardwareInfo {
    fn from(h: aae_core::hardware::Hardware) -> Self {
        HardwareInfo {
            memory_mb: h.memory_mb,
            cores: h.cores,
            storage_mb: h.storage_mb,
            width: h.width,
            height: h.height,
            density: h.density,
            software_graphics: h.software_graphics,
        }
    }
}

/// A battery health to choose: its name for `set_battery_health`, and in words.
#[derive(uniffi::Record, Clone)]
pub struct BatteryHealthInfo {
    pub name: String,
    pub label: String,
}

/// The healths a device's battery can be set to, good first.
#[uniffi::export]
pub fn battery_healths() -> Vec<BatteryHealthInfo> {
    aae_core::control::BatteryHealth::ALL
        .iter()
        .map(|h| BatteryHealthInfo {
            name: h.name().into(),
            label: h.label().into(),
        })
        .collect()
}

/// What the other end of a phone call does.
#[derive(uniffi::Enum, Clone)]
pub enum CallAction {
    /// Call the device from a number, so it rings.
    Ring,
    /// End the call.
    HangUp,
    /// Answer a call the device is making.
    Answer,
    /// Be busy for a call the device is making.
    Busy,
    Hold,
    Resume,
}

/// A point on the screen as the user sees it, in pixels.
#[derive(uniffi::Record, Clone, Copy)]
pub struct ScreenPoint {
    pub x: i32,
    pub y: i32,
}

/// A finger on the computer's touch screen, passed through to the device:
/// `x` and `y` from 0 to 1 across and down the screen as the user sees it.
#[derive(Clone, Copy, Debug)]
pub struct ScreenTouch {
    pub id: i32,
    pub x: f64,
    pub y: f64,
    /// False lifts the finger.
    pub down: bool,
}

/// Fingers down from `screen_touches`, and the screen as it was when the
/// first went down.
#[derive(Default)]
struct Touching {
    screen: Option<gestures::Screen>,
    down: HashSet<i32>,
}

/// A finger on the computer's touchpad, standing in for one on the screen.
#[derive(uniffi::Record, Clone, Copy, Debug, PartialEq)]
pub struct PadTouch {
    /// Which finger, from 0, kept for as long as it's down.
    pub id: i32,
    /// Where it is, as fractions of the screen as the user sees it: 0 at
    /// the left and top, where the status bar is, and 1 at the right and
    /// bottom.
    pub x: f64,
    pub y: f64,
    /// False lifts the finger.
    pub down: bool,
}

/// A point on the screen, as fractions of it as `PadTouch` gives them.
#[derive(uniffi::Record, Clone, Copy, Debug, PartialEq)]
pub struct PadPoint {
    pub x: f64,
    pub y: f64,
}

/// Something on the screen that can be touched.
#[derive(uniffi::Record, Clone)]
pub struct TouchTarget {
    /// What a screen reader would say, such as "Send, button".
    pub label: String,
    /// Its centre.
    pub x: i32,
    pub y: i32,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// The things on the screen that can be touched, and the screen's size as
/// the user sees it.
#[derive(uniffi::Record, Clone)]
pub struct TouchTargets {
    pub width: i32,
    pub height: i32,
    pub targets: Vec<TouchTarget>,
}

/// How a self-test check came out.
#[derive(uniffi::Enum, Clone, Copy, PartialEq)]
pub enum CheckOutcome {
    Passed,
    Warning,
    Failed,
}

/// One self-test check.
#[derive(uniffi::Record, Clone)]
pub struct CheckInfo {
    pub name: String,
    pub outcome: CheckOutcome,
    pub detail: String,
}

/// What the audio check found.
#[derive(uniffi::Record, Clone)]
pub struct AudioCheck {
    pub working: bool,
    /// In words.
    pub message: String,
}

/// What a shell command printed, and how it ended.
#[derive(uniffi::Record, Clone)]
pub struct CommandResult {
    /// Everything it printed, errors included.
    pub output: String,
    /// 0 when it succeeded.
    pub status: i32,
}

/// How important a log line is.
#[derive(uniffi::Enum, Clone, Copy)]
pub enum LogLevel {
    Verbose,
    Debug,
    Info,
    Warning,
    Error,
    Fatal,
}

impl From<logcat::Level> for LogLevel {
    fn from(level: logcat::Level) -> Self {
        match level {
            logcat::Level::Verbose => LogLevel::Verbose,
            logcat::Level::Debug => LogLevel::Debug,
            logcat::Level::Info => LogLevel::Info,
            logcat::Level::Warning => LogLevel::Warning,
            logcat::Level::Error => LogLevel::Error,
            logcat::Level::Fatal => LogLevel::Fatal,
        }
    }
}

impl From<LogLevel> for logcat::Level {
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Verbose => logcat::Level::Verbose,
            LogLevel::Debug => logcat::Level::Debug,
            LogLevel::Info => logcat::Level::Info,
            LogLevel::Warning => logcat::Level::Warning,
            LogLevel::Error => logcat::Level::Error,
            LogLevel::Fatal => logcat::Level::Fatal,
        }
    }
}

/// Which log lines to show. Empty fields match everything.
#[derive(uniffi::Record, Clone)]
pub struct LogFilter {
    /// An app's package name, or another process name.
    pub process: Option<String>,
    pub tag: Option<String>,
    /// The least important level shown.
    pub level: Option<LogLevel>,
    /// Text to find in the tag or message.
    pub text: Option<String>,
}

/// One line of the device log.
#[derive(uniffi::Record, Clone)]
pub struct LogEntryInfo {
    /// Counts up for each line, for asking what's new.
    pub seq: u64,
    /// The time of day, such as "18:27:36.037".
    pub clock: String,
    pub level: LogLevel,
    pub tag: String,
    pub message: String,
    pub process: Option<String>,
    /// The line as a screen reader user wants it, most important part first.
    pub spoken: String,
    /// The line as text, for copying and saving.
    pub line: String,
}

impl Session {
    /// The screen, with its size cached and its rotation read fresh.
    async fn screen(&self) -> Result<gestures::Screen, AaeError> {
        let mut cached = self.screen.lock().await;
        let mut screen = match *cached {
            Some(screen) => screen,
            None => gestures::Screen::read(&self.adb).await?,
        };
        screen.orientation = gestures::display_orientation(&self.adb).await;
        *cached = Some(screen);
        Ok(screen)
    }

    /// The screen as last read, reading it only the first time.
    async fn last_screen(&self) -> Result<gestures::Screen, AaeError> {
        let mut cached = self.screen.lock().await;
        if let Some(screen) = *cached {
            return Ok(screen);
        }
        let screen = gestures::Screen::read(&self.adb).await?;
        *cached = Some(screen);
        Ok(screen)
    }

    /// Streams touches to the device, so they reach it as fast as they come.
    fn pad_send(&self, points: Vec<aae_core::control::TouchPoint>) {
        if points.is_empty() {
            return;
        }
        let mut pad = self.pad.lock().unwrap();
        let stream = pad.get_or_insert_with(|| self.controller.touch_stream());
        let _ = stream.send(points);
    }

    async fn gesture(
        self: Arc<Self>,
        name: String,
        at: Option<ScreenPoint>,
        hold: bool,
    ) -> Result<(), AaeError> {
        let at = at.map(|p| (p.x, p.y));
        let gesture = Gesture::parse(&name).ok_or_else(|| AaeError::Failed {
            message: format!("\"{name}\" is not a gesture."),
        })?;
        on_runtime(async move {
            // Holding this lock for the whole gesture keeps gestures in order
            // and stops two from mixing their fingers.
            let mut held = self.held.lock().await;
            // Fingers still down from a held gesture lift first.
            if let Some(release) = held.take() {
                gestures::lift(&self.controller, &release).await?;
            }
            let screen = self.screen().await?;
            if hold {
                let release = gestures::press(&self.controller, &screen, &gesture, at).await?;
                *held = Some(release);
            } else {
                gestures::perform(&self.controller, &screen, &gesture, at).await?;
            }
            Ok(())
        })
        .await
    }
}

/// The kind of hardware a new device has.
#[derive(uniffi::Enum, Clone)]
pub enum DeviceProfile {
    SmallPhone,
    Phone,
    Tablet,
    Foldable,
}

impl From<DeviceProfile> for Profile {
    fn from(p: DeviceProfile) -> Self {
        match p {
            DeviceProfile::SmallPhone => Profile::SmallPhone,
            DeviceProfile::Phone => Profile::Phone,
            DeviceProfile::Tablet => Profile::Tablet,
            DeviceProfile::Foldable => Profile::Foldable,
        }
    }
}

/// AAE's core: the SDK and the devices.
#[derive(uniffi::Object)]
pub struct Engine {
    sdk: Sdk,
    store: DeviceStore,
}

#[uniffi::export]
impl Engine {
    #[uniffi::constructor]
    pub fn new() -> Result<Arc<Self>, AaeError> {
        {
            use aae_core::diagnostics::{LOG_FILTER, LogFile};
            use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*};
            // To standard error as AAE_LOG asks, and always to AAE's log
            // file, which a diagnostic report includes.
            let _ = tracing_subscriber::registry()
                .with(
                    fmt::layer()
                        .with_writer(std::io::stderr)
                        .with_filter(EnvFilter::from_env("AAE_LOG")),
                )
                .with(
                    fmt::layer()
                        .with_ansi(false)
                        .with_writer(LogFile::open)
                        .with_filter(EnvFilter::new(LOG_FILTER)),
                )
                .try_init();
        }
        tracing::info!("AAE's core started");
        Ok(Arc::new(Engine {
            sdk: Sdk::locate_or_new(),
            store: DeviceStore::open_default()?,
        }))
    }

    /// Checks everything AAE needs, without making a sound.
    pub async fn self_test(&self) -> Vec<CheckInfo> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            Ok(aae_core::diagnostics::self_test(&sdk, &store)
                .await
                .into_iter()
                .map(|c| CheckInfo {
                    name: c.name,
                    outcome: match c.outcome {
                        aae_core::diagnostics::Outcome::Passed => CheckOutcome::Passed,
                        aae_core::diagnostics::Outcome::Warning => CheckOutcome::Warning,
                        aae_core::diagnostics::Outcome::Failed => CheckOutcome::Failed,
                    },
                    detail: c.detail,
                })
                .collect())
        })
        .await
        .unwrap_or_default()
    }

    /// A diagnostic report for a bug report, as plain text with personal
    /// details taken out. `version` is the app's version.
    pub fn diagnostic_report(&self, version: String) -> String {
        aae_core::diagnostics::report(&self.sdk, &self.store, &version)
    }

    /// Records a problem the app showed the user in AAE's log.
    pub fn log_problem(&self, message: String) {
        tracing::warn!("{message}");
    }

    /// True when the emulator or SDK tools AAE needs aren't installed. Quick,
    /// and works offline; `setup_status` says what exactly.
    pub fn needs_setup(&self) -> bool {
        self.sdk.emulator_bin().is_err()
            || self.sdk.adb_bin().is_err()
            || self.sdk.aapt2_bin().is_none()
            || self.sdk.apksigner_bin().is_none()
    }

    /// What setting up the SDK still needs, from Google's list of tools.
    pub async fn setup_status(&self, refresh: bool) -> Result<SetupStatus, AaeError> {
        let sdk = self.sdk.clone();
        on_runtime(async move {
            let tools = load_tools(refresh).await?;
            let info = |t: &setup::Tool| ToolInfo {
                name: t.name.clone(),
                revision: t.revision.clone(),
                size: human_size(t.size),
            };
            let missing = tools.missing(&sdk);
            Ok(SetupStatus {
                sdk_path: sdk.root.display().to_string(),
                own_sdk: setup::is_own_sdk(&sdk.root),
                virtualisation_problem: match setup::virtualisation(&sdk) {
                    setup::Virtualisation::Missing(how) => Some(how),
                    _ => None,
                },
                missing_size: human_size(missing.iter().map(|t| t.size).sum()),
                performance_warning: setup::performance_warning(),
                missing: missing.into_iter().map(info).collect(),
                updates: tools.updates(&sdk).into_iter().map(info).collect(),
                managed_elsewhere: tools
                    .managed_elsewhere(&sdk)
                    .into_iter()
                    .map(|t| t.name.clone())
                    .collect(),
            })
        })
        .await
    }

    /// The licence the missing tools (and, with `update`, the updates) are
    /// under, if it hasn't been accepted yet.
    pub async fn tools_licence(&self, update: bool) -> Result<Option<LicenceInfo>, AaeError> {
        let sdk = self.sdk.clone();
        on_runtime(async move {
            let tools = load_tools(false).await?;
            let wanted = wanted_tools(&tools, &sdk, update);
            Ok(tools
                .licences_to_accept(&sdk, &wanted)
                .into_iter()
                .next()
                .map(|(id, text)| LicenceInfo { id, text }))
        })
        .await
    }

    /// Downloads and installs the missing tools, and with `update`, newer
    /// versions of installed ones, which needs every device stopped. Their
    /// licence must be accepted first. Progress is for all of them together.
    pub async fn install_tools(
        &self,
        update: bool,
        listener: Arc<dyn DownloadListener>,
    ) -> Result<(), AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let tools = load_tools(false).await?;
            let wanted: Vec<setup::Tool> = wanted_tools(&tools, &sdk, update)
                .into_iter()
                .cloned()
                .collect();
            if update {
                let running: Vec<String> = store
                    .list()?
                    .into_iter()
                    .filter(|d| emulator::running(d).is_ok())
                    .map(|d| d.meta.name)
                    .collect();
                if !running.is_empty() {
                    return Err(AaeError::Failed {
                        message: format!(
                            "Stop these devices first, as the emulator and adb are replaced: {}.",
                            running.join(", ")
                        ),
                    });
                }
            }
            tokio::task::spawn_blocking(move || {
                let total: u64 = wanted.iter().map(|t| t.size).sum::<u64>().max(1);
                let mut before = 0u64;
                let mut last = u32::MAX;
                for tool in &wanted {
                    listener.stage(format!("Downloading {}.", tool.name));
                    setup::install(&sdk, &tools, tool, |p| match p {
                        InstallProgress::Downloading { done, .. } => {
                            let percent = ((before + done) * 100 / total) as u32;
                            if percent != last {
                                last = percent;
                                listener.downloaded(percent);
                            }
                        }
                        InstallProgress::Verifying => {
                            listener.stage(format!("Checking {}.", tool.name))
                        }
                        InstallProgress::Unpacking => {
                            listener.stage(format!("Unpacking {}.", tool.name))
                        }
                    })?;
                    before += tool.size;
                }
                Ok::<(), aae_core::error::Error>(())
            })
            .await
            .map_err(|e| AaeError::Failed {
                message: e.to_string(),
            })??;
            Ok(())
        })
        .await
    }

    pub fn devices(&self) -> Result<Vec<DeviceInfo>, AaeError> {
        Ok(self
            .store
            .list()?
            .iter()
            .map(DeviceInfo::from_device)
            .collect())
    }

    /// Installed Android versions that run at full speed on this computer, newest first.
    pub fn images(&self) -> Vec<ImageInfo> {
        self.sdk
            .system_images()
            .into_iter()
            .filter(|i| i.runs_natively())
            .map(|i| ImageInfo {
                sysdir: i.sysdir.clone(),
                api: i.api,
                release: i.release.id.clone(),
                description: i.to_string(),
                form: form(&i.tag),
            })
            .collect()
    }

    /// Every Android version for this computer: installed ones, and ones Google
    /// offers to download. Newest first. Reads Google's list at most once a day
    /// unless `refresh` is true; works offline from the last list.
    /// Every Android version for this computer: installed ones, and ones Google
    /// offers to download, including later updates such as API 36.1. With
    /// `include_previews`, previews of upcoming releases too; installed
    /// previews are listed either way. Newest first. Reads Google's list at
    /// most once a day unless `refresh` is true; works offline from the last
    /// list.
    pub async fn versions(
        &self,
        refresh: bool,
        include_previews: bool,
    ) -> Result<Vec<VersionInfo>, AaeError> {
        let sdk = self.sdk.clone();
        on_runtime(async move {
            let catalogue = tokio::task::spawn_blocking(move || Catalogue::load(refresh))
                .await
                .map_err(|e| AaeError::Failed {
                    message: e.to_string(),
                })?;
            // Phones and tablets, then watches, then TVs, each sorted like
            // Google's list: newest version first, finished releases before
            // previews, later updates first.
            let order = |r: &aae_core::sdk::Release, tag: &str| {
                (
                    match Profile::for_image(tag) {
                        None => 0,
                        Some(Profile::Watch) => 1,
                        Some(_) => 2,
                    },
                    std::cmp::Reverse(r.api),
                    r.preview.is_some(),
                    std::cmp::Reverse(r.minor),
                    r.page_16k,
                    tag.to_string(),
                )
            };
            let mut versions: Vec<(_, VersionInfo)> = sdk
                .system_images()
                .into_iter()
                .filter(|i| i.runs_natively())
                .map(|i| {
                    (
                        order(&i.release, &i.tag),
                        VersionInfo {
                            id: i.sysdir.trim_end_matches('/').replace('/', ";"),
                            api: i.api,
                            preview: i.release.preview.is_some(),
                            tag: i.tag.clone(),
                            description: i.to_string(),
                            installed: true,
                            size: String::new(),
                            sysdir: i.sysdir.clone(),
                            form: form(&i.tag),
                        },
                    )
                })
                .collect();
            // Without the internet, the installed versions are still offered.
            if let Ok(catalogue) = catalogue {
                for image in catalogue.images.iter().filter(|i| {
                    !i.is_installed(&sdk) && (include_previews || i.release.preview.is_none())
                }) {
                    versions.push((
                        order(&image.release, &image.tag),
                        VersionInfo {
                            id: image.path.clone(),
                            api: image.api,
                            preview: image.release.preview.is_some(),
                            tag: image.tag.clone(),
                            description: image.describe(),
                            installed: false,
                            size: human_size(image.size),
                            sysdir: String::new(),
                            form: form(&image.tag),
                        },
                    ));
                }
            }
            versions.sort_by(|a, b| a.0.cmp(&b.0));
            let mut versions: Vec<VersionInfo> = versions.into_iter().map(|(_, v)| v).collect();
            // Last, so the newest emulator version stays the one chosen first.
            if aae_core::googlebook::supported() {
                let installed = aae_core::googlebook::install::installed();
                versions.push(VersionInfo {
                    id: aae_core::googlebook::TAG.to_string(),
                    api: aae_core::googlebook::API,
                    preview: false,
                    tag: aae_core::googlebook::TAG.to_string(),
                    description: format!("{}, virtual machine", aae_core::googlebook::RELEASE),
                    installed,
                    size: if installed {
                        String::new()
                    } else {
                        human_size(aae_core::googlebook::install::DOWNLOAD_BYTES)
                    },
                    sysdir: if installed {
                        aae_core::googlebook::TAG.to_string()
                    } else {
                        String::new()
                    },
                    form: String::new(),
                });
            }
            Ok(versions)
        })
        .await
    }

    /// The licence that must be accepted before downloading this version, or
    /// nothing if it's accepted already or the version is installed.
    pub async fn licence_to_accept(&self, id: String) -> Result<Option<LicenceInfo>, AaeError> {
        let sdk = self.sdk.clone();
        on_runtime(async move {
            let catalogue = load_catalogue().await?;
            let Some(image) = catalogue.find(&id) else {
                return Ok(None);
            };
            if image.is_installed(&sdk) {
                return Ok(None);
            }
            let text = catalogue
                .licences
                .get(&image.licence_id)
                .cloned()
                .unwrap_or_default();
            Ok(
                (!catalog::licence_accepted(&sdk, &image.licence_id, &text)).then(|| LicenceInfo {
                    id: image.licence_id.clone(),
                    text,
                }),
            )
        })
        .await
    }

    /// Records that the user accepted this licence text.
    pub fn accept_licence(&self, licence: LicenceInfo) -> Result<(), AaeError> {
        Ok(catalog::accept_licence(
            &self.sdk,
            &licence.id,
            &licence.text,
        )?)
    }

    /// Downloads and installs an Android version. Its licence must be accepted first.
    pub async fn install_version(
        &self,
        id: String,
        listener: Arc<dyn DownloadListener>,
    ) -> Result<ImageInfo, AaeError> {
        if id == aae_core::googlebook::TAG {
            return on_runtime(async move {
                tokio::task::spawn_blocking(move || {
                    let mut last = u32::MAX;
                    aae_core::googlebook::install::install(&mut |p| match p {
                        aae_core::googlebook::install::Progress::Step(step) => {
                            last = u32::MAX;
                            listener.stage(step)
                        }
                        aae_core::googlebook::install::Progress::Downloading { done, total, .. } => {
                            let percent = (done * 100 / total.max(1)).min(100) as u32;
                            if percent != last {
                                last = percent;
                                listener.downloaded(percent);
                            }
                        }
                    })
                })
                .await
                .map_err(|e| AaeError::Failed {
                    message: e.to_string(),
                })??;
                Ok(ImageInfo {
                    sysdir: aae_core::googlebook::TAG.to_string(),
                    api: aae_core::googlebook::API,
                    release: aae_core::googlebook::TAG.to_string(),
                    description: aae_core::googlebook::RELEASE.to_string(),
                    form: String::new(),
                })
            })
            .await;
        }
        let sdk = self.sdk.clone();
        on_runtime(async move {
            let catalogue = load_catalogue().await?;
            let image = catalogue
                .find(&id)
                .cloned()
                .ok_or_else(|| AaeError::Failed {
                    message: "Google no longer offers that Android version for this computer."
                        .into(),
                })?;
            let installed = tokio::task::spawn_blocking(move || {
                let mut last = u32::MAX;
                catalog::install(&sdk, &catalogue, &image, |p| match p {
                    InstallProgress::Downloading { .. } => {
                        let percent = p.percent().unwrap_or(0);
                        if percent != last {
                            last = percent;
                            listener.downloaded(percent);
                        }
                    }
                    InstallProgress::Verifying => listener.stage("Checking the download.".into()),
                    InstallProgress::Unpacking => listener.stage("Unpacking.".into()),
                })
            })
            .await
            .map_err(|e| AaeError::Failed {
                message: e.to_string(),
            })??;
            Ok(ImageInfo {
                sysdir: installed.sysdir.clone(),
                api: installed.api,
                release: installed.release.id.clone(),
                description: installed.to_string(),
                form: form(&installed.tag),
            })
        })
        .await
    }

    /// The screen reader APK used when none is chosen, if there is one.
    pub fn default_screen_reader(&self) -> Option<String> {
        provision::default_screen_reader_apk().map(|p| p.display().to_string())
    }

    /// The memory, cores and storage a new device of this size and Android
    /// version gets unless chosen. `tag` is the version's, as VersionInfo has it.
    pub fn default_hardware(&self, profile: DeviceProfile, tag: String) -> HardwareChoice {
        // Wear OS and TV images make a watch or a TV whatever the size chosen.
        let profile = Profile::for_image(&tag).unwrap_or(profile.into());
        aae_core::hardware::defaults(profile, tag.contains("playstore")).into()
    }

    /// Checks the hardware chosen for a new device is within AAE's limits,
    /// before its Android version is downloaded.
    pub fn check_hardware(&self, hardware: HardwareChoice) -> Result<(), AaeError> {
        Ok(aae_core::hardware::check_choice(&hardware.into())?)
    }

    /// Creates a device. `hardware` doesn't apply to Googlebook OS, whose
    /// memory, cores and storage are fixed.
    pub fn create_device(
        &self,
        name: String,
        sysdir: String,
        profile: DeviceProfile,
        hardware: HardwareChoice,
    ) -> Result<DeviceInfo, AaeError> {
        let choice: aae_core::hardware::Choice = hardware.into();
        if sysdir == aae_core::googlebook::TAG {
            if choice != Default::default() {
                return Err(AaeError::Failed {
                    message: "A Googlebook device's memory, cores and storage are fixed.".into(),
                });
            }
            let device = self.store.create_googlebook(&name)?;
            return Ok(DeviceInfo::from_device(&device));
        }
        let image = self
            .sdk
            .system_images()
            .into_iter()
            .find(|i| i.sysdir == sysdir)
            .ok_or_else(|| AaeError::Failed {
                message: "That Android version is no longer installed.".into(),
            })?;
        let mut device = self.store.create(&name, &image, profile.into())?;
        if let Err(e) = aae_core::hardware::choose(&mut device, &choice) {
            let _ = self.store.delete(&device);
            return Err(e.into());
        }
        Ok(DeviceInfo::from_device(&device))
    }

    /// Starts a device and waits until it is ready, setting it up on its first
    /// start. `screen_reader_apk` and `volume_boost` apply only to that first start.
    pub async fn start_device(
        &self,
        id: String,
        screen_reader_apk: Option<String>,
        volume_boost: bool,
        listener: Arc<dyn ProgressListener>,
    ) -> Result<(), AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let mut device = store.get(&id)?;
            let name = device.meta.name.clone();
            let setup = ProvisionOptions {
                screen_reader_apk: screen_reader_apk.map(PathBuf::from),
                full_volume: volume_boost,
                ..Default::default()
            };
            lifecycle::start_device(
                &sdk,
                &store,
                &mut device,
                &StartOptions::default(),
                &setup,
                |p| listener.progress(p.describe(&name)),
            )
            .await?;
            Ok(())
        })
        .await
    }

    /// Restarts Android on a running device, keeping everything on it, then
    /// checks the screen reader, keyboard and speech as a start does.
    pub async fn restart_device(
        &self,
        id: String,
        listener: Arc<dyn ProgressListener>,
    ) -> Result<(), AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let mut device = store.get(&id)?;
            let name = device.meta.name.clone();
            listener.progress(format!("Restarting Android on {name}."));
            emulator::reboot(&sdk, &device, lifecycle::BOOT_TIMEOUT).await?;
            lifecycle::start_device(
                &sdk,
                &store,
                &mut device,
                &StartOptions::default(),
                &ProvisionOptions::default(),
                |p| listener.progress(p.describe(&name)),
            )
            .await?;
            Ok(())
        })
        .await
    }

    /// Boots a device without its quick-boot snapshot, stopping it first if
    /// it's running, then checks it as a start does. Apps and data stay.
    pub async fn cold_boot_device(
        &self,
        id: String,
        listener: Arc<dyn ProgressListener>,
    ) -> Result<(), AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let mut device = store.get(&id)?;
            let name = device.meta.name.clone();
            lifecycle::cold_boot_device(
                &sdk,
                &store,
                &mut device,
                &ProvisionOptions::default(),
                |p| listener.progress(p.describe(&name)),
            )
            .await?;
            Ok(())
        })
        .await
    }

    /// Wipes a device back to its first-boot state and sets it up again,
    /// with its screen reader. Its apps, data and snapshots go; its name,
    /// hardware and volume stay.
    pub async fn wipe_device(
        &self,
        id: String,
        listener: Arc<dyn ProgressListener>,
    ) -> Result<(), AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let mut device = store.get(&id)?;
            let name = device.meta.name.clone();
            lifecycle::wipe_device(&sdk, &store, &mut device, |p| {
                listener.progress(p.describe(&name))
            })
            .await?;
            Ok(())
        })
        .await
    }

    /// Stops a device, saving its state so it starts quickly next time.
    pub async fn stop_device(&self, id: String) -> Result<(), AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let device = store.get(&id)?;
            emulator::stop(&sdk, &device, std::time::Duration::from_secs(60)).await?;
            Ok(())
        })
        .await
    }

    /// Every installed Android version, newest first, with its size and the
    /// devices that use it.
    pub async fn installed_images(&self) -> Result<Vec<InstalledImageInfo>, AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            tokio::task::spawn_blocking(move || {
                let mut images = sdk
                    .system_images()
                    .into_iter()
                    .map(|image| {
                        let users = catalog::image_users(&sdk, &store, &image)?;
                        Ok(InstalledImageInfo {
                            sysdir: image.sysdir.clone(),
                            description: image.to_string(),
                            size: human_size(catalog::image_size(&image)),
                            devices: users.devices,
                            other_devices: users.others,
                        })
                    })
                    .collect::<Result<Vec<_>, AaeError>>()?;
                if aae_core::googlebook::install::present() {
                    images.push(InstalledImageInfo {
                        sysdir: aae_core::googlebook::TAG.to_string(),
                        description: format!("{}, virtual machine", aae_core::googlebook::RELEASE),
                        size: human_size(aae_core::googlebook::install::size()),
                        devices: aae_core::googlebook::install::users(&store)?,
                        other_devices: Vec::new(),
                    });
                }
                Ok(images)
            })
            .await
            .map_err(|e| AaeError::Failed {
                message: e.to_string(),
            })?
        })
        .await
    }

    /// Deletes an installed Android version. Refused while any of AAE's
    /// devices use it. Returns the space freed, in words.
    pub async fn remove_image(&self, sysdir: String) -> Result<String, AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            tokio::task::spawn_blocking(move || {
                if sysdir == aae_core::googlebook::TAG {
                    return Ok(human_size(aae_core::googlebook::install::remove(&store)?));
                }
                let image = sdk
                    .system_images()
                    .into_iter()
                    .find(|i| i.sysdir == sysdir)
                    .ok_or_else(|| AaeError::Failed {
                        message: "That Android version isn't installed any more.".into(),
                    })?;
                Ok(human_size(catalog::remove(&sdk, &store, &image)?))
            })
            .await
            .map_err(|e| AaeError::Failed {
                message: e.to_string(),
            })?
        })
        .await
    }

    /// Deletes a device and its files. Returns how much space was freed, in words.
    pub fn delete_device(&self, id: String) -> Result<String, AaeError> {
        let device = self.store.get(&id)?;
        Ok(human_size(self.store.delete(&device)?))
    }

    /// How much disk space a device uses, in words.
    pub fn device_size(&self, id: String) -> Result<String, AaeError> {
        Ok(human_size(self.store.get(&id)?.disk_usage()))
    }

    pub fn clone_device(&self, id: String, new_name: String) -> Result<DeviceInfo, AaeError> {
        let source = self.store.get(&id)?;
        Ok(DeviceInfo::from_device(
            &self.store.clone_device(&source, &new_name)?,
        ))
    }

    /// Exports a stopped device, with its apps, data and named snapshots, to
    /// one file (ending .aaedevice), to import on another computer with the
    /// same kind of processor. Returns what to say.
    pub async fn export_device(
        &self,
        id: String,
        path: String,
        listener: Arc<dyn ProgressListener>,
    ) -> Result<String, AaeError> {
        let device = self.store.get(&id)?;
        let name = device.meta.name.clone();
        let file = runtime()
            .spawn_blocking(move || {
                let mut said = 0;
                aae_core::transfer::export(&device, std::path::Path::new(&path), |done, total| {
                    let percent = (done * 100 / total.max(1)) as u32;
                    if percent >= said + 10 && percent < 100 {
                        said = percent / 10 * 10;
                        listener.progress(format!("Exporting: {said} percent."));
                    }
                })
            })
            .await
            .map_err(|e| AaeError::Failed {
                message: e.to_string(),
            })??;
        let size = std::fs::metadata(&file).map_or(0, |m| m.len());
        Ok(format!(
            "Exported {name} to {}, {:.1} gigabytes.",
            file.file_name()
                .map_or(String::new(), |n| n.to_string_lossy().into_owned()),
            size as f64 / 1e9
        ))
    }

    /// Imports a device exported from AAE, under the name it had (with a
    /// number after it if that's taken). Its Android version must be
    /// installed here.
    pub async fn import_device(
        &self,
        path: String,
        listener: Arc<dyn ProgressListener>,
    ) -> Result<DeviceInfo, AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        let device = runtime()
            .spawn_blocking(move || {
                let mut said = 0;
                aae_core::transfer::import(
                    &sdk,
                    &store,
                    std::path::Path::new(&path),
                    None,
                    |done, total| {
                        let percent = (done * 100 / total.max(1)) as u32;
                        if percent >= said + 10 && percent < 100 {
                            said = percent / 10 * 10;
                            listener.progress(format!("Importing: {said} percent."));
                        }
                    },
                )
            })
            .await
            .map_err(|e| AaeError::Failed {
                message: e.to_string(),
            })??;
        Ok(DeviceInfo::from_device(&device))
    }

    /// A device's advanced hardware.
    pub fn device_hardware(&self, id: String) -> Result<HardwareInfo, AaeError> {
        let device = self.store.get(&id)?;
        Ok(aae_core::hardware::read(&device)?.into())
    }

    /// Changes a stopped device's advanced hardware, from its next start.
    /// Returns what to say.
    pub fn set_device_hardware(
        &self,
        id: String,
        hardware: HardwareInfo,
    ) -> Result<String, AaeError> {
        let mut device = self.store.get(&id)?;
        Ok(aae_core::hardware::write(
            &mut device,
            &aae_core::hardware::Hardware {
                memory_mb: hardware.memory_mb,
                cores: hardware.cores,
                storage_mb: hardware.storage_mb,
                width: hardware.width,
                height: hardware.height,
                density: hardware.density,
                software_graphics: hardware.software_graphics,
            },
        )?)
    }

    pub fn rename_device(&self, id: String, new_name: String) -> Result<DeviceInfo, AaeError> {
        let mut device = self.store.get(&id)?;
        self.store.rename(&mut device, &new_name)?;
        Ok(DeviceInfo::from_device(&device))
    }

    /// Installs a screen reader on a running device and makes it the device's
    /// screen reader. Returns its package.
    pub async fn add_screen_reader(
        &self,
        id: String,
        source: ScreenReaderSource,
    ) -> Result<String, AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let mut device = store.get(&id)?;
            let (_, _, adb) = emulator::attach(&sdk, &device).await?;
            let apk = match source {
                ScreenReaderSource::Backtalk => {
                    provision::download_backtalk(device.meta.api).await?
                }
                ScreenReaderSource::Apk { path } => PathBuf::from(path),
            };
            Ok(provision::add_screen_reader(&sdk, &mut device, &adb, &apk, false).await?)
        })
        .await
    }

    /// The package name of an app file.
    pub fn apk_package(&self, path: String) -> Result<String, AaeError> {
        Ok(provision::read_apk(&self.sdk, std::path::Path::new(&path))?.package)
    }

    /// Installs a screen reader build on a device and makes it its screen
    /// reader; a new build of the same screen reader keeps its settings. A
    /// stopped device gets it when it next starts. With `replace`, a copy
    /// signed differently is removed first, losing its settings. Says what
    /// happened.
    pub async fn install_screen_reader_build(
        &self,
        id: String,
        path: String,
        replace: bool,
    ) -> Result<String, AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let mut device = store.get(&id)?;
            let name = device.meta.name.clone();
            let apk = PathBuf::from(path);
            if emulator::running(&device).is_ok() {
                let (_, _, adb) = emulator::attach(&sdk, &device).await?;
                let package =
                    provision::add_screen_reader(&sdk, &mut device, &adb, &apk, replace).await?;
                Ok(format!("Installed {package} on {name}."))
            } else {
                let package = provision::queue_screen_reader(&sdk, &mut device, &apk)?;
                Ok(format!(
                    "{name} is stopped, so {package} will be installed when it next starts."
                ))
            }
        })
        .await
    }

    /// Records that the user wants no screen reader on this device, so AAE
    /// doesn't offer one again.
    pub fn decline_screen_reader(&self, id: String) -> Result<(), AaeError> {
        let mut device = self.store.get(&id)?;
        device.meta.screen_reader_declined = true;
        Ok(device.save_meta()?)
    }

    /// Connects to a running device, for its keyboard, audio and controls.
    pub async fn open_session(&self, id: String) -> Result<Arc<Session>, AaeError> {
        let (sdk, store) = (self.sdk.clone(), self.store.clone());
        on_runtime(async move {
            let device = store.get(&id)?;
            let (runtime, controller, adb) = emulator::attach(&sdk, &device).await?;
            provision::reselect_keyboard_layout_quietly(
                &adb,
                keyboard_layouts::for_device(&device.meta),
            )
            .await;
            Ok(Session::new(
                sdk,
                device,
                controller,
                adb,
                instance(&runtime),
            ))
        })
        .await
    }
}

/// True when AAE_KEYLOG=1 asks for keys to be logged, for diagnosing keyboard problems.
fn key_logging() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("AAE_KEYLOG").as_deref() == Ok("1"))
}

fn add_rows(node: &inspector::Node, parent: u32, rows: &mut Vec<InspectorRow>) {
    let index = rows.len() as u32;
    rows.push(InspectorRow {
        index,
        parent: Some(parent),
        summary: node.summary(),
        details: node.details(),
    });
    for child in &node.children {
        add_rows(child, index, rows);
    }
}

async fn load_tools(refresh: bool) -> Result<setup::Tools, AaeError> {
    tokio::task::spawn_blocking(move || setup::Tools::load(refresh))
        .await
        .map_err(|e| AaeError::Failed {
            message: e.to_string(),
        })?
        .map_err(AaeError::from)
}

/// The tools to install: the missing ones, and with `update`, newer versions.
fn wanted_tools<'a>(tools: &'a setup::Tools, sdk: &Sdk, update: bool) -> Vec<&'a setup::Tool> {
    let mut wanted = tools.missing(sdk);
    if update {
        wanted.extend(tools.updates(sdk));
    }
    wanted
}

async fn load_catalogue() -> Result<Catalogue, AaeError> {
    tokio::task::spawn_blocking(|| Catalogue::load(false))
        .await
        .map_err(|e| AaeError::Failed {
            message: e.to_string(),
        })?
        .map_err(AaeError::from)
}

enum KeyMessage {
    Evdev(i32, bool),
    /// Selects a keyboard layout, between keys.
    Layout(&'static Layout),
}

/// A screen reader's display name, from its package.
fn screen_reader_name(package: &str) -> String {
    match package {
        p if p.contains("backtalk") => "Backtalk".into(),
        "com.google.android.marvin.talkback" | "com.android.talkback" => "TalkBack".into(),
        "com.samsung.android.accessibility.talkback" => "Samsung's TalkBack".into(),
        "com.bjornloftis.jieshuo" | "com.nirenr.talkman" => "Jieshuo".into(),
        "com.github.hasanoz.commentary" => "Commentary".into(),
        other => other.into(),
    }
}

/// A connection to one running device.
#[derive(uniffi::Object)]
pub struct Session {
    /// The run of the emulator it's connected to (see DeviceInfo::instance).
    instance: String,
    sdk: Sdk,
    device: Mutex<Device>,
    controller: Controller,
    adb: Adb,
    keys: mpsc::UnboundedSender<KeyMessage>,
    audio: Mutex<Option<AudioPlayer>>,
    logs: Mutex<Option<LogStream>>,
    /// The computer's microphone, while it plays into the device's.
    microphone: Mutex<Option<aae_core::microphone::Microphone>>,
    /// A sound file waiting for, or playing into, the device's microphone.
    playing: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    /// A route being played.
    route: Mutex<Option<tokio::task::AbortHandle>>,
    /// The speech bridge client, while connected.
    bridge: Mutex<Option<aae_core::speech_bridge::Bridge>>,
    /// The screen recording going on: its file, and when it started.
    recording: Mutex<Option<(std::path::PathBuf, std::time::Instant)>>,
    /// The screen's size and density, read on the first gesture.
    screen: tokio::sync::Mutex<Option<gestures::Screen>>,
    /// The touches that lift fingers a held gesture left down.
    held: tokio::sync::Mutex<Option<Vec<aae_core::control::TouchPoint>>>,
    /// Fingers down from the computer's touch screen.
    touching: tokio::sync::Mutex<Touching>,
    /// Where touchpad touches go, once one has.
    pad: Mutex<Option<mpsc::UnboundedSender<Vec<aae_core::control::TouchPoint>>>>,
    /// The keyboard layout in use, and characters being typed with it.
    typing: Mutex<Typing>,
}

/// Typing characters on the device's layout (see `mac_key_text`).
struct Typing {
    layout: &'static Layout,
    keys: aae_core::keyboard_layouts::Keys,
    /// Keys typing a character, by where they came from (see `key_text`), and how.
    pressed: HashMap<u32, Pressed>,
    /// Dead keys: they type nothing themselves, so they're not sent.
    swallowed: HashSet<u32>,
    /// Left and right Shift, and Caps Lock, as the device has them.
    shift: [bool; 2],
    caps: bool,
    /// The device has a layout chosen for it, which typing doesn't change.
    chosen: bool,
}

/// A character's key, and the modifiers changed around it.
struct Pressed {
    key: i32,
    added_shift: bool,
    lifted_shift: [bool; 2],
    added_altgr: bool,
}

impl Typing {
    fn new(layout: &'static Layout) -> Self {
        Typing {
            layout,
            keys: layout.keys(),
            pressed: HashMap::new(),
            swallowed: HashSet::new(),
            shift: [false; 2],
            caps: false,
            chosen: false,
        }
    }

    /// Notes Shift and Caps Lock going to the device.
    fn track(&mut self, code: i32, down: bool) {
        match code {
            keyboard_layouts::SHIFT => self.shift[0] = down,
            keyboard_layouts::RIGHT_SHIFT => self.shift[1] = down,
            CAPS_LOCK if down => self.caps = !self.caps,
            _ => {}
        }
    }
}

const CAPS_LOCK: i32 = 58;

/// For AAE's own Rust programs, such as the remote server, which need more
/// than the apps do. Not part of the apps' interface.
impl Session {
    pub fn controller(&self) -> Controller {
        self.controller.clone()
    }

    pub fn adb(&self) -> Adb {
        self.adb.clone()
    }

    /// Moves, puts down or lifts fingers from the computer's touch screen,
    /// each by its id, in one event. Which way the device is turned is read
    /// when the first finger goes down. Call one at a time, in order.
    pub async fn screen_touches(self: Arc<Self>, touches: Vec<ScreenTouch>) -> Result<(), AaeError> {
        on_runtime(async move {
            let mut touching = self.touching.lock().await;
            let screen = match touching.screen {
                Some(screen) => screen,
                None => self.screen().await?,
            };
            let (width, height) = gestures::user_size(&screen);
            let points: Vec<_> = touches
                .iter()
                .map(|t| {
                    let x = (t.x.clamp(0.0, 1.0) * width).min(width - 1.0);
                    let y = (t.y.clamp(0.0, 1.0) * height).min(height - 1.0);
                    let (x, y) = gestures::to_touchscreen(&screen, x, y);
                    aae_core::control::TouchPoint {
                        id: t.id,
                        x,
                        y,
                        down: t.down,
                    }
                })
                .collect();
            let sent = self.controller.touch_points(&points).await;
            for t in &touches {
                if t.down {
                    touching.down.insert(t.id);
                } else {
                    touching.down.remove(&t.id);
                }
            }
            touching.screen = (!touching.down.is_empty()).then_some(screen);
            Ok(sent?)
        })
        .await
    }

    pub fn device_id(&self) -> String {
        self.device.lock().unwrap().id.clone()
    }

    /// The device as saved now: the apps, aae serve and the CLI each change
    /// it, and a copy kept from when the session opened would undo them.
    fn current_device(&self) -> Device {
        let mut device = self.device.lock().unwrap();
        device.reload_meta();
        device.clone()
    }

    /// Starts speaking for the device's screen reader, taking its speech
    /// over from any desktop app, as AAE Remote's server does for the phone
    /// using the device.
    pub fn start_speech_bridge_taking_over(&self, listener: Arc<dyn SpeechBridgeListener>) {
        self.bridge_to(listener, false);
    }

    fn bridge_to(&self, listener: Arc<dyn SpeechBridgeListener>, polite: bool) {
        use aae_core::speech_bridge::{Bridge, Request};
        let _inside = runtime().enter();
        let bridge = Bridge::start(self.adb.clone(), polite, move |request| match request {
            Request::Speak {
                id,
                text,
                language,
                rate,
                pitch,
            } => listener.speak(id, text, language, rate, pitch),
            Request::Stop => listener.stop(),
        });
        *self.bridge.lock().unwrap() = Some(bridge);
    }

    /// Brings AAE's helper on the device up to date, as for its vibration
    /// watching.
    pub async fn update_helper(&self) -> Result<(), AaeError> {
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        on_runtime(async move {
            provision::update_helper(&sdk, &adb).await?;
            Ok(())
        })
        .await
    }

    /// How fast the device really plays audio, as measured: 1.0 when right.
    pub fn audio_speed(&self) -> f64 {
        self.device.lock().unwrap().meta.audio_speed.unwrap_or(1.0)
    }

    /// Presses or releases a key by its Linux (evdev) code, which is also
    /// what Android reports as a hardware key's scan code. In order with
    /// every other key.
    pub fn evdev_key(&self, code: u16, down: bool) -> bool {
        self.typing.lock().unwrap().track(code as i32, down);
        self.keys.send(KeyMessage::Evdev(code as i32, down)).is_ok()
    }

    /// As `mac_key_text`, for a key by its Linux key code, as AAE Remote
    /// sends a phone keyboard's keys, with the character the phone's layout
    /// typed.
    pub fn evdev_key_text(&self, code: u16, text: &str, down: bool) -> bool {
        self.key_text(1 << 16 | code as u32, text, down, &|down| self.evdev_key(code, down))
    }
}

impl Session {
    fn new(
        sdk: Sdk,
        device: Device,
        controller: Controller,
        adb: Adb,
        instance: String,
    ) -> Arc<Self> {
        let device_meta = device.meta.clone();
        // Keys go through one queue, sent one at a time, so they reach the
        // device in the order they were pressed however fast they come.
        let (tx, mut rx) = mpsc::unbounded_channel::<KeyMessage>();
        let sender = controller.clone();
        let layouts = adb.clone();
        // A TV is used with its remote's Back button, which Escape stands for.
        let tv = device_meta.profile == Profile::Tv;
        runtime().spawn(async move {
            while let Some(message) = rx.recv().await {
                match message {
                    KeyMessage::Evdev(code, down) => {
                        let code = if tv && code == keys::ESCAPE { keys::BACK } else { code };
                        if let Err(e) = sender.evdev_key(code, down).await {
                            tracing::warn!("a key could not be sent: {e}");
                        }
                    }
                    KeyMessage::Layout(layout) => {
                        provision::reselect_keyboard_layout_quietly(&layouts, layout).await;
                    }
                }
            }
        });
        Arc::new(Session {
            instance,
            sdk,
            device: Mutex::new(device),
            controller,
            adb,
            keys: tx,
            audio: Mutex::new(None),
            logs: Mutex::new(None),
            microphone: Mutex::new(None),
            playing: Arc::new(Mutex::new(None)),
            recording: Mutex::new(None),
            route: Mutex::new(None),
            bridge: Mutex::new(None),
            screen: tokio::sync::Mutex::new(None),
            held: tokio::sync::Mutex::new(None),
            touching: tokio::sync::Mutex::new(Touching::default()),
            pad: Mutex::new(None),
            typing: Mutex::new(Typing {
                chosen: device_meta.keyboard_layout.is_some(),
                ..Typing::new(keyboard_layouts::for_device(&device_meta))
            }),
        })
    }

    fn send_key(&self, code: i32, down: bool) {
        let _ = self.keys.send(KeyMessage::Evdev(code, down));
    }

    /// Sends a key typing `text` as the key that types it on the device's
    /// layout, with Shift and AltGr as that needs; or by position with
    /// `by_position`, for keys typing no single character the layout has.
    /// `source` tells keys apart: a Mac key code, or a Linux one with 1 << 16.
    fn key_text(&self, source: u32, text: &str, down: bool, by_position: &dyn Fn(bool) -> bool) -> bool {
        let mut typing = self.typing.lock().unwrap();
        if !down {
            if typing.swallowed.remove(&source) {
                return true;
            }
            let Some(pressed) = typing.pressed.remove(&source) else {
                drop(typing);
                return by_position(false);
            };
            self.send_key(pressed.key, false);
            if pressed.added_altgr {
                self.send_key(keyboard_layouts::ALTGR, false);
            }
            if pressed.added_shift {
                self.send_key(keyboard_layouts::SHIFT, false);
            }
            // Shift back down if it's still held on the Mac.
            for (side, code) in [keyboard_layouts::SHIFT, keyboard_layouts::RIGHT_SHIFT]
                .into_iter()
                .enumerate()
            {
                if pressed.lifted_shift[side] && typing.shift[side] {
                    self.send_key(code, true);
                }
            }
            return true;
        }
        // Held down: the key repeats.
        if let Some(pressed) = typing.pressed.get(&source) {
            self.send_key(pressed.key, true);
            return true;
        }
        if typing.swallowed.contains(&source) {
            return true;
        }
        let mut chars = text.chars();
        let c = match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() => c,
            (None, _) => {
                typing.swallowed.insert(source);
                return true;
            }
            _ => {
                drop(typing);
                return by_position(true);
            }
        };
        if typing.keys.stroke(c).is_none() && !typing.chosen {
            // Not on the device's layout: switch to one it's on, unless a
            // layout was chosen for the device.
            if let Some(layout) = keyboard_layouts::with_character(c) {
                *typing = Typing {
                    chosen: false,
                    shift: typing.shift,
                    caps: typing.caps,
                    pressed: std::mem::take(&mut typing.pressed),
                    swallowed: std::mem::take(&mut typing.swallowed),
                    ..Typing::new(layout)
                };
                let _ = self.keys.send(KeyMessage::Layout(layout));
            }
        }
        let Some(mut stroke) = typing.keys.stroke(c) else {
            drop(typing);
            return by_position(true);
        };
        // Caps Lock on the device shifts letters itself.
        if typing.caps && c.to_lowercase().ne(c.to_uppercase()) {
            stroke.shift = !stroke.shift;
        }
        let held = typing.shift;
        let shifted = held[0] || held[1];
        let mut pressed = Pressed {
            key: stroke.key,
            added_shift: false,
            lifted_shift: [false; 2],
            added_altgr: false,
        };
        if stroke.shift && !shifted {
            self.send_key(keyboard_layouts::SHIFT, true);
            pressed.added_shift = true;
        }
        if !stroke.shift && shifted {
            for (side, code) in [keyboard_layouts::SHIFT, keyboard_layouts::RIGHT_SHIFT]
                .into_iter()
                .enumerate()
            {
                if held[side] {
                    self.send_key(code, false);
                    pressed.lifted_shift[side] = true;
                }
            }
        }
        if stroke.altgr {
            self.send_key(keyboard_layouts::ALTGR, true);
            pressed.added_altgr = true;
        }
        self.send_key(stroke.key, true);
        typing.pressed.insert(source, pressed);
        true
    }
}

#[uniffi::export]
impl Session {
    pub fn device_name(&self) -> String {
        self.device.lock().unwrap().meta.name.clone()
    }

    /// The run of the emulator this is connected to. When the device's
    /// DeviceInfo::instance differs, it was stopped and started again since,
    /// and this connection is to the old one.
    pub fn instance(&self) -> String {
        self.instance.clone()
    }

    /// Sends a key by its macOS virtual key code. Returns false if Android has
    /// no such key. Never blocks.
    pub fn mac_key(&self, keycode: u16, down: bool) -> bool {
        let code = keys::mac_to_evdev(keycode);
        // Key codes reveal what was typed, so they're only logged on request.
        if key_logging() {
            tracing::debug!(
                "Mac key {keycode:#04x} {} -> Android key {code:?}",
                if down { "down" } else { "up" }
            );
        }
        match code {
            Some(code) => {
                self.typing.lock().unwrap().track(code, down);
                self.keys.send(KeyMessage::Evdev(code, down)).is_ok()
            }
            None => false,
        }
    }

    /// Sends a key that types `text` on the Mac, as the key that types the
    /// same character on the device's layout, with Shift and AltGr as that
    /// needs, so the character is right whatever the two layouts are. The
    /// app calls this for keys pressed without Command, Control or Option;
    /// others, and keys typing no single character, go by position, as
    /// `mac_key` sends them. A dead key, typing nothing until the next key,
    /// isn't sent: the character it makes comes with the next key.
    pub fn mac_key_text(&self, keycode: u16, text: String, down: bool) -> bool {
        self.key_text(keycode as u32, &text, down, &|down| self.mac_key(keycode, down))
    }

    /// Uses the layout for the computer's keyboard on the device, unless the
    /// device has one chosen for it: `keyboard` is a Mac input source ID,
    /// such as "com.apple.keylayout.British", or a Windows keyboard layout
    /// ID, such as "00000809". Returns the layout's name, such as
    /// "English (UK)". Quick when it's already in use.
    pub async fn use_host_keyboard(&self, keyboard: String) -> Result<String, AaeError> {
        let chosen = self.device.lock().unwrap().meta.keyboard_layout.clone();
        let layout = match chosen.as_deref().and_then(keyboard_layouts::find) {
            Some(layout) => layout,
            None => keyboard_layouts::for_host(&keyboard),
        };
        {
            let mut typing = self.typing.lock().unwrap();
            if typing.layout.name == layout.name {
                return Ok(layout.label.to_string());
            }
            *typing = Typing {
                chosen: chosen.is_some(),
                ..Typing::new(layout)
            };
        }
        let adb = self.adb.clone();
        on_runtime(async move { Ok(provision::reselect_keyboard_layout(&adb, layout).await?) })
            .await?;
        Ok(layout.label.to_string())
    }

    /// The keyboard layout in use on the device, such as "English (UK)".
    pub fn keyboard_layout(&self) -> String {
        self.typing.lock().unwrap().layout.label.to_string()
    }

    /// Sends a key by its Windows scan code, with `extended` for keys sent
    /// with an E0 prefix, as a low-level keyboard hook reports them. Returns
    /// false if Android has no such key. Never blocks.
    pub fn windows_key(&self, scan: u16, extended: bool, down: bool) -> bool {
        let code = keys::windows_scan_to_evdev(scan, extended);
        if key_logging() {
            tracing::debug!(
                "Windows key {scan:#04x}{} {} -> Android key {code:?}",
                if extended { " (extended)" } else { "" },
                if down { "down" } else { "up" }
            );
        }
        match code {
            Some(code) => {
                self.typing.lock().unwrap().track(code, down);
                self.keys.send(KeyMessage::Evdev(code, down)).is_ok()
            }
            None => false,
        }
    }

    /// Selects AAE's full keyboard again, so Meta and the Home button work,
    /// in case Android dropped it. Call it before giving the keyboard to
    /// Android. Quick, and harmless when it's still selected.
    pub async fn ensure_keyboard_layout(&self) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        let layout = self.typing.lock().unwrap().layout;
        on_runtime(async move { Ok(provision::reselect_keyboard_layout(&adb, layout).await?) })
            .await
    }

    /// Whether the device is a watch, with a crown to turn.
    pub fn is_watch(&self) -> bool {
        self.device.lock().unwrap().meta.profile == Profile::Watch
    }

    /// Turns a watch's crown by `steps`: positive turns it up, moving the
    /// screen reader's focus back an item for each, or scrolling up.
    pub async fn turn_crown(&self, steps: i32) -> Result<(), AaeError> {
        if !self.is_watch() {
            return Err(AaeError::Failed {
                message: format!("{} isn't a watch, so it has no crown.", self.device_name()),
            });
        }
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.turn_crown(steps).await?) }).await
    }

    /// Presses a key by name, such as "back", "home" or "meta+right".
    pub async fn press(&self, name: String) -> Result<(), AaeError> {
        if let Some(code) = keys::android_only(&name) {
            let adb = self.adb.clone();
            return on_runtime(async move {
                adb.shell(&format!("input keyevent {code}")).await?;
                Ok(())
            })
            .await;
        }
        let key = keys::parse(&name).ok_or_else(|| AaeError::Failed {
            message: format!("\"{name}\" is not a key name."),
        })?;
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.press(&key).await?) }).await
    }

    /// Starts playing the device's audio on the Mac.
    /// Starts playing the device's audio. With `correct_pitch`, older Android
    /// versions that play slowly have their pitch raised back to normal.
    pub async fn start_audio(&self, correct_pitch: bool) -> Result<(), AaeError> {
        if self.audio.lock().unwrap().is_some() {
            return Ok(());
        }
        let controller = self.controller.clone();
        let (measured, output) = {
            let device = self.device.lock().unwrap();
            (
                device.meta.audio_speed.unwrap_or(1.0),
                device.meta.audio_output.clone(),
            )
        };
        let speed = if correct_pitch { measured } else { 1.0 };
        let player = on_runtime(async move {
            Ok(AudioPlayer::start_with_output(&controller, speed, output).await?)
        })
        .await?;
        player.set_volume(self.audio_volume());
        *self.audio.lock().unwrap() = Some(player);
        Ok(())
    }

    /// How loud AAE plays this device on the Mac, from 0 to 1.
    pub fn audio_volume(&self) -> f32 {
        self.device
            .lock()
            .unwrap()
            .meta
            .playback_volume
            .unwrap_or(1.0)
    }

    /// Checks the device's audio reaches AAE. With `probe`, also plays the
    /// helper's test tone with playback muted.
    pub async fn check_audio(&self, probe: bool) -> Result<AudioCheck, AaeError> {
        let adb = self.adb.clone();
        // The player can't cross to the runtime, so wait here, off the lock.
        let player = self.audio.lock().unwrap().take();
        let Some(player) = player else {
            return Ok(AudioCheck {
                working: false,
                message: "AAE isn't playing this device's audio.".into(),
            });
        };
        let (player, health) = on_runtime(async move {
            let health = if probe {
                player.probe(&adb).await
            } else {
                player.check(&adb).await
            };
            Ok((player, health))
        })
        .await?;
        *self.audio.lock().unwrap() = Some(player);
        Ok(match health {
            aae_core::audio::AudioHealth::Working => AudioCheck {
                working: true,
                message: "The device's sound is reaching AAE.".into(),
            },
            aae_core::audio::AudioHealth::Quiet => AudioCheck {
                working: true,
                message: "No recent audio to check.".into(),
            },
            aae_core::audio::AudioHealth::Broken(why) => AudioCheck {
                working: false,
                message: why,
            },
        })
    }

    /// Restarts AAE's side of the device's audio: a new connection to the
    /// emulator and to the Mac's output. The device itself isn't touched.
    pub async fn restart_audio(&self, correct_pitch: bool) -> Result<(), AaeError> {
        let muted = self
            .audio
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| p.is_muted());
        self.stop_audio();
        self.start_audio(correct_pitch).await?;
        if muted {
            self.toggle_mute();
        }
        Ok(())
    }

    pub fn stop_audio(&self) {
        if let Some(mut player) = self.audio.lock().unwrap().take() {
            player.stop();
        }
    }

    /// The computer's output this device plays through, by name, or None for
    /// the default output.
    pub fn audio_output(&self) -> Option<String> {
        self.device.lock().unwrap().meta.audio_output.clone()
    }

    /// Plays this device through one of the computer's outputs, by name as
    /// `audio_outputs` lists them, or None for the default, and remembers it.
    /// Returns what to say.
    pub async fn set_audio_output(
        &self,
        output: Option<String>,
        correct_pitch: bool,
    ) -> Result<String, AaeError> {
        {
            let mut device = self.device.lock().unwrap();
            let chosen = output.clone();
            device.update_meta(|meta| meta.audio_output = chosen)?;
        }
        if self.audio.lock().unwrap().is_some() {
            self.restart_audio(correct_pitch).await?;
        }
        Ok(match output {
            Some(name) => format!("{}: audio output {name}.", self.device_name()),
            None => format!(
                "{}: audio output set to the system default.",
                self.device_name()
            ),
        })
    }

    /// Sets how loud AAE plays this device on the Mac, from 0 to 1, and
    /// remembers it for the device.
    pub fn set_audio_volume(&self, volume: f32) -> Result<(), AaeError> {
        let volume = volume.clamp(0.0, 1.0);
        if let Some(player) = self.audio.lock().unwrap().as_ref() {
            player.set_volume(volume);
        }
        let mut device = self.device.lock().unwrap();
        Ok(device.update_meta(|meta| meta.playback_volume = (volume < 1.0).then_some(volume))?)
    }

    /// Silences this device while another is the one in use, or plays it
    /// again. Separate from the user's own mute.
    pub fn set_background(&self, background: bool) {
        if let Some(player) = self.audio.lock().unwrap().as_ref() {
            player.set_background(background);
        }
    }

    /// Mutes or unmutes the device's audio. Returns true if now muted.
    pub fn toggle_mute(&self) -> bool {
        self.audio
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(AudioPlayer::toggle_mute)
    }

    /// Sets the screen reader's volume on the device, from 0 to 100.
    pub async fn set_screen_reader_volume(&self, percent: u8) -> Result<i32, AaeError> {
        let mut device = self.current_device();
        let adb = self.adb.clone();
        let index = on_runtime(async move {
            let index = provision::boost_volume(&mut device, &adb, percent).await?;
            Ok((index, device))
        })
        .await?;
        *self.device.lock().unwrap() = index.1;
        Ok(index.0)
    }

    /// Rotates the device a quarter turn. Returns the new orientation in words.
    pub async fn rotate(&self, left: bool) -> Result<String, AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move {
            let now = controller.orientation().await?;
            let next = if left {
                now.turned_left()
            } else {
                now.turned_right()
            };
            controller.set_orientation(next).await?;
            Ok(next.describe().to_string())
        })
        .await
    }

    /// Reads the screen's accessibility tree, as a screen reader sees it, and
    /// checks it for common problems.
    pub async fn inspect(&self) -> Result<Inspection, AaeError> {
        let device = self.current_device();
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        on_runtime(async move {
            let helper = provision::HELPER_COMPONENT.to_string();
            let kept = device.meta.keep_enabled.contains(&helper);
            provision::update_helper(&sdk, &adb).await?;
            adb.ensure_services(std::slice::from_ref(&helper), provision::SERVICE_TIMEOUT)
                .await?;
            let tree = inspector::read_tree(&adb).await;
            if !kept {
                adb.disable_service(&helper).await?;
            }
            let tree = tree?;
            let mut rows = Vec::new();
            for window in &tree.windows {
                let index = rows.len() as u32;
                rows.push(InspectorRow {
                    index,
                    parent: None,
                    summary: window.describe(),
                    details: vec![format!("Window type: {}", window.kind)],
                });
                add_rows(&window.root, index, &mut rows);
            }
            let issues = inspector::check(&tree)
                .into_iter()
                .map(|i| IssueInfo {
                    error: i.severity == inspector::Severity::Error,
                    message: i.message,
                    element: i.element,
                    id: i.id,
                })
                .collect();
            Ok(Inspection {
                rows,
                issues,
                text: inspector::to_text(&tree),
                json: serde_json::to_string_pretty(&tree).unwrap_or_default(),
                html: inspector::to_html(
                    &tree,
                    &format!("{}: the screen's accessibility", device.meta.name),
                ),
            })
        })
        .await
    }

    /// Whether the speech bridge is on.
    pub fn speech_bridge(&self) -> bool {
        self.device.lock().unwrap().meta.speech_bridge
    }

    /// Turns the speech bridge on or off. The speech relay becomes the
    /// default engine while it's on; the app then calls
    /// `start_speech_bridge`. Returns a message.
    pub async fn set_speech_bridge(&self, on: bool) -> Result<String, AaeError> {
        if self.device.lock().unwrap().meta.speech_bridge == on {
            return Ok(if on {
                "The speech bridge is already on.".into()
            } else {
                "The speech bridge is already off.".into()
            });
        }
        self.set_relay(None, Some(on)).await?;
        if !on {
            self.stop_speech_bridge();
        }
        Ok(if on {
            "Speech bridge on.".into()
        } else {
            "Speech bridge off.".into()
        })
    }

    /// Sets the speech relay's roles; None leaves a role unchanged.
    async fn set_relay(&self, log: Option<bool>, bridge: Option<bool>) -> Result<(), AaeError> {
        let mut device = self.current_device();
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        let device = on_runtime(async move {
            provision::update_helper(&sdk, &adb).await?;
            let log = log.unwrap_or(device.meta.speech_log_on());
            let bridge = bridge.unwrap_or(device.meta.speech_bridge);
            tts::set_relay(&adb, &mut device, log, bridge).await?;
            Ok(device)
        })
        .await?;
        *self.device.lock().unwrap() = device;
        Ok(())
    }

    /// Connects the speech bridge: each utterance goes to `listener`, which
    /// reports completion with `speech_finished`. Polite: refused while
    /// AAE Remote is connected. Until connected, the device uses its own
    /// engine.
    pub fn start_speech_bridge(&self, listener: Arc<dyn SpeechBridgeListener>) {
        self.bridge_to(listener, true);
    }

    /// Says an utterance from the speech bridge has finished or was stopped.
    pub fn speech_finished(&self, id: u64) {
        if let Some(bridge) = self.bridge.lock().unwrap().as_ref() {
            bridge.finished(id);
        }
    }

    /// Disconnects the speech bridge; the device uses its own engine.
    pub fn stop_speech_bridge(&self) {
        self.bridge.lock().unwrap().take();
    }

    /// Turns the speech log on or off. Returns a message.
    pub async fn set_speech_log(&self, on: bool) -> Result<String, AaeError> {
        if self.device.lock().unwrap().meta.speech_log_on() == on {
            return Ok(if on {
                "The speech log is already on.".into()
            } else {
                "The speech log is already off.".into()
            });
        }
        self.set_relay(Some(on), None).await?;
        Ok(if on {
            "The speech log is on.".into()
        } else {
            "The speech log is off.".into()
        })
    }

    /// Whether the speech log is on for this device.
    pub fn speech_log_on(&self) -> bool {
        self.device.lock().unwrap().meta.speech_log_on()
    }

    /// What the screen reader said after `since` (milliseconds since 1970).
    /// With `clear`, the log is emptied too.
    pub async fn speech_log(
        &self,
        since: u64,
        clear: bool,
    ) -> Result<Vec<UtteranceInfo>, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move {
            Ok(tts::speech_log(&adb, since, clear)
                .await?
                .into_iter()
                .map(|u| UtteranceInfo {
                    time: u.time,
                    clock: tts::clock_time(u.time),
                    text: u.text,
                })
                .collect())
        })
        .await
    }

    /// Runs a command typed by the user in the device's shell, giving up after
    /// two minutes. A command that fails still returns what it printed.
    pub async fn run_command(&self, command: String) -> Result<CommandResult, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move {
            let (output, status) = adb
                .run_command(&command, std::time::Duration::from_secs(120))
                .await?;
            Ok(CommandResult { output, status })
        })
        .await
    }

    /// Performs a screen reader gesture by name, such as "swipe-right",
    /// "swipe-up-then-left", "double-tap" or "two-finger-swipe-down".
    /// Gestures run one at a time, in the order asked for.
    /// It happens at `at`, in pixels of the screen as the user sees it, or
    /// in the middle of the screen.
    pub async fn perform_gesture(
        self: Arc<Self>,
        name: String,
        at: Option<ScreenPoint>,
    ) -> Result<(), AaeError> {
        self.gesture(name, at, false).await
    }

    /// Performs a gesture, such as "double-tap-hold", but leaves its last
    /// touch down until `release_gesture`.
    pub async fn press_gesture(
        self: Arc<Self>,
        name: String,
        at: Option<ScreenPoint>,
    ) -> Result<(), AaeError> {
        self.gesture(name, at, true).await
    }

    /// The things on the screen that can be touched, in reading order, and
    /// the screen's size as the user sees it. AAE's helper must be on; see
    /// `use_helper`.
    /// Every property of the element at a point, in touch target pixels, as
    /// sentences to speak. None when nothing is there.
    pub async fn details_at(self: Arc<Self>, x: i32, y: i32) -> Result<Option<String>, AaeError> {
        on_runtime(async move {
            let tree = inspector::read_tree(&self.adb).await?;
            Ok(inspector::node_at(&tree, x, y).map(|node| node.spoken_details()))
        })
        .await
    }

    pub async fn touch_targets(self: Arc<Self>) -> Result<TouchTargets, AaeError> {
        on_runtime(async move {
            let screen = self.screen().await?;
            let tree = inspector::read_tree(&self.adb).await?;
            let (width, height) = gestures::user_size(&screen);
            Ok(TouchTargets {
                width: width as i32,
                height: height as i32,
                targets: inspector::targets(&tree)
                    .into_iter()
                    .map(|t| {
                        let (x, y) = t.centre();
                        let [left, top, right, bottom] = t.bounds;
                        TouchTarget {
                            label: t.label,
                            x,
                            y,
                            left,
                            top,
                            right,
                            bottom,
                        }
                    })
                    .collect(),
            })
        })
        .await
    }

    /// The screen's size in pixels as the user sees it, turned as it is,
    /// which gesture positions are given in.
    pub async fn screen_size(self: Arc<Self>) -> Result<ScreenPoint, AaeError> {
        on_runtime(async move {
            let screen = self.screen().await?;
            let (width, height) = gestures::user_size(&screen);
            Ok(ScreenPoint {
                x: width as i32,
                y: height as i32,
            })
        })
        .await
    }

    /// A screenshot as PNG, scaled to at most `width` pixels across, or the
    /// screen's own size for 0.
    pub async fn screenshot_png(&self, width: u32) -> Result<Vec<u8>, AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.screenshot_png_scaled(width).await?) }).await
    }

    /// The screen's accessibility tree as indented text, as the inspector
    /// shows it. AAE's helper must be on; see `use_helper`. Unlike
    /// `inspect`, this leaves the helper as it is, for reading the screen
    /// again and again.
    pub async fn screen_text(&self) -> Result<String, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(inspector::to_text(&inspector::read_tree(&adb).await?)) }).await
    }

    /// Turns AAE's helper on (true), for reading the screen, or back to how
    /// the device keeps it (false).
    pub async fn use_helper(&self, on: bool) -> Result<(), AaeError> {
        let device = self.current_device();
        let adb = self.adb.clone();
        on_runtime(async move {
            let helper = provision::HELPER_COMPONENT.to_string();
            if on {
                adb.ensure_services(std::slice::from_ref(&helper), provision::SERVICE_TIMEOUT)
                    .await?;
            } else if !device.meta.keep_enabled.contains(&helper) {
                adb.disable_service(&helper).await?;
            }
            Ok(())
        })
        .await
    }

    /// Lifts the fingers `press_gesture` left down, if any are.
    pub async fn release_gesture(self: Arc<Self>) -> Result<(), AaeError> {
        on_runtime(async move {
            if let Some(release) = self.held.lock().await.take() {
                gestures::lift(&self.controller, &release).await?;
            }
            Ok(())
        })
        .await
    }

    /// Puts fingers down on the screen, moves them or lifts them, as they
    /// go on a touchpad: live, so Android's touch exploration takes them as
    /// a real finger and the screen reader recognises its own gestures.
    /// Pass every finger down, and those lifting, each time one changes.
    /// Positions follow the screen's rotation as last read; see
    /// `refresh_screen`, which this doesn't wait for, so touches stay on time.
    pub async fn touch_screen(self: Arc<Self>, touches: Vec<PadTouch>) -> Result<(), AaeError> {
        on_runtime(async move {
            // Nothing here stops a lift going, or Android keeps the finger.
            let mut held = self.held.lock().await;
            let mut failed: Option<AaeError> = None;
            if let Some(release) = held.take()
                && let Err(e) = gestures::lift(&self.controller, &release).await
            {
                failed = Some(e.into());
            }
            let screen = match self.last_screen().await {
                Ok(screen) => Some(screen),
                Err(e) => {
                    failed = Some(e);
                    None
                }
            };
            let points: Vec<aae_core::control::TouchPoint> = touches
                .iter()
                // Without the screen, only lifts can go, where doesn't matter.
                .filter(|t| screen.is_some() || !t.down)
                .map(|t| {
                    let (x, y) = screen.map_or((0, 0), |s| gestures::touch_at(&s, t.x, t.y));
                    aae_core::control::TouchPoint {
                        id: t.id,
                        x,
                        y,
                        down: t.down,
                    }
                })
                .collect();
            self.pad_send(points);
            match failed {
                Some(e) => Err(e),
                None => Ok(()),
            }
        })
        .await
    }

    /// Plays a tap or swipe made on a touchpad, as cleanly as one from keys,
    /// so the screen reader recognises it whatever the timing on the way:
    /// each track is a finger's path, sampled together, on a touchpad
    /// `pad_width_mm` by `pad_height_mm`. See `gestures::replay`. Touches
    /// sent after it wait for it to end.
    pub async fn touch_gesture(
        self: Arc<Self>,
        tracks: Vec<Vec<PadPoint>>,
        pad_width_mm: f64,
        pad_height_mm: f64,
    ) -> Result<(), AaeError> {
        on_runtime(async move {
            if let Some(release) = self.held.lock().await.take() {
                let _ = gestures::lift(&self.controller, &release).await;
            }
            let screen = self.last_screen().await?;
            let tracks: Vec<Vec<(f64, f64)>> = tracks
                .iter()
                .map(|t| t.iter().map(|p| (p.x, p.y)).collect())
                .collect();
            let start = tokio::time::Instant::now();
            for frame in gestures::replay(&screen, &tracks, (pad_width_mm, pad_height_mm)) {
                tokio::time::sleep_until(start + std::time::Duration::from_millis(frame.at)).await;
                self.pad_send(frame.touches);
            }
            Ok(())
        })
        .await
    }

    /// Reads the screen's size and rotation again, for `touch_screen`.
    /// Call it before touches start and once fingers lift, as the device
    /// may have turned.
    pub async fn refresh_screen(self: Arc<Self>) -> Result<(), AaeError> {
        on_runtime(async move {
            // Read before taking the lock, which touches need meanwhile.
            // If the device doesn't answer, it keeps the rotation it had.
            let orientation = gestures::read_display_orientation(&self.adb).await;
            let cached = *self.screen.lock().await;
            let mut screen = match cached {
                Some(screen) => screen,
                None => gestures::Screen::read(&self.adb).await?,
            };
            if let Some(orientation) = orientation {
                screen.orientation = orientation;
            }
            *self.screen.lock().await = Some(screen);
            Ok(())
        })
        .await
    }

    /// The snapshots saved of this device, newest first.
    pub async fn snapshots(&self) -> Result<Vec<SnapshotInfo>, AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move {
            Ok(controller
                .snapshots()
                .await?
                .into_iter()
                .map(|s| SnapshotInfo {
                    taken: s.taken(),
                    size: human_size(s.size),
                    id: s.id,
                    name: s.name,
                    notes: s.notes,
                    loaded: s.loaded,
                    compatible: s.compatible,
                })
                .collect())
        })
        .await
    }

    /// Saves the device as it is now, under a name, with notes.
    pub async fn save_snapshot(&self, name: String, notes: String) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move {
            controller.save_named_snapshot(&name, &notes).await?;
            Ok(())
        })
        .await
    }

    /// Puts the device back as it was in a snapshot.
    pub async fn load_snapshot(&self, id: String) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.load_snapshot(&id).await?) }).await
    }

    /// Changes a snapshot's name and notes.
    pub async fn update_snapshot(
        &self,
        id: String,
        name: String,
        notes: String,
    ) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.update_snapshot(&id, &name, &notes).await?) }).await
    }

    pub async fn delete_snapshot(&self, id: String) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.delete_snapshot(&id).await?) }).await
    }

    /// The text on the device's clipboard.
    pub async fn device_clipboard(&self) -> Result<String, AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.clipboard().await?) }).await
    }

    /// Puts text on the device's clipboard.
    pub async fn set_device_clipboard(&self, text: String) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.set_clipboard(&text).await?) }).await
    }

    /// Types text on the device as key presses, for fields that block pasting.
    pub async fn type_text(&self, text: String) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.type_text(&text).await?) }).await
    }

    /// How many times the screen has changed, and how long it's been still,
    /// in milliseconds, for following it in the inspector. None if AAE's
    /// helper can't say. Brings the helper up to date the first time.
    pub async fn screen_changes(&self) -> Result<Option<ScreenChanges>, AaeError> {
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        on_runtime(async move {
            if let Some((count, quiet_ms)) = inspector::screen_changes(&adb).await? {
                return Ok(Some(ScreenChanges { count, quiet_ms }));
            }
            // An older helper doesn't count: update it, and ask again.
            provision::update_helper(&sdk, &adb).await?;
            Ok(inspector::screen_changes(&adb)
                .await?
                .map(|(count, quiet_ms)| ScreenChanges { count, quiet_ms }))
        })
        .await
    }

    /// Whether the computer's microphone is playing into the device's.
    pub fn microphone_on(&self) -> bool {
        self.microphone.lock().unwrap().is_some()
    }

    /// Turns sending the computer's microphone into the device's on or off.
    /// Returns what to say, such as "Microphone on: MacBook Air Microphone."
    pub async fn set_microphone(&self, on: bool) -> Result<String, AaeError> {
        if !on {
            return Ok(match self.microphone.lock().unwrap().take() {
                Some(microphone) => {
                    microphone.stop();
                    "Microphone off.".into()
                }
                None => "The microphone is already off.".into(),
            });
        }
        if let Some(microphone) = self.microphone.lock().unwrap().as_ref() {
            return Ok(format!(
                "The microphone is already on: {}.",
                microphone.name
            ));
        }
        let (sdk, controller, adb) = (self.sdk.clone(), self.controller.clone(), self.adb.clone());
        let microphone = on_runtime(async move {
            // The helper says when the device records, which is when sound goes in.
            provision::update_helper(&sdk, &adb).await?;
            Ok(aae_core::microphone::Microphone::start(&controller, &adb).await?)
        })
        .await?;
        let said = format!("Microphone on: {}.", microphone.name);
        if let Some(earlier) = self.microphone.lock().unwrap().replace(microphone) {
            earlier.stop();
        }
        Ok(said)
    }

    /// Plays an audio file into the device's microphone from the start of
    /// the next recording. Replaces any queued file. Returns a message when
    /// done.
    pub async fn play_into_microphone(&self, path: String) -> Result<String, AaeError> {
        let (sdk, controller, adb) = (self.sdk.clone(), self.controller.clone(), self.adb.clone());
        let playing = self.playing.clone();
        let name = std::path::Path::new(&path)
            .file_name()
            .map_or(path.clone(), |n| n.to_string_lossy().into_owned());
        on_runtime(async move {
            use aae_core::microphone::{self, Played};
            let sound = microphone::decode(std::path::Path::new(&path))?;
            provision::update_helper(&sdk, &adb).await?;
            let task =
                tokio::spawn(async move { microphone::play(&controller, &adb, &sound).await });
            if let Some(earlier) = playing.lock().unwrap().replace(task.abort_handle()) {
                earlier.abort();
            }
            match task.await {
                Ok(Ok(Played::Whole)) => {
                    Ok(format!("Finished playing {name} into the microphone."))
                }
                Ok(Ok(Played::Stopped(at))) => Ok(format!(
                    "The app stopped recording {at:.1} seconds into {name}."
                )),
                Ok(Err(e)) => Err(e.into()),
                Err(_) => Ok(format!("Stopped playing {name} into the microphone.")),
            }
        })
        .await
    }

    /// Whether a sound file is waiting for, or playing into, the microphone.
    pub fn playing_into_microphone(&self) -> bool {
        self.playing
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    /// Stops a sound file waiting for, or playing into, the microphone.
    /// Returns whether there was one.
    pub fn stop_playing_into_microphone(&self) -> bool {
        self.playing.lock().unwrap().take().is_some_and(|task| {
            let running = !task.is_finished();
            task.abort();
            running
        })
    }

    /// Injects a test tone and checks the device records it. No host audio.
    pub async fn check_microphone(&self) -> Result<String, AaeError> {
        let (sdk, controller, adb) = (self.sdk.clone(), self.controller.clone(), self.adb.clone());
        on_runtime(async move {
            provision::update_helper(&sdk, &adb).await?;
            let heard = aae_core::microphone::check(&controller, &adb).await?;
            Ok(aae_core::microphone::describe_check(heard)?)
        })
        .await
    }

    /// The device's network: airplane mode, Wi-Fi, mobile data and speed.
    pub async fn network(&self) -> Result<NetworkInfo, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move {
            let status = aae_core::network::status(&adb).await?;
            Ok(NetworkInfo {
                airplane: status.airplane,
                wifi: status.wifi,
                data: status.data,
                speed: status.speed.map(|s| s.name().to_string()),
                description: status.describe(),
            })
        })
        .await
    }

    pub async fn set_airplane_mode(&self, on: bool) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::network::set_airplane(&adb, on).await?) }).await
    }

    pub async fn set_wifi(&self, on: bool) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::network::set_wifi(&adb, on).await?) }).await
    }

    pub async fn set_mobile_data(&self, on: bool) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::network::set_data(&adb, on).await?) }).await
    }

    /// Sets the connection's speed and delay, by a name from `network_speeds`.
    pub async fn set_network_speed(&self, name: String) -> Result<(), AaeError> {
        let speed = aae_core::network::Speed::parse(&name).ok_or_else(|| AaeError::Failed {
            message: format!("{name} isn't a network speed AAE knows."),
        })?;
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::network::set_speed(&adb, speed).await?) }).await
    }

    /// Sets the battery level, from 0 to 100, and whether it's charging.
    pub async fn set_battery(&self, level: u32, charging: bool) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move {
            Ok(controller
                .set_battery(level.min(100) as i32, charging)
                .await?)
        })
        .await
    }

    /// Moves the device along a route from a GPX file, at `speed` times its
    /// own pace (or 30 km/h if it has no times), and returns what to say at
    /// the end. Replaces any route playing.
    pub async fn play_route(&self, path: String, speed: f64) -> Result<String, AaeError> {
        let text = std::fs::read_to_string(&path).map_err(|e| AaeError::Failed {
            message: format!("{path} can't be read: {e}"),
        })?;
        let points = aae_core::route::parse(&text)?;
        let controller = self.controller.clone();
        let task = runtime()
            .spawn(async move { aae_core::route::play(&controller, &points, speed).await });
        if let Some(earlier) = self.route.lock().unwrap().replace(task.abort_handle()) {
            earlier.abort();
        }
        match task.await {
            Ok(Ok(())) => Ok("The route has finished.".into()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Ok("Stopped the route.".into()),
        }
    }

    /// Says how long a GPX file's route takes at `speed` times its pace, and
    /// how many points it has, before playing it.
    pub fn describe_route(&self, path: String, speed: f64) -> Result<String, AaeError> {
        let text = std::fs::read_to_string(&path).map_err(|e| AaeError::Failed {
            message: format!("{path} can't be read: {e}"),
        })?;
        let points = aae_core::route::parse(&text)?;
        let seconds = aae_core::route::duration(&points, speed.clamp(0.1, 100.0)).round() as u64;
        let time = if seconds >= 120 {
            format!("{} minutes", (seconds + 30) / 60)
        } else {
            format!("{seconds} seconds")
        };
        Ok(format!("{} points, taking {time}.", points.len()))
    }

    /// Whether a route is playing.
    pub fn route_playing(&self) -> bool {
        self.route
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    /// Stops the route playing, leaving the device where it got to. Returns
    /// whether one was.
    pub fn stop_route(&self) -> bool {
        self.route.lock().unwrap().take().is_some_and(|task| {
            let running = !task.is_finished();
            task.abort();
            running
        })
    }

    /// Starts recording the screen with its sound into a WebM file (the
    /// path's ending is changed to .webm if need be), for up to three
    /// minutes. Returns what to say.
    pub async fn start_recording(&self, path: String) -> Result<String, AaeError> {
        if self.recording_screen() {
            return Err(AaeError::Failed {
                message: "The screen is already being recorded.".into(),
            });
        }
        let adb = self.adb.clone();
        let file = on_runtime(async move {
            Ok(aae_core::recording::start(
                &adb,
                std::path::Path::new(&path),
                aae_core::recording::LONGEST,
            )
            .await?)
        })
        .await?;
        let name = file
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        *self.recording.lock().unwrap() = Some((file, std::time::Instant::now()));
        Ok(format!("Recording to {name}, three minutes at most."))
    }

    /// Whether the screen is being recorded.
    pub fn recording_screen(&self) -> bool {
        self.recording
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(_, started)| {
                started.elapsed().as_secs() < aae_core::recording::LONGEST as u64
            })
    }

    /// Stops recording the screen. Returns what to say.
    pub async fn stop_recording(&self) -> Result<String, AaeError> {
        let Some((file, started)) = self.recording.lock().unwrap().take() else {
            return Err(AaeError::Failed {
                message: "The screen isn't being recorded.".into(),
            });
        };
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::recording::stop(&adb).await?) }).await?;
        let name = file
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let seconds = started.elapsed().as_secs();
        Ok(if seconds >= aae_core::recording::LONGEST as u64 {
            format!("The recording stopped by itself at three minutes. Saved {name}.")
        } else {
            format!("Saved {name}, {seconds} seconds.")
        })
    }

    /// The device's language, display and accessibility settings, with their
    /// values now. Settings the device doesn't have are left out.
    pub async fn device_settings(&self) -> Result<Vec<DeviceSettingInfo>, AaeError> {
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        on_runtime(async move {
            use aae_core::device_settings as settings;
            // The helper reads and sets the language.
            provision::update_helper(&sdk, &adb).await?;
            let values = settings::read(&adb).await?;
            Ok(settings::SETTINGS
                .iter()
                .filter_map(|s| {
                    let value = values.iter().find(|(n, _)| *n == s.name)?.1.clone();
                    let mut choices: Vec<SettingChoice> = s
                        .choices
                        .iter()
                        .map(|(v, l)| SettingChoice {
                            value: v.to_string(),
                            label: l.to_string(),
                        })
                        .collect();
                    if !choices.iter().any(|c| c.value == value) {
                        choices.insert(
                            0,
                            SettingChoice {
                                value: value.clone(),
                                label: value.clone(),
                            },
                        );
                    }
                    Some(DeviceSettingInfo {
                        name: s.name.into(),
                        label: s.label.into(),
                        choices,
                        value,
                    })
                })
                .collect())
        })
        .await
    }

    /// Remembers this device's display and language settings as the ones new
    /// devices start with. Returns what to say.
    pub async fn use_settings_for_new_devices(&self) -> Result<String, AaeError> {
        let settings = self.device_settings().await?;
        let chosen: Vec<(String, String)> =
            settings.into_iter().map(|s| (s.name, s.value)).collect();
        aae_core::device_settings::set_for_new_devices(&chosen)?;
        Ok(describe_new_device_settings())
    }

    /// Changes a language, display or accessibility setting. Returns what to
    /// say, such as "Font size: 150 percent."
    pub async fn change_device_setting(
        &self,
        name: String,
        value: String,
    ) -> Result<String, AaeError> {
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        on_runtime(async move {
            provision::update_helper(&sdk, &adb).await?;
            Ok(aae_core::device_settings::change(&adb, &name, &value).await?)
        })
        .await
    }

    /// The battery's health, by name, such as "good".
    pub async fn battery_health(&self) -> Result<String, AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.battery_health().await?.name().to_string()) }).await
    }

    /// Sets the battery's health, by name: good, failed, dead, overvoltage
    /// or overheated. Returns what to say.
    pub async fn set_battery_health(&self, health: String) -> Result<String, AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move {
            let health = aae_core::control::BatteryHealth::from_name(&health).ok_or_else(|| {
                AaeError::Failed {
                    message:
                        "The battery's health is good, failed, dead, overvoltage or overheated."
                            .into(),
                }
            })?;
            controller.set_battery_health(health).await?;
            Ok(format!("Battery health {}.", health.label().to_lowercase()))
        })
        .await
    }

    /// Touches the fingerprint sensor with a finger, from 1 to 10, and lifts
    /// it. Returns what to say.
    pub async fn touch_fingerprint(&self, finger: u32) -> Result<String, AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move {
            let finger = finger.clamp(1, 10);
            controller.touch_fingerprint(finger as i32).await?;
            Ok(format!(
                "Touched the fingerprint sensor with finger {finger}."
            ))
        })
        .await
    }

    /// Shakes the device, as for apps that act on a shake.
    pub async fn shake(&self) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.shake().await?) }).await
    }

    /// Folds or unfolds a foldable device. Returns a message.
    pub async fn set_folded(&self, folded: bool) -> Result<String, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::fold::set_folded(&adb, folded).await?) }).await
    }

    /// Sets where the device thinks it is.
    pub async fn set_location(&self, latitude: f64, longitude: f64) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.set_location(latitude, longitude).await?) }).await
    }

    /// Sends the device a text message.
    pub async fn send_sms(&self, from: String, text: String) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.send_sms(&from, &text).await?) }).await
    }

    /// Plays the other end of a phone call.
    pub async fn phone_call(&self, action: CallAction, number: String) -> Result<(), AaeError> {
        use aae_core::proto::android::emulation::control::phone_call::Operation;
        let operation = match action {
            CallAction::Ring => Operation::InitCall,
            CallAction::HangUp => Operation::DisconnectCall,
            CallAction::Answer => Operation::AcceptCall,
            CallAction::Busy => Operation::RejectCallBusy,
            CallAction::Hold => Operation::PlaceCallOnHold,
            CallAction::Resume => Operation::TakeCallOffHold,
        };
        let controller = self.controller.clone();
        on_runtime(async move { Ok(controller.phone(operation, &number).await?) }).await
    }

    /// The accessibility services installed on the device, screen readers first.
    pub async fn list_services(&self) -> Result<Vec<ServiceInfo>, AaeError> {
        let device = self.current_device();
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        on_runtime(async move {
            provision::update_helper(&sdk, &adb).await?;
            Ok(aae_core::services::list(&adb, &device)
                .await?
                .into_iter()
                .map(|s| ServiceInfo {
                    component: s.component,
                    label: s.label,
                    description: s.description,
                    screen_reader: s.screen_reader,
                    on: s.on,
                    current_screen_reader: s.current_screen_reader,
                })
                .collect())
        })
        .await
    }

    /// Turns a service on, to stay on, or off. Turning on a screen reader
    /// makes it the device's screen reader instead of the one it had.
    pub async fn set_service(&self, component: String, on: bool) -> Result<(), AaeError> {
        let mut device = self.current_device();
        let adb = self.adb.clone();
        let device = on_runtime(async move {
            use aae_core::services;
            let list = services::list(&adb, &device).await?;
            let service =
                services::find(&list, &component)
                    .cloned()
                    .ok_or_else(|| AaeError::Failed {
                        message: "That service isn't installed any more.".into(),
                    })?;
            services::set(&mut device, &adb, &service, on).await?;
            Ok(device)
        })
        .await?;
        *self.device.lock().unwrap() = device;
        Ok(())
    }

    /// The installed apps, by name; with `system`, Android's own too.
    pub async fn list_apps(&self, system: bool) -> Result<Vec<AppInfo>, AaeError> {
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        on_runtime(async move {
            provision::update_helper(&sdk, &adb).await?;
            Ok(aae_core::apps::list(&adb, system)
                .await?
                .into_iter()
                .map(|a| AppInfo {
                    package: a.package,
                    label: a.label,
                    version: a.version,
                    system: a.system,
                    enabled: a.enabled,
                    launchable: a.launchable,
                })
                .collect())
        })
        .await
    }

    /// An app's permissions and special access, and which it has.
    pub async fn app_permissions(&self, package: String) -> Result<AppPermissions, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move {
            use aae_core::apps;
            let permissions = apps::permissions(&adb, &package)
                .await?
                .into_iter()
                .map(|p| PermissionInfo {
                    name: p.name,
                    label: p.label,
                    granted: p.granted,
                })
                .collect();
            let mut access = Vec::new();
            for kind in apps::Access::ALL {
                access.push(AccessInfo {
                    kind: kind.into(),
                    name: kind.describe().to_string(),
                    allowed: apps::has_access(&adb, &package, kind).await?,
                });
            }
            Ok(AppPermissions {
                permissions,
                access,
            })
        })
        .await
    }

    pub async fn set_app_permission(
        &self,
        package: String,
        permission: String,
        grant: bool,
    ) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move {
            Ok(aae_core::apps::set_permission(&adb, &package, &permission, grant).await?)
        })
        .await
    }

    /// Grants every permission the app asks for. Returns how many.
    pub async fn grant_all_permissions(&self, package: String) -> Result<u32, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::apps::grant_all(&adb, &package).await? as u32) }).await
    }

    pub async fn set_app_access(
        &self,
        package: String,
        kind: AccessKind,
        allowed: bool,
    ) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move {
            Ok(aae_core::apps::set_access(&adb, &package, kind.into(), allowed).await?)
        })
        .await
    }

    pub async fn open_app(&self, package: String) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::apps::open(&adb, &package).await?) }).await
    }

    /// Opens one of an app's screens, such as `com.example/.Settings`.
    pub async fn open_app_screen(&self, component: String) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::apps::open_activity(&adb, &component).await?) }).await
    }

    /// Opens a link, in the given app's package or whichever Android chooses.
    pub async fn open_link(&self, link: String, package: Option<String>) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move {
            aae_core::apps::open_link(&adb, &link, package.as_deref()).await?;
            Ok(())
        })
        .await
    }

    /// Sends an intent, and returns what Android said.
    pub async fn send_intent(&self, intent: IntentInfo) -> Result<String, AaeError> {
        let adb = self.adb.clone();
        let non_empty =
            |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let intent = aae_core::apps::Intent {
            action: non_empty(intent.action),
            data: non_empty(intent.data),
            target: non_empty(intent.target),
            extras: intent
                .extras
                .into_iter()
                .map(|e| (e.key, e.value))
                .collect(),
            broadcast: intent.broadcast,
        };
        on_runtime(async move { Ok(aae_core::apps::send(&adb, &intent).await?) }).await
    }

    pub async fn force_stop_app(&self, package: String) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::apps::force_stop(&adb, &package).await?) }).await
    }

    pub async fn clear_app_data(&self, package: String) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(aae_core::apps::clear_data(&adb, &package).await?) }).await
    }

    pub async fn uninstall_app(&self, package: String) -> Result<(), AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(adb.uninstall(&package).await?) }).await
    }

    /// Starts reading the device log, if it isn't being read already.
    pub fn start_logs(&self) {
        let mut logs = self.logs.lock().unwrap();
        if logs.is_none() {
            let _runtime = runtime().enter();
            *logs = Some(LogStream::start(self.adb.clone(), 5000));
        }
    }

    /// Stops reading the device log and forgets the lines read.
    pub fn stop_logs(&self) {
        self.logs.lock().unwrap().take();
    }

    /// The last `limit` log lines after `since` that match the filter, oldest first.
    pub fn log_entries(&self, since: u64, filter: LogFilter, limit: u32) -> Vec<LogEntryInfo> {
        let logs = self.logs.lock().unwrap();
        let Some(stream) = logs.as_ref() else {
            return Vec::new();
        };
        let filter = logcat::Filter {
            process: filter.process,
            tag: filter.tag,
            level: filter.level.map(Into::into),
            text: filter.text,
        };
        stream
            .entries(since, &filter, limit as usize)
            .into_iter()
            .map(|e| LogEntryInfo {
                seq: e.seq,
                clock: e.clock().to_string(),
                level: e.level.into(),
                spoken: e.spoken(),
                line: e.to_line(),
                tag: e.tag,
                message: e.message,
                process: e.process,
            })
            .collect()
    }

    /// The number of the last log line read, or 0.
    pub fn log_latest(&self) -> u64 {
        self.logs
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, LogStream::latest)
    }

    /// The processes that have logged something, by name.
    pub fn log_processes(&self) -> Vec<String> {
        self.logs
            .lock()
            .unwrap()
            .as_ref()
            .map(LogStream::processes)
            .unwrap_or_default()
    }

    /// Forgets the log lines read so far.
    pub fn clear_logs(&self) {
        if let Some(stream) = self.logs.lock().unwrap().as_ref() {
            stream.clear();
        }
    }

    /// Why the log isn't being read right now, if it isn't.
    pub fn log_problem(&self) -> Option<String> {
        self.logs
            .lock()
            .unwrap()
            .as_ref()
            .and_then(LogStream::problem)
    }

    /// Runs a shell command on the device and returns what it printed.
    pub async fn shell(&self, command: String) -> Result<String, AaeError> {
        let adb = self.adb.clone();
        on_runtime(async move { Ok(adb.shell(&command).await?) }).await
    }

    /// Whether the device's screen reader is running right now, in words.
    pub async fn screen_reader_status(&self) -> Result<String, AaeError> {
        let device = self.current_device();
        let adb = self.adb.clone();
        on_runtime(async move {
            let Some(reader) = device.meta.screen_reader.clone() else {
                return Ok("No screen reader is set up.".to_string());
            };
            let running = adb.running_services().await?;
            let package = reader.split('/').next().unwrap_or(&reader);
            let name = screen_reader_name(package);
            Ok(
                if running
                    .iter()
                    .any(|c| aae_core::adb::same_component(c, &reader))
                {
                    format!("{name} is on.")
                } else {
                    format!("{name} is off.")
                },
            )
        })
        .await
    }

    /// Turns the device's kept services back on if Android turned any off.
    /// Returns what was turned back on, in words, or nothing.
    pub async fn guard_services(&self) -> Result<Option<String>, AaeError> {
        let device = self.current_device();
        let adb = self.adb.clone();
        on_runtime(async move {
            let restored = provision::guard_services(&device, &adb).await?;
            Ok((!restored.is_empty()).then(|| format!("Turned back on: {}.", restored.join(", "))))
        })
        .await
    }

    /// Saves a screenshot as a PNG file.
    pub async fn screenshot(&self, path: String) -> Result<(), AaeError> {
        let controller = self.controller.clone();
        on_runtime(async move {
            let png = controller.screenshot_png().await?;
            std::fs::write(&path, png).map_err(|e| AaeError::Failed {
                message: format!("Could not save the screenshot to {path}: {e}"),
            })
        })
        .await
    }

    /// Installs an app and turns on any accessibility services it has. Returns
    /// what happened, in words.
    pub async fn install_apk(&self, path: String) -> Result<InstallResult, AaeError> {
        let mut device = self.current_device();
        let (sdk, adb) = (self.sdk.clone(), self.adb.clone());
        let (result, device) = on_runtime(async move {
            let (info, parts) =
                provision::install_app(&sdk, &mut device, &adb, std::path::Path::new(&path))
                    .await?;
            let result = InstallResult {
                package: info.package,
                parts: parts.into_iter().map(AppPartInfo::from).collect(),
            };
            Ok((result, device))
        })
        .await?;
        *self.device.lock().unwrap() = device;
        Ok(result)
    }

    /// Turns app parts on or off as the user chose, and remembers the
    /// choices for this device.
    pub async fn set_app_choices(&self, choices: Vec<AppChoice>) -> Result<(), AaeError> {
        let mut device = self.current_device();
        let adb = self.adb.clone();
        let device = on_runtime(async move {
            let choices: Vec<(provision::AppPart, bool)> =
                choices.into_iter().map(|c| (c.part.into(), c.on)).collect();
            provision::apply_choices(&mut device, &adb, &choices).await?;
            Ok(device)
        })
        .await?;
        *self.device.lock().unwrap() = device;
        Ok(())
    }
}
