//! What the bridge says about a shade, and how that maps to a cover.
//!
//! Field names and value ranges are taken from the ESPSomfy-RTS firmware
//! source (v2.4.7).

use hub_core::entity::{CoverMotion, EntityState};
use serde::{Deserialize, Deserializer, de};

/// The fields of a shade the hub uses. Every report of the bridge carries
/// all of them, so a position never has to be read without knowing which
/// way it counts.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Shade {
    #[serde(rename = "shadeId")]
    pub id: u8,
    pub name: String,
    /// Called `shadeType` in the list and `type` in events.
    #[serde(alias = "type")]
    shade_type: u8,
    flip_position: bool,
    /// Percent, or `None` if the bridge does not know (it says -1).
    #[serde(deserialize_with = "position")]
    position: Option<u8>,
    /// Negative: moving up. Positive: moving down. Zero: at rest.
    direction: i8,
}

fn position<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u8>, D::Error> {
    match i16::deserialize(deserializer)? {
        -1 => Ok(None),
        position @ 0..=100 => Ok(Some(position as u8)),
        other => Err(de::Error::custom(format!("position {other} is no percent"))),
    }
}

impl Shade {
    /// The firmware's shade types that have no up and down: one-button
    /// garage doors and gates, and dry contacts. They only toggle, which a
    /// cover cannot express.
    pub fn is_toggle_only(&self) -> bool {
        matches!(self.shade_type, 5 | 9 | 10 | 14 | 15 | 16)
    }

    pub fn shade_type(&self) -> u8 {
        self.shade_type
    }

    pub fn model(&self) -> &'static str {
        match self.shade_type {
            0 => "RTS roller shade",
            1 => "RTS blind",
            2 | 7 | 8 => "RTS drapery",
            3 => "RTS awning",
            4 => "RTS shutter",
            6 => "RTS garage door",
            11..=13 => "RTS gate",
            _ => "RTS motor",
        }
    }

    pub fn is_moving(&self) -> bool {
        self.direction != 0
    }

    /// Converts between the bridge's position and the hub's percent open.
    /// The same in both directions.
    ///
    /// The bridge counts 0 as open and 100 as closed, unless the shade has
    /// "flip position" set: then it already reports, and expects, percent
    /// open.
    pub fn convert(&self, position: u8) -> u8 {
        let position = position.min(100);
        if self.flip_position {
            position
        } else {
            100 - position
        }
    }

    pub fn state(&self) -> EntityState {
        let position = self.position.map(|position| self.convert(position));
        let motion = match (self.direction, position) {
            (direction, _) if direction < 0 => CoverMotion::Opening,
            (direction, _) if direction > 0 => CoverMotion::Closing,
            (_, Some(100)) => CoverMotion::Open,
            (_, Some(0)) => CoverMotion::Closed,
            _ => CoverMotion::Stopped,
        };
        EntityState::Cover { motion, position }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn roller(flip: bool, position: i16, direction: i8) -> Shade {
        serde_json::from_value(json!({
            "shadeId": 1, "name": "Living room", "shadeType": 0,
            "flipPosition": flip, "position": position, "direction": direction,
        }))
        .unwrap()
    }

    fn state(shade: &Shade) -> (CoverMotion, Option<u8>) {
        match shade.state() {
            EntityState::Cover { motion, position } => (motion, position),
            other => panic!("not a cover: {other:?}"),
        }
    }

    #[test]
    fn bridge_position_is_percent_closed() {
        assert_eq!(state(&roller(false, 0, 0)), (CoverMotion::Open, Some(100)));
        assert_eq!(
            state(&roller(false, 100, 0)),
            (CoverMotion::Closed, Some(0))
        );
        assert_eq!(
            state(&roller(false, 30, 0)),
            (CoverMotion::Stopped, Some(70))
        );
    }

    #[test]
    fn flipped_position_is_already_percent_open() {
        assert_eq!(state(&roller(true, 0, 0)), (CoverMotion::Closed, Some(0)));
        assert_eq!(
            state(&roller(true, 30, 0)),
            (CoverMotion::Stopped, Some(30))
        );
        assert_eq!(roller(true, 0, 0).convert(40), 40);
        assert_eq!(roller(false, 0, 0).convert(40), 60);
    }

    #[test]
    fn direction_wins_over_position() {
        assert_eq!(
            state(&roller(false, 0, 1)),
            (CoverMotion::Closing, Some(100))
        );
        assert_eq!(
            state(&roller(false, 100, -1)),
            (CoverMotion::Opening, Some(0))
        );
        assert!(roller(false, 100, -1).is_moving());
        assert!(!roller(false, 100, 0).is_moving());
    }

    #[test]
    fn unknown_position_is_kept_unknown() {
        assert_eq!(state(&roller(false, -1, 0)), (CoverMotion::Stopped, None));
    }

    #[test]
    fn toggle_only_types_are_told_apart() {
        for shade_type in 0..=16 {
            let mut shade = roller(false, 0, 0);
            shade.shade_type = shade_type;
            assert_eq!(
                shade.is_toggle_only(),
                [5, 9, 10, 14, 15, 16].contains(&shade_type),
                "{shade_type}"
            );
        }
    }

    #[test]
    fn incomplete_or_unreadable_reports_are_errors() {
        let good = json!({
            "shadeId": 1, "name": "x", "type": 0,
            "flipPosition": false, "position": 40, "direction": 0,
        });
        assert!(serde_json::from_value::<Shade>(good.clone()).is_ok());
        for (field, value) in [
            ("position", json!(101)),
            ("position", json!(-2)),
            ("position", json!("half")),
            ("flipPosition", json!("maybe")),
            ("type", json!("roller")),
            ("direction", json!(null)),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            assert!(serde_json::from_value::<Shade>(bad).is_err(), "{field}");
        }
        for field in ["name", "type", "flipPosition", "position", "direction"] {
            let mut bad = good.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Shade>(bad).is_err(), "{field}");
        }
    }
}
