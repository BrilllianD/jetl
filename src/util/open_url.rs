//! The only place a link click may start a program (C8): the platform opener for web URLs.

use std::process::{Command, Stdio};

/// True when the query of `url` has a parameter named `attach` or `attachment` (key
/// percent-decoded, ASCII case-insensitive): some mail clients attach the named local file.
fn attaches_file(url: &str) -> bool {
    let query = url.split('#').next().and_then(|u| u.split_once('?')).map_or("", |(_, q)| q);
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or("").as_bytes();
        let mut out = Vec::with_capacity(key.len());
        let mut i = 0;
        while i < key.len() {
            let v = key.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
            match (key[i], v) {
                (b'%', Some(v)) => {
                    out.push(v);
                    i += 3;
                }
                (c, _) => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        out.eq_ignore_ascii_case(b"attach") || out.eq_ignore_ascii_case(b"attachment")
    })
}

/// The command that opens `url` in the platform opener, or `None` unless the scheme is
/// http, https or mailto (any ASCII case) and `url` has no ASCII control character.
/// The URL is the one argument, never run through a shell; the scheme starts with a letter,
/// so the opener never reads it as an option.
pub fn opener(url: &str) -> Option<Command> {
    let (scheme, _) = url.split_once(':')?;
    let allowed = ["http", "https", "mailto"].iter().any(|s| scheme.eq_ignore_ascii_case(s));
    if !allowed || url.chars().any(|c| c.is_ascii_control()) || (scheme.eq_ignore_ascii_case("mailto") && attaches_file(url)) {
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

    #[test]
    fn mailto_with_an_attachment_parameter_is_refused() {
        assert!(opener("mailto:a@b.c?subject=hi&body=x").is_some());
        assert!(opener("https://e.com/?attach=f").is_some());
        for url in ["mailto:a@b.c?attach=/etc/passwd", "MAILTO:a@b.c?x=1&Attachment=f", "mailto:a@b.c?%61ttach=f"] {
            assert!(opener(url).is_none(), "{url}");
        }
    }
}
