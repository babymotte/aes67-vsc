/*
 *  Copyright (C) 2025 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! Redundant streams (SMPTE ST 2022-7) are sent over two independent networks. Each copy of a stream
//! is called a *leg*, following the terminology of NMOS IS-05.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Something that exists once per network: always on the primary network, and optionally also on
/// the secondary network for redundant (SMPTE ST 2022-7) operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Legs<T> {
    pub primary: T,
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub secondary: Option<T>,
}

/// Identifies one of the [`Legs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Leg {
    Primary,
    Secondary,
}

impl<T: Default> Default for Legs<T> {
    /// A single leg with a default value.
    fn default() -> Self {
        Legs::single(T::default())
    }
}

impl Leg {
    /// Index of the leg, 0 for the primary and 1 for the secondary leg.
    pub fn index(self) -> usize {
        match self {
            Leg::Primary => 0,
            Leg::Secondary => 1,
        }
    }
}

impl fmt::Display for Leg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Leg::Primary => f.write_str("primary"),
            Leg::Secondary => f.write_str("secondary"),
        }
    }
}

impl<T> Legs<T> {
    /// A single, non-redundant leg.
    pub fn single(primary: T) -> Self {
        Legs {
            primary,
            secondary: None,
        }
    }

    /// Two redundant legs.
    pub fn redundant(primary: T, secondary: T) -> Self {
        Legs {
            primary,
            secondary: Some(secondary),
        }
    }

    pub fn is_redundant(&self) -> bool {
        self.secondary.is_some()
    }

    pub fn get(&self, leg: Leg) -> Option<&T> {
        match leg {
            Leg::Primary => Some(&self.primary),
            Leg::Secondary => self.secondary.as_ref(),
        }
    }

    pub fn get_mut(&mut self, leg: Leg) -> Option<&mut T> {
        match leg {
            Leg::Primary => Some(&mut self.primary),
            Leg::Secondary => self.secondary.as_mut(),
        }
    }

    /// The secondary leg, or the primary one if there is no secondary leg.
    pub fn secondary_or_primary(&self) -> &T {
        self.secondary.as_ref().unwrap_or(&self.primary)
    }

    /// All existing legs, primary first.
    pub fn iter(&self) -> impl Iterator<Item = (Leg, &T)> {
        std::iter::once((Leg::Primary, &self.primary))
            .chain(self.secondary.as_ref().map(|it| (Leg::Secondary, it)))
    }

    pub fn as_ref(&self) -> Legs<&T> {
        Legs {
            primary: &self.primary,
            secondary: self.secondary.as_ref(),
        }
    }

    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Legs<U> {
        Legs {
            primary: f(self.primary),
            secondary: self.secondary.map(f),
        }
    }

    pub fn try_map<U, E>(self, mut f: impl FnMut(T) -> Result<U, E>) -> Result<Legs<U>, E> {
        Ok(Legs {
            primary: f(self.primary)?,
            secondary: self.secondary.map(f).transpose()?,
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn single_leg_is_serialized_without_secondary() {
        let legs = Legs::single(1);
        let json = serde_json::to_string(&legs).expect("serializable");
        assert_eq!(json, r#"{"primary":1}"#);
        assert_eq!(
            serde_json::from_str::<Legs<i32>>(&json).expect("valid"),
            legs
        );
    }

    #[test]
    fn redundant_legs_round_trip() {
        let legs = Legs::redundant(1, 2);
        let json = serde_json::to_string(&legs).expect("serializable");
        assert_eq!(json, r#"{"primary":1,"secondary":2}"#);
        assert_eq!(
            serde_json::from_str::<Legs<i32>>(&json).expect("valid"),
            legs
        );
    }

    #[test]
    fn legs_are_iterated_primary_first() {
        let legs = Legs::redundant("a", "b");
        assert_eq!(
            legs.iter().collect::<Vec<_>>(),
            vec![(Leg::Primary, &"a"), (Leg::Secondary, &"b")]
        );
        assert_eq!(
            Legs::single("a").iter().collect::<Vec<_>>(),
            vec![(Leg::Primary, &"a")]
        );
    }

    #[test]
    fn try_map_fails_if_any_leg_fails() {
        let parse = |s: &str| s.parse::<u8>();
        assert_eq!(
            Legs::redundant("1", "2").try_map(parse),
            Ok(Legs::redundant(1, 2))
        );
        assert!(Legs::redundant("1", "x").try_map(parse).is_err());
    }
}
