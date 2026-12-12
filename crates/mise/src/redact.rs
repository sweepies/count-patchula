//! Secret-safe rendering of values that may be URLs.

/// A registry value as recorded when the Count cannot use it: any user,
/// password or query removed, so a secret in it never reaches a report.
pub fn redacted(value: &str) -> String {
    const UNREADABLE: &str = "<unreadable URL>";
    if !value.contains("://") {
        // A path or name; one with an `@` may be a URL with a user in it, and
        // a query or fragment may hold a token.
        return match value.split_once(['?', '#']) {
            _ if value.contains('@') => UNREADABLE.into(),
            Some((kept, _)) => format!("{kept} (credentials removed)"),
            None => value.to_owned(),
        };
    }
    let Ok(mut url) = url::Url::parse(value) else {
        return UNREADABLE.into();
    };
    let user = !url.username().is_empty() || url.password().is_some();
    // An `@` that did not end a user means a password holding `/`, `?` or `#`
    // ended the host early, leaving part of itself where the host should be.
    if value.contains('@') && !user {
        return UNREADABLE.into();
    }
    // A user ends at the last `@`; a parser that ended it sooner took part
    // of the password for the host.
    if let Some((_, after)) = value.rsplit_once('@')
        && !after
            .to_ascii_lowercase()
            .starts_with(url.host_str().unwrap_or("\0"))
    {
        return UNREADABLE.into();
    }
    let secret = user || url.query().is_some() || url.fragment().is_some();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    let kept = url.as_str().trim_end_matches('/');
    // Or it ended the host early and left the rest of itself in the path.
    if kept.contains('@') {
        return UNREADABLE.into();
    }
    if secret {
        format!("{kept} (credentials removed)")
    } else {
        kept.to_owned()
    }
}
