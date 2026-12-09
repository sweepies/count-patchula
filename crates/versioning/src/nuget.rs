//! NuGet versions: SemVer 2 with an optional fourth release number. Release
//! numbers compare numerically, prerelease labels case-insensitively, and
//! build metadata is ignored. Ranges use Maven's interval notation.
use super::*;

/// A version's compare key, ordered as its fields are declared: the four
/// release numbers, then a prerelease below the release itself, then the
/// prerelease labels one by one, a shorter list first when one is a prefix
/// of the other.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Key {
    release: [u64; 4],
    stable: bool,
    labels: Vec<Label>,
}
/// A prerelease label: numbers compare numerically and sort before text,
/// which compares case-insensitively.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Label {
    Number(u64),
    Text(String),
}

pub(super) fn key(version: &str) -> Key {
    let version = version.trim().split('+').next().unwrap_or("");
    let (release, pre) = match version.split_once('-') {
        Some((r, p)) => (r, Some(p)),
        None => (version, None),
    };
    let mut numbers = [0; 4];
    for (number, part) in numbers.iter_mut().zip(release.split('.')) {
        *number = part.parse().unwrap_or(0);
    }
    Key {
        release: numbers,
        stable: pre.is_none(),
        labels: pre
            .map(|pre| {
                pre.split('.')
                    .map(|label| match label.parse() {
                        Ok(number) => Label::Number(number),
                        Err(_) => Label::Text(label.to_ascii_lowercase()),
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

pub(super) fn parse(value: &str) -> Result<Parsed> {
    let value = value.trim();
    let invalid = || Error::Invalid(value.into());
    let release = value.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = release.split('.').collect();
    if parts.is_empty()
        || parts.len() > 4
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid());
    }
    let number = |i: usize| {
        parts
            .get(i)
            .map_or(Ok(0), |p| p.parse().map_err(|_| invalid()))
    };
    let mut version = Version::new(number(0)?, number(1)?, number(2)?);
    let key = key(value);
    if !key.stable {
        version.pre = semver::Prerelease::new("pre").expect("static prerelease");
    }
    Ok(Parsed(
        version,
        None,
        Some(value.into()),
        super::Keyed::Nuget(key),
    ))
}

pub(super) fn matches(range: &str, version: &Parsed) -> Result<bool> {
    let current = version.nuget().expect("NuGet parsed version");
    let against = |bound: &str| current.cmp(&key(bound));
    let range = range.trim();
    if !range.starts_with(['[', '(']) {
        return Ok(against(range).is_eq());
    }
    crate::maven::intervals(range, against)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn order(a: &str, b: &str) -> Ordering {
        key(a).cmp(&key(b))
    }
    #[test]
    fn semver2_with_a_fourth_number_and_case_insensitive_labels() {
        use Ordering::*;
        for (a, b, expected) in [
            ("9.0.0-preview.1", "9.0.0", Less),
            ("9.0.0-preview.2", "9.0.0-preview.10", Less),
            ("9.0.0-rc.1", "9.0.0-preview.9", Greater),
            ("1.0.0-Beta", "1.0.0-beta", Equal),
            ("4.0.0.1", "4.0.0", Greater),
            ("4.0", "4.0.0.0", Equal),
            ("1.0.0+build", "1.0.0", Equal),
            ("13.0.4", "13.0.10", Less),
        ] {
            assert_eq!(order(a, b), expected, "{a} vs {b}");
        }
        assert!(matches("[8.0,9.0)", &parse("8.0.11").unwrap()).unwrap());
        assert!(!matches("[8.0,9.0)", &parse("9.0.0").unwrap()).unwrap());
        assert!(!parse("9.0.0-rc.1").unwrap().0.pre.is_empty());
        assert!(parse("1.*").is_err());
    }
}
