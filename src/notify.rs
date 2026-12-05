//! Telling a person when an unattended run needs them.
//!
//! A scheduled refresh reports through its exit code and its log, and both
//! are read by nobody until something has already gone wrong: a server that
//! exited 4 twice a week for two months, every time saying exactly which
//! login had lapsed, was found by someone reading a journal for another
//! reason. The point of a schedule is that nobody has to look; the point of
//! this is that nobody has to look *and* still hears about it.
//!
//! The protocol is ntfy's: an HTTP POST whose body is the message, with
//! `Title`, `Priority` and `Tags` headers. That is ntfy.sh, a self-hosted
//! ntfy, and anything else that takes a plain POST.
//!
//! It is sent with `curl`, which ships with Windows 10 and later, macOS and
//! every Linux this runs on, rather than with an HTTP stack compiled into a
//! tool that holds credentials. Nothing it sends is a secret: the message is
//! rendered like any other output, by `ui::render`.

use std::io::Write;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;
use crate::error::CcredError;
use crate::paths::Paths;

/// Where notices go.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyConfig {
    /// The full URL, topic included. Shown only as [`describe`] has it: on a
    /// public ntfy server the topic is the only thing keeping strangers out,
    /// and an `?auth=` parameter is a credential outright.
    pub url: String,
}

/// One notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub title: String,
    pub body: String,
    /// ntfy's scale: 1 is min, 3 default, 5 urgent.
    pub priority: u8,
}

pub fn load(paths: &Paths) -> crate::Result<Option<NotifyConfig>> {
    let path = paths.notify_config();
    match std::fs::read(&path) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|source| CcredError::Json { path, source }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(CcredError::Io { path, source }),
    }
}

pub fn save(paths: &Paths, config: &NotifyConfig) -> crate::Result<()> {
    validate_url(&config.url)?;
    let path = paths.notify_config();
    let bytes = serde_json::to_vec_pretty(config).map_err(|source| CcredError::Json {
        path: path.clone(),
        source,
    })?;
    write_atomic(&path, &bytes, true)
}

/// Stop sending. Returns whether anything was configured.
pub fn clear(paths: &Paths) -> crate::Result<bool> {
    let path = paths.notify_config();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(CcredError::Io { path, source }),
    }
}

/// An `http(s)://` URL with no whitespace in it. Anything else is a typo
/// that would otherwise surface twice a week as a failed send nobody sees.
pub fn validate_url(url: &str) -> crate::Result<()> {
    let ok = (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() > "https://".len()
        && !url.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok {
        Ok(())
    } else {
        Err(CcredError::UnsafeWrite(
            "a notification URL starts with https:// or http:// and has no spaces in it".into(),
        ))
    }
}

/// The part of a URL that is safe to print: its scheme and host.
pub fn describe(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        // A `user:password@` prefix is a credential too.
        .rsplit('@')
        .next()
        .unwrap_or_default();
    if scheme.is_empty() {
        host.to_string()
    } else {
        format!("{scheme}://{host}")
    }
}

/// This machine's name, for telling notices from several machines apart.
pub fn host_name() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    if let Ok(name) = std::fs::read_to_string("/etc/hostname")
        && !name.trim().is_empty()
    {
        return name.trim().to_string();
    }
    Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "this machine".to_string())
}

/// Send one notice. The error is a sentence of our own, never curl's
/// output, which could quote the URL and with it the topic.
pub fn send(config: &NotifyConfig, message: &Message) -> Result<(), String> {
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    // Headers are one line each, and ASCII, which is what the project's
    // output already is.
    let header = |name: &str, value: &str| {
        let clean: String = value
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        format!("{name}: {clean}")
    };
    let mut child = Command::new(curl)
        .args(["-fsS", "--max-time", "20", "-X", "POST"])
        .arg("-H")
        .arg(header("Title", &message.title))
        .arg("-H")
        .arg(header(
            "Priority",
            &message.priority.clamp(1, 5).to_string(),
        ))
        .arg("-H")
        .arg(header("Tags", "key"))
        .args(["--data-binary", "@-"])
        .arg(&config.url)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("`{curl}` is not installed"),
            _ => format!("`{curl}` could not be started"),
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(message.body.as_bytes());
    }
    let status = child
        .wait()
        .map_err(|_| format!("`{curl}` did not finish"))?;
    match status.code() {
        Some(0) => Ok(()),
        Some(6) => Err("the notification server's name could not be resolved".into()),
        Some(7) => Err("the notification server could not be reached".into()),
        Some(22) => Err("the notification server refused the notice".into()),
        Some(28) => Err("the notification server did not answer in time".into()),
        Some(code) => Err(format!("`{curl}` exited with code {code}")),
        None => Err(format!("`{curl}` was stopped")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_scheme_and_host_are_ever_shown() {
        assert_eq!(
            describe("https://ntfy.example.com/secret-topic?auth=abc"),
            "https://ntfy.example.com"
        );
        assert_eq!(
            describe("https://user:pw@ntfy.example.com/t"),
            "https://ntfy.example.com"
        );
        assert_eq!(describe("http://10.0.0.1:8080/t"), "http://10.0.0.1:8080");
    }

    #[test]
    fn a_url_must_look_like_one() {
        assert!(validate_url("https://ntfy.sh/x").is_ok());
        assert!(validate_url("http://host/x").is_ok());
        for bad in ["ntfy.sh/x", "https://", "https://a b/c", "ftp://x/y", ""] {
            assert!(validate_url(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn config_round_trips_and_clears() {
        let home = tempfile::TempDir::new().unwrap();
        let paths = Paths::with_overrides(home.path().to_path_buf(), None, None);
        assert!(load(&paths).unwrap().is_none());
        save(
            &paths,
            &NotifyConfig {
                url: "https://ntfy.sh/topic".into(),
            },
        )
        .unwrap();
        assert_eq!(load(&paths).unwrap().unwrap().url, "https://ntfy.sh/topic");
        assert!(clear(&paths).unwrap());
        assert!(!clear(&paths).unwrap());
    }

    #[test]
    fn a_bad_url_is_never_saved() {
        let home = tempfile::TempDir::new().unwrap();
        let paths = Paths::with_overrides(home.path().to_path_buf(), None, None);
        assert!(save(&paths, &NotifyConfig { url: "nope".into() }).is_err());
        assert!(load(&paths).unwrap().is_none());
    }
}
