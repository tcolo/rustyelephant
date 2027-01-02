//! The files of dictionaries: src/backend/tsearch/ts_utils.c and ts_locale.c
//! (PostgreSQL 19.0). Those that PostgreSQL installs are part of the program;
//! others are read from the directory tsearch_data of the database.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{code, PgError, PgResult};
use crate::pg_err;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Of a wrong configuration file
pub const CONFIG_FILE_ERROR: &str = "F0000";

macro_rules! installed {
    ($($name:literal)*) => {
        &[$(($name, include_str!(concat!("data/", $name)))),*]
    };
}

static INSTALLED: &[(&str, &str)] = installed! {
    "danish.stop" "dutch.stop" "english.stop" "finnish.stop" "french.stop" "german.stop" "hungarian.stop" "italian.stop"
    "nepali.stop" "norwegian.stop" "portuguese.stop" "russian.stop" "spanish.stop" "swedish.stop" "turkish.stop"
    "hunspell_sample.affix" "hunspell_sample_long.affix" "hunspell_sample_long.dict" "hunspell_sample_num.affix"
    "hunspell_sample_num.dict" "ispell_sample.affix" "ispell_sample.dict" "synonym_sample.syn" "thesaurus_sample.ths"
};

static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

/// The database's directory, whose tsearch_data has more files
pub fn set_directory(d: &std::path::Path) {
    let _ = DIRECTORY.set(d.join("tsearch_data"));
}

/// A file that is read line by line
pub struct File {
    path: String,
    text: Cow<'static, str>,
}

/// get_tsearch_config_filename() and tsearch_readline_begin(). `what` is for
/// the message
pub fn open(base: &str, extension: &str, what: &str) -> PgResult<File> {
    if !base.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_') {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid text search configuration file name \"{base}\"");
    }
    let name = format!("{base}.{extension}");
    let path = DIRECTORY.get().map_or_else(|| PathBuf::from("tsearch_data"), PathBuf::clone).join(&name);
    let path_text = path.display().to_string();
    let failed = |e: String| PgError::new(CONFIG_FILE_ERROR, format!("could not open {what} file \"{path_text}\": {e}"));
    let own = if DIRECTORY.get().is_some() { std::fs::read(&path) } else { Err(std::io::ErrorKind::NotFound.into()) };
    let text = match own {
        Ok(b) => String::from_utf8(b).map(Cow::Owned).map_err(|_| PgError::new("22021", "invalid byte sequence for encoding \"UTF8\"").with_context(format!("file \"{path_text}\"")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match INSTALLED.iter().find(|f| f.0 == name) {
            Some(f) => Cow::Borrowed(f.1),
            None => return Err(failed("No such file or directory".into())),
        },
        Err(e) => return Err(failed(e.to_string())),
    };
    Ok(File { path: path_text, text })
}

impl File {
    /// tsearch_readline(): each line, with its end
    pub fn lines(&self, mut f: impl FnMut(&str) -> PgResult<bool>) -> PgResult<()> {
        for (n, line) in self.text.split_inclusive('\n').enumerate() {
            match f(line) {
                Ok(true) => {}
                Ok(false) => break,
                // tsearch_readline_callback()
                Err(e) => return Err(e.with_context(format!("line {} of configuration file \"{}\": \"{line}\"", n + 1, self.path))),
            }
        }
        Ok(())
    }
}

/// isspace() of the C locale
pub fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t'..='\r')
}

/// StopList
#[derive(Default)]
pub struct StopList(HashSet<String>);

impl StopList {
    /// readstoplist()
    pub fn read(name: &str) -> PgResult<StopList> {
        let mut s = StopList::default();
        if !name.is_empty() {
            open(name, "stop", "stop-word")?.lines(|l| {
                let word = l.split(is_space).next().unwrap_or("");
                if !word.is_empty() {
                    s.0.insert(crate::adt::ctype::lower_default(word));
                }
                Ok(true)
            })?;
        }
        Ok(s)
    }

    pub fn has(&self, word: &str) -> bool {
        self.0.contains(word)
    }
}
