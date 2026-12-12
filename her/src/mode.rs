//! Typed participation mode (`Mode`) for HER runtime dispatch and policy boundaries.

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Clear migration diagnostic returned when a legacy configuration still names `"reserved"`.
pub const RETIRED_RESERVED_MESSAGE: &str =
    "first-generation simulation mode \"reserved\" is retired; migrate to \"mimic\" or \"chatonly\"";

/// Whether a raw mode string names the retired first-generation simulation (`"reserved"`).
pub fn is_retired_reserved(raw: &str) -> bool {
    raw.trim() == "reserved"
}

/// Active bridge participation mode (`data/mode.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    ChatOnly,
    #[default]
    Mimic,
    ClosedAgent,
}

impl Mode {
    /// Public configuration accepts surrounding whitespace and the simulation alias.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "simulation" => Some(Self::Mimic),
            value => Self::from_wire(value),
        }
    }

    fn from_wire(value: &str) -> Option<Self> {
        match value {
            "chatonly" | "chat" => Some(Self::ChatOnly),
            "mimic" | "reserved2" => Some(Self::Mimic),
            "closed-agent" => Some(Self::ClosedAgent),
            _ => None,
        }
    }

    /// Canonical wire string for this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatOnly => "chatonly",
            Self::Mimic => "mimic",
            Self::ClosedAgent => "closed-agent",
        }
    }

    /// Whether this mode is a companion mode (uses personas rather than `prompt.mode.closedAgent`).
    pub const fn is_companion(self) -> bool {
        !matches!(self, Self::ClosedAgent)
    }

    /// Whether this mode executes scheduled reminders (`mimic` only).
    pub const fn supports_reminders(self) -> bool {
        matches!(self, Self::Mimic)
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Mode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Mode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ModeVisitor;

        impl<'de> de::Visitor<'de> for ModeVisitor {
            type Value = Mode;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a participation mode (chatonly, mimic or closed-agent)")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Mode::from_wire(value)
                    .ok_or_else(|| E::invalid_value(de::Unexpected::Str(value), &self))
            }
        }

        deserializer.deserialize_str(ModeVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::Mode;

    #[test]
    fn canonical_mode_aliases_are_input_only() {
        for (canonical, legacy) in [("chatonly", "chat"), ("mimic", "reserved2")] {
            let mode = Mode::parse(legacy).unwrap();
            assert_eq!(mode.as_str(), canonical);
            assert_eq!(Mode::parse(&format!(" {canonical} ")), Some(mode));
            for spelling in [legacy, canonical] {
                let decoded: Mode = serde_json::from_value(serde_json::json!(spelling)).unwrap();
                assert_eq!(decoded, mode);
                assert_eq!(serde_json::to_value(decoded).unwrap(), canonical);
            }
        }
        for invalid in ["simulation", " chat ", " reserved2 ", "MIMIC", "reserved"] {
            assert!(serde_json::from_value::<Mode>(serde_json::json!(invalid)).is_err());
        }
    }

    #[test]
    fn mode_parse_matches_canonical_and_simulation_alias() {
        assert_eq!(Mode::parse("chat"), Some(Mode::ChatOnly));
        assert_eq!(Mode::parse(" reserved "), None);
        assert_eq!(Mode::parse("reserved"), None);
        assert_eq!(Mode::parse("reserved2"), Some(Mode::Mimic));
        assert_eq!(Mode::parse("simulation"), Some(Mode::Mimic));
        assert_eq!(Mode::parse(" closed-agent\n"), Some(Mode::ClosedAgent));
        assert_eq!(Mode::parse(""), None);
        assert_eq!(Mode::parse("CHAT"), None);
        assert_eq!(Mode::parse("bogus"), None);
    }

    #[test]
    fn mode_wire_strings_companion_default_and_serde() {
        assert_eq!(Mode::default(), Mode::Mimic);
        assert_eq!(Mode::ChatOnly.as_str(), "chatonly");
        assert_eq!(Mode::Mimic.as_str(), "mimic");
        assert_eq!(Mode::ClosedAgent.as_str(), "closed-agent");

        assert!(Mode::ChatOnly.is_companion());
        assert!(Mode::Mimic.is_companion());
        assert!(!Mode::ClosedAgent.is_companion());

        for mode in [Mode::ChatOnly, Mode::Mimic, Mode::ClosedAgent] {
            assert_eq!(mode.to_string(), mode.as_str());
            let wire = serde_json::to_string(&mode).unwrap();
            assert_eq!(wire, format!("\"{}\"", mode.as_str()));
            let round_trip: Mode = serde_json::from_str(&wire).unwrap();
            assert_eq!(round_trip, mode);
        }

        assert!(serde_json::from_str::<Mode>("\"reserved\"").is_err());
        assert!(serde_json::from_str::<Mode>("\"simulation\"").is_err());
        assert!(serde_json::from_str::<Mode>("\"unknown\"").is_err());
    }
}
