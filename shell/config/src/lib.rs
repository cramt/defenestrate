//! shell.json: the shell's COSMIC settings, which dfnstrate writes next to
//! the shell's exe from the config's `cosmic` (cli/src/cosmic.rs, where each
//! one is described under its cosmic-comp name) and the shell reads at
//! startup (shell/src/settings.rs). Every type parses only what the shell can
//! do, so a file the shell would have to second-guess doesn't parse at all.

use std::fmt;
use std::num::{NonZeroU8, NonZeroU32};

use serde::{Deserialize, Serialize};

pub const FILE: &str = "shell.json";

/// The shell has nine workspaces, as COSMIC's keys 1–9 reach.
pub const WORKSPACES: usize = 9;

/// With the choices made: no flag that only means something next to
/// another one.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub autotile: bool,
    pub autotile_behavior: TileBehavior,
    pub focus_follows_cursor: Option<FocusFollowsCursor>,
    pub cursor_follows_focus: bool,
    pub activation_policy: ActivationPolicy,
    pub gaps: Gaps,
    pub active_hint: Option<ActiveHint>,
    pub shortcuts: Vec<Shortcut>,
    /// COSMIC's custom tiling exceptions, the enabled ones: windows that
    /// float although they'd tile.
    pub tiling_exceptions: Vec<TilingException>,
    /// Not COSMIC's: the config's `displays`.
    pub displays: Vec<DisplayMode>,
    /// COSMIC's Mode is_dark: Windows' dark mode.
    pub dark: bool,
    /// Not COSMIC's: the config's `autostart`, command lines run once per
    /// logon after what explorer would start.
    pub autostart: Vec<String>,
    /// Not COSMIC's: the config's `defaultApps`.
    #[serde(default)]
    pub default_apps: Vec<DefaultApp>,
    /// Not COSMIC's: the config's `panels`, bars along a monitor's edge.
    /// None is no bar at all and tiles get the whole monitor, so a file
    /// without them is written and read as it was before there were any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panels: Vec<Panel>,
}

impl Default for Settings {
    /// cosmic-comp's and COSMIC's dark theme's own defaults.
    fn default() -> Self {
        Settings {
            autotile: false,
            autotile_behavior: TileBehavior::Global,
            focus_follows_cursor: None,
            cursor_follows_focus: false,
            activation_policy: ActivationPolicy::Focus,
            gaps: Gaps { outer: 0, inner: 8 },
            // COSMIC's default accent, #63b1e4, as the drop preview has it.
            active_hint: Some(ActiveHint { thickness: NonZeroU8::new(3).expect("not 0"), colour: [0x63, 0xB1, 0xE4] }),
            shortcuts: Vec::new(),
            tiling_exceptions: Vec::new(),
            displays: Vec::new(),
            dark: true,
            autostart: Vec::new(),
            default_apps: Vec::new(),
            panels: Vec::new(),
        }
    }
}

impl Settings {
    pub fn parse(json: &str) -> Result<Settings, String> {
        serde_json::from_str(json).map_err(|e| e.to_string())
    }

    /// The shortcut bound to exactly these keys, if the config has one.
    pub fn shortcut(&self, keys: Keys) -> Option<&Action> {
        self.shortcuts.iter().find(|s| s.keys == keys).map(|s| &s.action)
    }
}

/// What Super+Y (ToggleTiling) toggles.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileBehavior {
    /// Every workspace at once.
    Global,
    /// The one being shown; `autotile` only decides how new ones start.
    PerWorkspace,
}

/// What a window raising itself gets (xdg-activation in COSMIC).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationPolicy {
    /// Its workspace is switched to and it gets focus.
    Focus,
    /// Focus if it's on the workspace being shown, else it's marked urgent.
    FocusIfActiveWorkspace,
    /// Only ever marked urgent.
    Urgent,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FocusFollowsCursor {
    /// Milliseconds the pointer has to stay over a window before it gets focus.
    pub delay_ms: u64,
}

/// In pixels at 100% scale, as cosmic-comp lays them out: `outer` around
/// the whole tiling, `inner` around each tile, halved (rounding down) on
/// sides that face another tile.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Gaps {
    pub outer: u16,
    pub inner: u16,
}

/// The focus border; no border at all is no `ActiveHint`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ActiveHint {
    /// Pixels at 100% scale.
    pub thickness: NonZeroU8,
    pub colour: [u8; 3],
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Shortcut {
    pub keys: Keys,
    pub action: Action,
}

/// Exactly these modifiers, and one key as a Windows virtual-key code.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Keys {
    #[serde(rename = "super")]
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub vk: u8,
}

impl fmt::Display for Keys {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (on, name) in [(self.logo, "Super+"), (self.ctrl, "Ctrl+"), (self.alt, "Alt+"), (self.shift, "Shift+")] {
            if on {
                f.write_str(name)?;
            }
        }
        write!(f, "vk {:#04x}", self.vk)
    }
}

/// COSMIC's shortcut actions (cosmic-settings-config's `Action`), the ones
/// the shell has.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// No binding: the keys go to Windows and the focused app.
    Disable,
    /// A command line, started in the user's home as Windows parses it
    /// (CreateProcess), not split by a shell.
    Spawn(CommandLine),
    System(System),
    Close,
    Maximize,
    ToggleTiling,
    ToggleWindowFloating,
    ToggleOrientation,
    /// A window becomes a stack of one, a stack windows again, and a
    /// selected group one stack.
    ToggleStacking,
    /// Held: Focus picks another window meanwhile, and letting go swaps
    /// the two.
    SwapWindow,
    Focus(FocusDirection),
    Move(Direction),
    Workspace(WorkspaceNumber),
    /// The window goes there, and so do you (the shell has no SendTo*).
    MoveToWorkspace(WorkspaceNumber),
    NextWorkspace,
    PreviousWorkspace,
    MoveToNextWorkspace,
    MoveToPreviousWorkspace,
    /// Focus the monitor that way.
    SwitchOutput(Direction),
    MoveToOutput(Direction),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum System {
    AppLibrary,
    HomeFolder,
    Launcher,
    LockScreen,
    LogOut,
    Terminal,
    Mute,
    VolumeLower,
    VolumeRaise,
    PlayPause,
    PlayNext,
    PlayPrev,
    /// The Snipping Tool's region overlay.
    Screenshot,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Where Focus goes: to a neighbour, or `Out` to select the stack or group
/// around what has focus, and `In` back again.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusDirection {
    Left,
    Right,
    Up,
    Down,
    In,
    Out,
}

/// 1 to `WORKSPACES`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(try_from = "u8")]
pub struct WorkspaceNumber(u8);

impl TryFrom<u8> for WorkspaceNumber {
    type Error = String;
    fn try_from(n: u8) -> Result<Self, String> {
        if (1..=WORKSPACES).contains(&n.into()) { Ok(Self(n)) } else { Err(format!("workspace {n}: the shell has workspaces 1 to {WORKSPACES}")) }
    }
}

impl WorkspaceNumber {
    /// Counted from 0.
    pub fn index(self) -> usize {
        usize::from(self.0) - 1
    }
}

/// Non-empty, one line.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "String")]
pub struct CommandLine(String);

impl TryFrom<String> for CommandLine {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if s.trim().is_empty() || s.chars().any(char::is_control) {
            Err(format!("{s:?} isn't a command line (non-empty, one line)"))
        } else {
            Ok(Self(s))
        }
    }
}

impl CommandLine {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Floats windows whose app ID and title both match, as COSMIC's
/// `tiling_exception_custom` does: unanchored regexes, so "" matches
/// anything. The app ID is the exe's name without `.exe`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TilingException {
    pub appid: Pattern,
    pub title: Pattern,
}

impl TilingException {
    pub fn new(appid: &str, title: &str) -> Result<Self, String> {
        Ok(TilingException { appid: appid.to_owned().try_into()?, title: title.to_owned().try_into()? })
    }

    pub fn matches(&self, app: &str, title: &str) -> bool {
        self.appid.0.is_match(app) && self.title.0.is_match(title)
    }
}

/// A regex as the shell's regex-lite reads it.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(try_from = "String", into = "String")]
pub struct Pattern(regex_lite::Regex);

impl TryFrom<String> for Pattern {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        regex_lite::Regex::new(&s).map(Pattern).map_err(|e| format!("{s:?}: {e}"))
    }
}

impl From<Pattern> for String {
    fn from(p: Pattern) -> String {
        p.0.as_str().to_owned()
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl Eq for Pattern {}

/// One monitor's mode. The monitor is matched by the model name and serial
/// in its EDID: the last two words of the name Linux compositors give it
/// ("Philips Consumer Electronics Company 49M2C8900 AU42447000108"), unlike
/// Windows' connector numbering, which changes when monitors come and go.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DisplayMode {
    pub model: EdidText,
    /// Only needed to tell apart two monitors of the same model.
    pub serial: Option<EdidText>,
    pub width: NonZeroU32,
    pub height: NonZeroU32,
    /// Hz; the nearest whole one the monitor offers, which is all Windows has.
    pub refresh: Refresh,
}

/// An EDID text descriptor's text: at most 13 bytes, compared trimmed of
/// its padding.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(try_from = "String", into = "String")]
pub struct EdidText(String);

impl TryFrom<String> for EdidText {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if (1..=13).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic() || b == b' ') && s.trim() == s {
            Ok(EdidText(s))
        } else {
            Err(format!("{s:?} isn't EDID text (1-13 printable ASCII characters, no padding)"))
        }
    }
}

impl From<EdidText> for String {
    fn from(t: EdidText) -> String {
        t.0
    }
}

impl EdidText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EdidText {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Hz, finite and above 0.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(try_from = "f64", into = "f64")]
pub struct Refresh(f64);

impl TryFrom<f64> for Refresh {
    type Error = String;
    fn try_from(hz: f64) -> Result<Self, String> {
        if hz.is_finite() && hz > 0.0 { Ok(Refresh(hz)) } else { Err(format!("{hz} isn't a refresh rate")) }
    }
}

impl From<Refresh> for f64 {
    fn from(r: Refresh) -> f64 {
        r.0
    }
}

impl Refresh {
    pub fn hz(self) -> f64 {
        self.0
    }
}

/// A file extension (".html") or URL scheme ("https") and the ProgId it
/// should open with.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DefaultApp {
    pub id: String,
    pub prog_id: String,
}

/// A bar along one edge of a monitor, as a KDE Plasma panel is: where, how
/// thick, and which widgets in which order. Its strip is taken from the
/// tiling and the work area, so tiles and maximized windows stop at it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    pub edge: Edge,
    /// Thickness, in pixels at 100% scale.
    #[serde(default = "PanelSize::default")]
    pub size: PanelSize,
    /// Hidden to a sliver along the edge until the pointer touches it, and
    /// then over the windows; only the sliver is kept free of tiles.
    #[serde(default)]
    pub autohide: bool,
    #[serde(default)]
    pub monitors: Monitors,
    /// Along the bar: left to right, or top to bottom on a side edge.
    pub widgets: Vec<Widget>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

impl Edge {
    /// Its widgets go left to right rather than top to bottom.
    pub fn horizontal(self) -> bool {
        matches!(self, Edge::Top | Edge::Bottom)
    }
}

/// 16 to 256 pixels at 100% scale: thinner can't fit a line of text,
/// thicker would leave little monitor to tile.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(try_from = "u16", into = "u16")]
pub struct PanelSize(u16);

impl PanelSize {
    pub const MIN: u16 = 16;
    pub const MAX: u16 = 256;

    pub fn px(self) -> u16 {
        self.0
    }
}

impl Default for PanelSize {
    /// About KDE's default panel height at 100%.
    fn default() -> Self {
        PanelSize(36)
    }
}

impl TryFrom<u16> for PanelSize {
    type Error = String;
    fn try_from(px: u16) -> Result<Self, String> {
        if (Self::MIN..=Self::MAX).contains(&px) {
            Ok(PanelSize(px))
        } else {
            Err(format!("panel size {px}: from {} to {} pixels", Self::MIN, Self::MAX))
        }
    }
}

impl From<PanelSize> for u16 {
    fn from(s: PanelSize) -> u16 {
        s.0
    }
}

/// Which monitors get the bar.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub enum Monitors {
    /// One on each.
    #[default]
    All,
    /// Windows' primary monitor.
    Primary,
    /// The monitor whose EDID has this model name, and serial if given,
    /// as `displays` matches them.
    Display {
        model: EdidText,
        #[serde(default)]
        serial: Option<EdidText>,
    },
}

/// What a bar shows. Only what the shell draws: a widget it doesn't have
/// fails the build rather than leaving a gap on the machine.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Widget {
    /// That monitor's workspaces with windows on them, and the one shown;
    /// a click switches to it.
    Workspaces,
    /// The windows on that monitor's shown workspace, minimized ones too,
    /// in the order they came. A click focuses one, or minimizes it if it
    /// has focus already, as COSMIC's app list does. Takes a share of the
    /// room left, as a spacer does.
    TaskList,
    Clock { format: ClockFormat },
    /// Previous, play/pause and next, for whatever is playing (the media
    /// session the media keys go to).
    MediaControls,
    /// Empty room, taking a share of what's left after the other widgets.
    Spacer,
}

impl Widget {
    /// Grows to fill the room left over, rather than being as long as what
    /// it shows.
    pub fn fills(&self) -> bool {
        matches!(self, Widget::TaskList | Widget::Spacer)
    }
}

/// strftime's spelling, the parts of it the clock has: %H %I %M %S %p
/// (hours, minutes, seconds, AM/PM), %a %A %b %B (English day and month
/// names, short and long), %d %e %m %y %Y (day, month, year) and %%.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct ClockFormat(String);

impl TryFrom<String> for ClockFormat {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if s.is_empty() || s.chars().any(char::is_control) {
            return Err(format!("clock format {s:?}: non-empty, one line"));
        }
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '%' {
                match chars.next() {
                    Some('H' | 'I' | 'M' | 'S' | 'p' | 'a' | 'A' | 'b' | 'B' | 'd' | 'e' | 'm' | 'y' | 'Y' | '%') => {}
                    Some(x) => return Err(format!("clock format {s:?}: no %{x} (has %H %I %M %S %p %a %A %b %B %d %e %m %y %Y %%)")),
                    None => return Err(format!("clock format {s:?}: ends in a lone %")),
                }
            }
        }
        Ok(ClockFormat(s))
    }
}

impl From<ClockFormat> for String {
    fn from(f: ClockFormat) -> String {
        f.0
    }
}

/// A local time, as Windows' SYSTEMTIME has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    pub year: u16,
    /// 1 to 12.
    pub month: u16,
    pub day: u16,
    /// 0 is Sunday.
    pub weekday: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl ClockFormat {
    pub fn format(&self, t: Time) -> String {
        const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
        const MONTHS: [&str; 12] =
            ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
        let day = DAYS[usize::from(t.weekday) % 7];
        let month = MONTHS[usize::from(t.month).saturating_sub(1) % 12];
        let twelve = match t.hour % 12 {
            0 => 12,
            h => h,
        };
        let mut out = String::new();
        let mut chars = self.0.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            // Checked when parsed: every % has one of these after it.
            match chars.next() {
                Some('H') => out += &format!("{:02}", t.hour),
                Some('I') => out += &format!("{twelve:02}"),
                Some('M') => out += &format!("{:02}", t.minute),
                Some('S') => out += &format!("{:02}", t.second),
                Some('p') => out += if t.hour < 12 { "AM" } else { "PM" },
                Some('a') => out += &day[..3],
                Some('A') => out += day,
                Some('b') => out += &month[..3],
                Some('B') => out += month,
                Some('d') => out += &format!("{:02}", t.day),
                Some('e') => out += &format!("{:>2}", t.day),
                Some('m') => out += &format!("{:02}", t.month),
                Some('y') => out += &format!("{:02}", t.year % 100),
                Some('Y') => out += &t.year.to_string(),
                _ => out.push('%'),
            }
        }
        out
    }

    /// Whether it shows seconds, so needs redrawing every second rather
    /// than every minute.
    pub fn has_seconds(&self) -> bool {
        self.0.split("%%").any(|part| part.contains("%S"))
    }
}

