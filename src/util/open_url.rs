//! The only place a link click may start a program (C8): the platform opener for web URLs.

use std::process::{Command, Stdio};

/// The command that opens `url` in the platform opener, or `None` unless the scheme is
/// http, https or mailto (any ASCII case) and `url` has no ASCII control character.
/// The URL is the one argument, never run through a shell; the scheme starts with a letter,
/// so the opener never reads it as an option.
pub fn opener(url: &str) -> Option<Command> {
    let (scheme, _) = url.split_once(':')?;
    let allowed = ["http", "https", "mailto"].iter().any(|s| scheme.eq_ignore_ascii_case(s));
    if !allowed || url.chars().any(|c| c.is_ascii_control()) {
        return None;
    }
    let mut cmd = Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" });
    cmd.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_urls_get_a_command_with_the_url_as_its_one_argument() {
        let cmd = opener("https://e.com/x").unwrap();
        assert_eq!(cmd.get_program(), if cfg!(target_os = "macos") { "open" } else { "xdg-open" });
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["https://e.com/x"]);
        assert!(opener("ftp://e.com").is_none());
        assert!(opener("https://e.com/\tx").is_none());
    }
}
