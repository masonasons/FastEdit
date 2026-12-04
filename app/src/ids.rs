//! Menu command identifiers.

use wxdragon::prelude::Id;

pub const NEW: Id = 1001;
pub const OPEN: Id = 1002;
pub const SAVE: Id = 1003;
pub const SAVE_AS: Id = 1004;
pub const SAVE_SELECTION_AS: Id = 1005;
pub const CLOSE: Id = 1006;
pub const CLOSE_ALL: Id = 1007;
pub const EXIT: Id = 1009;

pub const UNDO: Id = 1101;
pub const REDO: Id = 1102;
pub const CUT: Id = 1103;
pub const COPY: Id = 1104;
pub const PASTE: Id = 1105;
pub const MIX_PASTE: Id = 1106;
pub const DELETE: Id = 1107;
pub const TRIM: Id = 1108;
pub const SELECT_ALL: Id = 1109;
pub const SELECT_NONE: Id = 1110;
pub const SET_MARKERS: Id = 1111;
pub const INSERT_SILENCE: Id = 1112;
pub const MARK_START: Id = 1113;
pub const MARK_END: Id = 1114;
pub const PASTE_NEW: Id = 1115;
/// Edit > Channels.
pub const NEXT_CHANNEL: Id = 1120;
pub const PREV_CHANNEL: Id = 1121;
pub const ALL_CHANNELS: Id = 1122;
pub const SELECT_CHANNELS: Id = 1123;
/// Edit > Crossfade; Effects > Time and Pitch > Playback Rate, Resample.
pub const CROSSFADE: Id = 1140;
pub const PLAYBACK_RATE: Id = 1141;
pub const RESAMPLE: Id = 1142;
/// Edit > Loop Points.
pub const LOOP_SET: Id = 1130;
pub const LOOP_SELECT: Id = 1131;
pub const LOOP_REMOVE: Id = 1132;

pub const PLAY1: Id = 1201;
pub const PLAY2: Id = 1202;
pub const PLAY3: Id = 1203;
pub const PAUSE: Id = 1207;
pub const STOP: Id = 1208;
pub const GOTO: Id = 1209;
/// Hear the audio when moving while stopped (on/off).
pub const SEEK_AUDIO: Id = 1210;

pub const SPEAK_POSITION: Id = 1301;
pub const SPEAK_START: Id = 1302;
pub const SPEAK_END: Id = 1303;
pub const SPEAK_LENGTH: Id = 1304;
pub const SPEAK_INFO: Id = 1305;
pub const SPEAK_PEAK: Id = 1306;
pub const ZOOM_IN: Id = 1310;
pub const ZOOM_OUT: Id = 1311;
/// View > Zoom Step: ZOOM_SET_BASE + index into `ZOOM_LEVELS`, then Custom.
pub const ZOOM_SET_BASE: Id = 1320;
pub const ZOOM_SET_LAST: Id = 1339;
pub const ZOOM_CUSTOM: Id = 1340;

/// Menu items for commands that otherwise only have keys (`keymap`'s
/// `Action::Key`): KEY_CMD_BASE + index into `keymap::key_commands()`.
pub const KEY_CMD_BASE: Id = 2000;
pub const KEY_CMD_LAST: Id = 2299;

pub const SETTINGS: Id = 1350;
pub const KEYMAP: Id = 1351;
pub const RECORD_SETUP: Id = 1352;

/// Control menu: recording.
pub const RECORD: Id = 1360;
pub const RECORD_PAUSE: Id = 1361;
pub const RECORD_TIME: Id = 1362;
pub const RECORD_NEW: Id = 1363;
pub const RECORD_STOP: Id = 1364;

pub const KEYS_HELP: Id = 1401;
pub const ABOUT: Id = 1402;
pub const CHECK_UPDATES: Id = 1403;

/// Tools menu: text to speech; generators occupy GENERATOR_BASE + index
/// into `fastedit_dsp::generators()`.
pub const TEXT_TO_SPEECH: Id = 1500;
pub const DTMF: Id = 1501;
pub const GENERATOR_BASE: Id = 1510;
pub const GENERATOR_LAST: Id = 1599;

pub const REPEAT_EFFECT: Id = 1600;
pub const REOPEN_EFFECT: Id = 1601;
/// Effects > Plugins: scan for plugins; the plugins themselves are at
/// PLUGIN_BASE + index into `plugins::list()`.
pub const PLUGIN_SCAN: Id = 1602;
pub const NO_PLUGINS: Id = 1603;
pub const PLUGIN_RESCAN: Id = 1604;
pub const PLUGIN_BASE: Id = 20000;
pub const PLUGIN_LAST: Id = 29999;

/// Window menu: next / previous sound, the disabled placeholder shown when
/// nothing is open, and "switch to sound N" at SOUND_BASE + N - 1.
pub const NEXT_SOUND: Id = 1650;
pub const PREV_SOUND: Id = 1651;
pub const NO_SOUNDS: Id = 1652;
pub const SOUND_BASE: Id = 1700;
pub const SOUND_LAST: Id = 1799;

/// Effects occupy EFFECT_BASE + index into the registry.
///
/// Keep every id here out of 4999..=5999: wxWidgets reserves that range
/// for its stock items (wxID_OPEN = 5000, wxID_NEW = 5002, wxID_SAVE =
/// 5003...) and gives menu items with those ids the stock shortcuts, so
/// effects there showed "Ctrl+O", "Ctrl+N", "Ctrl+S" in their labels.
pub const EFFECT_BASE: Id = 10000;

/// wxWidgets' reserved stock ids (`wxID_LOWEST..=wxID_HIGHEST`).
#[cfg(test)]
pub const WX_RESERVED: std::ops::RangeInclusive<Id> = 4999..=5999;
