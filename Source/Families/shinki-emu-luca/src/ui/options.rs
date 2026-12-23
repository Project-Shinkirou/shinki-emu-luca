//! Settings/options screen presentation and interaction state.
//!
//! Tabs, background, control sheet, preview and check marker are discovered
//! from the configured UI entry names (the engine's `OPTIONS_*` / `CONFIG_*`
//! conventions). Geometry derives from the configured base resolution and the
//! discovered image aspect ratios; no work-specific coordinates are embedded.
//! The state machine edits a [`GlobalConfig`] copy; the session applies each
//! change immediately and keeps the original values for cancel.

use std::sync::Arc;

use crate::config::{GlobalConfig, MAX_SCALE, MIN_SCALE};
use crate::cz::Image;
use crate::exe::EngineProfile;
use crate::profile::ResourceIndex;
use crate::scene::canvas::Canvas;
use crate::text::render::FontFace;
use crate::ui::draw_image;

/// Alpha threshold used when classifying discovered option chrome.
const ALPHA_THRESHOLD: u8 = 16;

/// One settings page (tab) of the options screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsPageKind {
    Display,
    Text,
    Audio,
    Window,
    Page5,
    Page6,
    Page7,
    Page8,
    Page9,
    Page10,
    Page11,
}

impl OptionsPageKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Display => "Display",
            Self::Text => "Text",
            Self::Audio => "Audio",
            Self::Window => "Window",
            Self::Page5 => "Page 5",
            Self::Page6 => "Page 6",
            Self::Page7 => "Page 7",
            Self::Page8 => "Page 8",
            Self::Page9 => "Page 9",
            Self::Page10 => "Page 10",
            Self::Page11 => "Page 11",
        }
    }

    pub fn item_count(self) -> usize {
        OPTIONS_PAGE_ITEM_COUNTS[self.index()]
    }

    fn index(self) -> usize {
        match self {
            Self::Display => 0,
            Self::Text => 1,
            Self::Audio => 2,
            Self::Window => 3,
            Self::Page5 => 4,
            Self::Page6 => 5,
            Self::Page7 => 6,
            Self::Page8 => 7,
            Self::Page9 => 8,
            Self::Page10 => 9,
            Self::Page11 => 10,
        }
    }
}

/// Recorded item counts of the 11 A/B options pages
/// (`cOptions` constructor `0x1403AA7A0`: 2/5/5/3/6/3/3/8/3/3/3).
pub const OPTIONS_PAGE_ITEM_COUNTS: [usize; 11] = [2, 5, 5, 3, 6, 3, 3, 8, 3, 3, 3];

/// Fixed engine settings pages.
pub const OPTIONS_PAGES: [OptionsPageKind; 11] = [
    OptionsPageKind::Display,
    OptionsPageKind::Text,
    OptionsPageKind::Audio,
    OptionsPageKind::Window,
    OptionsPageKind::Page5,
    OptionsPageKind::Page6,
    OptionsPageKind::Page7,
    OptionsPageKind::Page8,
    OptionsPageKind::Page9,
    OptionsPageKind::Page10,
    OptionsPageKind::Page11,
];

/// One configurable setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsSetting {
    Language,
    ScreenScale,
    FontFamily,
    FontSize,
    RevealMicros,
    AutoWaitMicros,
    SkipIntervalMicros,
    SkipUnread,
    MasterVolume,
    BgmVolume,
    SeVolume,
    VoiceVolume,
    VoicePolicy,
    WindowAlpha,
    CursorAlpha,
    FadeMicros,
    /// A recorded page row whose control semantics are not mapped yet.
    Unmapped,
    ScreenMode,
    WindowSize,
    FontStyle,
    WindowColor,
    WindowTransparency,
    PreviouslyReadText,
    ReadTextColor,
    TextSpeed,
    WaitTimePerCharacter,
    BaseWaitTime,
    ShortcutMenu,
    SkipMode,
    FastForwardSpeed,
    ChoicesPosition,
    VoicePlayback,
    InitialCursorPosition,
    ControllerRumble,
    SystemVolume,
    TouchSkip,
    TouchRewind,
    JumpForward,
    JumpBackward,
    TouchText,
    KeyboardSkip,
    KeyboardRewind,
    QuickSave,
    QuickLoad,
    KeyboardLog,
    KeyboardText,
    MouseHideWindow,
    MouseSystemMenu,
    MouseWheelButton,
    MouseWheelUp,
    MouseWheelDown,
    MouseReturnButton,
    MouseGestures,
    MouseSnapPointer,
    MouseText,
}

/// Control rendering/interaction kind for a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsControlKind {
    Slider,
    Cycle,
    /// A recorded multi-option choice row.
    Choice,
    Toggle,
    /// A recorded label/action text row (`sub_140098A30`).
    Text,
}

impl OptionsSetting {
    pub fn page(self) -> OptionsPageKind {
        match self {
            Self::Language | Self::ScreenScale => OptionsPageKind::Display,
            Self::FontFamily
            | Self::FontSize
            | Self::RevealMicros
            | Self::AutoWaitMicros
            | Self::SkipIntervalMicros => OptionsPageKind::Text,
            Self::SkipUnread
            | Self::MasterVolume
            | Self::BgmVolume
            | Self::SeVolume
            | Self::VoiceVolume => OptionsPageKind::Audio,
            Self::VoicePolicy | Self::WindowAlpha | Self::CursorAlpha => OptionsPageKind::Window,
            Self::FadeMicros | Self::Unmapped => OptionsPageKind::Page5,
            Self::ScreenMode | Self::WindowSize => OptionsPageKind::Display,
            Self::FontStyle
            | Self::WindowColor
            | Self::WindowTransparency => OptionsPageKind::Text,
            Self::SystemVolume => OptionsPageKind::Audio,
            Self::PreviouslyReadText | Self::ReadTextColor | Self::TextSpeed => {
                OptionsPageKind::Window
            }
            Self::WaitTimePerCharacter
            | Self::BaseWaitTime
            | Self::ShortcutMenu
            | Self::SkipMode
            | Self::FastForwardSpeed
            | Self::ChoicesPosition => OptionsPageKind::Page5,
            Self::VoicePlayback | Self::InitialCursorPosition | Self::ControllerRumble => {
                OptionsPageKind::Page6
            }
            Self::TouchSkip | Self::TouchRewind | Self::JumpForward => OptionsPageKind::Page7,
            Self::JumpBackward
            | Self::TouchText
            | Self::KeyboardSkip
            | Self::KeyboardRewind
            | Self::QuickSave
            | Self::QuickLoad
            | Self::KeyboardLog
            | Self::MouseHideWindow => OptionsPageKind::Page8,
            Self::KeyboardText | Self::MouseSystemMenu | Self::MouseWheelButton => {
                OptionsPageKind::Page9
            }
            Self::MouseWheelUp | Self::MouseWheelDown | Self::MouseReturnButton => {
                OptionsPageKind::Page10
            }
            Self::MouseGestures | Self::MouseSnapPointer | Self::MouseText => {
                OptionsPageKind::Page11
            }
        }
    }

    pub fn kind(self) -> OptionsControlKind {
        match self {
            Self::ScreenScale
            | Self::FastForwardSpeed
            | Self::SystemVolume
            | Self::WindowSize
            | Self::WindowTransparency
            | Self::ReadTextColor
            | Self::TextSpeed
            | Self::WaitTimePerCharacter
            | Self::BaseWaitTime
            | Self::MasterVolume
            | Self::BgmVolume
            | Self::SeVolume
            | Self::VoiceVolume => OptionsControlKind::Slider,
            Self::ChoicesPosition
            | Self::TouchRewind
            | Self::JumpBackward
            | Self::MouseHideWindow
            | Self::KeyboardLog
            | Self::SkipUnread
            | Self::Unmapped => OptionsControlKind::Toggle,
            Self::TouchText | Self::KeyboardText | Self::MouseText => OptionsControlKind::Text,
            Self::Language | Self::FontFamily | Self::VoicePolicy => OptionsControlKind::Cycle,
            Self::FontSize
            | Self::RevealMicros
            | Self::AutoWaitMicros
            | Self::SkipIntervalMicros
            | Self::WindowAlpha
            | Self::CursorAlpha
            | Self::FadeMicros
            | Self::ScreenMode
            | Self::FontStyle
            | Self::WindowColor
            | Self::PreviouslyReadText
            | Self::ShortcutMenu
            | Self::SkipMode
            | Self::VoicePlayback
            | Self::InitialCursorPosition
            | Self::ControllerRumble
            | Self::TouchSkip
            | Self::JumpForward
            | Self::KeyboardSkip
            | Self::KeyboardRewind
            | Self::QuickSave
            | Self::QuickLoad
            | Self::MouseSystemMenu
            | Self::MouseWheelButton
            | Self::MouseWheelUp
            | Self::MouseWheelDown
            | Self::MouseReturnButton
            | Self::MouseGestures
            | Self::MouseSnapPointer => OptionsControlKind::Choice,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Language => "language",
            Self::ScreenScale => "screen.scale",
            Self::FontFamily => "font_family",
            Self::FontSize => "text.font_size",
            Self::RevealMicros => "text.reveal_micros",
            Self::AutoWaitMicros => "reading.auto_wait_micros",
            Self::SkipIntervalMicros => "reading.skip_interval_micros",
            Self::SkipUnread => "reading.skip_unread",
            Self::MasterVolume => "audio.master",
            Self::BgmVolume => "audio.bgm",
            Self::SeVolume => "audio.se",
            Self::VoiceVolume => "audio.voice",
            Self::VoicePolicy => "audio.voice_policy",
            Self::WindowAlpha => "message.window_alpha",
            Self::CursorAlpha => "message.cursor_alpha",
            Self::FadeMicros => "message.fade_micros",
            Self::Unmapped => "",
            Self::ScreenMode => "window.screen_mode",
            Self::WindowSize => "window.window_size",
            Self::FontStyle => "text.font_style",
            Self::WindowColor => "window.color",
            Self::WindowTransparency => "window.transparency",
            Self::PreviouslyReadText => "text.previously_read_mode",
            Self::ReadTextColor => "text.previously_read_color",
            Self::TextSpeed => "text.speed",
            Self::WaitTimePerCharacter => "text.wait_time_per_character",
            Self::BaseWaitTime => "text.base_wait_time",
            Self::ShortcutMenu => "input.shortcut_menu",
            Self::SkipMode => "reading.skip_mode",
            Self::FastForwardSpeed => "reading.fast_forward_speed",
            Self::ChoicesPosition => "ui.choices_position",
            Self::VoicePlayback => "audio.voice_playback",
            Self::InitialCursorPosition => "ui.initial_cursor_position",
            Self::ControllerRumble => "input.controller_rumble",
            Self::SystemVolume => "audio.system",
            Self::TouchSkip => "touch.skip",
            Self::TouchRewind => "touch.rewind",
            Self::JumpForward => "touch.jump_forward",
            Self::JumpBackward => "touch.jump_backward",
            Self::TouchText => "touch.reset",
            Self::KeyboardSkip => "keyboard.skip",
            Self::KeyboardRewind => "keyboard.rewind",
            Self::QuickSave => "keyboard.quick_save",
            Self::QuickLoad => "keyboard.quick_load",
            Self::KeyboardLog => "keyboard.message_log",
            Self::KeyboardText => "keyboard.reset",
            Self::MouseHideWindow => "mouse.hide_window",
            Self::MouseSystemMenu => "mouse.system_menu",
            Self::MouseWheelButton => "mouse.wheel_button",
            Self::MouseWheelUp => "mouse.wheel_up",
            Self::MouseWheelDown => "mouse.wheel_down",
            Self::MouseReturnButton => "mouse.return_proceed",
            Self::MouseGestures => "mouse.gestures",
            Self::MouseSnapPointer => "mouse.snap_pointer",
            Self::MouseText => "mouse.reset",
        }
    }

    pub fn page_settings(page: OptionsPageKind) -> &'static [OptionsSetting] {
        match page {
            OptionsPageKind::Display => &[Self::ScreenMode, Self::WindowSize],
            OptionsPageKind::Text => &[
                Self::Language,
                Self::FontFamily,
                Self::FontStyle,
                Self::WindowColor,
                Self::WindowTransparency,
            ],
            OptionsPageKind::Audio => &[
                Self::MasterVolume,
                Self::BgmVolume,
                Self::SeVolume,
                Self::VoiceVolume,
                Self::SystemVolume,
            ],
            OptionsPageKind::Window => {
                &[Self::PreviouslyReadText, Self::ReadTextColor, Self::TextSpeed]
            }
            OptionsPageKind::Page5 => &[
                Self::WaitTimePerCharacter,
                Self::BaseWaitTime,
                Self::ShortcutMenu,
                Self::SkipMode,
                Self::FastForwardSpeed,
                Self::ChoicesPosition,
            ],
            OptionsPageKind::Page6 => &[
                Self::VoicePlayback,
                Self::InitialCursorPosition,
                Self::ControllerRumble,
            ],
            OptionsPageKind::Page7 => &[Self::TouchSkip, Self::TouchRewind, Self::JumpForward],
            OptionsPageKind::Page8 => &[
                Self::JumpBackward,
                Self::TouchText,
                Self::KeyboardSkip,
                Self::KeyboardRewind,
                Self::QuickSave,
                Self::QuickLoad,
                Self::KeyboardLog,
                Self::MouseHideWindow,
            ],
            OptionsPageKind::Page9 => &[
                Self::KeyboardText,
                Self::MouseSystemMenu,
                Self::MouseWheelButton,
            ],
            OptionsPageKind::Page10 => &[
                Self::MouseWheelUp,
                Self::MouseWheelDown,
                Self::MouseReturnButton,
            ],
            OptionsPageKind::Page11 => &[
                Self::MouseGestures,
                Self::MouseSnapPointer,
                Self::MouseText,
            ],
        }
    }

    pub fn value_text(self, config: &GlobalConfig) -> String {
        match self {
            Self::Language => config.language.clone(),
            Self::ScreenScale => format!("{:.2}", config.screen.scale),
            Self::FontFamily => config
                .font_family
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            Self::FontSize => config
                .text
                .font_size
                .map(|size| size.to_string())
                .unwrap_or_else(|| "auto".to_string()),
            Self::RevealMicros => config.text.reveal_micros.to_string(),
            Self::AutoWaitMicros => config.reading.auto_wait_micros.to_string(),
            Self::SkipIntervalMicros => config.reading.skip_interval_micros.to_string(),
            Self::SkipUnread => config.reading.skip_unread.to_string(),
            Self::MasterVolume => config.audio.master.to_string(),
            Self::BgmVolume => config.audio.bgm.to_string(),
            Self::SeVolume => config.audio.se.to_string(),
            Self::VoiceVolume => config.audio.voice.to_string(),
            Self::VoicePolicy => match config.audio.voice_policy {
                crate::audio::mixer::VoiceInterrupt::Interrupt => "interrupt".to_string(),
                crate::audio::mixer::VoiceInterrupt::Ignore => "ignore".to_string(),
                crate::audio::mixer::VoiceInterrupt::Mix => "mix".to_string(),
            },
            Self::WindowAlpha => format!("{:.2}", config.message.window_alpha),
            Self::CursorAlpha => format!("{:.2}", config.message.cursor_alpha),
            Self::FadeMicros => config.message.fade_micros.to_string(),
            Self::Unmapped => String::new(),
            Self::ScreenMode => config.options.window_mode.clone(),
            Self::WindowSize => format!(
                "{}x{}",
                config.screen.base_width, config.screen.base_height
            ),
            Self::FontStyle => config.options.font_style.clone(),
            Self::WindowColor => config.options.window_color.clone(),
            Self::WindowTransparency => format!("{:.2}", config.message.window_alpha),
            Self::PreviouslyReadText => config.options.previously_read_mode.clone(),
            Self::ReadTextColor => config.options.read_text_color.clone(),
            Self::TextSpeed => format!("{} sec/char", config.options.text_speed),
            Self::WaitTimePerCharacter => config.reading.auto_wait_micros.to_string(),
            Self::BaseWaitTime => config.reading.skip_interval_micros.to_string(),
            Self::ShortcutMenu => config.options.shortcut_menu.clone(),
            Self::SkipMode => config.options.skip_mode.clone(),
            Self::FastForwardSpeed => config.options.fast_forward_speed.to_string(),
            Self::ChoicesPosition => config.options.choices_position.clone(),
            Self::VoicePlayback => match config.audio.voice_policy {
                crate::audio::mixer::VoiceInterrupt::Interrupt => "stop".to_string(),
                crate::audio::mixer::VoiceInterrupt::Ignore => "no_stop".to_string(),
                crate::audio::mixer::VoiceInterrupt::Mix => "mix".to_string(),
            },
            Self::InitialCursorPosition => config.options.initial_cursor_position.clone(),
            Self::ControllerRumble => config.options.controller_rumble.clone(),
            Self::SystemVolume => config.audio.system.to_string(),
            Self::TouchSkip => config.options.touch_skip.clone(),
            Self::TouchRewind => config.options.touch_rewind.clone(),
            Self::JumpForward => config.options.jump_forward.clone(),
            Self::JumpBackward => config.options.jump_backward.clone(),
            Self::TouchText => "reset".to_string(),
            Self::KeyboardSkip => config.options.keyboard_skip.clone(),
            Self::KeyboardRewind => config.options.keyboard_rewind.clone(),
            Self::QuickSave => config.options.quick_save.clone(),
            Self::QuickLoad => config.options.quick_load.clone(),
            Self::KeyboardLog => config.options.keyboard_log.clone(),
            Self::KeyboardText => "reset".to_string(),
            Self::MouseHideWindow => config.options.mouse_hide_window.clone(),
            Self::MouseSystemMenu => config.options.mouse_system_menu.clone(),
            Self::MouseWheelButton => config.options.mouse_wheel_button.clone(),
            Self::MouseWheelUp => config.options.mouse_wheel_up.clone(),
            Self::MouseWheelDown => config.options.mouse_wheel_down.clone(),
            Self::MouseReturnButton => config.options.mouse_return_button.clone(),
            Self::MouseGestures => config.options.mouse_gestures.clone(),
            Self::MouseSnapPointer => config.options.mouse_snap_pointer.clone(),
            Self::MouseText => "reset".to_string(),
        }
    }

    pub fn adjust(self, config: &mut GlobalConfig, direction: i8) -> bool {
        let up = direction >= 0;
        match self {
            Self::Language => {
                let options = ["default", "en", "ja", "zh"];
                let current = config.language.clone();
                let mut index = options
                    .iter()
                    .position(|value| *value == current.as_str())
                    .unwrap_or(options.len());
                if up {
                    index = (index + 1) % (options.len() + 1);
                } else {
                    index = if index == 0 {
                        options.len()
                    } else {
                        (index + options.len() - 1) % (options.len() + 1)
                    };
                }
                let next = if index < options.len() {
                    options[index].to_string()
                } else {
                    "default".to_string()
                };
                if next == config.language {
                    return false;
                }
                config.language = next;
                true
            }
            Self::ScreenScale => {
                let steps = [0.5f32, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
                let current = config.screen.scale.clamp(MIN_SCALE, MAX_SCALE);
                let next = if up {
                    steps
                        .iter()
                        .copied()
                        .find(|value| *value > current + 0.001)
                        .unwrap_or(MAX_SCALE)
                } else {
                    steps
                        .iter()
                        .rev()
                        .copied()
                        .find(|value| *value < current - 0.001)
                        .unwrap_or(MIN_SCALE)
                };
                if (next - config.screen.scale).abs() < 0.0001 {
                    return false;
                }
                config.screen.scale = next;
                true
            }
            Self::FontFamily => {
                let options: [Option<&str>; 4] =
                    [None, Some("GOTHIC"), Some("MINCHO"), Some("SANS")];
                let current = config.font_family.as_deref();
                let mut index = options
                    .iter()
                    .position(|value| *value == current)
                    .unwrap_or(options.len());
                if up {
                    index = (index + 1) % (options.len() + 1);
                } else {
                    index = if index == 0 {
                        options.len()
                    } else {
                        (index + options.len() - 1) % (options.len() + 1)
                    };
                }
                let next = if index < options.len() {
                    options[index]
                } else {
                    None
                };
                if next == config.font_family.as_deref() {
                    return false;
                }
                config.font_family = next.map(str::to_string);
                true
            }
            Self::FontSize => {
                let current = i32::from(config.text.font_size.unwrap_or(0));
                let next = if up {
                    (current + 2).min(72)
                } else {
                    (current - 2).max(8)
                };
                let next = if current == 0 && !up {
                    0
                } else if current == 0 {
                    8
                } else {
                    next
                };
                if next <= 0 {
                    if config.text.font_size.is_none() {
                        return false;
                    }
                    config.text.font_size = None;
                    return true;
                }
                let next = u16::try_from(next).unwrap_or(72);
                if config.text.font_size == Some(next) {
                    return false;
                }
                config.text.font_size = Some(next);
                true
            }
            Self::RevealMicros => adjust_u64(&mut config.text.reveal_micros, 0, 10_000_000, 2_000, up),
            Self::AutoWaitMicros => adjust_u64(
                &mut config.reading.auto_wait_micros,
                0,
                10_000_000,
                50_000,
                up,
            ),
            Self::SkipIntervalMicros => adjust_u64(
                &mut config.reading.skip_interval_micros,
                0,
                10_000_000,
                1_000,
                up,
            ),
            Self::SkipUnread => {
                config.reading.skip_unread = !config.reading.skip_unread;
                true
            }
            Self::MasterVolume => adjust_u8(&mut config.audio.master, 0, 100, 5, up),
            Self::BgmVolume => adjust_u8(&mut config.audio.bgm, 0, 100, 5, up),
            Self::SeVolume => adjust_u8(&mut config.audio.se, 0, 100, 5, up),
            Self::VoiceVolume => adjust_u8(&mut config.audio.voice, 0, 100, 5, up),
            Self::VoicePolicy => {
                use crate::audio::mixer::VoiceInterrupt;
                let order = [
                    VoiceInterrupt::Interrupt,
                    VoiceInterrupt::Ignore,
                    VoiceInterrupt::Mix,
                ];
                let index = order
                    .iter()
                    .position(|value| *value == config.audio.voice_policy)
                    .unwrap_or(0);
                let next = if up {
                    order[(index + 1) % order.len()]
                } else {
                    order[(index + order.len() - 1) % order.len()]
                };
                if next == config.audio.voice_policy {
                    return false;
                }
                config.audio.voice_policy = next;
                true
            }
            Self::WindowAlpha => adjust_f32(&mut config.message.window_alpha, 0.0, 1.0, 0.05, up),
            Self::CursorAlpha => adjust_f32(&mut config.message.cursor_alpha, 0.0, 1.0, 0.05, up),
            Self::FadeMicros => adjust_u64(
                &mut config.message.fade_micros,
                0,
                10_000_000,
                50_000,
                up,
            ),
            Self::Unmapped => false,
            Self::SystemVolume => adjust_u8(&mut config.audio.system, 0, 100, 5, up),
            Self::TextSpeed => adjust_u16(&mut config.options.text_speed, 0, 17, 1, up),
            Self::FastForwardSpeed => {
                adjust_u8(&mut config.options.fast_forward_speed, 0, 8, 1, up)
            }
            Self::ShortcutMenu => cycle_string(
                &mut config.options.shortcut_menu,
                &["all", "previously_read_only", "skip"],
                up,
            ),
            Self::SkipMode => cycle_string(
                &mut config.options.skip_mode,
                &["skip", "previously_read_only"],
                up,
            ),
            Self::ChoicesPosition => cycle_string(
                &mut config.options.choices_position,
                &["bottom", "center"],
                up,
            ),
            Self::InitialCursorPosition => cycle_string(
                &mut config.options.initial_cursor_position,
                &["yes", "no"],
                up,
            ),
            Self::ControllerRumble => cycle_string(
                &mut config.options.controller_rumble,
                &["disable", "min", "mid", "max"],
                up,
            ),
            Self::FontStyle => cycle_string(
                &mut config.options.font_style,
                &["gothic", "gothic2", "mincho"],
                up,
            ),
            Self::WindowColor => cycle_string(
                &mut config.options.window_color,
                &["aqua", "navy", "black"],
                up,
            ),
            Self::PreviouslyReadText => cycle_string(
                &mut config.options.previously_read_mode,
                &["off", "choices", "on"],
                up,
            ),
            Self::ReadTextColor => cycle_string(
                &mut config.options.read_text_color,
                &["yellow", "green", "blue", "purple", "red"],
                up,
            ),
            Self::TouchSkip => cycle_string(
                &mut config.options.touch_skip,
                &["disable", "skip", "start_stop"],
                up,
            ),
            Self::TouchRewind => cycle_string(
                &mut config.options.touch_rewind,
                &["disable", "rewind", "start_stop"],
                up,
            ),
            Self::JumpForward => cycle_string(
                &mut config.options.jump_forward,
                &["disable", "jump_forward", "start_stop"],
                up,
            ),
            Self::JumpBackward => cycle_string(
                &mut config.options.jump_backward,
                &["disable", "jump_backward", "start_stop"],
                up,
            ),
            Self::KeyboardSkip => cycle_string(
                &mut config.options.keyboard_skip,
                &["disable", "c_key", "s_key"],
                up,
            ),
            Self::KeyboardRewind => cycle_string(
                &mut config.options.keyboard_rewind,
                &["disable", "z_key", "s_key"],
                up,
            ),
            Self::QuickSave => cycle_string(
                &mut config.options.quick_save,
                &["disable", "s_key"],
                up,
            ),
            Self::QuickLoad => cycle_string(
                &mut config.options.quick_load,
                &["disable", "s_key"],
                up,
            ),
            Self::KeyboardLog => cycle_string(
                &mut config.options.keyboard_log,
                &["disable", "up_arrow", "message_log"],
                up,
            ),
            Self::MouseHideWindow => cycle_string(
                &mut config.options.mouse_hide_window,
                &["disable", "right_click", "left_right_click"],
                up,
            ),
            Self::MouseSystemMenu => cycle_string(
                &mut config.options.mouse_system_menu,
                &["disable", "right_click", "left_right_click"],
                up,
            ),
            Self::MouseWheelButton => cycle_string(
                &mut config.options.mouse_wheel_button,
                &["disable", "hide_window", "system_menu"],
                up,
            ),
            Self::MouseWheelUp => cycle_string(
                &mut config.options.mouse_wheel_up,
                &["disable", "message_log", "rewind_once"],
                up,
            ),
            Self::MouseWheelDown => cycle_string(
                &mut config.options.mouse_wheel_down,
                &["disable", "hide_window", "forward_once"],
                up,
            ),
            Self::MouseReturnButton => cycle_string(
                &mut config.options.mouse_return_button,
                &["disable", "jump_switch_pages", "return_proceed"],
                up,
            ),
            Self::MouseGestures => cycle_string(
                &mut config.options.mouse_gestures,
                &["enable", "disable"],
                up,
            ),
            Self::MouseSnapPointer => cycle_string(
                &mut config.options.mouse_snap_pointer,
                &["disable", "dialog_and_choices"],
                up,
            ),
            Self::TouchText => reset_touch_options(config),
            Self::KeyboardText => reset_keyboard_options(config),
            Self::MouseText => reset_mouse_options(config),
            Self::WaitTimePerCharacter => adjust_u64(
                &mut config.reading.auto_wait_micros,
                0,
                10_000_000,
                50_000,
                up,
            ),
            Self::BaseWaitTime => adjust_u64(
                &mut config.reading.skip_interval_micros,
                0,
                10_000_000,
                1_000,
                up,
            ),
            Self::WindowSize => adjust_f32(&mut config.screen.scale, MIN_SCALE, MAX_SCALE, 0.25, up),
            Self::WindowTransparency => {
                adjust_f32(&mut config.message.window_alpha, 0.0, 1.0, 0.05, up)
            }
            Self::ScreenMode => {
                if !cycle_string(
                    &mut config.options.window_mode,
                    &["fullscreen", "window"],
                    up,
                ) {
                    return false;
                }
                if config.options.window_mode == "window" {
                    config.screen.frame_width = Some(config.screen.base_width);
                    config.screen.frame_height = Some(config.screen.base_height);
                } else {
                    config.screen.frame_width = None;
                    config.screen.frame_height = None;
                }
                true
            }
            Self::VoicePlayback => {
                let next = match config.audio.voice_policy {
                    crate::audio::mixer::VoiceInterrupt::Interrupt => {
                        crate::audio::mixer::VoiceInterrupt::Ignore
                    }
                    crate::audio::mixer::VoiceInterrupt::Ignore => {
                        crate::audio::mixer::VoiceInterrupt::Mix
                    }
                    crate::audio::mixer::VoiceInterrupt::Mix => {
                        crate::audio::mixer::VoiceInterrupt::Interrupt
                    }
                };
                config.audio.voice_policy = next;
                true
            }
        }
    }
}

fn adjust_u64(value: &mut u64, min: u64, max: u64, step: u64, up: bool) -> bool {
    let next = if up {
        value.saturating_add(step).min(max)
    } else {
        value.saturating_sub(step).max(min)
    };
    if next == *value {
        return false;
    }
    *value = next;
    true
}

fn adjust_u8(value: &mut u8, min: u8, max: u8, step: u8, up: bool) -> bool {
    let next = if up {
        value.saturating_add(step).min(max)
    } else {
        value.saturating_sub(step).max(min)
    };
    if next == *value {
        return false;
    }
    *value = next;
    true
}

fn adjust_u16(value: &mut u16, min: u16, max: u16, step: u16, up: bool) -> bool {
    let next = if up {
        value.saturating_add(step).min(max)
    } else {
        value.saturating_sub(step).max(min)
    };
    if next == *value {
        return false;
    }
    *value = next;
    true
}

fn cycle_string(value: &mut String, choices: &[&str], up: bool) -> bool {
    let current = choices.iter().position(|choice| *choice == value.as_str());
    let next = match (current, up) {
        (Some(index), true) => (index + 1) % choices.len(),
        (Some(index), false) => (index + choices.len() - 1) % choices.len(),
        (None, true) => 0,
        (None, false) => choices.len().saturating_sub(1),
    };
    let next = choices[next];
    if value == next {
        return false;
    }
    *value = next.to_string();
    true
}

fn reset_touch_options(config: &mut GlobalConfig) -> bool {
    let before = (
        config.options.touch_skip.clone(),
        config.options.touch_rewind.clone(),
        config.options.jump_forward.clone(),
        config.options.jump_backward.clone(),
    );
    let default = crate::config::OptionsConfig::default();
    config.options.touch_skip = default.touch_skip;
    config.options.touch_rewind = default.touch_rewind;
    config.options.jump_forward = default.jump_forward;
    config.options.jump_backward = default.jump_backward;
    before
        != (
            config.options.touch_skip.clone(),
            config.options.touch_rewind.clone(),
            config.options.jump_forward.clone(),
            config.options.jump_backward.clone(),
        )
}

fn reset_keyboard_options(config: &mut GlobalConfig) -> bool {
    let before = (
        config.options.keyboard_skip.clone(),
        config.options.keyboard_rewind.clone(),
        config.options.quick_save.clone(),
        config.options.quick_load.clone(),
        config.options.keyboard_log.clone(),
    );
    let default = crate::config::OptionsConfig::default();
    config.options.keyboard_skip = default.keyboard_skip;
    config.options.keyboard_rewind = default.keyboard_rewind;
    config.options.quick_save = default.quick_save;
    config.options.quick_load = default.quick_load;
    config.options.keyboard_log = default.keyboard_log;
    before
        != (
            config.options.keyboard_skip.clone(),
            config.options.keyboard_rewind.clone(),
            config.options.quick_save.clone(),
            config.options.quick_load.clone(),
            config.options.keyboard_log.clone(),
        )
}

fn reset_mouse_options(config: &mut GlobalConfig) -> bool {
    let before = (
        config.options.mouse_hide_window.clone(),
        config.options.mouse_system_menu.clone(),
        config.options.mouse_wheel_button.clone(),
        config.options.mouse_wheel_up.clone(),
        config.options.mouse_wheel_down.clone(),
        config.options.mouse_return_button.clone(),
        config.options.mouse_gestures.clone(),
        config.options.mouse_snap_pointer.clone(),
    );
    let default = crate::config::OptionsConfig::default();
    config.options.mouse_hide_window = default.mouse_hide_window;
    config.options.mouse_system_menu = default.mouse_system_menu;
    config.options.mouse_wheel_button = default.mouse_wheel_button;
    config.options.mouse_wheel_up = default.mouse_wheel_up;
    config.options.mouse_wheel_down = default.mouse_wheel_down;
    config.options.mouse_return_button = default.mouse_return_button;
    config.options.mouse_gestures = default.mouse_gestures;
    config.options.mouse_snap_pointer = default.mouse_snap_pointer;
    before
        != (
            config.options.mouse_hide_window.clone(),
            config.options.mouse_system_menu.clone(),
            config.options.mouse_wheel_button.clone(),
            config.options.mouse_wheel_up.clone(),
            config.options.mouse_wheel_down.clone(),
            config.options.mouse_return_button.clone(),
            config.options.mouse_gestures.clone(),
            config.options.mouse_snap_pointer.clone(),
        )
}

fn adjust_f32(value: &mut f32, min: f32, max: f32, step: f32, up: bool) -> bool {
    let next = if up {
        (*value + step).min(max)
    } else {
        (*value - step).max(min)
    };
    let rounded = (next * 100.0).round() / 100.0;
    if (rounded - *value).abs() < 0.0001 {
        return false;
    }
    *value = rounded;
    true
}

/// Input actions accepted by the options state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsAction {
    Up,
    Down,
    Left,
    Right,
    Confirm,
    Cancel,
    PageNext,
    PagePrev,
}

/// Result of one interaction, telling the session whether live state changed
/// or the screen closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsOutcome {
    Unchanged,
    Changed,
    Applied,
    Cancelled,
}

/// Working/editing state of the options screen.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionsState {
    pub original: GlobalConfig,
    pub defaults: GlobalConfig,
    pub working: GlobalConfig,
    pub page: usize,
    pub focus: usize,
    pub open: bool,
    pub dirty: bool,
    pub adjustments: usize,
    pub applied: usize,
    pub cancelled: usize,
    pub defaults_restored: usize,
}

impl OptionsState {
    pub fn new(original: GlobalConfig, defaults: GlobalConfig) -> Self {
        Self {
            working: original.clone(),
            original,
            defaults,
            page: 0,
            focus: 0,
            open: true,
            dirty: false,
            adjustments: 0,
            applied: 0,
            cancelled: 0,
            defaults_restored: 0,
        }
    }

    pub fn page_kind(&self) -> OptionsPageKind {
        OPTIONS_PAGES
            .get(self.page)
            .copied()
            .unwrap_or(OptionsPageKind::Display)
    }

    pub fn settings(&self) -> &'static [OptionsSetting] {
        OptionsSetting::page_settings(self.page_kind())
    }

    /// Rows are the page's settings followed by OK, Cancel and Defaults.
    pub fn focus_count(&self) -> usize {
        self.settings().len() + 3
    }

    pub fn action_label(&self, index: usize) -> &'static str {
        match index {
            0 => "OK",
            1 => "Cancel",
            _ => "Defaults",
        }
    }

    pub fn focused_setting(&self) -> Option<OptionsSetting> {
        self.settings().get(self.focus).copied()
    }

    fn adjust_focus(&mut self, direction: i8) -> OptionsOutcome {
        let Some(setting) = self.focused_setting() else {
            return OptionsOutcome::Unchanged;
        };
        if !setting.adjust(&mut self.working, direction) {
            return OptionsOutcome::Unchanged;
        }
        self.adjustments = self.adjustments.saturating_add(1);
        self.dirty = self.working != self.original;
        OptionsOutcome::Changed
    }

    fn activate_row(&mut self, row: usize) -> OptionsOutcome {
        let setting_count = self.settings().len();
        if row < setting_count {
            self.focus = row;
            let Some(setting) = self.focused_setting() else {
                return OptionsOutcome::Unchanged;
            };
            let changed = match setting.kind() {
                OptionsControlKind::Slider
                | OptionsControlKind::Cycle
                | OptionsControlKind::Choice
                | OptionsControlKind::Toggle => setting.adjust(&mut self.working, 1),
                OptionsControlKind::Text => false,
            };
            if changed {
                self.adjustments = self.adjustments.saturating_add(1);
                self.dirty = self.working != self.original;
                OptionsOutcome::Changed
            } else {
                OptionsOutcome::Unchanged
            }
        } else if row == setting_count {
            self.applied = self.applied.saturating_add(1);
            self.open = false;
            OptionsOutcome::Applied
        } else if row == setting_count + 1 {
            self.working = self.original.clone();
            self.dirty = false;
            self.cancelled = self.cancelled.saturating_add(1);
            self.open = false;
            OptionsOutcome::Cancelled
        } else {
            let before = self.working.clone();
            self.working = self.defaults.clone();
            self.dirty = self.working != self.original;
            self.defaults_restored = self.defaults_restored.saturating_add(1);
            if self.working == before {
                OptionsOutcome::Unchanged
            } else {
                OptionsOutcome::Changed
            }
        }
    }

    /// Apply one navigation/adjust action.
    pub fn handle(&mut self, action: OptionsAction) -> OptionsOutcome {
        if !self.open {
            return OptionsOutcome::Unchanged;
        }
        let rows = self.focus_count();
        match action {
            OptionsAction::Up => {
                self.focus = if self.focus == 0 {
                    rows.saturating_sub(1)
                } else {
                    self.focus - 1
                };
                OptionsOutcome::Unchanged
            }
            OptionsAction::Down => {
                self.focus = (self.focus + 1) % rows.max(1);
                OptionsOutcome::Unchanged
            }
            OptionsAction::Left => self.adjust_focus(-1),
            OptionsAction::Right => self.adjust_focus(1),
            OptionsAction::Confirm => {
                let row = self.focus;
                self.activate_row(row)
            }
            OptionsAction::Cancel => {
                self.working = self.original.clone();
                self.dirty = false;
                self.cancelled = self.cancelled.saturating_add(1);
                self.open = false;
                OptionsOutcome::Cancelled
            }
            OptionsAction::PageNext => {
                self.page = (self.page + 1) % OPTIONS_PAGES.len();
                self.focus = 0;
                OptionsOutcome::Unchanged
            }
            OptionsAction::PagePrev => {
                self.page = if self.page == 0 {
                    OPTIONS_PAGES.len() - 1
                } else {
                    self.page - 1
                };
                self.focus = 0;
                OptionsOutcome::Unchanged
            }
        }
    }

    pub fn handle_key(&mut self, key: &str) -> OptionsOutcome {
        let action = match key {
            "ArrowUp" | "KeyW" => Some(OptionsAction::Up),
            "ArrowDown" | "KeyS" => Some(OptionsAction::Down),
            "ArrowLeft" | "KeyA" => Some(OptionsAction::Left),
            "ArrowRight" | "KeyD" => Some(OptionsAction::Right),
            "Enter" | "NumpadEnter" | "Space" | "KeyZ" => Some(OptionsAction::Confirm),
            "Escape" | "Backspace" => Some(OptionsAction::Cancel),
            "Tab" | "PageDown" => Some(OptionsAction::PageNext),
            "PageUp" => Some(OptionsAction::PagePrev),
            _ => None,
        };
        match action {
            Some(action) => self.handle(action),
            None => OptionsOutcome::Unchanged,
        }
    }

    /// Pointer click in base-resolution coordinates.
    pub fn handle_pointer(&mut self, x: u32, y: u32, layout: &OptionsLayout) -> OptionsOutcome {
        if !self.open {
            return OptionsOutcome::Unchanged;
        }
        let fx = f64::from(x);
        let fy = f64::from(y);
        if let Some(tab) = layout.hit_tab(fx, fy) {
            self.page = tab;
            self.focus = 0;
            return OptionsOutcome::Unchanged;
        }
        if let Some(row) = layout.hit_row(fx, fy) {
            if row < self.settings().len() {
                if let Some(value_rect) = layout.values.get(row)
                    && value_rect.contains(fx, fy)
                {
                    self.focus = row;
                    let center = value_rect.center();
                    let direction = if i32::try_from(x).unwrap_or(i32::MAX) >= center.0 {
                        1
                    } else {
                        -1
                    };
                    return self.adjust_focus(direction);
                }
                self.focus = row;
                return OptionsOutcome::Unchanged;
            }
            return self.activate_row(row);
        }
        if let Some(action) = layout.hit_action(fx, fy) {
            let base = self.settings().len();
            return self.activate_row(base + action);
        }
        OptionsOutcome::Unchanged
    }
}

/// Diagnostics describing discovered option chrome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptionsDiagnostics {
    pub family: &'static str,
    pub background: bool,
    pub tab_sheets: usize,
    pub parts: bool,
    pub preview: bool,
    pub check: bool,
    pub profile_templates: usize,
    pub missing: bool,
    pub fallback: bool,
}

/// Discovered option screen assets.
#[derive(Clone)]
pub struct OptionsPlan {
    background: Option<Arc<Image>>,
    tab_sheets: Vec<Arc<Image>>,
    parts: Option<Arc<Image>>,
    preview: Option<Arc<Image>>,
    check: Option<Arc<Image>>,
    pub diagnostics: OptionsDiagnostics,
}

/// Axis-aligned rectangle in base-resolution coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OptionsRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl OptionsRect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let x0 = f64::from(self.x);
        let y0 = f64::from(self.y);
        x >= x0 && y >= y0 && x < x0 + f64::from(self.width) && y < y0 + f64::from(self.height)
    }

    pub fn center(&self) -> (i32, i32) {
        (
            self.x + i32::try_from(self.width / 2).unwrap_or(i32::MAX),
            self.y + i32::try_from(self.height / 2).unwrap_or(i32::MAX),
        )
    }
}

/// Geometry of the current options page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptionsLayout {
    pub page: usize,
    pub tabs: Vec<OptionsRect>,
    pub rows: Vec<OptionsRect>,
    pub values: Vec<OptionsRect>,
    pub actions: Vec<OptionsRect>,
    pub preview: OptionsRect,
    pub band_height: u32,
}

impl OptionsLayout {
    pub fn hit_tab(&self, x: f64, y: f64) -> Option<usize> {
        topmost_hit(&self.tabs, x, y)
    }

    pub fn hit_row(&self, x: f64, y: f64) -> Option<usize> {
        topmost_hit(&self.rows, x, y)
    }

    pub fn hit_action(&self, x: f64, y: f64) -> Option<usize> {
        topmost_hit(&self.actions, x, y)
    }
}

fn topmost_hit(rects: &[OptionsRect], x: f64, y: f64) -> Option<usize> {
    rects
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, rect)| rect.contains(x, y).then_some(index))
}

impl OptionsPlan {
    pub fn empty() -> Self {
        Self {
            background: None,
            tab_sheets: Vec::new(),
            parts: None,
            preview: None,
            check: None,
            diagnostics: OptionsDiagnostics {
                family: "none",
                missing: true,
                fallback: true,
                ..OptionsDiagnostics::default()
            },
        }
    }

    pub fn has_background(&self) -> bool {
        self.background.is_some()
    }

    fn image_size(image: &Option<Arc<Image>>) -> (u32, u32) {
        image
            .as_ref()
            .map_or((0, 0), |image| (image.width, image.height))
    }

    /// Lay out tabs, rows, action buttons and the preview for a page.
    pub fn layout(
        &self,
        config: &GlobalConfig,
        page: usize,
        item_count: usize,
    ) -> OptionsLayout {
        let base_width = config.screen.base_width.max(1);
        let base_height = config.screen.base_height.max(1);
        let margin = (base_width / 32).max(1);
        let band_height = self
            .tab_sheets
            .first()
            .map(|sheet| {
                let ratio = (u64::from(sheet.height) * u64::from(base_width))
                    / u64::from(sheet.width.max(1));
                u32::try_from(ratio)
                    .unwrap_or(base_height / 12)
                    .min(base_height / 6)
                    .max(1)
            })
            .unwrap_or_else(|| (base_height / 12).max(1));
        let pages = u32::try_from(OPTIONS_PAGES.len()).unwrap_or(1).max(1);
        let mut tabs = Vec::with_capacity(OPTIONS_PAGES.len());
        for index in 0..pages {
            let x = (base_width * index) / pages;
            let next = (base_width * (index + 1)) / pages;
            tabs.push(OptionsRect {
                x: i32::try_from(x).unwrap_or(i32::MAX),
                y: 0,
                width: next.saturating_sub(x),
                height: band_height,
            });
        }
        let content_top = margin.saturating_add(band_height).saturating_add(margin);
        let action_height = (base_height / 16).max(1);
        let actions_y = base_height
            .saturating_sub(margin.saturating_add(action_height));
        let count = u32::try_from(item_count.max(1)).unwrap_or(u32::MAX);
        let available = actions_y
            .saturating_sub(content_top)
            .saturating_sub(margin);
        let gap = (margin / 2).max(1);
        let row_height = (available / count.max(1))
            .saturating_sub(gap)
            .min((base_height / 14).max(1))
            .max(1);
        let row_width = base_width
            .saturating_sub(margin.saturating_mul(2))
            .max(1);
        let value_x = margin
            .saturating_mul(2)
            .saturating_add(base_width.saturating_mul(3) / 10);
        let value_width = (base_width.saturating_mul(3) / 10).max(1);
        let mut rows = Vec::with_capacity(item_count);
        let mut values = Vec::with_capacity(item_count);
        for index in 0..item_count {
            let offset = u32::try_from(index).unwrap_or(u32::MAX);
            let y = content_top
                .saturating_add(
                    row_height
                        .saturating_add(gap)
                        .saturating_mul(offset),
                );
            rows.push(OptionsRect {
                x: i32::try_from(margin).unwrap_or(i32::MAX),
                y: i32::try_from(y).unwrap_or(i32::MAX),
                width: row_width,
                height: row_height,
            });
            values.push(OptionsRect {
                x: i32::try_from(value_x.max(margin.saturating_mul(2))).unwrap_or(i32::MAX),
                y: i32::try_from(y).unwrap_or(i32::MAX),
                width: value_width.min(row_width.saturating_sub(value_x.saturating_sub(margin))),
                height: row_height,
            });
        }
        let action_width = (base_width / 8).max(1);
        let actions_gap = gap;
        let actions_total = action_width
            .saturating_mul(3)
            .saturating_add(actions_gap.saturating_mul(2));
        let actions_x = base_width
            .saturating_sub(margin.saturating_add(actions_total));
        let mut actions = Vec::with_capacity(3);
        for index in 0..3u32 {
            let x = actions_x
                .saturating_add(action_width.saturating_add(actions_gap).saturating_mul(index));
            actions.push(OptionsRect {
                x: i32::try_from(x).unwrap_or(i32::MAX),
                y: i32::try_from(actions_y).unwrap_or(i32::MAX),
                width: action_width,
                height: action_height,
            });
        }
        let preview = if let Some(image) = &self.preview {
            let width = base_width.saturating_mul(30) / 100;
            let width = width.max(1);
            let height = u32::try_from(
                (u64::from(image.height) * u64::from(width))
                    / u64::from(image.width.max(1)),
            )
            .unwrap_or(0)
            .min(available.max(1));
            OptionsRect {
                x: i32::try_from(base_width.saturating_sub(margin.saturating_add(width)))
                    .unwrap_or(i32::MAX),
                y: i32::try_from(content_top).unwrap_or(i32::MAX),
                width,
                height,
            }
        } else {
            OptionsRect {
                x: i32::try_from(base_width).unwrap_or(i32::MAX),
                y: i32::try_from(content_top).unwrap_or(i32::MAX),
                width: 0,
                height: 0,
            }
        };
        OptionsLayout {
            page,
            tabs,
            rows,
            values,
            actions,
            preview,
            band_height,
        }
    }

    /// Paint the options screen for the current state.
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        layout: &OptionsLayout,
        state: &OptionsState,
        font: Option<&FontFace>,
    ) {
        if let Some(background) = &self.background {
            draw_image(
                canvas,
                background,
                0,
                0,
                background.width,
                background.height,
                0,
                0,
                canvas.width,
                canvas.height,
                1.0,
            );
        } else {
            canvas.fill_rect(0, 0, canvas.width, canvas.height, [12, 16, 24, 255]);
        }
        if let Some(first) = self.tab_sheets.first() {
            draw_image(
                canvas,
                first,
                0,
                0,
                first.width,
                first.height,
                0,
                0,
                canvas.width,
                layout.band_height,
                1.0,
            );
            if let Some(second) = self.tab_sheets.get(1) {
                let pages = u32::try_from(OPTIONS_PAGES.len()).unwrap_or(1).max(1);
                let active = u32::try_from(state.page).unwrap_or(0).min(pages - 1);
                let src_x = (second.width * active) / pages;
                let src_w = (second.width / pages).max(1);
                if let Some(rect) = layout.tabs.get(state.page) {
                    draw_image(
                        canvas,
                        second,
                        src_x,
                        0,
                        src_w,
                        second.height,
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                        1.0,
                    );
                }
            } else if let Some(rect) = layout.tabs.get(state.page) {
                canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, [255, 255, 255, 36]);
            }
        }
        if let Some(rect) = layout.tabs.get(state.page) {
            canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, [90, 170, 255, 28]);
        }
        if let Some(preview) = &self.preview
            && layout.preview.width > 0
            && layout.preview.height > 0
        {
            draw_image(
                canvas,
                preview,
                0,
                0,
                preview.width,
                preview.height,
                layout.preview.x,
                layout.preview.y,
                layout.preview.width,
                layout.preview.height,
                1.0,
            );
        }
        if let Some(parts) = &self.parts {
            let margin = (canvas.width / 32).max(1);
            let width = (canvas.width / 6).max(1).min(parts.width * 2);
            let height = u32::try_from(
                (u64::from(parts.height) * u64::from(width)) / u64::from(parts.width.max(1)),
            )
            .unwrap_or(1)
            .max(1);
            let y = canvas.height.saturating_sub(height.saturating_add(margin));
            draw_image(
                canvas,
                parts,
                0,
                0,
                parts.width,
                parts.height,
                i32::try_from(margin).unwrap_or(i32::MAX),
                i32::try_from(y).unwrap_or(i32::MAX),
                width,
                height,
                1.0,
            );
        }
        let check_size = layout
            .rows
            .first()
            .map_or(16, |row| row.height.max(8));
        let check_width = self.check.as_ref().map_or(0, |check| {
            check_size.saturating_mul(check.width.max(1)) / check.height.max(1).max(1)
        });
        if let Some(check) = &self.check {
            for (index, row) in layout.rows.iter().enumerate() {
                let y = row.y
                    + (i32::try_from(row.height.saturating_sub(check_size)).unwrap_or(0) / 2).max(0);
                draw_image(
                    canvas,
                    check,
                    0,
                    0,
                    check.width,
                    check.height,
                    row.x + 4,
                    y,
                    check_width,
                    check_size,
                    if index == state.focus { 1.0 } else { 0.65 },
                );
            }
        }
        let base = state.settings().len();
        for (index, row) in layout.rows.iter().enumerate() {
            if index == state.focus {
                canvas.fill_rect(row.x, row.y, row.width, row.height, [255, 255, 255, 32]);
            }
            if let Some(setting) = state.settings().get(index) {
                let color = if index == state.focus {
                    [255, 240, 180]
                } else {
                    [232, 236, 244]
                };
                let label_offset = if self.check.is_some() {
                    check_width.saturating_add(12)
                } else {
                    row.height.saturating_add(8)
                };
                let x = row.x + i32::try_from(label_offset).unwrap_or(0);
                let y = row.y + i32::try_from(row.height / 4).unwrap_or(0);
                if let Some(font) = font {
                    font.draw_text(canvas, setting.label(), x, y, color, 1.0);
                    if let Some(value) = layout.values.get(index) {
                        let value_text = setting.value_text(&state.working);
                        font.draw_text(
                            canvas,
                            &value_text,
                            value.x + 4,
                            y,
                            [180, 220, 255],
                            1.0,
                        );
                    }
                }
                if setting.kind() == OptionsControlKind::Slider
                    && let Some(value) = layout.values.get(index)
                {
                    canvas.fill_rect(value.x, value.y, value.width, value.height, [20, 30, 48, 120]);
                }
            }
        }
        if let Some(font) = font {
            for (index, rect) in layout.actions.iter().enumerate() {
                if base + index == state.focus {
                    canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, [255, 255, 255, 36]);
                }
                let label = state.action_label(index);
                font.draw_text(
                    canvas,
                    label,
                    rect.x + 6,
                    rect.y + i32::try_from(rect.height / 4).unwrap_or(0),
                    [232, 236, 244],
                    1.0,
                );
            }
        }
    }

    /// Deterministic summary compared against recorded baselines.
    pub fn summary(&self, config: &GlobalConfig) -> String {
        let (bg_w, bg_h) = Self::image_size(&self.background);
        let (parts_w, parts_h) = Self::image_size(&self.parts);
        let (preview_w, preview_h) = Self::image_size(&self.preview);
        let (check_w, check_h) = Self::image_size(&self.check);
        let layout = self.layout(config, 0, OptionsSetting::page_settings(OPTIONS_PAGES[0]).len());
        let geometry = format!(
            "{:?}|{:?}|{:?}|{:?}|{}",
            layout.tabs, layout.rows, layout.values, layout.actions, layout.band_height
        );
        let layout_hash = crate::save::native::fnv1a64(geometry.as_bytes());
        let total_items: usize = OPTIONS_PAGES
            .iter()
            .map(|page| OptionsSetting::page_settings(*page).len())
            .sum();
        format!(
            "family={} background={bg_w}x{bg_h} tabs={} parts={parts_w}x{parts_h} preview={preview_w}x{preview_h} check={check_w}x{check_h} profile_templates={} pages={} items={total_items} missing={} fallback={} layout_hash={layout_hash:016x}",
            self.diagnostics.family,
            self.diagnostics.tab_sheets,
            self.diagnostics.profile_templates,
            OPTIONS_PAGES.len(),
            self.diagnostics.missing,
            self.diagnostics.fallback,
        )
    }
}

/// Discover option screen chrome from the configured UI entries.
pub fn discover_with_names(
    index: &ResourceIndex,
    names: &[String],
    config: &GlobalConfig,
    profile: Option<&EngineProfile>,
) -> OptionsPlan {
    let base_width = config.screen.base_width.max(1);
    let mut names_sorted: Vec<String> = names.to_vec();
    names_sorted.sort();

    let mut options_roles = RoleSet::default();
    let mut config_roles = RoleSet::default();
    for name in &names_sorted {
        let base = base_lower(name);
        if base.contains("button") {
            continue;
        }
        if base.starts_with("check_") || base.contains("_check_") || base == "check" {
            if let Ok(image) = index.image(name) {
                options_roles.offer_check(&base, base_width, image.clone());
                config_roles.offer_check(&base, base_width, image);
            }
            continue;
        }
        let family = if base.contains("option") {
            Family::Options
        } else if base.contains("config") {
            Family::Config
        } else {
            continue;
        };
        let role = role_of(&base);
        let Some(role) = role else {
            continue;
        };
        if !matches!(role, Role::Background | Role::Tabs | Role::Parts | Role::Preview) {
            continue;
        }
        if !index.image_size(name).is_some_and(|(w, h)| w > 0 && h > 0) {
            continue;
        }
        let Ok(image) = index.image(name) else {
            continue;
        };
        let target = match family {
            Family::Options => &mut options_roles,
            Family::Config => &mut config_roles,
        };
        target.offer(role, &base, base_width, image);
    }
    let template_token_options = ["OPTIONS"];
    let template_token_config = ["CONFIG"];
    let options_templates = count_templates(profile, &template_token_options);
    let config_templates = count_templates(profile, &template_token_config);
    let options_score = options_roles.score()
        + i32::try_from(options_templates)
            .unwrap_or(i32::MAX)
            .saturating_mul(4);
    let config_score = config_roles.score()
        + i32::try_from(config_templates)
            .unwrap_or(i32::MAX)
            .saturating_mul(4);
    let (family, roles, templates) = if options_score >= config_score && options_score > 0 {
        ("options", options_roles, options_templates)
    } else if config_score > 0 {
        ("config", config_roles, config_templates)
    } else {
        ("none", RoleSet::default(), 0)
    };
    let RoleSet {
        background,
        tabs,
        parts,
        preview,
        check,
        ..
    } = roles;
    let tab_sheets: Vec<Arc<Image>> = tabs.into_iter().map(|(_, image, _)| image).collect();
    let missing = background.is_none() && tab_sheets.is_empty() && parts.is_none();
    let diagnostics = OptionsDiagnostics {
        family,
        background: background.is_some(),
        tab_sheets: tab_sheets.len(),
        parts: parts.is_some(),
        preview: preview.is_some(),
        check: check.is_some(),
        profile_templates: templates,
        missing,
        fallback: missing,
    };
    OptionsPlan {
        background,
        tab_sheets,
        parts,
        preview,
        check,
        diagnostics,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Options,
    Config,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Background,
    Tabs,
    Parts,
    Preview,
    Check,
}

fn role_of(base: &str) -> Option<Role> {
    if base.contains("pict_preview")
        || base.contains("pv_bg")
        || base.contains("pv_win")
        || (base.contains("preview") && !base.contains("tab"))
    {
        Some(Role::Preview)
    } else if base.contains("parts") {
        Some(Role::Parts)
    } else if base.contains("tab") {
        Some(Role::Tabs)
    } else if base.contains("check") {
        Some(Role::Check)
    } else if base.contains("bg")
        && !base.contains("pv")
        && !base.contains("preview")
        && !base.contains("switch")
        && !base.contains("win")
    {
        Some(Role::Background)
    } else {
        None
    }
}

fn base_lower(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn width_score(base: &str, base_width: u32) -> i32 {
    let Some(token) = base.rsplit('_').next() else {
        return 1;
    };
    match token.parse::<u32>() {
        Ok(width) if width == base_width => 3,
        Ok(_) => 0,
        Err(_) => 1,
    }
}

fn language_penalty(base: &str) -> i32 {
    match base.rsplit('_').next() {
        Some("en" | "zc" | "cn" | "ja") => -2,
        _ => 0,
    }
}

fn role_priority(base: &str, role: Role) -> i32 {
    match role {
        Role::Background => {
            if base.ends_with("bg2") || base.ends_with("_bg2") {
                -1
            } else {
                0
            }
        }
        Role::Preview => {
            if base.contains("pict_preview") || base.contains("preview") {
                4
            } else if base.contains("pv_win") {
                3
            } else {
                2
            }
        }
        Role::Tabs => i32::from(base.contains("tab")),
        _ => 0,
    }
}

fn rank(base: &str, base_width: u32, role: Role) -> i32 {
    width_score(base, base_width) + language_penalty(base) + role_priority(base, role)
}

#[derive(Default)]
struct RoleSet {
    background: Option<Arc<Image>>,
    background_rank: Option<(i32, String)>,
    tabs: Vec<(String, Arc<Image>, i32)>,
    parts: Option<Arc<Image>>,
    parts_rank: Option<(i32, String)>,
    preview: Option<Arc<Image>>,
    preview_rank: Option<(i32, String)>,
    check: Option<Arc<Image>>,
    check_rank: Option<(i32, String)>,
}

impl RoleSet {
    fn prefer(rank: i32, base: &str, current: &Option<(i32, String)>) -> bool {
        match current {
            None => true,
            Some((current_rank, current_base)) => {
                rank > *current_rank || (rank == *current_rank && base < current_base.as_str())
            }
        }
    }

    fn offer(&mut self, role: Role, base: &str, base_width: u32, image: Arc<Image>) {
        let score = rank(base, base_width, role);
        match role {
            Role::Background => {
                if Self::prefer(score, base, &self.background_rank) {
                    self.background_rank = Some((score, base.to_string()));
                    self.background = Some(image);
                }
            }
            Role::Parts => {
                if Self::prefer(score, base, &self.parts_rank) {
                    self.parts_rank = Some((score, base.to_string()));
                    self.parts = Some(image);
                }
            }
            Role::Preview => {
                if Self::prefer(score, base, &self.preview_rank) {
                    self.preview_rank = Some((score, base.to_string()));
                    self.preview = Some(image);
                }
            }
            Role::Check => {
                if Self::prefer(score, base, &self.check_rank) {
                    self.check_rank = Some((score, base.to_string()));
                    self.check = Some(image);
                }
            }
            Role::Tabs => {
                let stem = tab_stem(base);
                if let Some(existing) = self.tabs.iter_mut().find(|(name, _, _)| *name == stem) {
                    if score > existing.2 {
                        existing.1 = image;
                        existing.2 = score;
                    }
                } else {
                    self.tabs.push((stem, image, score));
                }
                self.tabs
                    .sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.2.cmp(&right.2)));
            }
        }
    }

    fn offer_check(&mut self, base: &str, base_width: u32, image: Arc<Image>) {
        let role = Role::Check;
        let score = rank(base, base_width, role);
        if Self::prefer(score, base, &self.check_rank) {
            self.check_rank = Some((score, base.to_string()));
            self.check = Some(image);
        }
    }

    fn score(&self) -> i32 {
        let mut total = 0;
        if self.background.is_some() {
            total += 3;
        }
        if !self.tabs.is_empty() {
            total += 2 + i32::try_from(self.tabs.len()).unwrap_or(0);
        }
        if self.parts.is_some() {
            total += 2;
        }
        if self.preview.is_some() {
            total += 1;
        }
        if self.check.is_some() {
            total += 1;
        }
        total
    }
}

fn tab_stem(base: &str) -> String {
    match base.rsplit_once('_') {
        Some((head, "en" | "zc" | "cn" | "ja")) => head.to_string(),
        _ => base.to_string(),
    }
}

fn count_templates(profile: Option<&EngineProfile>, tokens: &[&str]) -> usize {
    let Some(profile) = profile else {
        return 0;
    };
    let upper: Vec<String> = profile
        .templates()
        .iter()
        .map(|template| template.to_ascii_uppercase())
        .collect();
    upper
        .iter()
        .filter(|template| tokens.iter().any(|token| template.contains(token)))
        .count()
}

/// Alpha projection helper used by tests to validate band classification.
pub fn alpha_bands(image: &Image, rows: bool) -> Vec<(u32, u32)> {
    let (width, height) = (image.width as usize, image.height as usize);
    if width == 0 || height == 0 || image.pixels.len() < width * height * 4 {
        return Vec::new();
    }
    let mut counts = if rows {
        vec![0usize; height]
    } else {
        vec![0usize; width]
    };
    for y in 0..height {
        for x in 0..width {
            let alpha = image.pixels[(y * width + x) * 4 + 3];
            if alpha > ALPHA_THRESHOLD {
                if rows {
                    counts[y] += 1;
                } else {
                    counts[x] += 1;
                }
            }
        }
    }
    let mut bands = Vec::new();
    let mut start: Option<usize> = None;
    for (index, count) in counts.iter().enumerate() {
        if *count > 0 {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            bands.push((
                u32::try_from(begin).unwrap_or(u32::MAX),
                u32::try_from(index.saturating_sub(1)).unwrap_or(u32::MAX),
            ));
        }
    }
    if let Some(begin) = start {
        bands.push((
            u32::try_from(begin).unwrap_or(u32::MAX),
            u32::try_from(counts.len().saturating_sub(1)).unwrap_or(u32::MAX),
        ));
    }
    bands
}

/// Inputs of the B `ConfigWin` page-forwarding gate (`0x14029DFC0`).
///
/// `runtime_flag` is `dword_1410EC2C8 & 1`; `owner_flag_set` mirrors
/// `qword_140BD0FE0 & ~qword_140BD2A48 & 0x100000 != 0`. The engine only
/// runs the forwarding body when those two are not both set, then requires an
/// active owner/page (`+0x3148` or its embedded `cItemSelect`), zero at
/// `+0x3330`, a clear `byte_140AAF6B3`, and a ready system callback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigForwardGate {
    pub runtime_flag: bool,
    pub owner_flag_set: bool,
    pub page_active: bool,
    pub state_index_zero: bool,
    pub byte_gate_clear: bool,
    pub system_ready: bool,
}

/// Evaluate the recorded B `ConfigWin` forwarding gate.
pub fn config_forwarding_gate(gate: ConfigForwardGate) -> bool {
    let outer_not_blocked = !(gate.runtime_flag && gate.owner_flag_set);
    outer_not_blocked
        && gate.page_active
        && gate.state_index_zero
        && gate.byte_gate_clear
        && gate.system_ready
}

/// Page-grid extent from `0x1402BDF50`: `base + step * (count - 1)`.
///
/// A `count` of zero or one keeps the base extent.
pub fn options_page_extent(base: u16, step: u16, count: u16) -> u16 {
    base.saturating_add(step.saturating_mul(count.saturating_sub(1)))
}

/// Recorded B `ConfigWin` row geometry from `0x14004FB70`.
pub const CONFIG_WIN_ROW_WIDTH: u16 = 204;
/// Recorded B `ConfigWin` row height from `0x14004FB70`.
pub const CONFIG_WIN_ROW_HEIGHT: u16 = 70;
/// Row vertical stride used by `0x14004FB70`/`0x14029E0E0`.
pub const CONFIG_WIN_ROW_STRIDE_Y: u16 = 70;
/// Maximum number of rows addressable by the ConfigWin table (`n <= 0x3F`).
pub const CONFIG_WIN_MAX_ROWS: usize = 64;

/// One B `ConfigWin` row rectangle, matching the four `i16` fields stored by
/// `0x14004FB70` (`x`, `y`, `width`, `height`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigWinRect {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

/// Geometry of the `index`th ConfigWin row (`0x14004FB70`):
/// `x = 0`, `y = 70 * index`, `width = 204`, `height = 70`.
///
/// The engine bounds-checks the row index with `index <= 0x3F`, so indices
/// `0..=63` map and `>= 64` are rejected.
pub fn config_win_row_rect(index: u16) -> Option<ConfigWinRect> {
    if usize::from(index) >= CONFIG_WIN_MAX_ROWS {
        return None;
    }
    let y = u32::from(index) * u32::from(CONFIG_WIN_ROW_STRIDE_Y);
    let y = i16::try_from(y).ok()?;
    Some(ConfigWinRect {
        x: 0,
        y,
        width: CONFIG_WIN_ROW_WIDTH,
        height: CONFIG_WIN_ROW_HEIGHT,
    })
}

/// Page extent for `rows` ConfigWin rows: the bottom edge of the last row.
///
/// This is the generic `0x1402BDF50` extent formula with the recorded row
/// stride and a one-row baseline: `70 * rows`.
pub fn config_win_page_extent(rows: u16) -> u16 {
    CONFIG_WIN_ROW_HEIGHT.saturating_mul(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> GlobalConfig {
        GlobalConfig::fallback()
    }

    #[test]
    fn options_pages_match_the_recorded_eleven_page_counts() {
        assert_eq!(OPTIONS_PAGES.len(), 11);
        assert_eq!(
            OPTIONS_PAGE_ITEM_COUNTS,
            [2, 5, 5, 3, 6, 3, 3, 8, 3, 3, 3]
        );
        for (index, page) in OPTIONS_PAGES.iter().enumerate() {
            assert_eq!(
                OptionsSetting::page_settings(*page).len(),
                OPTIONS_PAGE_ITEM_COUNTS[index]
            );
            assert_eq!(page.item_count(), OPTIONS_PAGE_ITEM_COUNTS[index]);
        }
        let total: usize = OPTIONS_PAGES
            .iter()
            .map(|page| OptionsSetting::page_settings(*page).len())
            .sum();
        assert_eq!(total, 44);
    }

    #[test]
    fn page_navigation_and_pointer_action_buttons_route() {
        let defaults = config();
        let mut state = OptionsState::new(defaults.clone(), defaults.clone());
        assert_eq!(state.page, 0);
        state.handle(OptionsAction::PagePrev);
        assert_eq!(state.page, 10);
        state.handle(OptionsAction::PageNext);
        assert_eq!(state.page, 0);

        let plan = OptionsPlan::empty();
        let layout = plan.layout(&defaults, state.page, state.settings().len());
        assert_eq!(layout.tabs.len(), 11);
        let tab10 = layout.tabs[10].center();
        state.handle_pointer(tab10.0 as u32, tab10.1 as u32, &layout);
        assert_eq!(state.page, 10);
        assert_eq!(state.focus, 0);

        let state_layout = plan.layout(&defaults, state.page, state.settings().len());
        let ok = state_layout.actions[0].center();
        assert_eq!(
            state.handle_pointer(ok.0 as u32, ok.1 as u32, &state_layout),
            OptionsOutcome::Applied
        );
        assert!(!state.open);
        assert_eq!(state.applied, 1);
    }

    #[test]
    fn config_forward_gate_matches_ida_boolean_branches() {
        let ready = ConfigForwardGate {
            runtime_flag: false,
            owner_flag_set: false,
            page_active: true,
            state_index_zero: true,
            byte_gate_clear: true,
            system_ready: true,
        };
        assert!(config_forwarding_gate(ready));
        assert!(!config_forwarding_gate(ConfigForwardGate {
            runtime_flag: true,
            owner_flag_set: true,
            ..ready
        }));
        assert!(config_forwarding_gate(ConfigForwardGate {
            runtime_flag: true,
            owner_flag_set: false,
            ..ready
        }));
        assert!(!config_forwarding_gate(ConfigForwardGate {
            page_active: false,
            ..ready
        }));
        assert!(!config_forwarding_gate(ConfigForwardGate {
            state_index_zero: false,
            ..ready
        }));
        assert!(!config_forwarding_gate(ConfigForwardGate {
            byte_gate_clear: false,
            ..ready
        }));
        assert!(!config_forwarding_gate(ConfigForwardGate {
            system_ready: false,
            ..ready
        }));
    }

    #[test]
    fn page_extent_follows_the_item_select_grid_formula() {
        assert_eq!(options_page_extent(100, 0x60, 4), 100 + 0x60 * 3);
        assert_eq!(options_page_extent(100, 0x64, 1), 100);
        assert_eq!(options_page_extent(100, 0x64, 0), 100);
    }

    #[test]
    fn decoded_pages_have_no_unmapped_placeholders_and_audio_has_five_volumes() {
        for page in OPTIONS_PAGES {
            assert!(
                OptionsSetting::page_settings(page)
                    .iter()
                    .all(|setting| *setting != OptionsSetting::Unmapped),
                "{page:?} still has unmapped rows"
            );
        }
        let audio = OptionsSetting::page_settings(OptionsPageKind::Audio);
        assert_eq!(
            audio,
            [
                OptionsSetting::MasterVolume,
                OptionsSetting::BgmVolume,
                OptionsSetting::SeVolume,
                OptionsSetting::VoiceVolume,
                OptionsSetting::SystemVolume,
            ]
        );
        assert!(!audio.contains(&OptionsSetting::SkipUnread));
        assert!(audio.iter().all(|setting| setting.kind() == OptionsControlKind::Slider));
        let mut config = config();
        assert!(OptionsSetting::MasterVolume.adjust(&mut config, -1));
        assert!(config.audio.master < crate::config::DEFAULT_VOLUME);
    }

    #[test]
    fn decoded_rows_adjust_live_config_and_persist() {
        let mut config = config();
        assert!(OptionsSetting::SystemVolume.adjust(&mut config, -1));
        assert_eq!(config.audio.system, 95);
        assert!(OptionsSetting::SystemVolume.adjust(&mut config, 1));
        assert_eq!(config.audio.system, 100);
        assert!(OptionsSetting::SystemVolume.adjust(&mut config, -1));
        assert_eq!(config.audio.system, 95);
        assert_eq!(OptionsSetting::SystemVolume.value_text(&config), "95");
        assert!(OptionsSetting::FontStyle.adjust(&mut config, 1));
        assert_eq!(config.options.font_style, "gothic2");
        assert!(OptionsSetting::ShortcutMenu.adjust(&mut config, 1));
        assert_eq!(config.options.shortcut_menu, "previously_read_only");
        assert!(OptionsSetting::TextSpeed.adjust(&mut config, 1));
        assert_eq!(config.options.text_speed, 1);
        assert!(OptionsSetting::TouchSkip.adjust(&mut config, 1));
        config.options.touch_skip = "skip".to_string();
        assert!(OptionsSetting::TouchText.adjust(&mut config, 1));
        assert_eq!(config.options.touch_skip, "disable");

        let text = config.write_text();
        let mut parsed = GlobalConfig::fallback();
        let issues = parsed.read_text(&text);
        assert!(issues.is_empty(), "config parse issues: {issues:?}");
        assert_eq!(parsed.audio.system, 95);
        assert_eq!(parsed.options.font_style, "gothic2");
        assert_eq!(parsed.options.shortcut_menu, "previously_read_only");
        assert_eq!(parsed.options.text_speed, 1);
    }

    #[test]
    fn decoded_row_kinds_cover_choice_toggle_slider_and_text() {
        assert_eq!(
            OptionsSetting::ShortcutMenu.kind(),
            OptionsControlKind::Choice
        );
        assert_eq!(
            OptionsSetting::ChoicesPosition.kind(),
            OptionsControlKind::Toggle
        );
        assert_eq!(
            OptionsSetting::WindowSize.kind(),
            OptionsControlKind::Slider
        );
        assert_eq!(OptionsSetting::TouchText.kind(), OptionsControlKind::Text);
        assert_eq!(OptionsSetting::KeyboardText.kind(), OptionsControlKind::Text);
        assert_eq!(OptionsSetting::MouseText.kind(), OptionsControlKind::Text);
    }

    #[test]
    fn config_win_rows_follow_the_recorded_stride_and_bounds() {
        assert_eq!(
            config_win_row_rect(0),
            Some(ConfigWinRect {
                x: 0,
                y: 0,
                width: 204,
                height: 70,
            })
        );
        assert_eq!(
            config_win_row_rect(3),
            Some(ConfigWinRect {
                x: 0,
                y: 210,
                width: 204,
                height: 70,
            })
        );
        assert_eq!(config_win_row_rect(63).map(|row| row.y), Some(63 * 70));
        assert_eq!(config_win_row_rect(64), None);
        assert_eq!(config_win_page_extent(0), 0);
        assert_eq!(config_win_page_extent(1), 70);
        assert_eq!(config_win_page_extent(5), 350);
    }
}



