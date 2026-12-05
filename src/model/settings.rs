//! Patching Claude Code's `settings.json`.
//!
//! The one key that is ours is `env.CLAUDE_CODE_OAUTH_TOKEN`. Claude Code
//! applies the `env` block of its user settings to every session it starts,
//! and that variable outranks the login in `.credentials.json` -- measured
//! with 2.1.337: `claude auth status` reports `authMethod: "oauth_token"`
//! with the variable set there and nowhere else. So a long-lived token
//! written here reaches every `claude` on the machine, however it is started:
//! a shell, an editor, a terminal multiplexer, a scheduled job.
//!
//! Everything else in the file is someone else's -- permissions, hooks,
//! the status line, other variables -- so, as with `.claude.json`, it is
//! patched as an opaque tree and never regenerated.

use std::path::Path;

use serde_json::{Map, Value};

use crate::atomic::write_atomic;
use crate::error::CcredError;
use crate::redact::Secret;

/// The variable Claude Code reads a long-lived OAuth token from.
pub const TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// A loaded `settings.json`, kept as an opaque tree.
#[derive(Debug, Clone)]
pub struct SettingsDoc {
    root: Value,
    /// Top-level key count when loaded, used as a corruption guard on write.
    loaded_key_count: usize,
    /// Whether the file was there at all. An absent file reads as `{}`.
    existed: bool,
    /// Whether the file ended in a newline, so a rewrite leaves it as found.
    trailing_newline: bool,
    /// `env` was removed because the token was the last thing in it, which
    /// is the one shrink the key-count guard must allow.
    dropped_env: bool,
}

impl SettingsDoc {
    /// Read the file, or start from `{}` when there is none.
    pub fn load(path: &Path) -> crate::Result<Self> {
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::empty(false)),
            Err(source) => {
                return Err(CcredError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        // See `store::without_bom`: a Windows editor may have left one here.
        let raw = crate::store::without_bom(raw);
        if let Some(e) = crate::store::encoding_error(&raw, path) {
            return Err(e);
        }
        // An empty file is what an editor that was closed without saving
        // leaves behind. Claude Code treats it as no settings; so do we.
        if raw.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::empty(true));
        }
        let root: Value = serde_json::from_slice(&raw).map_err(|source| CcredError::Json {
            path: path.to_path_buf(),
            source,
        })?;
        let Some(obj) = root.as_object() else {
            return Err(CcredError::UnsafeWrite(format!(
                "{} is not a JSON object; fix or remove it first",
                path.display()
            )));
        };
        Ok(SettingsDoc {
            loaded_key_count: obj.len(),
            root,
            existed: true,
            trailing_newline: raw.last() == Some(&b'\n'),
            dropped_env: false,
        })
    }

    fn empty(existed: bool) -> Self {
        SettingsDoc {
            root: Value::Object(Map::new()),
            loaded_key_count: 0,
            existed,
            // What Claude Code itself writes, so a file created here looks
            // like one it created.
            trailing_newline: true,
            dropped_env: false,
        }
    }

    pub fn existed(&self) -> bool {
        self.existed
    }

    /// The long-lived token the settings put in force, if any.
    ///
    /// Anything that is not a non-blank string is no token at all: Claude
    /// Code reads environment values as strings, and a blank one is the
    /// `jq -e` trap this project exists to avoid.
    pub fn env_token(&self) -> Option<Secret> {
        let value = self.root.get("env")?.get(TOKEN_ENV)?;
        if !value.is_string() {
            return None;
        }
        serde_json::from_value::<Secret>(value.clone())
            .ok()
            .filter(|s| !s.is_blank())
    }

    /// Put `token` in force for every session started from now on.
    pub fn set_env_token(&mut self, token: &Secret) -> crate::Result<()> {
        let obj = self.root.as_object_mut().ok_or_else(|| {
            CcredError::UnsafeWrite("`settings.json` is not a JSON object".into())
        })?;
        let env = obj
            .entry("env")
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(env) = env.as_object_mut() else {
            return Err(CcredError::UnsafeWrite(
                "`env` in settings.json is not an object; fix it by hand first".into(),
            ));
        };
        // Serialised, not exposed: `Secret` is transparent to serde, so this
        // is the token as a JSON string without a third call to `expose`.
        let value = serde_json::to_value(token).map_err(|source| CcredError::Json {
            path: std::path::PathBuf::from("settings.json"),
            source,
        })?;
        env.insert(TOKEN_ENV.to_string(), value);
        Ok(())
    }

    /// Take the token out again. Returns whether there was one.
    ///
    /// An `env` block left empty by this goes too: it was most likely made
    /// for the token, and `"env": {}` is noise in a file people read.
    pub fn remove_env_token(&mut self) -> bool {
        let Some(obj) = self.root.as_object_mut() else {
            return false;
        };
        let Some(env) = obj.get_mut("env").and_then(Value::as_object_mut) else {
            return false;
        };
        let removed = env.shift_remove(TOKEN_ENV).is_some();
        if removed && env.is_empty() {
            obj.shift_remove("env");
            self.dropped_env = true;
        }
        removed
    }

    /// Write back atomically, refusing an implausible shrink.
    ///
    /// Private (0600 on Unix) once it holds a token, because then it holds a
    /// credential. Claude Code reads the file either way.
    pub fn save_atomic(&self, path: &Path) -> crate::Result<()> {
        let now = self.root.as_object().map(|o| o.len()).unwrap_or(0);
        let allowed = self
            .loaded_key_count
            .saturating_sub(usize::from(self.dropped_env));
        if now < allowed {
            return Err(CcredError::UnsafeWrite(format!(
                "refusing to write {}: top-level keys dropped from {} to {}",
                path.display(),
                self.loaded_key_count,
                now
            )));
        }
        let mut bytes =
            serde_json::to_vec_pretty(&self.root).map_err(|source| CcredError::Json {
                path: path.to_path_buf(),
                source,
            })?;
        if self.trailing_newline {
            bytes.push(b'\n');
        }
        write_atomic(path, &bytes, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "sk-ant-oat01-SETTINGSSENTINEL00000000000000000000000000000";

    fn doc_from(text: &str) -> (tempfile::TempDir, std::path::PathBuf, SettingsDoc) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, text).unwrap();
        let doc = SettingsDoc::load(&path).unwrap();
        (dir, path, doc)
    }

    #[test]
    fn an_absent_file_reads_as_no_settings() {
        let dir = tempfile::TempDir::new().unwrap();
        let doc = SettingsDoc::load(&dir.path().join("settings.json")).unwrap();
        assert!(!doc.existed());
        assert!(doc.env_token().is_none());
    }

    #[test]
    fn setting_the_token_keeps_every_other_key_in_its_place() {
        let (_dir, path, mut doc) = doc_from(
            r#"{
  "permissions": {"allow": ["Bash(ls)"]},
  "env": {"FOO": "bar"},
  "statusLine": {"type": "command", "command": "x"}
}"#,
        );
        doc.set_env_token(&Secret::new(TOKEN)).unwrap();
        doc.save_atomic(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let back: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back["env"]["FOO"], "bar");
        assert_eq!(back["env"][TOKEN_ENV], TOKEN);
        assert_eq!(back["permissions"]["allow"][0], "Bash(ls)");
        let keys: Vec<_> = back.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["permissions", "env", "statusLine"], "order moved");
        // The original had no trailing newline, so neither does the rewrite.
        assert!(!text.ends_with('\n'));
    }

    #[test]
    fn the_token_reads_back_and_a_blank_one_is_none() {
        let (_dir, _path, doc) = doc_from(&format!(r#"{{"env":{{"{TOKEN_ENV}":"{TOKEN}"}}}}"#));
        assert_eq!(doc.env_token(), Some(Secret::new(TOKEN)));

        let (_dir, _path, doc) = doc_from(&format!(r#"{{"env":{{"{TOKEN_ENV}":"  "}}}}"#));
        assert!(doc.env_token().is_none(), "a blank value is no token");

        let (_dir, _path, doc) = doc_from(&format!(r#"{{"env":{{"{TOKEN_ENV}":42}}}}"#));
        assert!(doc.env_token().is_none(), "a number is no token");
    }

    #[test]
    fn removing_the_last_variable_removes_the_env_block_too() {
        let (_dir, path, mut doc) = doc_from(&format!(
            "{{\n  \"model\": \"opus\",\n  \"env\": {{\"{TOKEN_ENV}\": \"{TOKEN}\"}}\n}}\n"
        ));
        assert!(doc.remove_env_token());
        doc.save_atomic(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let back: Value = serde_json::from_str(&text).unwrap();
        assert!(back.get("env").is_none(), "{text}");
        assert_eq!(back["model"], "opus");
        assert!(text.ends_with('\n'), "the trailing newline was lost");
    }

    #[test]
    fn removing_keeps_the_other_variables() {
        let (_dir, path, mut doc) = doc_from(&format!(
            r#"{{"env":{{"A":"1","{TOKEN_ENV}":"{TOKEN}","B":"2"}}}}"#
        ));
        assert!(doc.remove_env_token());
        doc.save_atomic(&path).unwrap();
        let back: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let keys: Vec<_> = back["env"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["A", "B"]);
    }

    #[test]
    fn removing_when_there_is_nothing_to_remove_says_so() {
        let (_dir, _path, mut doc) = doc_from(r#"{"env":{"A":"1"}}"#);
        assert!(!doc.remove_env_token());
    }

    #[test]
    fn an_env_that_is_not_an_object_is_refused_not_overwritten() {
        let (_dir, _path, mut doc) = doc_from(r#"{"env":"nonsense"}"#);
        assert!(doc.set_env_token(&Secret::new(TOKEN)).is_err());
    }

    #[test]
    fn a_file_that_is_not_an_object_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "[1,2]").unwrap();
        assert!(SettingsDoc::load(&path).is_err());
    }

    #[test]
    fn an_empty_file_counts_as_no_settings() {
        let (_dir, _path, doc) = doc_from("  \n");
        assert!(doc.existed());
        assert!(doc.env_token().is_none());
    }

    #[test]
    fn debug_of_a_loaded_document_is_not_how_the_token_leaks() {
        // The tree is a plain `Value`, so `Debug` of the document would print
        // the token. Nothing renders it -- this pins that nothing should.
        let (_dir, _path, doc) = doc_from(&format!(r#"{{"env":{{"{TOKEN_ENV}":"{TOKEN}"}}}}"#));
        let token = doc.env_token().unwrap();
        assert!(!format!("{token:?}").contains("SETTINGSSENTINEL"));
    }
}
