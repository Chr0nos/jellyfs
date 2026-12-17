//! Reading the password: from `--password-file`, or from stdin (prompt without
//! echo on a terminal, first line silently on a pipe). The password is wrapped
//! in a [`SecretString`] as soon as it is read.

use std::fs;
use std::io::{self, BufRead, IsTerminal};
use std::path::Path;

use secrecy::SecretString;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PasswordError {
    #[error("cannot read password file {path}: {source}")]
    File { path: String, source: io::Error },
    #[error("cannot read password from the terminal: {0}")]
    Terminal(io::Error),
    #[error("cannot read password from stdin: {0}")]
    Stdin(io::Error),
    #[error(
        "no password: stdin is empty and not a terminal; use --password-file or pipe the password on stdin"
    )]
    Missing,
}

/// Read the password from `file` if given, otherwise from stdin.
pub fn read_password(
    file: Option<&Path>,
    username: &str,
    host: &str,
) -> Result<SecretString, PasswordError> {
    match file {
        Some(path) => from_file(path),
        None => from_stdin(username, host),
    }
}

/// First line of `path`, trailing newline removed. On Unix, warns if group or
/// others have any access to the file.
pub fn from_file(path: &Path) -> Result<SecretString, PasswordError> {
    let file_err = |source| PasswordError::File {
        path: path.display().to_string(),
        source,
    };
    let meta = fs::metadata(path).map_err(file_err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use tracing::warn;
        if is_insecure_mode(meta.permissions().mode()) {
            warn!(
                path = %path.display(),
                mode = format!("{:04o}", meta.permissions().mode() & 0o7777),
                "password file is accessible by other users; use chmod 600"
            );
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    let file = fs::File::open(path).map_err(file_err)?;
    match first_line(io::BufReader::new(file)).map_err(file_err)? {
        Some(pw) => Ok(pw),
        None => Ok(SecretString::from(String::new())),
    }
}

fn from_stdin(username: &str, host: &str) -> Result<SecretString, PasswordError> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        let prompt = format!("Password for {username}@{host}: ");
        // The default rpassword prompt goes to /dev/tty; the spec wants stderr.
        let config = rpassword::ConfigBuilder::new()
            .output_writer(io::stderr())
            .build();
        rpassword::prompt_password_with_config(prompt, config)
            .map(SecretString::from)
            .map_err(PasswordError::Terminal)
    } else {
        first_line(stdin.lock())
            .map_err(PasswordError::Stdin)?
            .ok_or(PasswordError::Missing)
    }
}

/// True if group or others have any permission bit set (i.e. not `0600`/`0400`).
pub fn is_insecure_mode(mode: u32) -> bool {
    mode & 0o077 != 0
}

/// Read the first line; `None` if the input is empty (EOF before any byte).
pub fn first_line(mut r: impl BufRead) -> io::Result<Option<SecretString>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let trimmed_len = line.trim_end_matches(['\n', '\r']).len();
    line.truncate(trimmed_len);
    Ok(Some(SecretString::from(line)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::ExposeSecret;
    use std::io::Write;

    fn expose(s: Option<SecretString>) -> Option<String> {
        s.map(|s| s.expose_secret().to_string())
    }

    #[test]
    fn first_line_variants() {
        assert_eq!(
            expose(first_line(&b"hunter2\nsecond\n"[..]).unwrap()).as_deref(),
            Some("hunter2")
        );
        assert_eq!(
            expose(first_line(&b"crlf\r\n"[..]).unwrap()).as_deref(),
            Some("crlf")
        );
        assert_eq!(
            expose(first_line(&b"no-newline"[..]).unwrap()).as_deref(),
            Some("no-newline")
        );
        assert_eq!(
            expose(first_line(&b" spaces kept \n"[..]).unwrap()).as_deref(),
            Some(" spaces kept ")
        );
        assert_eq!(expose(first_line(&b"\n"[..]).unwrap()).as_deref(), Some(""));
        assert!(first_line(&b""[..]).unwrap().is_none());
    }

    #[test]
    fn modes() {
        assert!(!is_insecure_mode(0o100600));
        assert!(!is_insecure_mode(0o100400));
        assert!(is_insecure_mode(0o100640));
        assert!(is_insecure_mode(0o100604));
    }

    #[test]
    fn reads_file() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "s3cret").unwrap();
        writeln!(f, "ignored").unwrap();
        let pw = from_file(f.path()).unwrap();
        assert_eq!(pw.expose_secret(), "s3cret");
    }

    #[test]
    fn missing_file_is_error() {
        let err = from_file(Path::new("/nonexistent/jellyfs-pw")).unwrap_err();
        assert!(err.to_string().contains("/nonexistent/jellyfs-pw"));
    }

    #[test]
    fn secret_not_in_debug() {
        let pw = first_line(&b"hunter2\n"[..]).unwrap().unwrap();
        assert!(!format!("{pw:?}").contains("hunter2"));
    }
}
