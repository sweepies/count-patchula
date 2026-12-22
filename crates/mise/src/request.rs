//! What a version a configuration requests of a tool allows.

/// Whether `request` leaves the release to mise, which records the one it
/// picked in its lockfile: `latest`, `lts`, or a release line such as `3` or
/// `3.0`. A whole version, and a request in any other form (`temurin-21`,
/// `prefix:1`), is not.
pub fn loose(request: &str) -> bool {
    matches!(request, "latest" | "lts") || fields(request).is_some_and(|fields| fields < 3)
}

/// Whether the loose `request` allows `version`: any release for `latest`,
/// one of its line for `3.0`. Which releases are LTS is the catalog's to
/// say, so `lts` allows any here.
pub fn allows(request: &str, version: &str) -> bool {
    if matches!(request, "latest" | "lts") {
        return true;
    }
    let version = version.trim_start_matches('v');
    loose(request)
        && version
            .strip_prefix(request.trim_start_matches('v'))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// How many numeric fields `request` has, when it is only those.
fn fields(request: &str) -> Option<usize> {
    let fields: Vec<&str> = request.trim_start_matches('v').split('.').collect();
    fields
        .iter()
        .all(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
        .then_some(fields.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loose_request_allows_its_release_line() {
        for (request, version, allowed) in [
            ("latest", "4.1.0", true),
            ("lts", "24.1.0", true),
            ("3", "3.10.0", true),
            ("3.1", "3.1.4", true),
            ("v3.1", "3.1.4", true),
            ("3.1", "3.10.0", false),
            ("3.1", "3.2.0", false),
            ("3.1.4", "3.1.4", false),
            ("temurin-21", "temurin-21.0.1", false),
        ] {
            assert_eq!(allows(request, version), allowed, "{request} {version}");
        }
    }
}
