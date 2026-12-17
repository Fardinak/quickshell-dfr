//! `$XDG_CONFIG_HOME/waystrip/config.toml` and the choice of shell.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Replaces the QML lookup: an argv list, or a string run by `sh -c`.
    pub command: Option<Command>,
    /// Extra environment for the shell; overrides our defaults.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Command {
    Argv(Vec<String>),
    Shell(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShellChoice {
    pub argv: Vec<String>,
    /// Human-readable origin, for logs.
    pub origin: String,
    /// The packaged default rather than something the user configured.
    pub is_default: bool,
}

pub struct Dirs {
    pub config_home: PathBuf,
    /// `/usr/share/waystrip`, overridable for tests and development.
    pub data_dir: PathBuf,
}

impl Dirs {
    pub fn from_env() -> Dirs {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
            });
        let data_dir = std::env::var_os("WAYSTRIP_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/share/waystrip"));
        Dirs {
            config_home,
            data_dir,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_home.join("waystrip/config.toml")
    }
}

pub fn load(path: &Path) -> Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).with_context(|| format!("{}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error).with_context(|| format!("{}", path.display())),
    }
}

pub fn parse(text: &str) -> Result<Config> {
    Ok(toml::from_str(text)?)
}

/// First match of the lookup order in docs/architecture.md.
pub fn choose_shell(
    config: &Config,
    dirs: &Dirs,
    exists: impl Fn(&Path) -> bool,
) -> Option<ShellChoice> {
    let config_file = dirs.config_file();
    match &config.command {
        Some(Command::Argv(argv)) if !argv.is_empty() => {
            return Some(ShellChoice {
                argv: argv.clone(),
                origin: format!("command in {}", config_file.display()),
                is_default: false,
            })
        }
        Some(Command::Shell(line)) if !line.trim().is_empty() => {
            return Some(ShellChoice {
                argv: vec!["sh".into(), "-c".into(), line.clone()],
                origin: format!("command in {}", config_file.display()),
                is_default: false,
            })
        }
        _ => {}
    }
    let candidates = [
        (dirs.config_home.join("waystrip/touchbar.qml"), false),
        (
            dirs.config_home.join("quickshell/touchbar/shell.qml"),
            false,
        ),
        (dirs.data_dir.join("touchbar/shell.qml"), true),
    ];
    candidates
        .into_iter()
        .find(|(path, _)| exists(path))
        .map(|(path, is_default)| ShellChoice {
            argv: vec!["quickshell".into(), "-p".into(), path.display().to_string()],
            origin: path.display().to_string(),
            is_default,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> Dirs {
        Dirs {
            config_home: "/home/u/.config".into(),
            data_dir: "/usr/share/waystrip".into(),
        }
    }

    fn argv(choice: Option<ShellChoice>) -> Vec<String> {
        choice.unwrap().argv
    }

    #[test]
    fn parses_command_forms_and_env() {
        let config =
            parse("command = [\"foo\", \"--bar\"]\n[env]\nQT_QUICK_BACKEND = \"opengl\"\n")
                .unwrap();
        assert_eq!(
            config.command,
            Some(Command::Argv(vec!["foo".into(), "--bar".into()]))
        );
        assert_eq!(config.env["QT_QUICK_BACKEND"], "opengl");
        let config = parse("command = \"foo | bar\"").unwrap();
        assert_eq!(
            argv(choose_shell(&config, &dirs(), |_| false)),
            ["sh", "-c", "foo | bar"]
        );
        assert!(parse("comand = []").is_err());
        assert_eq!(parse("").unwrap(), Config::default());
    }

    #[test]
    fn command_wins_over_files() {
        let config = Config {
            command: Some(Command::Argv(vec!["x".into()])),
            ..Default::default()
        };
        let choice = choose_shell(&config, &dirs(), |_| true).unwrap();
        assert_eq!(choice.argv, ["x"]);
        assert!(!choice.is_default);
    }

    #[test]
    fn lookup_order() {
        let config = Config::default();
        let only = |wanted: &'static str| move |path: &Path| path == Path::new(wanted);
        assert_eq!(
            argv(choose_shell(&config, &dirs(), |_| true)),
            ["quickshell", "-p", "/home/u/.config/waystrip/touchbar.qml"]
        );
        let choice = choose_shell(
            &config,
            &dirs(),
            only("/home/u/.config/quickshell/touchbar/shell.qml"),
        )
        .unwrap();
        assert_eq!(
            choice.argv[2],
            "/home/u/.config/quickshell/touchbar/shell.qml"
        );
        assert!(!choice.is_default);
        let choice = choose_shell(
            &config,
            &dirs(),
            only("/usr/share/waystrip/touchbar/shell.qml"),
        )
        .unwrap();
        assert!(choice.is_default);
        assert_eq!(choose_shell(&config, &dirs(), |_| false), None);
    }

    #[test]
    fn empty_command_falls_back_to_lookup() {
        let config = parse("command = []").unwrap();
        assert!(choose_shell(&config, &dirs(), |_| true).unwrap().argv[2].ends_with("touchbar.qml"));
    }
}
