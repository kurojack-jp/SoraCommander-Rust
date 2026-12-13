//! Startup check ordering and results shared by future Windows launchers.
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    TunnelPresent,
    BrokerPresent,
    WaitBroker(u8),
    PortFree(u16),
    PortListening(u16),
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchCheck {
    Help,
    AllowedRoots,
    Readiness(Vec<Probe>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum AllowedRoots {
    Valid,
    Skipped(Vec<usize>),
    Refused { line: usize, reason: &'static str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeError {
    pub winerror: Option<i32>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckOutcome {
    pub exit_code: u8,
    pub lines: Vec<String>,
}

impl CheckOutcome {
    fn code(exit_code: u8) -> Self {
        Self { exit_code, lines: Vec::new() }
    }

    fn hold(exit_code: u8, line: String) -> Self {
        Self { exit_code, lines: vec![format!("[HOLD] {line}")] }
    }
}

impl LaunchCheck {
    /// This parses only the documented startup flags and returns usage errors
    /// for the launcher to map to exit code 2.
    pub fn parse<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<Self, &'static str> {
        let mut args = args.into_iter();
        let (mut tunnel, mut broker, mut roots) = (false, false, false);
        let (mut wait, mut free, mut listening) = (None, None, None);
        while let Some(input) = args.next() {
            let (flag, value) = input.split_once('=').map_or((input, None), |(flag, value)| (flag, Some(value)));
            match flag {
                "-h" | "--help" if value.is_none() => return Ok(Self::Help),
                "--tunnel-absent" if value.is_none() => tunnel = true,
                "--broker-absent" if value.is_none() => broker = true,
                "--allowed-roots" if value.is_none() => roots = true,
                "--wait-broker" | "--port-free" | "--port-listening" => {
                    let input = value.or_else(|| args.next()).ok_or("missing launch check value")?;
                    let number = input.trim().parse::<u16>().ok().filter(|number| *number != 0);
                    match flag {
                        "--wait-broker" => wait = Some(number.filter(|value| *value <= 120)
                            .ok_or("SECONDS must be between 1 and 120")? as u8),
                        "--port-free" => free = Some(number.ok_or("PORT must be between 1 and 65535")?),
                        "--port-listening" => listening = Some(number.ok_or("PORT must be between 1 and 65535")?),
                        _ => unreachable!(),
                    }
                }
                _ => return Err("unrecognized launch check"),
            }
        }
        let readiness = [
            tunnel.then_some(Probe::TunnelPresent),
            broker.then_some(Probe::BrokerPresent),
            wait.map(Probe::WaitBroker),
            free.map(Probe::PortFree),
            listening.map(Probe::PortListening),
        ].into_iter().flatten().collect::<Vec<_>>();
        match (roots, readiness.is_empty()) {
            (true, true) => Ok(Self::AllowedRoots),
            (true, false) => Err("--allowed-roots must be used by itself"),
            (false, true) => Err("select at least one launch check"),
            (false, false) => Ok(Self::Readiness(readiness)),
        }
    }

    /// Evaluate using supplied check results. A failure does not start a
    /// process or proceed to a later check.
    pub fn evaluate(
        self, checkout: &Path, mut probe: impl FnMut(Probe) -> Result<bool, ProbeError>,
        allowed_roots: impl FnOnce() -> AllowedRoots,
    ) -> CheckOutcome {
        let checks = match self {
            Self::Help => return CheckOutcome::code(0),
            Self::AllowedRoots => return match allowed_roots() {
                AllowedRoots::Valid => CheckOutcome::code(0),
                AllowedRoots::Skipped(lines) => CheckOutcome {
                    exit_code: 8,
                    lines: lines.into_iter().map(|line| format!("{line}: folder does not exist")).collect(),
                },
                AllowedRoots::Refused { line, reason } => CheckOutcome {
                    exit_code: 9, lines: vec![format!("{line}: {reason}")],
                },
            },
            Self::Readiness(checks) => checks,
        };
        if checkout.as_os_str().as_encoded_bytes().contains(&b' ') {
            return CheckOutcome::hold(6,
                "The folder path contains a space. Move Sora Commander to a folder without spaces.".into());
        }

        let path = checkout.as_os_str().as_encoded_bytes();
        if path.iter().any(|byte| !byte.is_ascii_graphic() || b"&%^!()\"<>|".contains(byte)) {
            return CheckOutcome::hold(6,
                "The folder path contains an unsupported character. Move Sora Commander to a simpler path.".into());
        }

        for check in checks {
            let (description, blocked, code) = match check {
                Probe::TunnelPresent => ("tunnel processes", true, 3),
                Probe::BrokerPresent => ("Broker pipes", true, 5),
                Probe::WaitBroker(_) => ("Broker pipes", false, 4),
                Probe::PortFree(_) => ("the loopback port", false, 3),
                Probe::PortListening(_) => ("TCP listeners", true, 3),
            };
            match probe(check) {
                Ok(result) if result == blocked => return CheckOutcome::code(code),
                Ok(_) => {}
                Err(error) => {
                    let detail = error.winerror.map_or_else(String::new, |error| format!(" [WinError {error}]"));
                    return CheckOutcome::hold(7, format!("Could not check {description}.{detail}"));
                }
            }
        }
        CheckOutcome::code(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_use_fixed_check_order_and_require_values_in_range() {
        let args = ["--port-free=65535", "--wait-broker", "120", "--broker-absent", "--tunnel-absent"];
        assert_eq!(LaunchCheck::parse(args), Ok(LaunchCheck::Readiness(vec![
            Probe::TunnelPresent, Probe::BrokerPresent, Probe::WaitBroker(120), Probe::PortFree(65535),
        ])));
        for invalid in [
            vec![], vec!["--port-free"], vec!["--port-listening", "0"], vec!["--port-free=65536"],
            vec!["--wait-broker=121"], vec!["--broker-abs"], vec!["--allowed-roots", "--tunnel-absent"],
        ] { assert!(LaunchCheck::parse(invalid).is_err()); }
        assert_eq!(LaunchCheck::parse(["--help"]), Ok(LaunchCheck::Help));
    }

    #[test]
    fn readiness_stops_on_the_first_blocked_or_unavailable_check() {
        let checkout = Path::new(r"D:\Synthetic");
        let checks = ["--wait-broker", "30", "--broker-absent", "--port-free", "8765"];
        let mut observed = Vec::new();
        let result = LaunchCheck::parse(checks).unwrap().evaluate(checkout, |check| {
            observed.push(check);
            Ok(false)
        }, || unreachable!());
        assert_eq!(observed, [Probe::BrokerPresent, Probe::WaitBroker(30)]);
        assert_eq!(result.exit_code, 4);
        observed.clear();
        let pair = LaunchCheck::parse(["--broker-absent", "--tunnel-absent", "--port-listening=8765"])
            .unwrap().evaluate(checkout, |check| { observed.push(check); Ok(true) }, || unreachable!());
        assert_eq!(observed, [Probe::TunnelPresent]);
        assert_eq!(pair.exit_code, 3);
        let result = LaunchCheck::parse(checks).unwrap().evaluate(checkout,
            |_| Ok(true), || unreachable!());
        assert_eq!(result.exit_code, 5);
        let result = LaunchCheck::parse(checks).unwrap().evaluate(checkout,
            |_| Err(ProbeError { winerror: Some(5) }), || unreachable!());
        assert_eq!(result, CheckOutcome { exit_code: 7,
            lines: vec!["[HOLD] Could not check Broker pipes. [WinError 5]".into()] });
        let result = LaunchCheck::parse(checks).unwrap().evaluate(checkout,
            |check| Ok(check != Probe::BrokerPresent), || unreachable!());
        assert_eq!(result.exit_code, 0);
    }

    #[test]
    fn spaced_path_blocks_readiness_but_roots_check_is_independent() {
        let checkout = Path::new(r"D:\Synthetic folder");
        let check = LaunchCheck::parse(["--broker-absent"]).unwrap().evaluate(
            checkout, |_| unreachable!(), || unreachable!());
        assert_eq!(check.exit_code, 6);
        assert!(check.lines[0].starts_with("[HOLD] The folder path contains a space."));
        for raw in ["D:\\bad&folder", "D:\\bad%folder", "D:\\bad\tfolder", "D:\\\u{65e5}"] {
            let hold = LaunchCheck::parse(["--broker-absent"]).unwrap().evaluate(
                Path::new(raw), |_| unreachable!(), || unreachable!());
            assert_eq!(hold.exit_code, 6);
            assert!(hold.lines[0].starts_with("[HOLD] The folder path contains an unsupported character."));
        }
        for (roots, expected) in [
            (AllowedRoots::Valid, 0), (AllowedRoots::Skipped(vec![3]), 8),
            (AllowedRoots::Refused { line: 4, reason: "configuration unavailable or invalid" }, 9),
        ] {
            let result = LaunchCheck::parse(["--allowed-roots"]).unwrap().evaluate(
                checkout, |_| unreachable!(), || roots);
            assert_eq!(result.exit_code, expected);
            if expected == 8 { assert_eq!(result.lines, ["3: folder does not exist"]); }
        }
    }
}
