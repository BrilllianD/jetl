//! Time formatting helpers.

/// `HH:MM:SS` of Unix seconds (already shifted to local time).
pub fn hms(secs: i64) -> String {
    let s = secs.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_format() {
        assert_eq!(hms(0), "00:00:00");
        assert_eq!(hms(1_700_000_000), "22:13:20");
        assert_eq!(hms(1_700_000_000 + 3 * 3600), "01:13:20");
        assert_eq!(hms(-1), "23:59:59");
    }
}
