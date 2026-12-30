//! Keeps the credentials of a repository URL out of the logs, and out of the
//! errors that a job records and the API returns.

/// `text`, a URL or a message with URLs in it, with `***` for the credentials
/// of each one. All that comes before the `@` is hidden, since a token is
/// often the user name (`https://<token>@host/`), except the user of an SSH
/// URL without a password.
///
/// As git and curl read it, the host ends at the first `/`, `?` or `#`. A
/// space does not end it: a password may hold one, although no server is
/// reached with it.
pub fn redact_urls(text: &str) -> String {
    replace_credentials(text, "***@")
}

/// `url` without the credentials that [`redact_urls`] hides.
pub fn strip_credentials(url: &str) -> String {
    replace_credentials(url, "")
}

fn replace_credentials(text: &str, replacement: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(separator) = rest.find("://") {
        let (scheme, mut after) = rest.split_at(separator + "://".len());
        shown.push_str(scheme);
        if !ends_in(scheme, "file://") {
            // curl reads `http:///host` as `http://host`.
            let host = after.trim_start_matches('/');
            shown.push_str(&after[..after.len() - host.len()]);
            after = host;
        }
        let end = after.find(['/', '?', '#', '\n']).unwrap_or(after.len());
        let (authority, tail) = after.split_at(end);
        match authority.rsplit_once('@') {
            Some((user, host)) if user.contains(':') || !ends_in(scheme, "ssh://") => {
                shown.push_str(replacement);
                shown.push_str(host);
            }
            _ => shown.push_str(authority),
        }
        rest = tail;
    }
    shown.push_str(rest);
    shown
}

/// Whether `text` ends in `scheme`, in any letter case.
fn ends_in(text: &str, scheme: &str) -> bool {
    text.to_ascii_lowercase().ends_with(scheme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_credentials_are_hidden() {
        for (text, want) in [
            ("https://u:tok@host/o/r.git", "https://***@host/o/r.git"),
            ("https://tok@host:8443/r.git", "https://***@host:8443/r.git"),
            ("HTTP://u:t@k@host/r.git", "HTTP://***@host/r.git"),
            ("https://u:t k@host/r.git", "https://***@host/r.git"),
            ("https://u:contraseña@host", "https://***@host"),
            ("ssh://git:tok@host/r.git", "ssh://***@host/r.git"),
            ("http:///u:tok@host/r.git", "http:///***@host/r.git"),
            (
                "could not read Password for 'https://tok@host': no terminal",
                "could not read Password for 'https://***@host': no terminal",
            ),
            (
                "a https://u:tok@one/r\nb https://two\nc https://tok@three/r",
                "a https://***@one/r\nb https://two\nc https://***@three/r",
            ),
        ] {
            assert_eq!(redact_urls(text), want);
        }
    }

    #[test]
    fn test_text_without_credentials_is_kept() {
        for text in [
            "",
            "https://host/o/r.git",
            "https://host/o/r@v1.git",
            "https://host?user=a@b",
            "git@host:o/r.git",
            "ssh://git@host:22/o/r.git",
            "git+ssh://git@host/o/r.git",
            "/src/a@b",
            "file:///src/a@b",
            "file:///a@b",
            "branch 'main' not found",
        ] {
            assert_eq!(redact_urls(text), text);
            assert_eq!(strip_credentials(text), text);
        }
    }

    #[test]
    fn test_credentials_are_stripped() {
        for (url, want) in [
            ("https://u:tok@host/o/r.git", "https://host/o/r.git"),
            ("http://tok@host:8443", "http://host:8443"),
            ("http:///tok@host/.git", "http:///host/.git"),
        ] {
            assert_eq!(strip_credentials(url), want);
        }
    }
}
