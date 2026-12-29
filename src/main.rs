use evdev::{AttributeSet, EventType, InputEvent, KeyCode, LedCode, uinput::VirtualDevice};
use std::{
    collections::HashSet,
    f64::consts::PI,
    fs::{self, File},
    io::{Read, Write},
    process::{ChildStdin, Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

const RING: [&str; 6] = [
    "speech dispatcher module",
    "rate",
    "pitch",
    "volume",
    "language",
    "voice",
];
const RING2: [&str; 3] = ["character echo", "word echo", "punctuation level"];
const PUNCT: [&str; 4] = ["None", "Some", "Most", "All"];

enum Ev {
    Key(InputEvent),
    Leds(bool, bool),
}

#[derive(Clone, Copy)]
enum Motion {
    PrevLine,
    CurLine,
    NextLine,
    PrevWord,
    CurWord,
    NextWord,
    PrevChar,
    CurChar,
    NextChar,
}

#[derive(Clone, Copy)]
enum Act {
    Quit,
    Restart,
    Progress,
    Auto,
    Mute,
    Save,
    Ring(i32),
    Value(i32),
    Ring2(i32),
    Set(i32),
    Move(Motion),
}

fn action(key: KeyCode, shift: bool, ctrl: bool) -> Option<Act> {
    use Act::*;
    use Motion::*;
    if shift {
        return match key {
            KeyCode::KEY_Q => Some(Restart),
            KeyCode::KEY_P => Some(Progress),
            KeyCode::KEY_LEFT => Some(Ring2(-1)),
            KeyCode::KEY_RIGHT => Some(Ring2(1)),
            KeyCode::KEY_UP => Some(Set(1)),
            KeyCode::KEY_DOWN => Some(Set(-1)),
            _ => None,
        };
    }
    if ctrl {
        return (key == KeyCode::KEY_S).then_some(Save);
    }
    Some(match key {
        KeyCode::KEY_Q => Quit,
        KeyCode::KEY_S => Mute,
        KeyCode::KEY_ENTER => Auto,
        KeyCode::KEY_LEFT => Ring(-1),
        KeyCode::KEY_RIGHT => Ring(1),
        KeyCode::KEY_UP => Value(1),
        KeyCode::KEY_DOWN => Value(-1),
        KeyCode::KEY_U => Move(PrevLine),
        KeyCode::KEY_I => Move(CurLine),
        KeyCode::KEY_O => Move(NextLine),
        KeyCode::KEY_J => Move(PrevWord),
        KeyCode::KEY_K => Move(CurWord),
        KeyCode::KEY_L => Move(NextWord),
        KeyCode::KEY_M => Move(PrevChar),
        KeyCode::KEY_COMMA => Move(CurChar),
        KeyCode::KEY_DOT => Move(NextChar),
        _ => return None,
    })
}

struct Screen {
    rows: usize,
    cols: usize,
    cells: Vec<char>,
    x: usize,
    y: usize,
}

impl Screen {
    fn line(&self, r: usize) -> &[char] {
        &self.cells[r * self.cols..(r + 1) * self.cols]
    }

    fn row(&self, r: usize) -> String {
        self.line(r)
            .iter()
            .collect::<String>()
            .trim_end()
            .to_string()
    }
}

// Current VT contents: vcsa holds rows, cols, cursor x and y in a 4-byte header;
// vcsu holds one UTF-32 cell per character, with no header.
fn read_screen() -> Option<Screen> {
    let active = fs::read_to_string("/sys/devices/virtual/tty/tty0/active").ok()?;
    let n = active.trim().strip_prefix("tty")?;
    let mut head = [0u8; 4];
    File::open(format!("/dev/vcsa{n}"))
        .ok()?
        .read_exact(&mut head)
        .ok()?;
    let (rows, cols) = (head[0] as usize, head[1] as usize);
    if rows == 0 || cols == 0 {
        return None;
    }
    let mut data = vec![0u8; rows * cols * 4];
    File::open(format!("/dev/vcsu{n}"))
        .ok()?
        .read_exact(&mut data)
        .ok()?;
    let cells = data
        .chunks_exact(4)
        .map(|b| char::from_u32(u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(' '))
        .collect();
    Some(Screen {
        rows,
        cols,
        cells,
        x: head[2] as usize,
        y: head[3] as usize,
    })
}

// The one character typed since the last screen: the cursor advanced by one and
// only the cell it left changed. A space changes nothing visible, so a recent
// space key press stands in for it.
fn typed_char(prev: &Screen, s: &Screen, space_pressed: bool) -> Option<char> {
    if prev.rows != s.rows || prev.cols != s.cols || s.y != prev.y || s.x != prev.x + 1 {
        return None;
    }
    let idx = prev.y * prev.cols + prev.x;
    let diff: Vec<usize> = (0..s.cells.len())
        .filter(|&i| prev.cells[i] != s.cells[i])
        .collect();
    match diff.as_slice() {
        [] if space_pressed => Some(' '),
        [i] if *i == idx => Some(s.cells[idx]),
        _ => None,
    }
}

// Progress from a changed line: a percentage, a bar such as [#####   ], or n/m.
fn detect(t: &str) -> Option<f64> {
    if let Some(p) = t.find('%') {
        let head = &t[..p];
        let start = head
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_digit() || c == '.'))
            .map_or(0, |(i, c)| i + c.len_utf8());
        if let Ok(v) = head[start..].parse::<f64>() {
            if v <= 100.0 {
                return Some(v);
            }
        }
    }
    if let Some(a) = t.find('[') {
        if let Some(b) = t[a + 1..].find(']') {
            let inner = &t[a + 1..a + 1 + b];
            if !inner.is_empty() && inner.chars().all(|c| "#=>-. █▏▎▍▌▋▊▉░".contains(c))
            {
                let filled = inner.chars().filter(|c| "#=>█▏▎▍▌▋▊▉".contains(*c)).count();
                return Some(100.0 * filled as f64 / inner.chars().count() as f64);
            }
        }
    }
    for tok in t.split_whitespace() {
        if let Some((n, d)) = tok.split_once('/') {
            if let (Ok(n), Ok(d)) = (n.parse::<f64>(), d.parse::<f64>()) {
                if d > 0.0 && d <= 1000.0 && n <= d {
                    return Some(100.0 * n / d);
                }
            }
        }
    }
    None
}

// Review movement over the screen. Returns the new position and the text to speak,
// or None when the cursor cannot move that way (for example, no previous word).
fn navigate(s: &Screen, m: Motion, (r, c): (usize, usize)) -> Option<((usize, usize), String)> {
    let line = s.line(r);
    let on_space = line[c] == ' ';
    // Start and inclusive end of the word containing column i (i on a word character).
    let start = |i: usize| {
        (0..i)
            .rev()
            .take_while(|&k| line[k] != ' ')
            .last()
            .unwrap_or(i)
    };
    let end = |i: usize| {
        (i..line.len())
            .take_while(|&k| line[k] != ' ')
            .last()
            .unwrap_or(i)
    };
    let word = |a: usize| (a, line[a..=end(a)].iter().collect::<String>());
    match m {
        Motion::PrevLine => {
            let r = r.saturating_sub(1);
            Some(((r, 0), s.row(r)))
        }
        Motion::CurLine => Some(((r, c), s.row(r))),
        Motion::NextLine => {
            let r = (r + 1).min(s.rows - 1);
            Some(((r, 0), s.row(r)))
        }
        Motion::CurWord if on_space => Some(((r, c), char_text(' '))),
        Motion::CurWord => {
            let (a, t) = word(start(c));
            Some(((r, a), t))
        }
        Motion::PrevWord => {
            let mut i = if on_space { c } else { start(c) };
            while i > 0 && line[i - 1] == ' ' {
                i -= 1;
            }
            if i == 0 {
                return None;
            }
            let (a, t) = word(start(i - 1));
            Some(((r, a), t))
        }
        Motion::NextWord => {
            let mut i = if on_space { c } else { end(c) } + 1;
            while i < line.len() && line[i] == ' ' {
                i += 1;
            }
            if i >= line.len() {
                return None;
            }
            let (a, t) = word(i);
            Some(((r, a), t))
        }
        Motion::CurChar => Some(((r, c), char_text(line[c]))),
        Motion::PrevChar | Motion::NextChar => {
            let idx = r * s.cols + c;
            let next = match m {
                Motion::PrevChar => idx.checked_sub(1),
                _ => Some(idx + 1).filter(|&i| i < s.rows * s.cols),
            }?;
            Some(((next / s.cols, next % s.cols), char_text(s.cells[next])))
        }
    }
}

// Speech Dispatcher settings, in ring order: module, rate, pitch, volume, language, voice.
// An empty list entry means "leave it to Speech Dispatcher". Voices are shown
// only for the selected language.
struct Voice {
    ring: usize,
    nums: [i32; 3],
    punct: usize,
    sel: [usize; 3],
    modules: Vec<String>,
    langs: Vec<String>,
    voices: Vec<(String, String)>,
}

fn wrap(i: usize, dir: i32, n: usize) -> usize {
    (i as i32 + dir).rem_euclid(n.max(1) as i32) as usize
}

impl Voice {
    fn voice_list(&self) -> Vec<String> {
        let lang = self.langs.get(self.sel[1]).cloned().unwrap_or_default();
        self.voices
            .iter()
            .filter(|(n, l)| n.is_empty() || lang.is_empty() || *l == lang)
            .map(|(n, _)| n.clone())
            .collect()
    }

    fn value(&self) -> String {
        let pick = |list: &[String], i: usize| match list.get(i) {
            Some(s) if !s.is_empty() => s.clone(),
            _ => "default".into(),
        };
        match self.ring {
            0 => pick(&self.modules, self.sel[0]),
            1..=3 => self.nums[self.ring - 1].to_string(),
            4 => pick(&self.langs, self.sel[1]),
            _ => pick(&self.voice_list(), self.sel[2]),
        }
    }

    fn change(&mut self, dir: i32) {
        match self.ring {
            1..=3 => {
                let n = &mut self.nums[self.ring - 1];
                *n = (*n + 10 * dir).clamp(-100, 100);
            }
            0 => self.sel[0] = wrap(self.sel[0], dir, self.modules.len()),
            4 => {
                self.sel[1] = wrap(self.sel[1], dir, self.langs.len());
                self.sel[2] = 0;
            }
            _ => self.sel[2] = wrap(self.sel[2], dir, self.voice_list().len()),
        }
    }

    fn args(&self) -> Vec<String> {
        let mut a: Vec<String> = vec![
            "-r".into(),
            self.nums[0].to_string(),
            "-p".into(),
            self.nums[1].to_string(),
            "-i".into(),
            self.nums[2].to_string(),
            "-m".into(),
            PUNCT[self.punct].to_lowercase(),
        ];
        let picks = [
            ("-o", self.modules.get(self.sel[0]).cloned()),
            ("-l", self.langs.get(self.sel[1]).cloned()),
            ("-y", self.voice_list().get(self.sel[2]).cloned()),
        ];
        for (flag, value) in picks {
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                a.push(flag.into());
                a.push(v);
            }
        }
        a
    }
}

fn spd(args: &[&str]) -> String {
    // A stuck Speech Dispatcher must not keep rux from starting.
    Command::new("timeout")
        .args(["3", "spd-say"])
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn load_voice() -> Voice {
    let with_default = |v: Vec<String>| std::iter::once(String::new()).chain(v).collect::<Vec<_>>();
    let modules = spd(&["-O"])
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains(' '))
        .map(String::from)
        .collect();
    // Voice table: NAME LANGUAGE VARIANT, with a header line first. Names can
    // contain spaces, so the language is the second field from the right.
    let rows: Vec<(String, String)> = spd(&["-L"])
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() >= 3).then(|| (f[..f.len() - 2].join(" "), f[f.len() - 2].to_string()))
        })
        // Some rows print the language glued to the variant; drop them.
        .filter(|(_, lang)| {
            lang.len() <= 8 && lang.chars().all(|c| c.is_ascii_alphabetic() || c == '-')
        })
        .collect();
    let mut langs: Vec<String> = rows.iter().map(|r| r.1.clone()).collect();
    langs.sort();
    langs.dedup();
    let voices = std::iter::once((String::new(), String::new()))
        .chain(rows)
        .collect();
    Voice {
        ring: 0,
        nums: [0; 3],
        punct: 1,
        sel: [0; 3],
        modules: with_default(modules),
        langs: with_default(langs),
        voices,
    }
}

// Speech runs on one worker so messages keep their order. Each message cancels
// the one before it, so navigation always speaks the newest text.
fn speaker() -> Sender<(Vec<String>, String)> {
    let (tx, rx) = mpsc::channel::<(Vec<String>, String)>();
    thread::spawn(move || {
        for (args, text) in rx {
            let _ = Command::new("spd-say").arg("-C").status();
            let _ = Command::new("spd-say")
                .args(&args)
                .arg("--")
                .arg(&text)
                .status();
        }
    });
    tx
}

// Progress tones: 40 ms sine at 110 * 2^(p/25) Hz, streamed to aplay as raw PCM.
fn tone_stream() -> Option<ChildStdin> {
    Command::new("aplay")
        .args(["-q", "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "1"])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
        .and_then(|mut c| c.stdin.take())
}

// Settings are saved to settings.json in the folder rux is run from.
const SETTINGS: &str = "settings.json";

fn char_text(c: char) -> String {
    if c == ' ' {
        "espacio".into()
    } else {
        c.to_string()
    }
}

fn onoff(on: bool) -> &'static str {
    if on { "enabled" } else { "disabled" }
}

struct App {
    voice: Voice,
    speech: Sender<(Vec<String>, String)>,
    out: VirtualDevice,
    meta: bool,
    shift: bool,
    ctrl: bool,
    swallowed: HashSet<u16>,
    screen: Option<Screen>,
    review: (usize, usize),
    auto: bool,
    progress: bool,
    char_echo: bool,
    word_echo: bool,
    muted: bool,
    ring2: usize,
    pending: Option<f64>,
    space_at: Option<Instant>,
    tone: Option<ChildStdin>,
    tone_free: Instant,
    leds: Option<(bool, bool)>,
}

impl App {
    fn say(&self, text: &str) {
        if self.muted {
            return;
        }
        let _ = self.speech.send((self.voice.args(), text.to_string()));
    }

    fn key(&mut self, e: InputEvent) {
        let code = e.code();
        let v = e.value();
        let key = KeyCode(code);
        if key == KeyCode::KEY_LEFTMETA || key == KeyCode::KEY_RIGHTMETA {
            self.meta = v != 0;
            return;
        }
        if key == KeyCode::KEY_LEFTSHIFT || key == KeyCode::KEY_RIGHTSHIFT {
            self.shift = v != 0;
        }
        if key == KeyCode::KEY_LEFTCTRL || key == KeyCode::KEY_RIGHTCTRL {
            self.ctrl = v != 0;
        }
        if self.swallowed.contains(&code) {
            if v == 0 {
                self.swallowed.remove(&code);
            }
            return;
        }
        if v != 0 && self.meta {
            if let Some(a) = action(key, self.shift, self.ctrl) {
                self.swallowed.insert(code);
                self.act(a);
                return;
            }
        }
        if v == 1 && key == KeyCode::KEY_SPACE {
            self.space_at = Some(Instant::now());
        }
        let _ = self.out.emit(&[e]);
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Quit => std::process::exit(0),
            Act::Restart => {
                let exe = std::env::current_exe().unwrap_or_else(|_| "rux".into());
                // The child waits for this process to exit and release the keyboard.
                let _ = Command::new("sh")
                    .args(["-c", "sleep 1; exec \"$0\""])
                    .arg(exe)
                    .spawn();
                std::process::exit(0);
            }
            Act::Progress => {
                self.progress = !self.progress;
                self.pending = None;
                self.say(if self.progress {
                    "progress monitoring on"
                } else {
                    "progress monitoring off"
                });
            }
            Act::Auto => {
                self.auto = !self.auto;
                self.say(if self.auto {
                    "automatic reading on"
                } else {
                    "automatic reading off"
                });
            }
            Act::Mute => {
                if self.muted {
                    self.muted = false;
                    self.say("speech enabled");
                } else {
                    // Speak the notice first, then stay silent until toggled back.
                    self.say("speech disabled");
                    self.muted = true;
                }
            }
            Act::Save => {
                let msg = match self.save() {
                    Ok(()) => "settings saved",
                    Err(_) => "settings not saved",
                };
                self.say(msg);
            }
            Act::Ring(d) => {
                self.voice.ring = wrap(self.voice.ring, d, RING.len());
                self.say(&format!("{} {}", RING[self.voice.ring], self.voice.value()));
            }
            Act::Value(d) => {
                self.voice.change(d);
                self.say(&format!("{} {}", RING[self.voice.ring], self.voice.value()));
            }
            Act::Ring2(d) => {
                self.ring2 = wrap(self.ring2, d, RING2.len());
                let state = match self.ring2 {
                    0 => onoff(self.char_echo).to_string(),
                    1 => onoff(self.word_echo).to_string(),
                    _ => PUNCT[self.voice.punct].to_lowercase(),
                };
                self.say(&format!("{}, currently {}", RING2[self.ring2], state));
            }
            Act::Set(d) => match self.ring2 {
                0 => {
                    self.char_echo = d > 0;
                    self.say(if d > 0 { "Enabled" } else { "Disabled" });
                }
                1 => {
                    self.word_echo = d > 0;
                    self.say(if d > 0 { "Enabled" } else { "Disabled" });
                }
                _ => {
                    self.voice.punct = wrap(self.voice.punct, d, PUNCT.len());
                    self.say(PUNCT[self.voice.punct]);
                }
            },
            Act::Move(m) => self.motion(m),
        }
    }

    fn motion(&mut self, m: Motion) {
        let Some(s) = &self.screen else { return };
        let Some((pos, text)) = navigate(s, m, self.review) else {
            return;
        };
        self.review = pos;
        self.say(if text.trim().is_empty() {
            "vacío"
        } else {
            text.as_str()
        });
    }

    fn tick(&mut self) {
        let Some(s) = read_screen() else { return };
        let Some(prev) = self.screen.take() else {
            self.screen = Some(s);
            return;
        };
        if (s.x, s.y) != (prev.x, prev.y) {
            self.review = (s.y, s.x);
        }
        let changed = s.cells != prev.cells;
        let space = self
            .space_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(300));
        match typed_char(&prev, &s, space) {
            Some(ch) => {
                // Typing is echoed by the settings instead of autoread.
                self.space_at = None;
                let mut parts = Vec::new();
                if self.char_echo {
                    parts.push(char_text(ch));
                }
                if self.word_echo && ch == ' ' {
                    if let Some((_, word)) = navigate(&s, Motion::PrevWord, (prev.y, prev.x)) {
                        parts.push(word);
                    }
                }
                if !parts.is_empty() {
                    self.say(&parts.join(" "));
                }
            }
            None if changed && self.auto => {
                let old: HashSet<String> = (0..prev.rows).map(|r| prev.row(r)).collect();
                let fresh: Vec<String> = (0..s.rows)
                    .map(|r| s.row(r))
                    .filter(|t| !t.trim().is_empty() && !old.contains(t))
                    .collect();
                if !fresh.is_empty() {
                    self.say(&fresh.join(". "));
                }
            }
            None => {}
        }
        if changed && self.progress && prev.rows == s.rows && prev.cols == s.cols {
            for r in 0..s.rows {
                let now = s.row(r);
                if now != prev.row(r) {
                    if let Some(p) = detect(&now) {
                        self.pending = Some(p);
                    }
                }
            }
        }
        self.review = (
            self.review.0.min(s.rows.saturating_sub(1)),
            self.review.1.min(s.cols.saturating_sub(1)),
        );
        self.screen = Some(s);
    }

    // One tone at a time: a new tone waits until the previous 40 ms has played,
    // so the audio stream never builds a backlog.
    fn play_pending(&mut self) {
        let Some(p) = self.pending else { return };
        if Instant::now() < self.tone_free {
            return;
        }
        self.pending = None;
        let Some(out) = self.tone.as_mut() else {
            return;
        };
        let freq = 110.0 * 2f64.powf(p / 25.0);
        let n = 48000 * 40 / 1000;
        let mut buf = Vec::with_capacity(n * 2);
        for i in 0..n {
            let fade = (i.min(n - 1 - i) as f64 / 96.0).min(1.0);
            let v = (2.0 * PI * freq * i as f64 / 48000.0).sin() * 7000.0 * fade;
            buf.extend((v as i16).to_le_bytes());
        }
        if out.write_all(&buf).is_err() {
            self.tone = None;
        }
        self.tone_free = Instant::now() + Duration::from_millis(40);
    }

    fn leds(&mut self, num: bool, caps: bool) {
        if let Some((pn, pc)) = self.leds {
            if pn != num {
                self.say(if num { "Num Lock on" } else { "Num Lock off" });
            }
            if pc != caps {
                self.say(if caps {
                    "Caps Lock on"
                } else {
                    "Caps Lock off"
                });
            }
        }
        self.leds = Some((num, caps));
    }

    fn save(&self) -> std::io::Result<()> {
        let v = &self.voice;
        let pick = |list: &[String], i: usize| list.get(i).cloned().unwrap_or_default();
        let settings = serde_json::json!({
            "auto": self.auto,
            "progress": self.progress,
            "char_echo": self.char_echo,
            "word_echo": self.word_echo,
            "punctuation": v.punct,
            "rate": v.nums[0],
            "pitch": v.nums[1],
            "volume": v.nums[2],
            "module": pick(&v.modules, v.sel[0]),
            "language": pick(&v.langs, v.sel[1]),
            "voice": pick(&v.voice_list(), v.sel[2]),
        });
        fs::write(SETTINGS, serde_json::to_string_pretty(&settings)?)
    }

    fn load(&mut self) {
        let Some(json) = fs::read_to_string(SETTINGS)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        else {
            return;
        };
        let flag = |k: &str, default: bool| json[k].as_bool().unwrap_or(default);
        self.auto = flag("auto", self.auto);
        self.progress = flag("progress", self.progress);
        self.char_echo = flag("char_echo", self.char_echo);
        self.word_echo = flag("word_echo", self.word_echo);
        let v = &mut self.voice;
        if let Some(p) = json["punctuation"]
            .as_u64()
            .map(|p| p as usize)
            .filter(|&p| p < PUNCT.len())
        {
            v.punct = p;
        }
        for (i, k) in ["rate", "pitch", "volume"].iter().enumerate() {
            if let Some(n) = json[*k].as_i64() {
                v.nums[i] = (n as i32).clamp(-100, 100);
            }
        }
        // Names are stored, not indexes, so a list that changed still finds the name or falls back to default.
        let pos = |list: &[String], k: &str| {
            json[k]
                .as_str()
                .and_then(|name| list.iter().position(|x| x == name))
                .unwrap_or(0)
        };
        v.sel[0] = pos(&v.modules, "module");
        v.sel[1] = pos(&v.langs, "language");
        let voice = pos(&v.voice_list(), "voice");
        v.sel[2] = voice;
    }
}

fn main() {
    let mut keys = AttributeSet::<KeyCode>::new();
    for k in 0..=0x2ff {
        keys.insert(KeyCode(k));
    }
    let (tx, rx) = mpsc::channel::<Ev>();
    let mut found = false;
    for (_, mut dev) in evdev::enumerate() {
        let is_keyboard = dev
            .supported_keys()
            .is_some_and(|k| k.contains(KeyCode::KEY_A) && k.contains(KeyCode::KEY_ENTER));
        if !is_keyboard || dev.grab().is_err() {
            continue;
        }
        found = true;
        let tx = tx.clone();
        thread::spawn(move || {
            loop {
                let events: Vec<InputEvent> = match dev.fetch_events() {
                    Ok(it) => it.filter(|e| e.event_type() == EventType::KEY).collect(),
                    Err(_) => return,
                };
                for e in events {
                    if tx.send(Ev::Key(e)).is_err() {
                        return;
                    }
                }
                if let Ok(led) = dev.get_led_state() {
                    if tx
                        .send(Ev::Leds(
                            led.contains(LedCode::LED_NUML),
                            led.contains(LedCode::LED_CAPSL),
                        ))
                        .is_err()
                    {
                        return;
                    }
                }
            }
        });
    }
    if !found {
        eprintln!("rux: no keyboard found, or permission denied (run as root)");
        std::process::exit(1);
    }
    let out = VirtualDevice::builder()
        .and_then(|b| b.name("rux keyboard").with_keys(&keys))
        .and_then(|b| b.build())
        .expect("create virtual keyboard");

    let mut app = App {
        voice: load_voice(),
        speech: speaker(),
        out,
        meta: false,
        shift: false,
        ctrl: false,
        swallowed: HashSet::new(),
        screen: None,
        review: (0, 0),
        auto: true,
        progress: true,
        char_echo: true,
        word_echo: false,
        muted: false,
        ring2: 0,
        pending: None,
        space_at: None,
        tone: tone_stream(),
        tone_free: Instant::now(),
        leds: None,
    };
    app.load();
    app.say("rux");

    let mut last = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Ev::Key(e)) => app.key(e),
            Ok(Ev::Leds(n, c)) => app.leds(n, c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last.elapsed() >= Duration::from_millis(50) {
            app.tick();
            last = Instant::now();
        }
        app.play_pending();
    }
}
