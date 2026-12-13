//! X11 clipboard support via xclip/xsel, plus an in-process fallback.
//!
//! Terminals are expected to set the CLIPBOARD and PRIMARY selections. Owning
//! an X11 selection directly would mean implementing the selection protocol
//! and an event loop; delegating to a tiny external tool is simpler and keeps
//! our memory footprint low. If neither tool is installed, copy/paste still
//! work inside ct through the internal buffer.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Clipboard,
    Primary,
}

#[derive(Clone, Copy)]
enum Tool {
    Xclip,
    Xsel,
}

pub struct Clipboard {
    tool: Option<Tool>,
    internal: Option<String>,
    owners: Vec<std::process::Child>,
}

impl Clipboard {
    pub fn new() -> Self {
        let tool = if std::env::var_os("DISPLAY").is_some() {
            if which("xclip").is_some() {
                Some(Tool::Xclip)
            } else if which("xsel").is_some() {
                Some(Tool::Xsel)
            } else {
                None
            }
        } else {
            None
        };
        Self {
            tool,
            internal: None,
            owners: Vec::new(),
        }
    }

    pub fn available(&self) -> bool {
        self.tool.is_some()
    }

    pub fn get(&self, kind: Kind) -> Option<String> {
        if let Some(tool) = self.tool {
            let mut cmd = Command::new(match tool {
                Tool::Xclip => "xclip",
                Tool::Xsel => "xsel",
            });
            match (tool, kind) {
                (Tool::Xclip, Kind::Clipboard) => {
                    cmd.args(["-selection", "clipboard", "-o"]);
                }
                (Tool::Xclip, Kind::Primary) => {
                    cmd.args(["-selection", "primary", "-o"]);
                }
                (Tool::Xsel, Kind::Clipboard) => {
                    cmd.args(["--clipboard", "--output"]);
                }
                (Tool::Xsel, Kind::Primary) => {
                    cmd.args(["--primary", "--output"]);
                }
            }
            cmd.stdin(Stdio::null());
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).into_owned();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
        self.internal.clone()
    }

    pub fn set(&mut self, text: &str, kind: Kind) {
        self.internal = Some(text.to_string());
        // Reap selection owners that lost the selection or exited.
        self.owners
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        let Some(tool) = self.tool else { return };
        let mut cmd = Command::new(match tool {
            Tool::Xclip => "xclip",
            Tool::Xsel => "xsel",
        });
        match (tool, kind) {
            (Tool::Xclip, Kind::Clipboard) => {
                cmd.args(["-selection", "clipboard", "-in"]);
            }
            (Tool::Xclip, Kind::Primary) => {
                cmd.args(["-selection", "primary", "-in"]);
            }
            (Tool::Xsel, Kind::Clipboard) => {
                cmd.args(["--clipboard", "--input"]);
            }
            (Tool::Xsel, Kind::Primary) => {
                cmd.args(["--primary", "--input"]);
            }
        }
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        // xclip keeps running as the selection owner; do not wait for it, but
        // remember the child so a later copy can reap it once it exits.
        if let Ok(mut child) = cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
                let _ = stdin.flush();
            }
            self.owners.push(child);
        }
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Read from a command into a string, with a sanity limit.
#[allow(dead_code)]
fn read_limited(mut r: impl Read, limit: usize) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while buf.len() < limit {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}
