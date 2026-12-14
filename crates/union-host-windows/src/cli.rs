use serde::{Deserialize, Serialize};

pub const HELP: &str = "union-host --inventory-only [--json]\nunion-host --probe [--seconds 10] [--monitor-index N] [--json]\n\nNo mode: no capture and exit 2. --probe explicitly consents to capture the\nselected monitor (default: primary). Monitor indices are zero-based in the\nEnumDisplayMonitors order reported by the probe. 1 <= seconds <= 60.\nNo networking, input injection, clipboard, recording or software codec fallback.\nOne-frame hardware H.264 probe; native Windows execution NOT VERIFIED.\n--seconds bounds capture wait; encoder/drain has a further 5-second budget.\nPROBE ONLY: captured BGRA pixels are CPU-read back and converted to NV12 in RAM.\n--inventory-only initializes COM/MF and enumerates hardware H.264/NV12 MFTs,\nwithout activating an encoder or capturing a desktop. --help does no probing.";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    InventoryOnly,
    Probe,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Args {
    pub mode: Mode,
    pub seconds: u64,
    pub monitor_index: Option<usize>,
    pub json: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ParseResult {
    Help,
    Run(Args),
}

impl Args {
    pub fn parse(arguments: impl IntoIterator<Item = String>) -> Result<ParseResult, String> {
        let values: Vec<String> = arguments.into_iter().collect();
        if values == ["--help"] || values == ["-h"] {
            return Ok(ParseResult::Help);
        }
        let mut iter = values.into_iter();
        let mut mode = None;
        let mut seconds = None;
        let mut monitor_index = None;
        let mut json = false;
        while let Some(value) = iter.next() {
            match value.as_str() {
                "--probe" | "--inventory-only" => {
                    if mode.is_some() {
                        return Err("specify exactly one mode, once".into());
                    }
                    mode = Some(if value == "--probe" {
                        Mode::Probe
                    } else {
                        Mode::InventoryOnly
                    });
                }
                "--seconds" if seconds.is_none() => {
                    let value = iter.next().ok_or("--seconds needs a value")?;
                    if !value.bytes().all(|c| c.is_ascii_digit()) || value.is_empty() {
                        return Err("--seconds must be a decimal integer from 1 through 60".into());
                    }
                    let value: u64 = value.parse().map_err(|_| "invalid --seconds")?;
                    if !(1..=60).contains(&value) {
                        return Err("--seconds must be from 1 through 60".into());
                    }
                    seconds = Some(value);
                }
                "--monitor-index" if monitor_index.is_none() => {
                    let value = iter.next().ok_or("--monitor-index needs a value")?;
                    if !value.bytes().all(|c| c.is_ascii_digit()) || value.is_empty() {
                        return Err("--monitor-index must be a nonnegative decimal integer".into());
                    }
                    monitor_index = Some(value.parse().map_err(|_| "invalid --monitor-index")?);
                }
                "--json" if !json => json = true,
                _ => return Err(format!("unknown, duplicate or misplaced argument: {value}")),
            }
        }
        let mode = mode.ok_or("explicit --probe or --inventory-only is required")?;
        if mode == Mode::InventoryOnly && (seconds.is_some() || monitor_index.is_some()) {
            return Err("--seconds and --monitor-index require --probe".into());
        }
        Ok(ParseResult::Run(Self {
            mode,
            seconds: seconds.unwrap_or(10),
            monitor_index,
            json,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(values: &[&str]) -> Result<ParseResult, String> {
        Args::parse(values.iter().map(|value| (*value).to_owned()))
    }

    #[test]
    fn launch_requires_explicit_consent_mode() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["--json"]).is_err());
        assert_eq!(parse(&["--help"]), Ok(ParseResult::Help));
    }

    #[test]
    fn probe_default_is_primary_for_ten_seconds() {
        assert_eq!(
            parse(&["--probe", "--json"]),
            Ok(ParseResult::Run(Args {
                mode: Mode::Probe,
                seconds: 10,
                monitor_index: None,
                json: true,
            }))
        );
    }

    #[test]
    fn explicit_monitor_and_duration() {
        assert_eq!(
            parse(&["--probe", "--monitor-index", "0", "--seconds", "1"]),
            Ok(ParseResult::Run(Args {
                mode: Mode::Probe,
                seconds: 1,
                monitor_index: Some(0),
                json: false,
            }))
        );
        assert!(parse(&["--probe", "--seconds", "60"]).is_ok());
    }

    #[test]
    fn rejects_bad_missing_duplicate_and_conflicting_arguments() {
        for values in [
            vec!["--probe", "--inventory-only"],
            vec!["--probe", "--probe"],
            vec!["--probe", "--seconds"],
            vec!["--probe", "--seconds", "0"],
            vec!["--probe", "--seconds", "61"],
            vec!["--probe", "--seconds", "-1"],
            vec!["--probe", "--seconds", "1.5"],
            vec!["--probe", "--seconds", "+1"],
            vec!["--probe", "--seconds", "18446744073709551616"],
            vec!["--probe", "--monitor-index", "-1"],
            vec!["--probe", "--monitor-index"],
            vec!["--inventory-only", "--seconds", "1"],
            vec!["--inventory-only", "--monitor-index", "0"],
            vec!["--probe", "--seconds", "1", "--seconds", "2"],
            vec!["--probe", "--json", "--json"],
            vec!["--unknown"],
            vec!["--help", "--probe"],
        ] {
            assert!(parse(&values).is_err(), "accepted {values:?}");
        }
    }

    #[test]
    fn inventory_has_no_capture_consent() {
        assert_eq!(
            parse(&["--inventory-only"]),
            Ok(ParseResult::Run(Args {
                mode: Mode::InventoryOnly,
                seconds: 10,
                monitor_index: None,
                json: false,
            }))
        );
    }
}
