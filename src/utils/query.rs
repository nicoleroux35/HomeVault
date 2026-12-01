/* =============================================================================
 * File          : query.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/11/2026
 * Last modified : 28/11/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Query-string deserialization helpers for handler query structs.
 *
 * Dependencies:
 *   - serde (>= 1.0)
 *
 * Usage:
 *   `#[serde(default, deserialize_with = "deserialize_opt_number")]` on an
 *   `Option<u8|u32|u64|usize>` field of a `Deserialize` query struct.
 * =============================================================================
 */

//! Query-string deserialization helpers.
//!
//! `serde_urlencoded` hands every query parameter to the deserializer as a
//! **string**. A plain `Option<u32>` field is fine on its own — the crate's
//! own `Part` deserializer parses it — but the moment a struct carries a
//! `#[serde(flatten)]` child, serde buffers the whole parameter map into
//! `Content` values first, and every value in there is a `Content::String`.
//! Deserializing a number from that buffer fails, so a *documented* numeric
//! query parameter is answered with the framework's generic
//! `400 The request is not valid.` — the filter is not applied, and the caller
//! cannot tell a bad value from a value the extractor refused to read.
//!
//! That is exactly what happened to `GET /journal/export` (flattened
//! `JournalQuery`) and `GET /audit/export` (flattened `AuditQuery`): the
//! Journal's **Export CSV** button sends `priority` whenever the
//! System (journald) source is selected, so exporting that source always
//! failed with "The request is not valid." while the same filter worked on
//! `/journal/entries`.
//!
//! [`deserialize_opt_number`] accepts both shapes — a real JSON number and a
//! numeric string — so one field annotation keeps a parameter working whether
//! or not the struct is flattened. An empty value means "not set", which is
//! what a cleared filter sends.

use serde::Deserializer;
use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

/// Deserialize an `Option<T>` number from either a number or a numeric string.
///
/// `T` only needs `TryFrom<u64>` and `FromStr`, which covers every unsigned
/// integer width used by a query parameter (`u8`, `u32`, `u64`, `usize`).
pub fn deserialize_opt_number<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: TryFrom<u64> + FromStr,
    <T as TryFrom<u64>>::Error: fmt::Display,
    <T as FromStr>::Err: fmt::Display,
{
    deserializer.deserialize_option(OptNumberVisitor(PhantomData))
}

struct OptNumberVisitor<T>(PhantomData<T>);

impl<'de, T> serde::de::Visitor<'de> for OptNumberVisitor<T>
where
    T: TryFrom<u64> + FromStr,
    <T as TryFrom<u64>>::Error: fmt::Display,
    <T as FromStr>::Err: fmt::Display,
{
    type Value = Option<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a number or a numeric string")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(None)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(NumberVisitor(PhantomData))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        NumberVisitor(PhantomData).visit_u64(value)
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        NumberVisitor(PhantomData).visit_i64(value)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        NumberVisitor(PhantomData).visit_str(value)
    }
}

/// The inner visitor: the actual number-or-string parsing.
struct NumberVisitor<T>(PhantomData<T>);

impl<'de, T> serde::de::Visitor<'de> for NumberVisitor<T>
where
    T: TryFrom<u64> + FromStr,
    <T as TryFrom<u64>>::Error: fmt::Display,
    <T as FromStr>::Err: fmt::Display,
{
    type Value = Option<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a number or a numeric string")
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        T::try_from(value)
            .map(Some)
            .map_err(|e| E::custom(e.to_string()))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        match u64::try_from(value) {
            Ok(value) => self.visit_u64(value),
            Err(_) => Err(E::custom("a count cannot be negative")),
        }
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        // A cleared filter arrives as `key=` — that means "not set", not a
        // bad value, so the request keeps working instead of turning a
        // cleared box into a 400.
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        trimmed
            .parse::<T>()
            .map(Some)
            .map_err(|e| E::custom(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    /// The shape that broke: a `#[serde(flatten)]` child struct. serde buffers
    /// the whole parameter map into `Content::String` values before the child
    /// sees it, so every field arrives as a string.
    #[derive(Deserialize, Debug, Default)]
    struct Flattened {
        #[serde(flatten)]
        inner: Inner,
        #[serde(default)]
        format: Option<String>,
    }

    #[derive(Deserialize, Debug, Default)]
    struct Inner {
        #[serde(default, deserialize_with = "deserialize_opt_number")]
        limit: Option<usize>,
        #[serde(default, deserialize_with = "deserialize_opt_number")]
        priority: Option<u8>,
        #[serde(default)]
        source: Option<String>,
    }

    /// The regression this module exists for: a documented numeric parameter
    /// reached the deserializer as a string and was refused, so the endpoint
    /// answered `400 The request is not valid.`
    #[test]
    fn test_flattened_query_accepts_its_numeric_fields() {
        let parsed: Flattened =
            serde_urlencoded::from_str("source=system&priority=6&limit=50&format=csv")
                .expect("a flattened query struct must accept its numeric fields");
        assert_eq!(parsed.inner.source.as_deref(), Some("system"));
        assert_eq!(parsed.inner.priority, Some(6));
        assert_eq!(parsed.inner.limit, Some(50));
        assert_eq!(parsed.format.as_deref(), Some("csv"));
    }

    #[test]
    fn test_absent_and_empty_numbers_mean_not_set() {
        let parsed: Flattened = serde_urlencoded::from_str("source=app&priority=")
            .expect("an empty value means 'cleared', not invalid");
        assert_eq!(parsed.inner.priority, None);
        assert_eq!(parsed.inner.limit, None);

        let parsed: Flattened =
            serde_urlencoded::from_str("source=app").expect("an absent key means not set");
        assert_eq!(parsed.inner.priority, None);
    }

    #[test]
    fn test_a_non_numeric_value_is_an_error_not_a_silent_zero() {
        let err = serde_urlencoded::from_str::<Flattened>("priority=high")
            .expect_err("'high' is not a priority");
        let text = err.to_string().to_lowercase();
        assert!(
            text.contains("invalid digit") || text.contains("number"),
            "{err}"
        );
    }

    #[test]
    fn test_an_out_of_range_value_is_refused() {
        // 300 does not fit the `u8` a syslog priority is stored in.
        assert!(serde_urlencoded::from_str::<Flattened>("priority=300").is_err());
    }

    #[test]
    fn test_a_negative_value_is_refused() {
        assert!(serde_urlencoded::from_str::<Flattened>("limit=-1").is_err());
    }

    #[test]
    fn test_a_real_number_still_deserializes() {
        // A struct with no flatten hands serde a real integer; the visitor must
        // accept that shape too, so one annotation works in both places.
        #[derive(Deserialize)]
        struct Plain {
            #[serde(default, deserialize_with = "deserialize_opt_number")]
            limit: Option<u32>,
        }
        let parsed: Plain = serde_json::from_str(r#"{"limit":42}"#).expect("parses");
        assert_eq!(parsed.limit, Some(42));
        let parsed: Plain = serde_json::from_str(r#"{"limit":"42"}"#).expect("parses");
        assert_eq!(parsed.limit, Some(42));
        let parsed: Plain = serde_json::from_str("{}").expect("parses");
        assert_eq!(parsed.limit, None);
    }
}
