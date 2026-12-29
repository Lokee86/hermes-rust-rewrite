//! Native Voice & Audio: intentional on-device dictation and installed system speech.
//! No recognition authorization, audio engine, or microphone is opened at startup.
use crate::i18n::tr;
use super::{Mercury, Message, Session, ui};
use crate::appearance::text;
use iced::{
    Alignment, Element, Fill, Task,
    widget::{Space, button, checkbox, column, container, pick_list, row, scrollable, text_input},
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
#[cfg(not(target_os = "macos"))]
mod system;
// Built on every platform so its conversion tests run everywhere.
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod recorder;
mod wake;
mod playback;
mod devices;
use playback::{Origin, PendingSpeech};
#[cfg(test)]
mod dictation_tests;
#[cfg(test)]
mod wake_input_tests;

#[cfg(target_os = "macos")]
use mac::dictation_unavailable as platform_dictation_unavailable;

#[cfg(not(target_os = "macos"))]
const fn platform_dictation_unavailable() -> Option<&'static str> {
    None
}

#[derive(Clone)]
pub(super) enum Action {
    Devices(devices::Change),
    Record,
    StopRecord,
    CancelRecord,
    Signal(u64, Signal),
    FinishTimeout(u64),
    Speak(String, String),
    StopSpeaking,
    PollSpeech(u64),
    SelectVoice(Voice),
    Rate(f32),
    AutoRead(bool),
    Language(String),
    Save,
    /// Voice conversation mode: listen, send, read the reply aloud, listen again.
    Conversation(bool),
    /// End of an utterance after a pause (epoch, transcript revision when scheduled).
    Silence(u64, u64),
    /// Turn the wake word on or off (saved).
    Wake(bool),
    #[cfg(not(target_os = "macos"))]
    WakePhrase(String),
    /// Start (or restart) listening for the wake word when idle.
    WakeArm,
    #[cfg(any(target_os = "macos", test))]
    CheckInputStream(u64),
}
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VoiceAction")
    }
}
/// The input level indicator's highest step.
pub(super) const LEVEL_STEPS: u8 = 8;
#[derive(Debug, Clone)]
pub(super) enum Signal {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    SpeechPermission(bool),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MicrophonePermission(bool),
    Transcript(String, bool),
    /// How loud the local recorder's input is, in steps.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Level(u8),
    /// Provisional words for the recording in progress. Never a transcript.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Preview(String),
    /// The words of a manual take and why its microphone stopped before the user did.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Interrupted(String, String),
    InputOpened(String, u32),
    InputFailure(String),
    Failure(String),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Voice {
    pub id: String,
    pub name: String,
    pub locale: String,
}
impl std::fmt::Display for Voice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.id.is_empty() { tr("System voice") } else { &self.name })
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Preferences {
    #[serde(default)]
    pub voice_id: String,
    #[serde(default = "default_speed")]
    pub speed: f32,
    #[serde(default)]
    pub auto_read: bool,
    #[serde(default)]
    pub locale: String,
    #[serde(default = "default_wake_phrase", deserialize_with = "read_wake_phrase")]
    pub wake_phrase: String,
    /// Older settings saved "Hey Mercury" even when no override was chosen.
    #[serde(default)]
    wake_phrase_explicit: bool,
    /// Listen on-device for the wake phrase and start a voice conversation.
    #[serde(default)]
    pub wake_word: bool,
}
const WAKE_PHRASE: &str = "Hey Mercury";
const CHINESE_WAKE_PHRASE: &str = "你好水星";
fn default_wake_phrase() -> String { WAKE_PHRASE.into() }
fn read_wake_phrase<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let phrase = String::deserialize(input)?;
    Ok(if phrase == "Hey Hermes" { default_wake_phrase() } else { phrase })
}
fn default_speed() -> f32 {
    1.0
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            voice_id: String::new(),
            speed: 1.0,
            auto_read: false,
            locale: String::new(),
            wake_word: false,
            wake_phrase: default_wake_phrase(),
            wake_phrase_explicit: false,
        }
    }
}


// System speech voices carry regional tags. eSpeak also uses cmn for Mandarin.
fn mandarin_locale(locale: &str) -> Option<&'static str> {
    match locale.to_ascii_lowercase().replace('_', "-").as_str() {
        "zh" | "zh-cn" | "zh-hans" | "zh-hans-cn" | "cmn" => Some("zh-CN"),
        "zh-tw" | "zh-hant" | "zh-hant-tw" => Some("zh-TW"),
        _ => None,
    }
}

impl Preferences {
    fn speech_locale(&self) -> &str {
        let locale = self.locale.trim();
        if locale.is_empty() {
            crate::i18n::language().speech_locale()
        } else {
            mandarin_locale(locale).unwrap_or(locale)
        }
    }

    fn output_voice_id<'a>(&'a self, installed: &'a [Voice]) -> &'a str {
        if !self.voice_id.is_empty() {
            return &self.voice_id;
        }
        let Some(target) = mandarin_locale(self.speech_locale()) else { return "" };
        installed.iter()
            .filter_map(|voice| mandarin_locale(&voice.locale).map(|locale| (locale != target, voice)))
            .min_by_key(|(fallback, voice)| (*fallback, !voice.locale.eq_ignore_ascii_case(target)))
            .map_or("", |(_, voice)| voice.id.as_str())
    }

    fn default_phrase(&self) -> &'static str {
        if mandarin_locale(self.speech_locale()).is_some() { CHINESE_WAKE_PHRASE } else { WAKE_PHRASE }
    }

    fn automatic_wake_phrase(&self) -> bool {
        !self.wake_phrase_explicit && self.wake_phrase == WAKE_PHRASE
    }

    pub(super) fn active_wake_phrase(&self) -> &str {
        if cfg!(target_os = "macos") || self.automatic_wake_phrase() {
            self.default_phrase()
        } else {
            self.wake_phrase.trim()
        }
    }
}

pub(super) struct State {
    devices: devices::Devices,
    pub preferences: Preferences,
    #[cfg(not(target_os = "macos"))]
    wake_phrase_draft: String,
    pub voices: Vec<Voice>,
    pub selected_voice: Option<Voice>,
    pub recording: bool,
    pub authorizing: bool,
    pub finishing: bool,
    pub transcript: String,
    /// Shown only while this recording captures: the input level and the words heard so far.
    pub level: Option<u8>,
    pub preview: String,
    pub error: Option<String>,
    pub speaking: Option<String>,
    /// Read-aloud waits for the current recording's final words to reach its draft.
    pending_speech: Option<PendingSpeech>,
    /// Voice conversation mode is on.
    pub conversation: bool,
    /// The microphone is open only to spot the wake word.
    pub wake_listening: bool,
    #[cfg(not(target_os = "macos"))]
    speech: mercury_engine::transcribe::Speech,
    #[cfg(not(target_os = "macos"))]
    microphone: recorder::Microphone,
    dictation_check: fn() -> Option<&'static str>,
    wake_retry_after: Option<std::time::Instant>,
    wake_failure: Option<String>,
    epoch: u64,
    transcript_revision: u64,
    speech_epoch: u64,
    sender: async_channel::Sender<(u64, Signal)>,
    receiver: async_channel::Receiver<(u64, Signal)>,
    #[cfg(target_os = "macos")]
    input: Option<mac::Recording>,
    output: Option<Box<dyn playback::Sink>>,
    speech_owner: Option<playback::Owner>,
    #[cfg(not(target_os = "macos"))]
    input: Option<recorder::Recording>,
}
impl Default for State {
    fn default() -> Self {
        let (sender, receiver) = async_channel::unbounded();
        Self {
            devices: devices::Devices::default(),
            preferences: Preferences::default(),
            #[cfg(not(target_os = "macos"))]
            wake_phrase_draft: String::new(),
            voices: Vec::new(),
            selected_voice: None,
            recording: false,
            authorizing: false,
            finishing: false,
            transcript: String::new(),
            level: None,
            preview: String::new(),
            error: None,
            speaking: None,
            pending_speech: None,
            conversation: false,
            wake_listening: false,
            #[cfg(not(target_os = "macos"))]
            speech: mercury_engine::transcribe::Speech::default(),
            #[cfg(not(target_os = "macos"))]
            microphone: recorder::SYSTEM_MICROPHONE,
            dictation_check: platform_dictation_unavailable,
            wake_retry_after: None,
            wake_failure: None,
            epoch: 0,
            transcript_revision: 0,
            speech_epoch: 0,
            sender,
            receiver,
            input: None,
            output: None,
            speech_owner: None,
        }
    }
}
impl State {
    pub fn open() -> Self {
        let mut state = Self::default();
        state.devices = devices::Devices::open();
        if let Ok(dir) = Session::default_dir() {
            match std::fs::read(dir.join("voice-settings.json")) {
                Ok(bytes) => match serde_json::from_slice::<Preferences>(&bytes) {
                    Ok(p)
                        if (0.5..=2.0).contains(&p.speed)
                            && p.locale.len() <= 64
                            && p.wake_phrase.len() <= 128 =>
                    {
                        state.preferences = p
                    }
                    Ok(_) | Err(_) => {
                        state.error = Some(tr("Saved voice settings could not be read.").into())
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => state.error = Some(error.to_string()),
            }
        }
        #[cfg(not(target_os = "macos"))]
        if !state.preferences.automatic_wake_phrase() {
            state.wake_phrase_draft.clone_from(&state.preferences.wake_phrase);
        }
        #[cfg(target_os = "macos")]
        {
            state.voices = mac::voices();
        }
        #[cfg(not(target_os = "macos"))]
        {
            state.voices = system::voices();
        }
        state.selected_voice = state
            .voices
            .iter()
            .find(|voice| voice.id == state.preferences.voice_id)
            .cloned();
        if state.selected_voice.is_none() && !state.preferences.voice_id.is_empty() {
            state.error=Some(tr("Your saved speech voice is not installed. Choose an installed voice to use speech output.").into());
        }
        state
    }
    fn wake_is_blocked(&self, running: bool, now: std::time::Instant) -> bool {
        !self.preferences.wake_word
            || self.capture_in_progress()
            || self.conversation
            || self.wake_listening
            || self.speaking.is_some()
            || running
            || self.wake_retry_after.is_some_and(|retry| now < retry)
    }

    /// Show feedback from the recording that is capturing now. Anything from
    /// an earlier, stopping or wake recording is dropped.
    fn show_feedback(&mut self, epoch: u64, signal: Signal) {
        if epoch != self.epoch || !self.recording || self.wake_listening {
            return;
        }
        match signal {
            Signal::Level(step) => self.level = Some(step),
            Signal::Preview(text) => self.preview = text,
            _ => {}
        }
    }

    /// Temporary feedback ends with the capture it described.
    pub(crate) fn clear_feedback(&mut self) {
        self.level = None;
        self.preview.clear();
    }

    pub(super) fn capture_in_progress(&self) -> bool {
        self.has_active_input() || self.finishing
    }

    fn has_active_input(&self) -> bool {
        self.recording || self.authorizing
    }

    pub fn events(&self) -> async_channel::Receiver<(u64, Signal)> {
        self.receiver.clone()
    }
    fn save(edit: impl FnOnce(&mut Preferences)) -> Result<(), String> {
        let dir = Session::default_dir().map_err(|e| e.to_string())?;
        super::credential_files::update_json(&dir.join("voice-settings.json"), edit)?;
        Ok(())
    }
    pub fn stop_all(&mut self) {
        self.cancel_input();
        self.interrupt_speech();
        self.conversation = false;
    }
    pub fn dictation_unavailable(&self) -> Option<&'static str> {
        self.devices.input().err().or_else(|| (self.dictation_check)())
    }

    pub fn speech_unavailable(&self) -> Option<&'static str> {
        if let Err(reason) = self.devices.output() {
            return Some(reason);
        }
        if !self.voices.is_empty() {
            return None;
        }
        #[cfg(target_os = "windows")]
        {
            Some(
                tr("No installed Windows System.Speech voice is available. Install a Windows speech voice and restart Mercury."),
            )
        }
        #[cfg(target_os = "linux")]
        {
            Some(
                tr("Speech output requires eSpeak NG or eSpeak. Install one using your system package manager, then restart Mercury."),
            )
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            Some(tr("No installed system speech voice is available."))
        }
    }

    /// A voice conversation needs a speech output: without one the reply is never spoken and
    /// the automatic listen-after-playback step cannot run. Explain that instead of starting it.
    pub(super) fn begin_conversation(&mut self) -> bool {
        if let Some(reason) = self.speech_unavailable() {
            self.conversation = false;
            self.error = Some(reason.into());
            return false;
        }
        self.conversation = true;
        true
    }
}

impl Mercury {
    pub(super) fn voice_update(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Devices(change) => self.change_device(change),
            Action::Record => {
                if self.voice.wake_listening && !self.voice.conversation {
                    self.voice.cancel_input();
                }
                self.voice_update_record()
            }
            Action::Signal(epoch, signal @ (Signal::Level(_) | Signal::Preview(_))) => {
                self.voice.show_feedback(epoch, signal);
                Task::none()
            }
            // A device failure that keeps the words heard so far. They go to the draft with
            // the failure shown, and are never sent.
            Action::Signal(epoch, Signal::Interrupted(text, reason)) => {
                if epoch == self.voice.epoch && !self.voice.wake_listening {
                    self.voice.transcript = text;
                }
                self.voice_update_rest(Action::Signal(epoch, Signal::InputFailure(reason)))
            }
            action => self.voice_update_rest(action),
        }
    }
    fn voice_update_record(&mut self) -> Task<Message> {
        {
            {
                if self.voice.recording {
                    return self.voice_update(Action::StopRecord);
                }
                if self.voice.authorizing || self.voice.finishing {
                    return Task::none();
                }
                if let Some(reason) = self.voice.dictation_unavailable() {
                    self.voice.error = Some(reason.into());
                    return Task::none();
                }
                self.voice.interrupt_speech();
                self.voice.error = None;
                self.voice.transcript.clear();
                self.voice.epoch = self.voice.epoch.wrapping_add(1);
                let epoch = self.voice.epoch;
                #[cfg(target_os = "macos")]
                {
                    match mac::authorize_speech(epoch, self.voice.sender.clone()) {
                        Ok(()) => self.voice.authorizing = true,
                        Err(error) => self.voice.error = Some(error),
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let mode = if self.voice.conversation {
                        recorder::Mode::Conversation
                    } else {
                        recorder::Mode::Dictation
                    };
                    self.start_local_recording(mode, epoch);
                }
            }
        }
        Task::none()
    }
    #[cfg(not(target_os = "macos"))]
    fn start_local_recording(&mut self, mode: recorder::Mode, epoch: u64) {
        let device = match self.voice.devices.input() {
            Ok(device) => device.clone(),
            Err(reason) => { self.input_failed(reason.into()); return; }
        };
        let data = match Session::default_dir() {
            Ok(data) => data,
            Err(error) => { self.voice.error = Some(error.to_string()); return; }
        };
        if !mercury_engine::transcribe::installed(&data) {
            self.note(tr("Local speech recognition downloads its model the first time (about 77 MiB). No audio is uploaded."));
        }
        self.voice.error = None;
        self.voice.input = Some(recorder::Recording::start(
            data, self.voice.speech.clone(), self.voice.preferences.speech_locale().to_owned(), mode, epoch, self.voice.sender.clone(), self.voice.microphone,
            device,
        ));
        self.voice.recording = mode != recorder::Mode::Wake;
        self.voice.wake_listening = mode == recorder::Mode::Wake;
    }

    fn voice_update_rest(&mut self, action: Action) -> Task<Message> {
        #[cfg(target_os = "macos")]
        if let Action::Signal(epoch, Signal::Transcript(_, _)) = &action {
            let selected = self.voice.input.as_ref().map(mac::Recording::on_selected_device);
            if devices::routing::lost_input(*epoch, self.voice.epoch, self.voice.recording, selected) {
                self.input_failed("The selected microphone disconnected.".into());
                return Task::none();
            }
        }
        match action {
            Action::Wake(on) => return self.set_wake(on),
            Action::CancelRecord | Action::StopRecord if self.voice.wake_listening => return self.set_wake(false),
            #[cfg(not(target_os = "macos"))]
            Action::WakePhrase(value) => {
                if value.len() <= 128 {
                    self.voice.wake_phrase_draft = value;
                }
            }
            Action::WakeArm => {
                if self.voice.wake_is_blocked(self.running, std::time::Instant::now()) {
                    return Task::none();
                }
                // The current bundle or OS may not support capture. Suppress
                // automatic ticks here without changing the saved preference.
                if let Some(reason) = self.voice.dictation_unavailable() {
                    self.voice.preferences.wake_word = false;
                    self.voice.wake_failure = Some(reason.into());
                    return Task::none();
                }
                #[cfg(not(target_os = "macos"))]
                {
                    if !self.voice.preferences.wake_phrase.chars().any(char::is_alphanumeric) {
                        return Task::none();
                    }
                    self.voice.epoch = self.voice.epoch.wrapping_add(1);
                    self.start_local_recording(recorder::Mode::Wake, self.voice.epoch);
                }
                #[cfg(target_os = "macos")]
                {
                    let record = self.voice_update_record();
                    self.voice.wake_listening = self.voice.has_active_input();
                    return record;
                }
            }
            #[cfg(any(target_os = "macos", test))]
            Action::CheckInputStream(epoch) if self.voice.recording && epoch == self.voice.epoch => {
                #[cfg(target_os = "macos")]
                if self.voice.input.as_ref().is_some_and(mac::Recording::active) {
                    return wake::check_stream(epoch);
                }
                self.input_failed(tr("The microphone disconnected.").into());
            }
            Action::Signal(epoch, Signal::Transcript(text, final_result)) if epoch == self.voice.epoch && self.voice.wake_listening => {
                #[cfg(not(target_os = "macos"))]
                {
                    if !final_result { return Task::none(); }
                    self.voice.wake_listening = false;
                    let _ = self.voice_update(Action::CancelRecord);
                    if let Some(command) = mercury_engine::transcribe::wake_command(self.voice.preferences.active_wake_phrase(), &text)
                        && !self.running
                    {
                        if command.is_empty() {
                            let action = self.wake_action();
                            return self.voice_update(action);
                        }
                        self.voice.transcript = command.to_owned();
                        if !self.voice.begin_conversation() {
                            // A wake request must never replace a selection in a typed draft.
                            self.protect_voice_draft();
                        }
                        return self.finish_voice_turn();
                    }
                    return self.voice_update(Action::WakeArm);
                }
                #[cfg(target_os = "macos")]
                {
                    if wake_phrase(self.voice.preferences.active_wake_phrase(), &text) {
                        self.voice.wake_listening = false;
                        let _ = self.voice_update(Action::CancelRecord);
                        let action = self.wake_action();
                        return self.voice_update(action);
                    }
                    if wake_restart_due(final_result, text.len()) {
                        // A system recognition session ends after about a minute.
                        self.voice.cancel_input();
                        return Task::perform(async { tokio::time::sleep(Duration::from_millis(300)).await; }, |_| Message::Voice(Action::WakeArm));
                    }
                }
            }
            Action::Signal(epoch, Signal::Failure(error)) if epoch == self.voice.epoch && self.voice.wake_listening => {
                #[cfg(target_os = "macos")]
                if let Some(false) = self.voice.input.as_ref().map(mac::Recording::active) {
                    self.input_failed(error);
                    return Task::none();
                }
                self.voice.cancel_input();
                self.voice.error = Some(error);
                self.voice.wake_retry_after = Some(std::time::Instant::now() + Duration::from_secs(30));
            }
            Action::Signal(epoch, signal) if epoch == self.voice.epoch => match signal {
                Signal::InputOpened(name, rate) if self.voice.recording || self.voice.wake_listening => {
                    self.voice.devices.active_input = Some(format!("{name} · {rate} Hz"));
                }
                Signal::InputFailure(error) => self.input_failed(error),
                Signal::SpeechPermission(true) if self.voice.authorizing => {
                    #[cfg(target_os = "macos")]
                    if let Err(error) = mac::authorize_microphone(epoch, self.voice.sender.clone())
                    {
                        self.input_failed(error);
                    }
                }
                Signal::SpeechPermission(false) => {
                    self.input_failed(tr("Speech recognition permission was denied. You can allow Mercury in System Settings → Privacy & Security → Speech Recognition.").into());
                }
                Signal::MicrophonePermission(true) if self.voice.authorizing => {
                    self.voice.authorizing = false;
                    #[cfg(target_os = "macos")]
                    {
                        match mac::Recording::start(
                            self.voice.preferences.speech_locale(),
                            match self.voice.devices.input() {
                                Ok(device) => device,
                                Err(reason) => { self.input_failed(reason.into()); return Task::none(); }
                            },
                            epoch,
                            self.voice.sender.clone(),
                        ) {
                            Ok(input) => {
                                self.voice.input = Some(input);
                                self.voice.recording = true;
                                return wake::check_stream(epoch);
                            }
                            Err(signal) => return self.voice_update(Action::Signal(epoch, signal)),
                        }
                    }
                }
                Signal::MicrophonePermission(false) => {
                    self.input_failed(tr("Microphone permission was denied. You can allow Mercury in System Settings → Privacy & Security → Microphone.").into());
                }
                Signal::Transcript(text, final_result) => {
                    if self.voice.conversation && !text.trim().is_empty() {
                        self.voice.stop_automatic_reading();
                    }
                    self.voice.transcript_revision = self.voice.transcript_revision.wrapping_add(1);
                    self.voice.transcript = text;
                    if final_result {
                        return self.finish_voice_turn();
                    }
                    // In a voice conversation a 1.5s pause ends the utterance.
                    if self.voice.conversation && self.voice.recording {
                        let (epoch, revision) = (self.voice.epoch, self.voice.transcript_revision);
                        return Task::perform(async { tokio::time::sleep(Duration::from_millis(1500)).await; }, move |_| Message::Voice(Action::Silence(epoch, revision)));
                    }
                }
                Signal::Failure(error) => {
                    self.voice.error = Some(error);
                    self.finish_dictation();
                }
                _ => {}
            },
            Action::StopRecord if self.voice.recording => {
                self.voice.recording = false;
                self.voice.finishing = true;
                self.voice.clear_feedback();
                if let Some(input) = &mut self.voice.input {
                    input.finish();
                }
                let epoch = self.voice.epoch;
                // A platform recognizer has been listening all along. The other transcribes now,
                // after a download the first time.
                let wait = if cfg!(target_os = "macos") { 3 } else { 900 };
                return Task::perform(
                    async move {
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    },
                    move |_| Message::Voice(Action::FinishTimeout(epoch)),
                );
            }
            Action::FinishTimeout(epoch) if epoch == self.voice.epoch && self.voice.finishing => {
                return self.finish_voice_turn();
            }
            Action::Silence(epoch, revision) if epoch == self.voice.epoch && self.voice.recording && self.voice.transcript_revision == revision && !self.voice.transcript.trim().is_empty() => {
                return self.voice_update(Action::StopRecord);
            }
            Action::Conversation(on) => {
                if self.voice.wake_listening { self.voice.wake_listening = false; let _ = self.voice_update(Action::CancelRecord); }
                if on {
                    if !self.voice.begin_conversation() { return Task::none(); }
                    return self.voice_update(Action::Record);
                }
                self.voice.conversation = false;
                let _ = self.voice_update(Action::CancelRecord);
                let stop = self.voice_update(Action::StopSpeaking);
                return Task::batch([stop, Task::perform(async { tokio::time::sleep(Duration::from_millis(800)).await; }, |_| Message::Voice(Action::WakeArm))]);
            }
            Action::CancelRecord => self.voice.cancel_input(),
            Action::Speak(id, body) => return self.play_speech(id, body, Origin::Message),
            Action::PollSpeech(epoch) => return self.poll_speech(epoch),
            Action::StopSpeaking => self.voice.interrupt_speech(),
            Action::SelectVoice(voice) => {
                self.voice.preferences.voice_id = voice.id.clone();
                self.voice.selected_voice = Some(voice);
                if let Err(error) = State::save(|saved| saved.voice_id.clone_from(&self.voice.preferences.voice_id)) {
                    self.voice.error = Some(error);
                }
            }
            Action::Rate(speed) => {
                self.voice.preferences.speed = speed.clamp(0.5, 2.0);
                if let Err(error) = State::save(|saved| saved.speed = self.voice.preferences.speed) {
                    self.voice.error = Some(error);
                }
            }
            Action::AutoRead(value) => {
                self.voice.preferences.auto_read = value;
                if !value && self.voice.stop_automatic_reading() {
                    // The cancelled poll was responsible for resuming input.
                    // End this conversation instead of opening a microphone.
                    self.voice.conversation = false;
                }
                if let Err(error) = State::save(|saved| saved.auto_read = value) {
                    self.voice.error = Some(error);
                }
            }
            Action::Language(value) => {
                if value.len() <= 64 {
                    self.voice.preferences.locale = value;
                }
            }
            Action::Save => {
                #[cfg(not(target_os = "macos"))]
                let (phrase, explicit) = match self.voice.wake_phrase_draft.trim() {
                    "" => (default_wake_phrase(), false),
                    phrase => (phrase.to_owned(), true),
                };
                #[cfg(target_os = "macos")]
                let (phrase, explicit) = (self.voice.preferences.wake_phrase.clone(), self.voice.preferences.wake_phrase_explicit);
                if !cfg!(target_os = "macos") && !phrase.chars().any(char::is_alphanumeric) {
                    self.voice.error = Some(tr("Enter a wake phrase with at least one word.").into());
                    return Task::none();
                }
                match State::save(|saved| {
                    saved.locale.clone_from(&self.voice.preferences.locale);
                    saved.wake_phrase.clone_from(&phrase);
                    saved.wake_phrase_explicit = explicit;
                }) {
                    Ok(()) => {
                        self.voice.preferences.wake_phrase = phrase;
                        self.voice.preferences.wake_phrase_explicit = explicit;
                        self.voice.error = None;
                        self.note(tr("Voice settings saved"));
                        if self.voice.wake_listening {
                            self.voice.wake_listening = false;
                            let _ = self.voice_update(Action::CancelRecord);
                        }
                    }
                    Err(error) => self.voice.error = Some(error),
                }
            },
            _ => {}
        }
        Task::none()
    }
    fn protect_voice_draft(&mut self) -> bool {
        use iced::widget::text_editor;
        if self.composer_has_payload() || self.draft_files.pending > 0 {
            self.composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            return true;
        }
        false
    }

    fn wake_action(&mut self) -> Action {
        if self.protect_voice_draft() { Action::Record } else { Action::Conversation(true) }
    }

    /// In a voice conversation, send what was just dictated.
    fn finish_voice_turn(&mut self) -> Task<Message> {
        let pending_speech = self.voice.pending_speech.take();
        if pending_speech.as_ref().is_some_and(|speech| !speech.owner.matches(self)) {
            return self.voice_update(Action::CancelRecord);
        }
        let spoken = !self.voice.transcript.trim().is_empty();
        // Text or attachments can arrive while the recognizer is listening.
        if spoken && self.voice.conversation && self.protect_voice_draft() {
            self.voice.conversation = false;
            self.note(tr("Wake command added to the existing draft, not sent."));
        }
        self.finish_dictation();
        if spoken && self.voice.conversation && !self.running { return self.update(Message::Send); }
        if let Some(speech) = pending_speech {
            return self.play_speech(speech.id, speech.body, speech.owner.origin);
        }
        Task::none()
    }
    fn finish_dictation(&mut self) {
        self.voice.devices.active_input = None;
        let text = std::mem::take(&mut self.voice.transcript);
        self.voice.clear_feedback();
        self.voice.epoch = self.voice.epoch.wrapping_add(1);
        self.voice.recording = false;
        self.voice.authorizing = false;
        self.voice.finishing = false;
        self.voice.input.take();
        self.voice.pending_speech = None;
        if !text.trim().is_empty() {
            // Paste replaces the selection. Iced's cursor columns are UTF-8 byte offsets.
            let cursor = self.composer.cursor();
            let start = cursor.selection.into_iter().chain([cursor.position])
                .min_by_key(|p| (p.line, p.column)).unwrap();
            let line = self.composer.line(start.line).unwrap_or_default();
            let left = line.text.get(..start.column).unwrap_or_default();
            let prefix = mercury_engine::transcribe::speech_separator(left, text.trim());
            self.composer
                .perform(iced::widget::text_editor::Action::Edit(
                    iced::widget::text_editor::Edit::Paste(std::sync::Arc::from(format!(
                        "{prefix}{}",
                        text.trim()
                    ))),
                ));
            if let Err(error) = self.save_draft() {
                self.error(crate::tr_format!(
                    "Dictation added, but the draft could not be saved: {error}", "已添加听写内容，但无法保存草稿。{error}", "已添加聽寫內容，但無法儲存草稿。{error}"
                ));
            }
        }
    }
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let mut body = column![
        devices::view(app),
        super::settings::section_title(tr("Dictation"), app.dark)
    ]
    .spacing(12);
    if let Some(reason) = app.voice.dictation_unavailable() {
        body = body.push(text(reason).size(12).color(p.muted));
    } else {
        let language = text_input(
            match crate::i18n::language().speech_locale() {
                "" => tr("System default (or locale, e.g. en-US)"),
                locale => locale,
            },
            &app.voice.preferences.locale,
        )
        .on_input(|value| Message::Voice(Action::Language(value)))
        .size(12)
        .padding(8);
        let help = if cfg!(target_os = "macos") {
            tr("Use the microphone button to dictate into your draft. macOS needs an installed on-device speech model.")
        } else {
            tr("Use the microphone button to dictate into your draft. Mercury downloads its local speech model the first time; audio stays on this computer.")
        };
        body=body.push(text(help).size(12).color(p.muted))
            .push(row![text(tr("Language")).size(13).width(110),language].spacing(12).align_y(Alignment::Center));
        #[cfg(target_os = "macos")]
        {
            body = body.push(button(text(tr("Save")).size(12)).on_press(Message::Voice(Action::Save)).padding([6,12]));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        body = body
            .push(checkbox(app.voice.preferences.wake_word).label(tr("Listen for a wake phrase"))
                .on_toggle(|value| Message::Voice(Action::Wake(value))).text_size(12))
            .push(row![text(tr("Wake phrase")).size(13).width(110),
                crate::wayland::ime_input(text_input(app.voice.preferences.default_phrase(), &app.voice.wake_phrase_draft)
                    .on_input(|value| Message::Voice(Action::WakePhrase(value)))
                    .on_submit(Message::Voice(Action::Save)).size(12).padding(8))]
                .spacing(12).align_y(Alignment::Center))
            .push(button(text(tr("Save voice settings")).size(12)).on_press(Message::Voice(Action::Save)).padding([6,12]));
    }
    body = body
        .push(Space::new().height(18))
        .push(text(tr("Speech output")).size(14));
    if let Some(reason) = app.voice.speech_unavailable() {
        body = body.push(text(reason).size(12).color(p.muted));
    } else {
        let voice = pick_list(
            app.voice.voices.clone(),
            app.voice.selected_voice.clone(),
            |voice| Message::Voice(Action::SelectVoice(voice)),
        )
        .placeholder(tr("Choose voice"))
        .text_size(12)
        .padding(7);
        let mut rates = row![text(tr("Speed")).size(13), Space::new().width(Fill)]
            .spacing(5)
            .align_y(Alignment::Center);
        for rate in [0.75, 1.0, 1.25, 1.5, 2.0] {
            let active = (app.voice.preferences.speed - rate).abs() < 0.01;
            rates = rates.push(
                button(text(format!("{rate}×")).size(11))
                    .on_press(Message::Voice(Action::Rate(rate)))
                    .padding([5, 8])
                    .style(move |theme, status| {
                        if active {
                            button::primary(theme, status)
                        } else {
                            button::text(theme, status)
                        }
                    }),
            );
        }
        body=body.push(row![text(tr("Voice")).size(13).width(110),voice].spacing(12).align_y(Alignment::Center)).push(rates)
        .push(checkbox(app.voice.preferences.auto_read).label(tr("Read replies aloud")).on_toggle(|value|Message::Voice(Action::AutoRead(value))).text_size(12))
        .push(text(tr("Installed system voices provide speech output. You can also read an individual reply aloud from its message controls.")).size(12).color(p.muted));
    }
    if app.voice.speaking.is_some() {
        body = body.push(
            button(text(tr("Stop speaking")).size(12))
                .on_press(Message::Voice(Action::StopSpeaking))
                .padding([6, 12])
                .style(button::secondary),
        );
    }
    if let Some(reason) = &app.voice.wake_failure {
        body = body.push(row![
            text(reason).size(12).width(Fill),
            button(text(tr("Retry wake listening")).size(12))
                .on_press(Message::Voice(Action::Wake(true))).style(button::secondary)
        ].spacing(8).align_y(Alignment::Center));
    }
    if let Some(error) = &app.voice.error {
        body = body.push(text(error).size(12).color(p.muted));
    }
    scrollable(container(body).padding([12, 32]).width(Fill))
        .height(Fill)
        .into()
}

#[cfg(target_os = "macos")]
mod mac {
    use super::devices::{Choice, apple};
    use super::{Signal, Voice};
    use block2::RcBlock;
    use objc2_foundation::{NSBundle, NSError, NSLocale, NSString};
    use objc2_avf_audio::{
        AVAudioApplication, AVAudioEngine, AVAudioInputNode, AVAudioPCMBuffer, AVAudioTime,
        AVSpeechBoundary, AVSpeechSynthesisVoice, AVSpeechSynthesizer, AVSpeechUtterance,
    };
    use objc2_speech::{
        SFSpeechAudioBufferRecognitionRequest, SFSpeechRecognitionResult, SFSpeechRecognitionTask,
        SFSpeechRecognizer, SFSpeechRecognizerAuthorizationStatus,
    };
    use objc2::{
        AnyThread,
        rc::Retained,
        runtime::{AnyClass, Bool},
    };
    use std::ptr::NonNull;
    type Sender = async_channel::Sender<(u64, Signal)>;

    pub fn voices() -> Vec<Voice> {
        unsafe {
            let mut voices = vec![Voice {
                id: String::new(),
                name: "System voice".into(),
                locale: String::new(),
            }];
            let installed = AVSpeechSynthesisVoice::speechVoices();
            for index in 0..installed.count() {
                let voice = installed.objectAtIndex(index);
                voices.push(Voice {
                    id: voice.identifier().to_string(),
                    name: format!("{} ({})", voice.name(), voice.language()),
                    locale: voice.language().to_string(),
                });
            }
            voices
        }
    }
    pub fn authorize_speech(epoch: u64, sender: Sender) -> Result<(), String> {
        if let Some(reason) = dictation_unavailable() {
            return Err(reason.into());
        }
        let block = RcBlock::new(move |status: SFSpeechRecognizerAuthorizationStatus| {
            let _ = sender.try_send((
                epoch,
                Signal::SpeechPermission(
                    status == SFSpeechRecognizerAuthorizationStatus::Authorized,
                ),
            ));
        });
        unsafe {
            SFSpeechRecognizer::requestAuthorization(&block);
        }
        Ok(())
    }
    pub fn dictation_unavailable() -> Option<&'static str> {
        let bundle = NSBundle::mainBundle();
        for key in [
            "NSMicrophoneUsageDescription",
            "NSSpeechRecognitionUsageDescription",
        ] {
            if bundle
                .objectForInfoDictionaryKey(&NSString::from_str(key))
                .is_none()
            {
                return Some(
                    crate::i18n::tr("Dictation requires the packaged Mercury.app with speech and microphone usage descriptions. Launch Mercury.app to use it."),
                );
            }
        }
        if AnyClass::get(c"AVAudioApplication").is_none() {
            return Some(
                crate::i18n::tr("On-device dictation requires macOS 14 or later. Read aloud remains available."),
            );
        }
        None
    }
    pub fn authorize_microphone(epoch: u64, sender: Sender) -> Result<(), String> {
        if AnyClass::get(c"AVAudioApplication").is_none() {
            return Err(
                crate::i18n::tr("Native microphone authorization is unavailable on this macOS version.").into(),
            );
        }
        let block = RcBlock::new(move |granted: Bool| {
            let _ = sender.try_send((epoch, Signal::MicrophonePermission(granted.as_bool())));
        });
        unsafe {
            AVAudioApplication::requestRecordPermissionWithCompletionHandler(&block);
        }
        Ok(())
    }

    pub struct Recording {
        _recognizer: Retained<SFSpeechRecognizer>,
        engine: Retained<AVAudioEngine>,
        input: Retained<AVAudioInputNode>,
        request: Retained<SFSpeechAudioBufferRecognitionRequest>,
        task: Retained<SFSpeechRecognitionTask>,
        device: Option<u32>,
        tapped: bool,
    }
    impl Recording {
        // AVAudioEngine startup needs a real microphone and OS permission.
        #[cfg_attr(test, mutants::skip)]
        pub fn start(language: &str, device: &Choice, epoch: u64, sender: Sender) -> Result<Self, Signal> {
            unsafe {
                let recognizer = if language.trim().is_empty() {
                    SFSpeechRecognizer::init(SFSpeechRecognizer::alloc())
                } else {
                    let locale = NSLocale::initWithLocaleIdentifier(
                        NSLocale::alloc(),
                        &NSString::from_str(language.trim()),
                    );
                    SFSpeechRecognizer::initWithLocale(SFSpeechRecognizer::alloc(), &locale)
                }
                .ok_or_else(|| Signal::Failure(crate::i18n::tr("Speech recognition is unavailable for that language").into()))?;
                super::wake::check_recognizer(recognizer.supportsOnDeviceRecognition(), recognizer.isAvailable())?;
                let request = SFSpeechAudioBufferRecognitionRequest::new();
                request.setRequiresOnDeviceRecognition(true);
                request.setShouldReportPartialResults(true);
                let engine = AVAudioEngine::new();
                let input = engine.inputNode();
                let (device, name) = apple::route(&input, device).map_err(Signal::InputFailure)?;
                let format = input.outputFormatForBus(0);
                if !super::devices::routing::usable_format(format.channelCount(), format.sampleRate()) {
                    return Err(Signal::InputFailure(crate::i18n::tr("No usable microphone input is available.").into()));
                }
                let opened = sender.clone();
                let results = RcBlock::new(
                    move |result: *mut SFSpeechRecognitionResult, error: *mut NSError| {
                        if let Some(result) = result.as_ref() {
                            let transcript =
                                result.bestTranscription().formattedString().to_string();
                            let _ = sender.try_send((
                                epoch,
                                Signal::Transcript(transcript, result.isFinal()),
                            ));
                        }
                        if let Some(error) = error.as_ref() {
                            let _ = sender.try_send((
                                epoch,
                                Signal::Failure(error.localizedDescription().to_string()),
                            ));
                        }
                    },
                );
                let task = recognizer.recognitionTaskWithRequest_resultHandler(&request, &results);
                let append = request.clone();
                let tap = RcBlock::new(
                    move |buffer: NonNull<AVAudioPCMBuffer>, _: NonNull<AVAudioTime>| {
                        append.appendAudioPCMBuffer(buffer.as_ref())
                    },
                );
                input.installTapOnBus_bufferSize_format_block(
                    0,
                    1024,
                    Some(&format),
                    RcBlock::as_ptr(&tap),
                );
                let mut recording = Self {
                    _recognizer: recognizer,
                    engine,
                    input,
                    request,
                    task,
                    device,
                    tapped: true,
                };
                recording.engine.prepare();
                if let Err(error) = recording.engine.startAndReturnError() {
                    recording.finish();
                    return Err(Signal::InputFailure(error.localizedDescription().to_string()));
                }
                if !recording.active() {
                    return Err(Signal::InputFailure("The selected microphone disconnected.".into()));
                }
                let _ = opened.try_send((epoch, Signal::InputOpened(name, format.sampleRate() as u32)));
                Ok(recording)
            }
        }
        // Querying the native engine requires a running macOS recording.
        #[cfg_attr(test, mutants::skip)]
        pub fn active(&self) -> bool {
            (unsafe { self.engine.isRunning() }) && self.on_selected_device()
        }
        // Read the live input unit only for an explicitly selected microphone.
        #[cfg_attr(test, mutants::skip)]
        pub fn on_selected_device(&self) -> bool {
            super::devices::routing::selected(self.device, || apple::current(&self.input))
        }
        pub fn finish(&mut self) {
            unsafe {
                self.engine.stop();
                if self.tapped {
                    self.input.removeTapOnBus(0);
                    self.tapped = false;
                }
                self.request.endAudio();
                self.task.finish();
            }
        }
    }
    impl Drop for Recording {
        fn drop(&mut self) {
            unsafe {
                self.engine.stop();
                if self.tapped {
                    self.input.removeTapOnBus(0);
                }
                self.request.endAudio();
                self.task.cancel();
            }
        }
    }
    pub struct Output {
        synth: Retained<AVSpeechSynthesizer>,
    }
    impl Output {
        pub fn new() -> Self {
            Self {
                synth: unsafe { AVSpeechSynthesizer::new() },
            }
        }
        fn utterance(text: &str, voice_id: &str, speed: f32) -> Result<Retained<AVSpeechUtterance>, String> {
            unsafe {
                if text.trim().is_empty() {
                    return Err(crate::i18n::tr("This message has no text to read.").into());
                }
                let utterance =
                    AVSpeechUtterance::speechUtteranceWithString(&NSString::from_str(text));
                if !voice_id.is_empty() {
                    // voiceWithIdentifier can return a fallback for a missing voice.
                    let installed = AVSpeechSynthesisVoice::speechVoices();
                    let voice = (0..installed.count())
                        .map(|i| installed.objectAtIndex(i))
                        .find(|v| v.identifier().to_string() == voice_id)
                        .ok_or(crate::i18n::tr("The selected speech voice is no longer installed"))?;
                    utterance.setVoice(Some(&voice));
                }
                utterance.setRate((0.5 * speed).clamp(0.1, 1.0));
                Ok(utterance)
            }
        }
        pub fn speak(&self, text: &str, voice_id: &str, speed: f32) -> Result<(), String> {
            self.stop();
            let utterance = Self::utterance(text, voice_id, speed)?;
            unsafe { self.synth.speakUtterance(&utterance) };
            Ok(())
        }
        pub fn speaking(&self) -> bool {
            unsafe { self.synth.isSpeaking() }
        }
        pub fn stop(&self) {
            unsafe {
                self.synth
                    .stopSpeakingAtBoundary(AVSpeechBoundary::Immediate);
            }
        }
    }
    impl Drop for Output {
        fn drop(&mut self) {
            self.stop();
        }
    }

    #[test]
    fn mac_speech_retains_voice_locale_text_and_rate_without_playback() {
        crate::i18n::activate(Some(crate::i18n::Language::Traditional));
        let installed = voices();
        assert_eq!(installed[0].to_string(), "系統語音");
        assert!(installed[0].id.is_empty() && installed[0].locale.is_empty());
        let message = "早安，水星！";
        let utterance = Output::utterance(message, "", 0.5).unwrap();
        assert_eq!(unsafe { utterance.speechString() }.to_string(), message);
        assert_eq!(unsafe { utterance.rate() }, 0.25);
        assert!(Output::utterance(message, "missing-fixture", 1.0).is_err());
        if let Some(voice) = installed.get(1) {
            let utterance = Output::utterance(message, &voice.id, 1.0).unwrap();
            let selected = unsafe { utterance.voice() }.unwrap();
            assert_eq!(unsafe { selected.identifier() }.to_string(), voice.id);
            assert_eq!(unsafe { selected.language() }.to_string(), voice.locale);
        }
        crate::i18n::activate(None);
    }
}

#[cfg(any(target_os = "macos", test))]
/// Whether a live transcript contains the wake phrase (and its common mis-hearings).
fn wake_phrase(phrase: &str, text: &str) -> bool {
    if phrase == CHINESE_WAKE_PHRASE {
        // macOS streams a cumulative transcript, including speech before the greeting.
        return text.chars().filter(|c| c.is_alphanumeric()).collect::<String>().contains(phrase);
    }
    let mut greeting = false;
    for word in text.split(|ch: char| !ch.is_alphanumeric()).filter(|word| !word.is_empty()) {
        if greeting && word.eq_ignore_ascii_case("mercury") { return true; }
        greeting = ["hey", "hi", "hay"].iter().any(|prefix| word.eq_ignore_ascii_case(prefix));
    }
    false
}

#[cfg(any(target_os = "macos", test))]
fn wake_restart_due(final_result: bool, transcript_bytes: usize) -> bool {
    final_result || transcript_bytes > 400
}

#[cfg(test)]
mod wake_tests {
    #[test]
    fn older_settings_keep_the_wake_preference_and_default_phrase() {
        let prefs: super::Preferences = serde_json::from_str(r#"{"wake_word":true}"#).unwrap();
        assert!(prefs.wake_word);
        assert_eq!(prefs.active_wake_phrase(), "Hey Mercury");
        let saved: super::Preferences = serde_json::from_str(r#"{"wake_phrase":"Hey Hermes"}"#).unwrap();
        assert_eq!(saved.wake_phrase, "Hey Mercury");
        let custom: super::Preferences = serde_json::from_str(r#"{"wake_phrase":"Hey Jerry"}"#).unwrap();
        assert_eq!(custom.wake_phrase, "Hey Jerry");
        assert!(!custom.automatic_wake_phrase());
        let old: super::Preferences = serde_json::from_str(r#"{"locale":"zh-CN","wake_phrase":"Hey Mercury"}"#).unwrap();
        assert_eq!(old.active_wake_phrase(), "你好水星");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_dictation_requires_usage_descriptions_in_the_app_bundle() {
        assert_eq!(super::mac::dictation_unavailable(), Some(
            "Dictation requires the packaged Mercury.app with speech and microphone usage descriptions. Launch Mercury.app to use it.",
        ));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn native_dictation_does_not_require_the_python_host() {
        let mut state = super::State::default();
        state.preferences.wake_phrase = "Hey Jerry".into();
        assert_eq!(state.dictation_unavailable(), None);
        assert_eq!(state.preferences.active_wake_phrase(), "Hey Jerry");
    }

    #[test]
    fn mandarin_uses_regional_voices_and_respects_explicit_overrides() {
        let voices = ["en-US", "cmn", "zh-TW", "zh-CN"].map(|locale| super::Voice {
            id: locale.into(),
            name: String::new(),
            locale: locale.into(),
        });
        let mut prefs = super::Preferences { locale: " zh_Hant ".into(), ..Default::default() };
        assert_eq!(prefs.speech_locale(), "zh-TW");
        assert_eq!(prefs.active_wake_phrase(), "你好水星");
        assert_eq!(prefs.output_voice_id(&voices), "zh-TW");
        assert_eq!(prefs.output_voice_id(&voices[..2]), "cmn");
        assert_eq!(prefs.output_voice_id(&voices[..1]), "");
        prefs.locale = "zh-Hans-CN".into();
        assert_eq!(prefs.speech_locale(), "zh-CN");
        assert_eq!(prefs.output_voice_id(&voices), "zh-CN");
        prefs.voice_id = "en-US".into();
        assert_eq!(prefs.output_voice_id(&voices), "en-US");
        prefs.locale = "fr-CA".into();
        assert_eq!(prefs.speech_locale(), "fr-CA");
        assert_eq!(prefs.active_wake_phrase(), "Hey Mercury");
        for (language, expected) in [(crate::i18n::Language::Simplified, "zh-CN"), (crate::i18n::Language::Traditional, "zh-TW")] {
            crate::i18n::activate(Some(language));
            let automatic = super::Preferences::default();
            assert_eq!(automatic.speech_locale(), expected);
            assert_eq!(automatic.output_voice_id(&voices), expected);
            assert_eq!(automatic.active_wake_phrase(), "你好水星");
            assert_eq!(prefs.speech_locale(), "fr-CA");
            assert_eq!(prefs.output_voice_id(&voices), "en-US");
            assert_eq!(prefs.active_wake_phrase(), "Hey Mercury");
        }
        prefs.voice_id.clear();
        assert_eq!(prefs.output_voice_id(&voices), "");
        prefs.locale = " zh_HANS ".into();
        assert_eq!(prefs.output_voice_id(&voices), "zh-CN");
        assert_eq!(prefs.output_voice_id(&voices[1..3]), "cmn");
        crate::i18n::activate(None);
    }

    #[test]
    fn spots_the_wake_phrase() {
        let matches = |text| super::wake_phrase(super::WAKE_PHRASE, text);
        assert!(matches("Hey, Mercury! What's up"));
        assert!(matches("ok so hey mercury"));
        assert!(matches("HI, MERCURY"));
        assert!(matches("hay Mercury"));
        assert!(!matches("Mercury is a planet"));
        assert!(!matches("Okay, Mercury"));
        assert!(!matches("a mercury thermometer"));
        assert!(!matches("hey mercuryish"));
        assert!(!matches("hey there"));
        assert!(super::wake_phrase("你好水星", "你好，水星！"));
        assert!(super::wake_phrase("你好水星", "嗯，你好 水星，打开笔记"));
        assert!(!super::wake_phrase("你好水星", "嗯，你好小水星"));
        assert!(!super::wake_phrase("你好水星", "Hey Mercury"));
    }

    #[test]
    fn system_wake_restarts_after_a_final_result_or_a_long_transcript() {
        assert!(super::wake_restart_due(true, 0));
        assert!(!super::wake_restart_due(false, 400));
        assert!(super::wake_restart_due(false, 401));
    }
}

#[cfg(test)]
mod conversation_tests {
    use super::*;

    #[test]
    fn system_voice_label_follows_language_without_renaming_installed_voices() {
        let system = Voice { id: String::new(), name: "System voice".into(), locale: String::new() };
        let real = Voice { id: "installed".into(), ..system.clone() };
        assert_eq!(system.to_string(), "System voice");
        crate::i18n::activate(Some(crate::i18n::Language::Traditional));
        assert_eq!(system.to_string(), "系統語音");
        assert_eq!(real.to_string(), "System voice");
    }

    #[test]
    fn speech_availability_follows_the_installed_voice_list() {
        let mut state = State::default();
        let reason = state.speech_unavailable().expect("missing voices need an explanation");
        #[cfg(target_os = "linux")]
        assert!(reason.contains("eSpeak"));
        #[cfg(target_os = "windows")]
        assert!(reason.contains("Windows System.Speech"));
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        assert!(reason.contains("system speech voice"));
        state.voices.push(Voice { id: "fixture".into(), name: "Fixture".into(), locale: String::new() });
        assert_eq!(state.speech_unavailable(), None);
    }

    #[test]
    fn permission_denials_end_only_the_current_authorization() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            for (signal, setting) in [
                (Signal::SpeechPermission(false), "Speech Recognition"),
                (Signal::MicrophonePermission(false), "Microphone"),
            ] {
                app.voice.authorizing = true;
                app.voice.error = None;
                let epoch = app.voice.epoch;
                let _ = app.voice_update(Action::Signal(epoch.wrapping_sub(1), signal.clone()));
                assert!(app.voice.authorizing && app.voice.error.is_none());
                let _ = app.voice_update(Action::Signal(epoch, signal));
                assert!(!app.voice.authorizing && !app.voice.recording);
                let error = app.voice.error.as_deref().expect("explain the denied permission");
                assert!(error.contains("permission was denied") && error.contains(setting), "{error}");
            }
        });
    }

    #[test]
    fn saved_voice_settings_reject_invalid_values_individually() {
        crate::interaction_tests::isolated_ui_test(|| {
            let home = Session::default_dir().unwrap();
            std::fs::create_dir_all(&home).unwrap();
            let file = home.join("voice-settings.json");
            for invalid in [
                Preferences { speed: 2.5, ..Preferences::default() },
                Preferences { locale: "a".repeat(65), ..Preferences::default() },
                Preferences { wake_phrase: "a".repeat(129), ..Preferences::default() },
            ] {
                std::fs::write(&file, serde_json::to_vec(&invalid).unwrap()).unwrap();
                let state = State::open();
                assert_eq!(state.error.as_deref(), Some("Saved voice settings could not be read."));
                assert_eq!(state.preferences.speed, Preferences::default().speed);
                assert_eq!(state.preferences.locale, Preferences::default().locale);
                assert_eq!(state.preferences.wake_phrase, Preferences::default().wake_phrase);
            }
            std::fs::write(home.join("appearance-preferences.json"), r#"{"language":"zh-Hant"}"#).unwrap();
            let (app, _) = Mercury::new();
            assert_eq!(app.voice.error.as_deref(), Some("無法讀取已儲存的語音設定。"));
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn native_wake_and_manual_dictation_start_the_intended_capture() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.voice.microphone = recorder::SILENT_MICROPHONE;
            app.voice.dictation_check = || Some("fixture dictation unavailable");
            let _ = app.voice_update(Action::Record);
            assert_eq!(app.voice.error.as_deref(), Some("fixture dictation unavailable"));
            assert!(app.voice.input.is_none());
            app.voice.dictation_check = || None;
            app.voice.preferences.wake_word = true;
            app.voice.preferences.wake_phrase = "!".into();
            let idle_epoch = app.voice.epoch;
            let _ = app.voice_update(Action::WakeArm);
            assert_eq!(app.voice.epoch, idle_epoch);
            assert!(app.voice.input.is_none());

            app.banner = None;
            let installed = mercury_engine::transcribe::installed(&Session::default_dir().unwrap());
            let _ = app.voice_update(Action::Record);
            assert_eq!(app.voice.epoch, idle_epoch.wrapping_add(1));
            assert!(app.voice.recording && !app.voice.wake_listening);
            assert!(app.voice.input.is_some());
            if installed {
                assert!(app.banner.is_none());
            } else {
                assert!(app.banner.as_ref().unwrap().text.contains("downloads its model"));
            }
            let _ = app.voice_update(Action::CancelRecord);

            app.voice.preferences.wake_phrase = "Hey Jerry".into();
            let _ = app.voice_update(Action::WakeArm);
            assert!(!app.voice.recording && app.voice.wake_listening);
            assert!(app.voice.input.is_some());
            let wake_epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Record);
            assert_eq!(app.voice.epoch, wake_epoch.wrapping_add(2));
            assert!(app.voice.recording && !app.voice.wake_listening);
            let _ = app.voice_update(Action::CancelRecord);
        });
    }

    #[test]
    fn speaking_yields_the_wake_listener_and_keeps_finished_dictation() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.voice.voices = vec![Voice { id: "v".into(), name: "Fixture".into(), locale: String::new() }];
            (app.voice.recording, app.voice.wake_listening, app.voice.transcript) = (true, true, "hey her".into());
            let _ = app.voice_update(Action::Speak("0:0".into(), String::new()));
            assert!(!app.voice.wake_listening && !app.voice.recording);
            assert!(!app.composer.text().contains("hey her"), "the wake listener's words are not a draft");
            (app.voice.recording, app.voice.transcript) = (true, "dictated words".into());
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Speak("0:0".into(), String::new()));
            assert!(app.voice.finishing, "read-aloud waits for the recognizer to finish");
            let _ = app.voice_update(Action::Signal(epoch, Signal::Transcript("dictated words".into(), true)));
            assert!(app.composer.text().contains("dictated words"), "dictation is finished into the draft");
        });
    }
    #[test]
    fn stopping_voice_for_a_chat_switch_lets_the_fallback_wake_listener_rearm() {
        let mut voice = State { wake_listening: true, recording: true, ..State::default() };
        voice.stop_all();
        assert!(!voice.wake_listening && !voice.recording, "WakeArm skips the microphone while the flag stays set");
    }
    #[test]
    fn wake_is_armed_only_when_enabled_idle_and_outside_cooldown() {
        let mut voice = State::default();
        let now = std::time::Instant::now();
        assert!(voice.wake_is_blocked(false, now));
        voice.preferences.wake_word = true;
        assert!(!voice.wake_is_blocked(false, now));
        assert!(voice.wake_is_blocked(true, now));

        let busy_flags: [fn(&mut State) -> &mut bool; 5] = [
            |voice| &mut voice.recording,
            |voice| &mut voice.authorizing,
            |voice| &mut voice.finishing,
            |voice| &mut voice.conversation,
            |voice| &mut voice.wake_listening,
        ];
        for flag in busy_flags {
            *flag(&mut voice) = true;
            assert!(voice.wake_is_blocked(false, now));
            *flag(&mut voice) = false;
            assert!(!voice.wake_is_blocked(false, now));
        }

        voice.speaking = Some("reply".into());
        assert!(voice.wake_is_blocked(false, now));
        voice.speaking = None;
        let retry = now + Duration::from_secs(30);
        voice.wake_retry_after = Some(retry);
        assert!(voice.wake_is_blocked(false, now));
        assert!(!voice.wake_is_blocked(false, retry));
        assert!(!voice.wake_is_blocked(false, retry + Duration::from_secs(1)));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn wake_settings_and_slash_command_work_without_opening_a_microphone() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.running = true;
            app.voice.preferences.wake_phrase = "!".into(); // Two independent gates prevent opening a microphone.
            assert!(crate::slash::run(&mut app, "/wake on").is_some());
            assert!(app.voice.preferences.wake_word);
            assert!(!app.voice.wake_listening);
            assert!(crate::slash::run(&mut app, "/wake off").is_some());
            assert!(!app.voice.preferences.wake_word);

            let phrase = "Jerry ".repeat(21) + "go";
            assert_eq!(phrase.len(), 128);
            let _ = app.voice_update(Action::WakePhrase(phrase.clone()));
            let _ = app.voice_update(Action::WakePhrase("a".repeat(129)));
            assert_eq!(app.voice.wake_phrase_draft, phrase);
            let locale = "en-x".to_owned() + &"a".repeat(60);
            let _ = app.voice_update(Action::Language(locale.clone()));
            let _ = app.voice_update(Action::Language("a".repeat(65)));
            let _ = app.voice_update(Action::Save);
            assert!(app.voice.error.is_none());
            let stored = State::open();
            assert_eq!(stored.preferences.locale, locale);
            assert_eq!(stored.wake_phrase_draft, phrase);
            assert_eq!(stored.preferences.active_wake_phrase(), phrase);
            assert!(!stored.preferences.wake_word);

            let _ = app.voice_update(Action::WakePhrase(" ! ".into()));
            let _ = app.voice_update(Action::Save);
            assert!(app.voice.error.as_deref().unwrap().contains("at least one word"));
            assert_eq!(State::open().preferences.active_wake_phrase(), phrase);
        });
    }

    #[test]
    fn transient_recognition_failure_for_the_current_wake_session_starts_a_retry_delay() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.voice.wake_listening = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(epoch.wrapping_sub(1), Signal::Failure("old".into())));
            assert!(app.voice.wake_listening);
            assert!(app.voice.wake_retry_after.is_none());
            let now = std::time::Instant::now();
            let _ = app.voice_update(Action::Signal(epoch, Signal::Failure("recognizer busy".into())));
            assert!(!app.voice.wake_listening);
            assert_eq!(app.voice.error.as_deref(), Some("recognizer busy"));
            assert!(app.voice.wake_retry_after.unwrap() >= now + Duration::from_secs(30));
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn custom_wake_and_voice_survive_language_changes_until_cleared() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _ = app.voice_update(Action::WakePhrase(" 早安水星 ".into()));
            let _ = app.voice_update(Action::SelectVoice(Voice {
                id: "missing-fixture".into(), name: "Fixture".into(), locale: "en-US".into(),
            }));
            let _ = app.voice_update(Action::Save);
            crate::i18n::activate(Some(crate::i18n::Language::Traditional));
            app.voice = State::open();
            assert_eq!(app.voice.preferences.speech_locale(), "zh-TW");
            assert_eq!(app.voice.wake_phrase_draft, "早安水星");
            assert_eq!(app.voice.preferences.active_wake_phrase(), "早安水星");
            assert_eq!(app.voice.preferences.output_voice_id(&[]), "missing-fixture");
            assert!(app.voice.selected_voice.is_none());
            assert_eq!(app.voice.error.as_deref(), Some(tr("Your saved speech voice is not installed. Choose an installed voice to use speech output.")));

            let _ = app.voice_update(Action::SelectVoice(Voice {
                id: String::new(), name: "System voice".into(), locale: String::new(),
            }));
            let _ = app.voice_update(Action::WakePhrase(" Hey Mercury ".into()));
            let _ = app.voice_update(Action::Save);
            assert_eq!(app.voice.preferences.active_wake_phrase(), "Hey Mercury");
            app.voice = State::open();
            assert_eq!(app.voice.wake_phrase_draft, "Hey Mercury");
            assert_eq!(app.voice.preferences.active_wake_phrase(), "Hey Mercury");
            let _ = app.voice_update(Action::WakePhrase(" ".into()));
            let _ = app.voice_update(Action::Save);
            let saved = State::open();
            assert!(saved.error.is_none());
            assert!(saved.wake_phrase_draft.is_empty());
            assert_eq!(saved.preferences.active_wake_phrase(), "你好水星");
            assert!(saved.preferences.voice_id.is_empty());
            crate::i18n::activate(None);
            assert_eq!(saved.preferences.active_wake_phrase(), "Hey Mercury");
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn chinese_wake_appends_a_contiguous_command_to_an_existing_draft() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.voice.preferences.locale = "zh-CN".into();
            app.voice.wake_listening = true;
            app.composer = iced::widget::text_editor::Content::with_text("请帮我");
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(
                epoch, Signal::Transcript("你好水星打开笔记。".into(), true),
            ));
            assert_eq!(app.composer.text(), "请帮我打开笔记。");
            assert!(!app.voice.conversation && !app.running);
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn native_wake_command_does_not_send_or_replace_an_existing_draft() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.voice.voices = vec![Voice { id: "v".into(), name: "Fixture".into(), locale: String::new() }];
            app.voice.preferences.wake_phrase = "Hey Jerry".into();
            app.voice.wake_listening = true;
            app.composer = iced::widget::text_editor::Content::with_text("Keep my draft.");
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(
                epoch.wrapping_sub(1), Signal::Transcript("Hey Jerry, stale".into(), true),
            ));
            assert_eq!(app.composer.text(), "Keep my draft.");
            assert!(app.voice.wake_listening);
            let _ = app.voice_update(Action::Signal(
                epoch, Signal::Transcript("Hey Jerry, open my notes.".into(), true),
            ));
            assert_eq!(app.composer.text(), "Keep my draft. open my notes.");
            assert!(!app.voice.wake_listening && !app.voice.conversation && !app.running);

            let directory = tempfile::tempdir().unwrap();
            let file = mercury_engine::Attachment::capture_bytes(
                directory.path(), "notes.txt".into(), b"draft fixture",
            ).unwrap();
            for pending in [false, true] {
                app.composer = iced::widget::text_editor::Content::new();
                app.draft_files.files = if pending { vec![] } else { vec![file.clone()] };
                app.draft_files.pending = usize::from(pending);
                app.voice.wake_listening = true;
                let epoch = app.voice.epoch;
                let _ = app.voice_update(Action::Signal(
                    epoch, Signal::Transcript("Hey Jerry, open my notes.".into(), true),
                ));
                assert_eq!(app.composer.text(), "open my notes.");
                assert_eq!(app.draft_files.files.len(), usize::from(!pending));
                assert!(!app.voice.conversation && !app.running);
            }

            app.composer = iced::widget::text_editor::Content::new();
            app.draft_files.pending = 0;
            app.draft_files.files = vec![file];
            app.voice.microphone = recorder::SILENT_MICROPHONE;
            app.voice.dictation_check = || None;
            app.voice.wake_listening = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(
                epoch, Signal::Transcript("Hey Jerry".into(), true),
            ));
            assert!(app.voice.recording && !app.voice.conversation);
            let _ = app.voice_update(Action::CancelRecord);

            app.draft_files.files.clear();
            app.voice.wake_listening = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(
                epoch, Signal::Transcript("Hey Jerry, open my notes.".into(), true),
            ));
            assert!(app.voice.conversation);
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn wake_without_a_speech_output_explains_and_keeps_dictation() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.voice.voices.clear();
            app.voice.dictation_check = || None;
            app.voice.preferences.wake_phrase = "Hey Jerry".into();
            let reason = app.voice.speech_unavailable().expect("no installed voice is a reason");
            app.composer = iced::widget::text_editor::Content::with_text("Keep my draft.");
            app.composer.perform(iced::widget::text_editor::Action::SelectAll);

            app.voice.wake_listening = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(
                epoch, Signal::Transcript("Hey Jerry, open my notes.".into(), true),
            ));
            assert!(!app.voice.conversation, "a wake request cannot start a conversation that cannot speak");
            assert_eq!(app.composer.text(), "Keep my draft. open my notes.");
            assert!(!app.running);
            assert_eq!(app.voice.error.as_deref(), Some(reason));

            app.composer = iced::widget::text_editor::Content::new();
            app.voice.wake_listening = true;
            let epoch = app.voice.epoch;
            let _ = app.voice_update(Action::Signal(epoch, Signal::Transcript("Hey Jerry".into(), true)));
            assert!(!app.voice.conversation && !app.voice.recording);
            assert_eq!(app.voice.error.as_deref(), Some(reason));
        });
    }

    #[test]
    fn empty_speech_preserves_a_typed_draft_and_revised_speech_resets_the_timer() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            app.composer = iced::widget::text_editor::Content::with_text("keep my draft");
            app.voice.conversation = true;
            app.voice.recording = true;
            app.banner = None;
            let epoch = app.voice.epoch;
            let _task = app.voice_update(Action::Signal(epoch, Signal::Transcript(String::new(), true)));
            assert!(app.banner.is_none(), "an empty utterance attempted to submit the existing draft");
            assert_eq!(app.composer.text(), "keep my draft");
            let epoch = app.voice.epoch;
            app.voice.recording = true;
            let timer = app.voice_update(Action::Signal(epoch, Signal::Transcript("hello".into(), false)));
            let _latest = app.voice_update(Action::Signal(epoch, Signal::Transcript("world".into(), false)));
            let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            runtime.block_on(async {
                use iced::futures::StreamExt;
                let mut stream = iced_runtime::task::into_stream(timer).unwrap();
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action { let _task = app.update(message); }
                }
            });
            assert!(app.voice.recording, "the older partial transcript stopped recording");
        });
    }
}
