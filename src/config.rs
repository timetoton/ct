//! Configuration: defaults, kitty theme import, `ct.conf`, CLI flags.
//!
//! There is intentionally no toml/serde dependency: a terminal should start in
//! a few milliseconds and use as little memory as possible.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn packed(self) -> u32 {
        ((self.0 as u32) << 16) | ((self.1 as u32) << 8) | self.2 as u32
    }

    pub fn parse(s: &str) -> Option<Rgb> {
        let s = s.trim().trim_start_matches('#');
        match s.len() {
            3 => {
                let r = u8::from_str_radix(&s[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&s[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&s[2..3], 16).ok()? * 17;
                Some(Rgb(r, g, b))
            }
            6 => {
                let r = u8::from_str_radix(&s[0..2], 16).ok()?;
                let g = u8::from_str_radix(&s[2..4], 16).ok()?;
                let b = u8::from_str_radix(&s[4..6], 16).ok()?;
                Some(Rgb(r, g, b))
            }
            _ => None,
        }
    }

    pub fn mix(self, other: Rgb, t: f32) -> Rgb {
        let t = t.clamp(0.0, 1.0);
        let f = |a: u8, b: u8| (a as f32 * (1.0 - t) + b as f32 * t).round() as u8;
        Rgb(f(self.0, other.0), f(self.1, other.1), f(self.2, other.2))
    }
}

#[derive(Clone)]
pub struct Theme {
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Rgb,
    pub selection_fg: Rgb,
    pub selection_bg: Rgb,
    pub scrollbar_track: Rgb,
    pub scrollbar_thumb: Rgb,
    pub palette: [Rgb; 16],
}

impl Theme {
    fn dark() -> Self {
        // Catppuccin-ish default; replaced by the user's kitty theme if found.
        Self {
            fg: Rgb(0xcd, 0xd6, 0xf4),
            bg: Rgb(0x1e, 0x1e, 0x2e),
            cursor: Rgb(0xf5, 0xe0, 0xdc),
            selection_fg: Rgb(0xcd, 0xd6, 0xf4),
            selection_bg: Rgb(0x58, 0x5b, 0x70),
            scrollbar_track: Rgb(0x1e, 0x1e, 0x2e),
            scrollbar_thumb: Rgb(0x58, 0x5b, 0x70),
            palette: [
                Rgb(0x45, 0x47, 0x5a),
                Rgb(0xf3, 0x8b, 0xa8),
                Rgb(0xa6, 0xe3, 0xa1),
                Rgb(0xf9, 0xe2, 0xaf),
                Rgb(0x89, 0xb4, 0xfa),
                Rgb(0xf5, 0xc2, 0xe7),
                Rgb(0x94, 0xe2, 0xd5),
                Rgb(0xba, 0xc2, 0xde),
                Rgb(0x58, 0x5b, 0x70),
                Rgb(0xf3, 0x8b, 0xa8),
                Rgb(0xa6, 0xe3, 0xa1),
                Rgb(0xf9, 0xe2, 0xaf),
                Rgb(0x89, 0xb4, 0xfa),
                Rgb(0xf5, 0xc2, 0xe7),
                Rgb(0x94, 0xe2, 0xd5),
                Rgb(0xa6, 0xad, 0xc8),
            ],
        }
    }
}

pub struct Config {
    pub font_path: PathBuf,
    pub font_size: f32,
    pub scrollback: usize,
    pub shell: Vec<String>,
    pub padding: f32,
    pub theme: Theme,
}

impl Config {
    fn default() -> Self {
        Self {
            font_path: PathBuf::new(),
            font_size: 14.0,
            scrollback: 2000,
            shell: Vec::new(),
            padding: 6.0,
            theme: Theme::dark(),
        }
    }

    pub fn font_data(&self) -> std::io::Result<Vec<u8>> {
        std::fs::read(&self.font_path)
    }

    fn apply(&mut self, key: &str, value: &str) {
        match key {
            "font" | "font_path" => {
                let p = expand_home(value);
                if p.is_file() {
                    self.font_path = p;
                }
            }
            "font_family" => {
                if let Some(p) = find_font(value) {
                    self.font_path = p;
                }
            }
            "font_size" => {
                if let Ok(v) = value.parse::<f32>() {
                    self.font_size = v.clamp(4.0, 96.0);
                }
            }
            "scrollback" | "scrollback_lines" => {
                if let Ok(v) = value.parse::<usize>() {
                    self.scrollback = v.min(100_000);
                }
            }
            "shell" => {
                let parts: Vec<String> = value.split_whitespace().map(str::to_string).collect();
                if !parts.is_empty() {
                    self.shell = parts;
                }
            }
            "padding" => {
                if let Ok(v) = value.parse::<f32>() {
                    self.padding = v.clamp(0.0, 64.0);
                }
            }
            "background" | "background_color" => {
                if let Some(c) = Rgb::parse(value) {
                    self.theme.bg = c;
                    self.theme.scrollbar_track = c.mix(self.theme.fg, 0.06);
                }
            }
            "foreground" | "foreground_color" => {
                if let Some(c) = Rgb::parse(value) {
                    self.theme.fg = c;
                    self.theme.scrollbar_track = self.theme.bg.mix(c, 0.06);
                }
            }
            "cursor" | "cursor_color" => {
                if let Some(c) = Rgb::parse(value) {
                    self.theme.cursor = c;
                }
            }
            "selection_foreground" => {
                if let Some(c) = Rgb::parse(value) {
                    self.theme.selection_fg = c;
                }
            }
            "selection_background" => {
                if let Some(c) = Rgb::parse(value) {
                    self.theme.selection_bg = c;
                }
            }
            "scrollbar_thumb" => {
                if let Some(c) = Rgb::parse(value) {
                    self.theme.scrollbar_thumb = c;
                }
            }
            "scrollbar_track" => {
                if let Some(c) = Rgb::parse(value) {
                    self.theme.scrollbar_track = c;
                }
            }
            _ => {
                if let Some(idx) = key
                    .strip_prefix("color")
                    .and_then(|n| n.parse::<usize>().ok())
                {
                    if idx < 16 {
                        if let Some(c) = Rgb::parse(value) {
                            self.theme.palette[idx] = c;
                        }
                    }
                }
            }
        }
    }
}

fn expand_home(s: &str) -> PathBuf {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(s)
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn config_dir() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(x));
    }
    home().map(|h| h.join(".config"))
}

fn find_font(family: &str) -> Option<PathBuf> {
    // fc-match is the most reliable way to resolve family names. It is tiny
    // and only runs once at startup.
    let out = std::process::Command::new("fc-match")
        .arg("-f")
        .arg("%{file}")
        .arg(family)
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            let p = PathBuf::from(&s);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn font_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(h) = home() {
        out.push(h.join(".fonts/JetBrainsMono-Regular.ttf"));
        out.push(h.join(".local/share/fonts/JetBrainsMono-Regular.ttf"));
    }
    for p in [
        "/usr/share/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/truetype/jetbrains/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
    ] {
        out.push(PathBuf::from(p));
    }
    out
}

fn resolve_font(cfg: &mut Config) {
    if !cfg.font_path.as_os_str().is_empty() && cfg.font_path.is_file() {
        return;
    }
    if let Some(p) = find_font("JetBrains Mono").or_else(|| find_font("monospace")) {
        cfg.font_path = p;
        return;
    }
    if let Some(p) = font_candidates().into_iter().find(|p| p.is_file()) {
        cfg.font_path = p;
        return;
    }
    // Last resort: let the user pick.
    cfg.font_path = PathBuf::from("/usr/share/fonts/TTF/DejaVuSansMono.ttf");
}

/// Parse simple `key value` or `key = value` lines. Both kitty's config
/// format and our own config format are accepted, which lets us pull the
/// color scheme straight out of an existing kitty install.
fn parse_file(cfg: &mut Config, path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let (key, value) = if let Some((k, v)) = line.split_once('=') {
            (k.trim(), v.trim())
        } else {
            let mut it = line.splitn(2, char::is_whitespace);
            match (it.next(), it.next()) {
                (Some(k), Some(v)) => (k.trim(), v.trim()),
                _ => continue,
            }
        };
        // Strip trailing comments ("value # note") without eating "#rrggbb".
        let value = match value.find(" #") {
            Some(i) => value[..i].trim(),
            None => value,
        };
        cfg.apply(key, value);
    }
}

pub struct Args {
    pub config: Option<PathBuf>,
    pub font: Option<PathBuf>,
    pub size: Option<f32>,
    pub scrollback: Option<usize>,
    pub padding: Option<f32>,
    pub command: Option<Vec<String>>,
    pub help: bool,
    pub version: bool,
}

pub fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        config: None,
        font: None,
        size: None,
        scrollback: None,
        padding: None,
        command: None,
        help: false,
        version: false,
    };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => args.help = true,
            "-V" | "--version" => args.version = true,
            "--config" => {
                args.config = Some(expand_home(&it.next().ok_or("--config needs a path")?))
            }
            "--font" => args.font = Some(expand_home(&it.next().ok_or("--font needs a path")?)),
            "--size" => {
                let v = it.next().ok_or("--size needs a number")?;
                args.size = Some(v.parse().map_err(|_| "invalid --size")?);
            }
            "--scrollback" => {
                let v = it.next().ok_or("--scrollback needs a number")?;
                args.scrollback = Some(v.parse().map_err(|_| "invalid --scrollback")?);
            }
            "--padding" => {
                let v = it.next().ok_or("--padding needs a number")?;
                args.padding = Some(v.parse().map_err(|_| "invalid --padding")?);
            }
            "-e" => {
                let cmd: Vec<String> = it.collect();
                if cmd.is_empty() {
                    return Err("-e needs a command".into());
                }
                args.command = Some(cmd);
                break;
            }
            "--" => {
                let cmd: Vec<String> = it.collect();
                if !cmd.is_empty() {
                    args.command = Some(cmd);
                }
                break;
            }
            other => {
                // Like kitty: `ct command args...` is treated as -e.
                let mut cmd = vec![other.to_string()];
                cmd.extend(it);
                args.command = Some(cmd);
                break;
            }
        }
    }
    Ok(args)
}

pub fn load(args: &Args) -> Config {
    let mut cfg = Config::default();

    // Inherit colors from kitty if the user has a theme configured. This
    // makes ct look at home immediately, without any extra setup.
    if let Some(dir) = config_dir() {
        let kitty_theme = dir.join("kitty/current-theme.conf");
        let kitty_conf = dir.join("kitty/kitty.conf");
        if kitty_theme.is_file() {
            parse_file(&mut cfg, &kitty_theme);
        } else if kitty_conf.is_file() {
            parse_file(&mut cfg, &kitty_conf);
        }
    }

    if let Some(path) = args
        .config
        .clone()
        .or_else(|| config_dir().map(|d| d.join("ct/ct.conf")))
    {
        if path.is_file() {
            parse_file(&mut cfg, &path);
        }
    }

    if let Some(f) = &args.font {
        cfg.font_path = f.clone();
    }
    if let Some(s) = args.size {
        cfg.font_size = s.clamp(4.0, 96.0);
    }
    if let Some(s) = args.scrollback {
        cfg.scrollback = s.min(100_000);
    }
    if let Some(p) = args.padding {
        cfg.padding = p.clamp(0.0, 64.0);
    }
    if let Some(cmd) = &args.command {
        cfg.shell = cmd.clone();
    }

    resolve_font(&mut cfg);

    if cfg.shell.is_empty() {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let name = Path::new(&shell)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut cmd = vec![shell];
        if matches!(
            name.as_str(),
            "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "mksh"
        ) {
            cmd.push("-l".to_string());
        }
        cfg.shell = cmd;
    }

    // Ensure the scrollbar has sane colors even with custom themes.
    if cfg.theme.scrollbar_track == cfg.theme.bg {
        cfg.theme.scrollbar_track = cfg.theme.bg.mix(cfg.theme.fg, 0.06);
    }

    cfg
}
