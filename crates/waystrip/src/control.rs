//! The QML control socket protocol (docs/architecture.md, "QML control
//! socket"): newline-delimited JSON. Pure; the event loop lives in `main`.

use std::collections::BTreeSet;

use serde::Deserialize;
use waystrip_proto::BacklightLevel;

use crate::keys;

/// Longest accepted request line, newline excluded.
pub const MAX_LINE: usize = 1024;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Key {
        key: String,
        #[serde(default)]
        modifiers: Vec<String>,
        #[serde(default)]
        action: Action,
    },
    Backlight {
        level: BacklightLevel,
    },
}

#[derive(Debug, Default, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    #[default]
    Tap,
    Press,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Key { code: u16, pressed: bool },
    Backlight(BacklightLevel),
}

/// Keys one connection holds down, released when it goes away.
#[derive(Debug, Default)]
pub struct Held(BTreeSet<u16>);

impl Held {
    pub fn release_all(&mut self) -> Vec<Effect> {
        let released = std::mem::take(&mut self.0);
        released
            .into_iter()
            .rev()
            .map(|code| Effect::Key {
                code,
                pressed: false,
            })
            .collect()
    }

    /// Forget without releasing (`waystripd` already released everything).
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

fn code(name: &str) -> Result<u16, String> {
    // waystripd never sends SysRq.
    if name.eq_ignore_ascii_case("SYSRQ") {
        return Err("SYSRQ is not allowed".into());
    }
    keys::code(name).ok_or_else(|| format!("unknown key {name:?}"))
}

/// Turns one request line into effects. `display` is whether the Touch Bar
/// is ours right now; requests are refused otherwise, as `waystripd` would
/// ignore them.
pub fn handle_line(line: &str, held: &mut Held, display: bool) -> Result<Vec<Effect>, String> {
    let request: Request =
        serde_json::from_str(line).map_err(|error| format!("bad request: {error}"))?;
    let (key, modifiers, action) = match request {
        Request::Backlight { .. } if !display => {
            return Err("display not active, backlight unchanged".into())
        }
        Request::Backlight { level } => return Ok(vec![Effect::Backlight(level)]),
        Request::Key {
            key,
            modifiers,
            action,
        } => (key, modifiers, action),
    };
    let key = code(&key)?;
    let modifiers = modifiers
        .iter()
        .map(|name| code(name))
        .collect::<Result<Vec<_>, _>>()?;
    if !display {
        return Err("display not active, key dropped".into());
    }
    let press = |code| Effect::Key {
        code,
        pressed: true,
    };
    let release = |code| Effect::Key {
        code,
        pressed: false,
    };
    let mut effects = Vec::new();
    if action != Action::Release {
        effects.extend(modifiers.iter().copied().map(press));
        effects.push(press(key));
    }
    if action != Action::Press {
        effects.push(release(key));
        effects.extend(modifiers.iter().rev().copied().map(release));
    }
    for effect in &effects {
        if let Effect::Key { code, pressed } = *effect {
            if pressed {
                held.0.insert(code);
            } else {
                held.0.remove(&code);
            }
        }
    }
    Ok(effects)
}

pub fn state_line(fn_pressed: bool, display: bool) -> String {
    format!("{{\"type\":\"state\",\"fn\":{fn_pressed},\"display\":{display}}}\n")
}

pub fn error_line(message: &str) -> String {
    let message = serde_json::Value::from(message);
    format!("{{\"type\":\"error\",\"message\":{message}}}\n")
}

/// Splits a byte stream into lines of at most [`MAX_LINE`] bytes.
#[derive(Default)]
pub struct LineBuffer(Vec<u8>);

#[derive(Debug, PartialEq)]
pub struct LineTooLong;

impl LineBuffer {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, LineTooLong> {
        self.0.extend_from_slice(bytes);
        let mut lines = Vec::new();
        while let Some(end) = self.0.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.0.drain(..=end).collect();
            if line.len() - 1 > MAX_LINE {
                return Err(LineTooLong);
            }
            let line = String::from_utf8_lossy(&line[..end]).trim().to_string();
            if !line.is_empty() {
                lines.push(line);
            }
        }
        if self.0.len() > MAX_LINE {
            return Err(LineTooLong);
        }
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u16, pressed: bool) -> Effect {
        Effect::Key { code, pressed }
    }

    #[test]
    fn tap_wraps_modifiers_around_the_key() {
        let mut held = Held::default();
        let effects = handle_line(
            r#"{"type":"key","key":"C","modifiers":["LEFTCTRL","LEFTSHIFT"]}"#,
            &mut held,
            true,
        )
        .unwrap();
        assert_eq!(
            effects,
            vec![
                key(29, true),
                key(42, true),
                key(46, true),
                key(46, false),
                key(42, false),
                key(29, false)
            ]
        );
        assert!(held.release_all().is_empty());
    }

    #[test]
    fn press_holds_until_release_or_disconnect() {
        let mut held = Held::default();
        let effects = handle_line(
            r#"{"type":"key","key":"VOLUMEUP","action":"press"}"#,
            &mut held,
            true,
        )
        .unwrap();
        assert_eq!(effects, vec![key(115, true)]);
        assert_eq!(held.release_all(), vec![key(115, false)]);

        handle_line(
            r#"{"type":"key","key":"F1","action":"press","modifiers":["LEFTALT"]}"#,
            &mut held,
            true,
        )
        .unwrap();
        let effects = handle_line(
            r#"{"type":"key","key":"F1","action":"release","modifiers":["LEFTALT"]}"#,
            &mut held,
            true,
        )
        .unwrap();
        assert_eq!(effects, vec![key(59, false), key(56, false)]);
        assert!(held.release_all().is_empty());
    }

    #[test]
    fn errors() {
        let mut held = Held::default();
        assert_eq!(
            handle_line(r#"{"type":"key","key":"F99"}"#, &mut held, true),
            Err("unknown key \"F99\"".into())
        );
        assert!(handle_line(
            r#"{"type":"key","key":"F1","modifiers":["NOPE"]}"#,
            &mut held,
            true
        )
        .is_err());
        assert!(handle_line(
            r#"{"type":"key","key":"F1","action":"hold"}"#,
            &mut held,
            true
        )
        .is_err());
        assert!(handle_line(r#"{"type":"jump"}"#, &mut held, true).is_err());
        assert!(handle_line("not json", &mut held, true).is_err());
        let inactive = handle_line(r#"{"type":"key","key":"F1"}"#, &mut held, false).unwrap_err();
        assert!(inactive.contains("not active"));
    }

    #[test]
    fn backlight_needs_the_display() {
        let mut held = Held::default();
        let line = r#"{"type":"backlight","level":"dim"}"#;
        assert!(handle_line(line, &mut held, false).is_err());
        let effects = handle_line(line, &mut held, true).unwrap();
        assert_eq!(effects, vec![Effect::Backlight(BacklightLevel::Dim)]);
    }

    #[test]
    fn messages() {
        assert_eq!(
            state_line(true, false),
            "{\"type\":\"state\",\"fn\":true,\"display\":false}\n"
        );
        let error: serde_json::Value = serde_json::from_str(&error_line("x \"y\"")).unwrap();
        assert_eq!(error["message"], "x \"y\"");
    }

    #[test]
    fn line_buffer_splits_and_limits() {
        let mut buffer = LineBuffer::default();
        assert_eq!(
            buffer.push(b"{\"a\":1}\n\n{\"b\"").unwrap(),
            vec!["{\"a\":1}"]
        );
        assert_eq!(buffer.push(b":2}\r\n").unwrap(), vec!["{\"b\":2}"]);
        assert_eq!(
            buffer.push(&[b'x'; MAX_LINE]).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(buffer.push(b"x"), Err(LineTooLong));
        let mut buffer = LineBuffer::default();
        let mut long = vec![b'x'; MAX_LINE + 1];
        long.push(b'\n');
        assert_eq!(buffer.push(&long), Err(LineTooLong));
    }
}
