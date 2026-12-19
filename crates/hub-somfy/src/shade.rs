//! What the bridge publishes per shade, and how that maps to a cover.
//!
//! The bridge publishes one plain-text value per topic,
//! `<root>/shades/<id>/<field>`, all retained. Formats are taken from the
//! ESPSomfy-RTS firmware source: numbers in decimal, booleans as
//! `true`/`false`.

use hub_core::entity::{CoverMotion, EntityState};

/// The fields of a shade the hub uses. Everything else is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    ShadeType,
    FlipPosition,
    Position,
    Direction,
}

/// A topic below the bridge's root topic that the hub cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    /// `status`: `online` or `offline`, the latter also as the bridge's
    /// last will.
    Status,
    /// `shades/<id>/<field>`.
    Shade(u8, Field),
}

/// Parses the part of a topic after `<root>/`. `None` for everything the
/// hub does not use: groups, rooms, tilt, sun and wind, `/set` topics.
pub fn parse_topic(rest: &str) -> Option<Topic> {
    if rest == "status" {
        return Some(Topic::Status);
    }
    let mut parts = rest.strip_prefix("shades/")?.split('/');
    let id = parts.next()?.parse().ok()?;
    let field = match parts.next()? {
        "name" => Field::Name,
        "shadeType" => Field::ShadeType,
        "flipPosition" => Field::FlipPosition,
        "position" => Field::Position,
        "direction" => Field::Direction,
        _ => return None,
    };
    parts.next().is_none().then_some(Topic::Shade(id, field))
}

/// Parses the bridge's status payload.
pub fn parse_online(payload: &str) -> Option<bool> {
    match payload.trim() {
        "online" => Some(true),
        "offline" => Some(false),
        _ => None,
    }
}

fn parse_bool(payload: &str) -> Option<bool> {
    match payload.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// The firmware's shade types that have no up and down: one-button garage
/// doors and gates, and dry contacts. They only toggle, which a cover
/// cannot express.
fn is_toggle_only(shade_type: u8) -> bool {
    matches!(shade_type, 5 | 9 | 10 | 14 | 15 | 16)
}

fn model(shade_type: u8) -> &'static str {
    match shade_type {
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

/// What the bridge has told us about one shade so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shade {
    name: Option<String>,
    shade_type: Option<u8>,
    flip_position: Option<bool>,
    /// As published: percent, or `None` once the bridge said it does not
    /// know (it publishes -1). The outer option is "nothing received yet".
    position: Option<Option<u8>>,
    /// Negative: moving up. Positive: moving down. Zero: at rest.
    direction: i8,
}

/// What a shade amounts to with the fields received so far.
#[derive(Debug, Clone, PartialEq)]
pub enum View {
    /// Fields are still missing; wait for more.
    Incomplete,
    /// A type the hub does not show.
    ToggleOnly(u8),
    Cover {
        name: String,
        model: &'static str,
        state: EntityState,
    },
}

impl Shade {
    /// Stores one published value. `false` if the payload is unreadable, in
    /// which case nothing changed.
    pub fn set(&mut self, field: Field, payload: &str) -> bool {
        let payload = payload.trim();
        match field {
            Field::Name => self.name = Some(payload.to_owned()),
            Field::ShadeType => match payload.parse() {
                Ok(shade_type) => self.shade_type = Some(shade_type),
                Err(_) => return false,
            },
            Field::FlipPosition => match parse_bool(payload) {
                Some(flip) => self.flip_position = Some(flip),
                None => return false,
            },
            Field::Position => match payload.parse::<i16>() {
                Ok(position @ 0..=100) => self.position = Some(Some(position as u8)),
                Ok(-1) => self.position = Some(None),
                _ => return false,
            },
            Field::Direction => match payload.parse::<i16>() {
                Ok(direction) => self.direction = direction.signum() as i8,
                Err(_) => return false,
            },
        }
        true
    }

    pub fn is_moving(&self) -> bool {
        self.direction != 0
    }

    /// Converts between the bridge's position and the hub's percent open.
    /// The same in both directions.
    ///
    /// The bridge counts 0 as open and 100 as closed, unless the shade has
    /// "flip position" set: then it already publishes, and expects, percent
    /// open. `None` until the bridge has said which applies.
    pub fn convert(&self, position: u8) -> Option<u8> {
        let position = position.min(100);
        Some(if self.flip_position? {
            position
        } else {
            100 - position
        })
    }

    /// Name, type, flip setting and position must all be known before the
    /// shade is shown: retained topics arrive in no particular order, and a
    /// position read before the flip setting would be upside down.
    pub fn view(&self) -> View {
        let (Some(name), Some(shade_type), Some(_), Some(position)) = (
            &self.name,
            self.shade_type,
            self.flip_position,
            self.position,
        ) else {
            return View::Incomplete;
        };
        if is_toggle_only(shade_type) {
            return View::ToggleOnly(shade_type);
        }
        let position = position.and_then(|position| self.convert(position));
        let motion = match (self.direction, position) {
            (direction, _) if direction < 0 => CoverMotion::Opening,
            (direction, _) if direction > 0 => CoverMotion::Closing,
            (_, Some(100)) => CoverMotion::Open,
            (_, Some(0)) => CoverMotion::Closed,
            _ => CoverMotion::Stopped,
        };
        View::Cover {
            name: name.clone(),
            model: model(shade_type),
            state: EntityState::Cover { motion, position },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shade(fields: &[(Field, &str)]) -> Shade {
        let mut shade = Shade::default();
        for (field, payload) in fields {
            assert!(shade.set(*field, payload), "{field:?} {payload:?}");
        }
        shade
    }

    fn roller(flip: &str, position: &str, direction: &str) -> Shade {
        shade(&[
            (Field::Name, "Living room"),
            (Field::ShadeType, "0"),
            (Field::FlipPosition, flip),
            (Field::Position, position),
            (Field::Direction, direction),
        ])
    }

    fn state(shade: &Shade) -> (CoverMotion, Option<u8>) {
        match shade.view() {
            View::Cover {
                state: EntityState::Cover { motion, position },
                ..
            } => (motion, position),
            other => panic!("not a cover: {other:?}"),
        }
    }

    #[test]
    fn topics_are_recognized() {
        assert_eq!(parse_topic("status"), Some(Topic::Status));
        assert_eq!(
            parse_topic("shades/12/position"),
            Some(Topic::Shade(12, Field::Position))
        );
        assert_eq!(
            parse_topic("shades/1/flipPosition"),
            Some(Topic::Shade(1, Field::FlipPosition))
        );
        for ignored in [
            "shades/1/target",
            "shades/1/direction/set",
            "shades/1/tiltPosition",
            "shades/x/name",
            "shades/300/name",
            "groups/1/direction",
            "shades",
            "",
        ] {
            assert_eq!(parse_topic(ignored), None, "{ignored}");
        }
    }

    #[test]
    fn bridge_position_is_percent_closed() {
        assert_eq!(
            state(&roller("false", "0", "0")),
            (CoverMotion::Open, Some(100))
        );
        assert_eq!(
            state(&roller("false", "100", "0")),
            (CoverMotion::Closed, Some(0))
        );
        assert_eq!(
            state(&roller("false", "30", "0")),
            (CoverMotion::Stopped, Some(70))
        );
    }

    #[test]
    fn flipped_position_is_already_percent_open() {
        assert_eq!(
            state(&roller("true", "0", "0")),
            (CoverMotion::Closed, Some(0))
        );
        assert_eq!(
            state(&roller("true", "30", "0")),
            (CoverMotion::Stopped, Some(30))
        );
        assert_eq!(roller("true", "0", "0").convert(40), Some(40));
        assert_eq!(roller("false", "0", "0").convert(40), Some(60));
    }

    #[test]
    fn direction_wins_over_position() {
        assert_eq!(
            state(&roller("false", "0", "1")),
            (CoverMotion::Closing, Some(100))
        );
        assert_eq!(
            state(&roller("false", "100", "-1")),
            (CoverMotion::Opening, Some(0))
        );
        assert!(roller("false", "100", "-1").is_moving());
        assert!(!roller("false", "100", "0").is_moving());
    }

    #[test]
    fn unknown_position_is_kept_unknown() {
        assert_eq!(
            state(&roller("false", "-1", "0")),
            (CoverMotion::Stopped, None)
        );
    }

    #[test]
    fn incomplete_until_everything_needed_arrived() {
        let mut shade = Shade::default();
        for (field, payload) in [
            (Field::Position, "10"),
            (Field::Name, "Bedroom"),
            (Field::ShadeType, "4"),
        ] {
            shade.set(field, payload);
            assert_eq!(shade.view(), View::Incomplete);
        }
        shade.set(Field::FlipPosition, "false");
        assert!(matches!(
            shade.view(),
            View::Cover { name, model: "RTS shutter", .. } if name == "Bedroom"
        ));
    }

    #[test]
    fn toggle_only_types_are_not_covers() {
        for shade_type in ["5", "9", "10", "14", "15", "16"] {
            let mut shade = roller("false", "0", "0");
            shade.set(Field::ShadeType, shade_type);
            assert!(matches!(shade.view(), View::ToggleOnly(_)), "{shade_type}");
        }
        for shade_type in ["0", "1", "2", "3", "4", "6", "7", "8", "11", "12", "13"] {
            let mut shade = roller("false", "0", "0");
            shade.set(Field::ShadeType, shade_type);
            assert!(matches!(shade.view(), View::Cover { .. }), "{shade_type}");
        }
    }

    #[test]
    fn unreadable_values_change_nothing() {
        let mut shade = roller("false", "40", "0");
        let before = shade.clone();
        assert!(!shade.set(Field::Position, "half"));
        assert!(!shade.set(Field::Position, "101"));
        assert!(!shade.set(Field::Position, "-2"));
        assert!(!shade.set(Field::FlipPosition, "maybe"));
        assert!(!shade.set(Field::ShadeType, "roller"));
        assert!(!shade.set(Field::Direction, ""));
        assert_eq!(shade, before);
    }

    #[test]
    fn status_payload() {
        assert_eq!(parse_online("online"), Some(true));
        assert_eq!(parse_online("offline\n"), Some(false));
        assert_eq!(parse_online(""), None);
    }
}
