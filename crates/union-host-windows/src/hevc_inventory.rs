use serde::{Deserialize, Serialize};

/// Registered hardware encoder candidates only; no activation or encoding test.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "enumeration_only", rename_all = "snake_case")]
pub(crate) enum Inventory {
    NoMatches,
    Matches { count: u32 },
    Failed { hresult: i32 },
}

#[cfg(any(windows, test))]
pub(crate) fn inventory(
    mode: crate::cli::Mode,
    enumerate: impl FnOnce() -> Result<u32, i32>,
) -> Option<Inventory> {
    (mode == crate::cli::Mode::ServeView).then(|| match enumerate() {
        Ok(0) => Inventory::NoMatches,
        Ok(count) => Inventory::Matches { count },
        Err(hresult) => Inventory::Failed { hresult },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Mode;
    use serde_json::json;

    #[test]
    fn distinguishes_no_matches_from_failure_and_registration_from_encoding() {
        for (result, expected) in [
            (Ok(0), json!({"enumeration_only": "no_matches"})),
            (Ok(2), json!({"enumeration_only": "matches", "count": 2})),
            (
                Err(-1),
                json!({"enumeration_only": "failed", "hresult": -1}),
            ),
        ] {
            let outcome = inventory(Mode::ServeView, || result);
            assert_eq!(serde_json::to_value(outcome).unwrap(), expected);
        }
    }

    #[test]
    fn other_modes_never_enumerate_hevc() {
        for mode in [
            Mode::InventoryOnly,
            Mode::Probe,
            Mode::SyntheticFixture,
            Mode::SyntheticStream,
            Mode::SyntheticVideoLoopback,
        ] {
            assert!(inventory(mode, || panic!("unexpected HEVC query")).is_none());
        }
    }
}
