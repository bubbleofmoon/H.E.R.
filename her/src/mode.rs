//! Typed participation mode (`Mode`) for HER runtime dispatch and policy boundaries.

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Clear migration diagnostic returned when a legacy configuration still names `"reserved"`.
pub const RETIRED_RESERVED_MESSAGE: &str =
    "first-generation simulation mode \"reserved\" is retired; migrate to \"reserved2\" or \"chat\"";

/// Whether a raw mode string names the retired first-generation simulation (`"reserved"`).
pub fn is_retired_reserved(raw: &str) -> bool {
    raw.trim() == "reserved"
}

/// Active bridge participation mode (`data/mode.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    Chat,
    #[default]
    Reserved2,
    ClosedAgent,
}

impl Mode {
    /// Parse a configured or user-supplied mode spelling (matching `config::normalize_mode`).
    /// `"simulation"` is accepted as the public alias for `Mode::Reserved2`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "chat" => Some(Self::Chat),
            "reserved2" | "simulation" => Some(Self::Reserved2),
            "closed-agent" => Some(Self::ClosedAgent),
            _ => None,
        }
    }

    /// Canonical wire string for this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Reserved2 => "reserved2",
            Self::ClosedAgent => "closed-agent",
        }
    }

    /// Whether this mode is a companion mode (uses personas rather than `prompt.mode.closedAgent`).
    pub const fn is_companion(self) -> bool {
        !matches!(self, Self::ClosedAgent)
    }

    /// Whether this mode executes scheduled reminders (`reserved2` only).
    pub const fn supports_reminders(self) -> bool {
        matches!(self, Self::Reserved2)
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
                formatter.write_str("one of \"chat\", \"reserved2\", or \"closed-agent\"")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "chat" => Ok(Mode::Chat),
                    "reserved2" => Ok(Mode::Reserved2),
                    "closed-agent" => Ok(Mode::ClosedAgent),
                    other => Err(E::invalid_value(de::Unexpected::Str(other), &self)),
                }
            }
        }

        deserializer.deserialize_str(ModeVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::Mode;

    #[test]
    fn mode_parse_matches_canonical_and_simulation_alias() {
        assert_eq!(Mode::parse("chat"), Some(Mode::Chat));
        assert_eq!(Mode::parse(" reserved "), None);
        assert_eq!(Mode::parse("reserved"), None);
        assert_eq!(Mode::parse("reserved2"), Some(Mode::Reserved2));
        assert_eq!(Mode::parse("simulation"), Some(Mode::Reserved2));
        assert_eq!(Mode::parse(" closed-agent\n"), Some(Mode::ClosedAgent));
        assert_eq!(Mode::parse(""), None);
        assert_eq!(Mode::parse("CHAT"), None);
        assert_eq!(Mode::parse("bogus"), None);
    }

    #[test]
    fn mode_wire_strings_companion_default_and_serde() {
        assert_eq!(Mode::default(), Mode::Reserved2);
        assert_eq!(Mode::Chat.as_str(), "chat");
        assert_eq!(Mode::Reserved2.as_str(), "reserved2");
        assert_eq!(Mode::ClosedAgent.as_str(), "closed-agent");

        assert!(Mode::Chat.is_companion());
        assert!(Mode::Reserved2.is_companion());
        assert!(!Mode::ClosedAgent.is_companion());

        for mode in [Mode::Chat, Mode::Reserved2, Mode::ClosedAgent] {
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
