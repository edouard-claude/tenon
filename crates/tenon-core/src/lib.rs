#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidId;

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid Tenon ID")
    }
}

impl std::error::Error for InvalidId {}

macro_rules! identifier {
    ($name:ident, $prefix:literal $(, $alias:literal)*) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let suffix = value.strip_prefix($prefix)$(.or_else(|| value.strip_prefix($alias)))*.ok_or(InvalidId)?;
                if suffix.len() == 26
                    && matches!(suffix.as_bytes()[0], b'0'..=b'7')
                    && suffix
                        .bytes()
                        .all(|byte| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&byte))
                {
                    Ok(Self(value.to_owned()))
                } else {
                    Err(InvalidId)
                }
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                value.parse()
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

identifier!(PrincipalId, "actor_");
identifier!(WorkspaceId, "ws_");
identifier!(RunId, "run_");
identifier!(ScheduleId, "sch_");
identifier!(SessionId, "ses_");
identifier!(EffectId, "fx_", "eff_");

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Counter(u64);

impl Counter {
    pub fn previous(self) -> Option<Self> {
        self.0.checked_sub(1).map(Self)
    }

    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl TryFrom<String> for Counter {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || (value.len() > 1 && value.starts_with('0'))
            || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err("expected a canonical unsigned decimal string");
        }
        value.parse().map(Self).map_err(|_| "counter exceeds u64")
    }
}

impl From<Counter> for String {
    fn from(value: Counter) -> Self {
        value.0.to_string()
    }
}
