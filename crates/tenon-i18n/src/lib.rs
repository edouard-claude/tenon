//! Languages shared by server-rendered pages and browser interactions.

mod run_state;
mod workflow;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Locale {
    #[default]
    En,
    Fr,
}

impl Locale {
    pub fn tag(self) -> &'static str {
        self.text("en", "fr")
    }

    pub fn text<'a>(self, en: &'a str, fr: &'a str) -> &'a str {
        match self {
            Self::En => en,
            Self::Fr => fr,
        }
    }

    pub fn from_tag(tag: &str) -> Self {
        Self::supported(tag).unwrap_or_default()
    }

    fn supported(tag: &str) -> Option<Self> {
        let mut parts = tag.split('-');
        let language = parts.next()?;
        if !parts
            .all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return None;
        }
        if language.eq_ignore_ascii_case("fr") {
            Some(Self::Fr)
        } else if language.eq_ignore_ascii_case("en") {
            Some(Self::En)
        } else {
            None
        }
    }

    /// Choose from the browser's language preferences, using English as fallback.
    pub fn negotiate<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        // Order breaks ties between equally weighted explicit preferences.
        let mut english = None;
        let mut french = None;
        let mut wildcard = None;
        for (index, item) in values
            .into_iter()
            .flat_map(|value| value.split(','))
            .enumerate()
        {
            let (tag, weight) = match item.trim().split_once(';') {
                Some((tag, param)) => {
                    let Some(weight) = quality(param) else {
                        continue;
                    };
                    (tag.trim(), weight)
                }
                None => (item.trim(), 1000),
            };
            let slot = match Self::supported(tag) {
                Some(Self::En) => &mut english,
                Some(Self::Fr) => &mut french,
                None if tag == "*" => &mut wildcard,
                None => continue,
            };
            let priority = (weight, std::cmp::Reverse(index));
            *slot = Some(slot.map_or(priority, |previous| priority.max(previous)));
        }
        let en = english.or(wildcard).filter(|(q, _)| *q > 0);
        let fr = french.or(wildcard).filter(|(q, _)| *q > 0);
        if fr > en { Self::Fr } else { Self::En }
    }
}

fn quality(parameter: &str) -> Option<u16> {
    let (name, value) = parameter.trim().split_once('=')?;
    if !name.trim().eq_ignore_ascii_case("q") {
        return None;
    }
    let (whole, fraction) = value.trim().split_once('.').unwrap_or((value.trim(), ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match whole {
        "1" if fraction.bytes().all(|b| b == b'0') => Some(1000),
        "0" => Some(
            fraction
                .bytes()
                .zip([100, 10, 1])
                .map(|(b, factor)| u16::from(b - b'0') * factor)
                .sum(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::Locale::{self, En, Fr};
    #[test]
    fn ranks_supported_families_and_handles_exclusions() {
        for (value, result) in [
            ("", En),
            ("de-DE", En),
            ("fr-CA", Fr),
            ("FR-ch, en", Fr),
            ("en-GB,fr-FR", En),
            ("es, fr;q=0.9, en-US;q=0.8", Fr),
            ("fr;q=0.3,en;q=0.9", En),
            ("*;q=1, en;q=0", Fr),
            ("fr;q=0, *", En),
            ("fr;q=oops", En),
            ("fr;q=1.5", En),
            ("fr---,en", En),
            ("fr;q=0.001", Fr),
            ("fr;q=0.000", En),
        ] {
            assert_eq!(Locale::negotiate([value]), result, "{value}");
        }
        assert_eq!(Locale::negotiate(["de-DE,fr;q=0.8", "en;q=0.9"]), En);
    }
}
