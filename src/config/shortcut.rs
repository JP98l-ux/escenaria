//! Los atajos se guardan como texto legible («Ctrl+Shift+F13»).

use ::platform::keyboard::Shortcut;
use serde::{Deserialize, Deserializer, Serializer};

pub fn serialize<S: Serializer>(shortcut: &Shortcut, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(shortcut)
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Shortcut, D::Error> {
    let text = String::deserialize(deserializer)?;
    Shortcut::parse(&text).map_err(serde::de::Error::custom)
}
