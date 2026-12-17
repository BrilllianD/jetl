//! The only place a link click may start a program (C8): the platform opener for web URLs.

use std::process::{Command, Stdio};

/// One pass of percent-decoding: each `%XX` with two ASCII hex digits becomes that byte.
fn decode_once(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match (b[i], b.get(i + 1), b.get(i + 2)) {
            (b'%', Some(h), Some(l)) if h.is_ascii_hexdigit() && l.is_ascii_hexdigit() => {
                let hex = [*h, *l];
                out.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap_or("0"), 16).unwrap_or(0));
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Most decode passes `attaches_file` runs; a URL still changing after them is refused.
const MAX_DECODE_PASSES: usize = 8;

/// True when the text of `url` after its scheme, percent-decoded until nothing changes (at most
/// `MAX_DECODE_PASSES` passes; a URL still changing then counts as attaching) and
/// ASCII-lowercased, contains `attach`: some mail clients attach a named local file, and they
/// parse the URL in different ways.
fn attaches_file(url: &str) -> bool {
    let rest = url.split_once(':').map_or(url, |(_, r)| r);
    let mut cur = rest.as_bytes().to_vec();
    let mut settled = false;
    for _ in 0..MAX_DECODE_PASSES {
        let next = decode_once(&cur);
        if next == cur {
            settled = true;
            break;
        }
        cur = next;
    }
    if !settled {
        return true;
    }
    cur.make_ascii_lowercase();
    cur.windows(6).any(|w| w == b"attach")
}

/// The command that opens `url` in the platform opener, or `None` unless the scheme is
/// http, https or mailto (any ASCII case) and `url` has no ASCII control character.
/// The URL is the one argument, never run through a shell; the scheme starts with a letter,
/// so the opener never reads it as an option. A mailto URL whose text after the scheme, fully
/// percent-decoded and ASCII-lowercased, contains `attach` is refused, because some mail
/// clients would attach the named local file; so is one that needs more than
/// `MAX_DECODE_PASSES` decode passes.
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
        for url in [
            "mailto:a@b.c?attach=/etc/passwd",
            "MAILTO:a@b.c?x=1&Attachment=f",
            "mailto:a@b.c?%61ttach=f",
            "mailto:a@b.c#?attach=/home/u/.ssh/id_rsa",
            "mailto:a@b.c?subject=x#&attach=f",
            "mailto:a@b.c? attach=f",
            "mailto:a@b.c?%20attach=f",
            "mailto:a@b.c?subject=x%26attach=f",
            "mailto:a@b.c?%2561ttach=f",
            "mailto:a%41TTACH@b.c",
        ] {
            assert!(opener(url).is_none(), "{url}");
        }
    }

    #[test]
    fn mailto_nested_deeper_than_the_decode_cap_is_refused_fast() {
        let deep = format!("mailto:a@b.c?x=%{}61ttach=f", "25".repeat(MAX_DECODE_PASSES + 2));
        assert!(opener(&deep).is_none());
        let huge = format!("mailto:a@b.c?x=%{}", "25".repeat(100_000));
        let t = std::time::Instant::now();
        assert!(opener(&huge).is_none());
        assert!(t.elapsed() < std::time::Duration::from_millis(500), "{:?}", t.elapsed());
    }
}
