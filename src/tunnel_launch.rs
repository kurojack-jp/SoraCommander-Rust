//! Local, fail-closed admission and launch of the fixed tunnel profiles.
mod startup_log;
mod unified;
use crate::{
    launch_checks::{LaunchCheck, Probe, ProbeError},
    process_list::tunnel_client_present,
    screen_capture::valid_package_family,
    windows_broker_identity::{local_owner_evidence, process_elevated},
    windows_broker_pipe::broker_pipe_present,
    read_files::{DosPath, ReadRoots, TunnelPathKind, open_tunnel_path, same_tunnel_file},
    read_files::allowed_roots_config::{OwnerSetting, open_tunnel_key, read_owner_setting},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString, fs::File, io::{self, Read}, net::{Ipv4Addr, TcpListener},
    path::Path, process::{Command, Stdio}, sync::Mutex,
};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};

// SHA-256 of the EXE inside the official v0.0.22 runtime archive
// (b657fc0fc18b7b6a8b8ecb77f894b9edf6743a826f0f55c83bacfacd60d363e7), not of the archive.
const CLIENT_SHA256: Option<&str> = Some("c1312f22ba4bfa536fa2a321a055c535eb715d495f293bbb7721c8916a10e42c");
const PORT: u16 = 8080;
const HOST: &str = "/target/debug/sora-commander-rust.exe";
const MCP_COMMAND_HOST: &str = r#"{checkout}/target/debug/sora-commander-rust.exe"#;
const MCP_COMMAND_ROOT: &str = r#" --read-root "{root}""#;
const MAX_ROOTS: usize = 16;
const MAX_COMMAND_CHARS: usize = 8000;
const CONFIRM: &str = "[CONFIRM] Type START to open this read-only tunnel once. Anything else cancels.";
const CHILD_ENV: &[&str] = &[
    "USERPROFILE", "SystemRoot", "WINDIR", "SystemDrive", "ProgramFiles", "ProgramFiles(x86)",
    "ProgramW6432", "ProgramData", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP",
];
const CHECK_OK: &str = "[OK] Tunnel prerequisites are present. Nothing started.";

#[derive(Clone, Copy)]
pub enum Mode { ReadOnly, Command, Screen, WindowAction, Unified }

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrokerPolicy { None, Existing, Own }

#[derive(Clone, Copy)]
struct FolderSpec {
    setting: OwnerSetting,
    prefix: &'static str,
    unavailable: Hold,
    format: Hold,
    count: Hold,
    path: Hold,
}

const READ_FOLDERS: FolderSpec = FolderSpec {
    setting: OwnerSetting::TunnelRoots, prefix: "read:",
    unavailable: ROOTS_UNAVAILABLE, format: ROOTS_FORMAT, count: ROOTS_COUNT, path: ROOTS_PATH,
};

struct CommandMode {
    folders: FolderSpec,
    mcp_flags: &'static str,
    argument: &'static str,
    header: &'static str,
    folder_label: &'static str,
    notices: [&'static str; 2],
}

struct ScreenMode {
    setting: OwnerSetting,
    args_prefix: &'static str,
    heading: &'static str,
    notices: &'static [&'static str],
}

struct ModeSpec {
    word: &'static [u8],
    broker: BrokerPolicy,
    prompt: &'static str,
    command: Option<CommandMode>,
    screen: Option<ScreenMode>,
}

impl Mode {
    fn spec(self) -> ModeSpec {
        match self {
            Self::ReadOnly => ModeSpec { word: b"START", prompt: CONFIRM, broker: BrokerPolicy::None, command: None, screen: None },
            Self::Command => ModeSpec {
                word: b"START COMMANDS",
                broker: BrokerPolicy::Existing,
                prompt: "[CONFIRM] Type START COMMANDS to open this command tunnel once. Anything else cancels.",
                screen: None,
                command: Some(CommandMode {
                    folders: FolderSpec {
                        setting: OwnerSetting::TunnelCommandRoots, prefix: "run:",
                        unavailable: Hold(17, "[HOLD] The tunnel command folder list is missing or unreadable."),
                        format: Hold(17, r#"[HOLD] Every line of the tunnel command folder list must be "run: <folder>", in UTF-8."#),
                        count: Hold(17, "[HOLD] The tunnel command folder list must name 1 to 16 folders."),
                        path: Hold(17, "[HOLD] A folder path in the tunnel command folder list is not supported."),
                    },
                    mcp_flags: " --tunnel-command --dev-broker-read --dev-broker-effects",
                    argument: r#" --command-check-root "{root}""#,
                    header: "[INFO] ChatGPT can ask to run commands in these folders",
                    folder_label: "COMMAND FOLDER",
                    notices: [
                        "[INFO] Every command needs your approval in the local review window.",
                        "[INFO] Approved commands run with your rights and can reach other folders. Their output is sent to ChatGPT.",
                    ],
                }),
            },
            Self::Screen => ModeSpec {
                word: b"START SCREEN",
                broker: BrokerPolicy::None,
                prompt: "[CONFIRM] Type START SCREEN to open this screen tunnel once. Anything else cancels.",
                command: None,
                screen: Some(ScreenMode {
                    setting: OwnerSetting::TunnelScreenApp,
                    args_prefix: " --tunnel-screen --screen-app ",
                    heading: "[INFO] ChatGPT can take pictures of this application's window:",
                    notices: &[
                        "[INFO] It can do so at any time until you stop this tunnel with Ctrl+C.",
                        "[INFO] Everything visible in that window is sent to ChatGPT, including account names, keys, passwords and messages shown there.",
                        "[INFO] Sora Commander cannot recognize secrets in a picture. Hide them before you continue.",
                    ],
                }),
            },
            Self::Unified => {
                let mut command = Self::Command.spec().command.expect("command profile");
                command.mcp_flags = " --tunnel-unified";
                let mut screen = Self::WindowAction.spec().screen.expect("window profile");
                screen.args_prefix = " --screen-app ";
                screen.notices = &[
                    "[INFO] Screenshots of this window need no further prompt. Hide passwords, keys and private messages before starting.",
                    "[INFO] Each press, scroll or field replacement needs separate local approval. The app may save or send by itself.",
                    "[INFO] This starts a new Owner Broker with window actions enabled. Existing Brokers are never adopted.",
                    "[INFO] Press Ctrl+C here once to stop this tunnel and its Broker.",
                ];
                ModeSpec {
                    word: b"START UNIFIED", broker: BrokerPolicy::Own,
                    prompt: "[CONFIRM] Type START UNIFIED to start the Broker and open this combined tunnel once. Anything else cancels.",
                    command: Some(command), screen: Some(screen),
                }
            }
            Self::WindowAction => ModeSpec {
                word: b"START WINDOW ACTIONS",
                broker: BrokerPolicy::Existing,
                prompt: "[CONFIRM] Type START WINDOW ACTIONS to open this window action tunnel once. Anything else cancels.",
                command: None,
                screen: Some(ScreenMode {
                    setting: OwnerSetting::TunnelScreenApp,
                    args_prefix: " --tunnel-window-action --screen-app ",
                    heading: "[INFO] ChatGPT can take pictures of this application's window and ask to operate it:",
                    notices: &[
                        "[INFO] It can ask for one press, one scroll or one field replacement at a time. Each one needs your approval in the local review window.",
                        "[INFO] Everything visible in that window, and every text it asks to enter, passes through ChatGPT. Hide keys, passwords and private messages before you continue.",
                        "[INFO] The application may save or send by itself, even without Enter.",
                        "[INFO] This works only if the Broker was started with window actions on. This check does not test that.",
                        "[INFO] To stop, press Ctrl+C here. An open review window then closes.",
                    ],
                }),
            },
        }
    }
}

struct Input<'a> {
    mode: Mode,
    elevated: Option<bool>,
    checkout: &'a str,
    profile: Option<&'a str>,
    image: Option<&'a Path>,
    pin: Option<&'a str>,
    port: u16,
}

struct Checked<'a> {
    input: &'a Input<'a>,
    profile: &'a str,
    client: String,
    id: String,
    folders: Vec<String>,
    command_folders: Vec<String>,
    screen_app: Option<String>,
    command: String,
    held: Vec<File>,
    // Keep the checked parent chains stable for the entire combined session.
    _walks: Vec<crate::read_files::Walk>,
}

#[derive(Clone, Copy)]
pub(crate) struct Hold(u8, &'static str);
const ELEVATED: Hold = Hold(19, "[HOLD] This is an administrator console. Open a normal PowerShell window and try again.");
const ELEVATION_UNKNOWN: Hold = Hold(7, "[HOLD] Could not check whether this is an administrator console.");
const BAD_CHECKOUT: Hold = Hold(6, "[HOLD] Checkout must be an absolute local path without unsupported characters.");
const BUSY: Hold = Hold(3, "[HOLD] A tunnel client is already running or the loopback port is in use.");
const BROKER_ABSENT: Hold = Hold(3, "[HOLD] Start the local Owner Broker first.");
const BROKER_UNKNOWN: Hold = Hold(7, "[HOLD] Could not verify local Owner Broker readiness.");
const BROKER_BUSY: Hold = Hold(3, "[HOLD] Another Broker is present. Stop it yourself before starting the unified tunnel.");
const BROKER_REFUSED: Hold = Hold(16, "[HOLD] Could not verify the checkout Broker executable.");
const BROKER_EXE: &str = "/target/debug/sora-commander-broker.exe";
const PROBE_FAILED: Hold = Hold(7, "[HOLD] Could not check tunnel processes or the loopback port.");
const HOST_REFUSED: Hold = Hold(16, "[HOLD] The checkout Host could not be verified as this executable.");
const NO_PIN: Hold = Hold(10, "[HOLD] The tunnel client EXE hash has not been pinned.");
const CLIENT_SETTING_UNAVAILABLE: Hold = Hold(10, "[HOLD] The tunnel client setting is missing or unreadable.");
const CLIENT_SETTING_FORMAT: Hold = Hold(10, r#"[HOLD] The tunnel client setting must contain exactly one "client: <path to the EXE>" line."#);
const CLIENT_REFUSED: Hold = Hold(10, "[HOLD] The pinned tunnel client file could not be verified.");
const ROOT_REFUSED: Hold = Hold(13, "[HOLD] A listed folder could not be admitted exactly as written.");
const OVERLAP: Hold = Hold(13, "[HOLD] Listed folders must not overlap.");
const ROOTS_UNAVAILABLE: Hold = Hold(17, "[HOLD] The tunnel folder list is missing or unreadable.");
const ROOTS_FORMAT: Hold = Hold(17, r#"[HOLD] Every line of the tunnel folder list must be "read: <folder>", in UTF-8."#);
const ROOTS_COUNT: Hold = Hold(17, "[HOLD] The tunnel folder list must name 1 to 16 folders.");
const ROOTS_PATH: Hold = Hold(17, "[HOLD] A folder path in the tunnel folder list is not supported.");
const SCREEN_SETTING_UNAVAILABLE: Hold = Hold(17, "[HOLD] The screen application setting is missing or unreadable.");
const SCREEN_SETTING_FORMAT: Hold = Hold(17, r#"[HOLD] The screen application setting must contain exactly one "app: <package family name>" line."#);
const SCREEN_APPS_FORMAT: Hold = Hold(17, r#"[HOLD] The screen application list must contain 1 to 4 different "app: <package family name>" lines."#);
const ROOTS_LENGTH: Hold = Hold(17, "[HOLD] The tunnel folder list is too long to start.");
const NOT_CONFIRMED: Hold = Hold(18, "[HOLD] The start was not confirmed on the local console.");
const ID_REFUSED: Hold = Hold(11, "[HOLD] The tunnel ID setting is missing, unreadable, or invalid.");
const KEY_REFUSED: Hold = Hold(12, "[HOLD] The tunnel key setting is missing, unreadable, or invalid.");
const START_REFUSED: Hold = Hold(14, "[HOLD] The tunnel client could not be started.");
const WAIT_FAILED: Hold = Hold(15, "[HOLD] The tunnel client exit could not be confirmed.");

fn probe_error() -> ProbeError { ProbeError { winerror: None } }

fn native_probe(probe: Probe) -> Result<bool, ProbeError> {
    match probe {
        Probe::TunnelPresent => tunnel_client_present().map_err(|_| probe_error()),
        Probe::PortFree(port) => match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => { drop(listener); Ok(true) }
            Err(error) if matches!(error.raw_os_error(), Some(10048 | 10013)) => Ok(false),
            Err(_) => Err(probe_error()),
        },
        _ => Err(probe_error()),
    }
}

fn command_probe(probe: Probe) -> Result<bool, ProbeError> {
    if probe != Probe::BrokerPresent { return native_probe(probe); }
    let owner = local_owner_evidence().ok().filter(|owner| owner.eligible()).ok_or_else(probe_error)?;
    broker_pipe_present(&owner.pipe_name()).map_err(|_| probe_error())
}

fn unified_probe(probe: Probe) -> Result<bool, ProbeError> {
    if probe == Probe::BrokerPresent && crate::process_list::broker_process_present().map_err(|_| probe_error())? {
        return Ok(true);
    }
    command_probe(probe)
}

fn check_broker(mode: &ModeSpec, probe: &mut impl FnMut(Probe) -> Result<bool, ProbeError>) -> Result<(), Hold> {
    if mode.broker == BrokerPolicy::None { return Ok(()); }
    match probe(Probe::BrokerPresent) {
        Ok(true) if mode.broker == BrokerPolicy::Own => Err(BROKER_BUSY),
        Ok(false) if mode.broker == BrokerPolicy::Existing => Err(BROKER_ABSENT),
        Ok(_) => Ok(()),
        Err(_) => Err(BROKER_UNKNOWN),
    }
}

fn supported_checkout(checkout: &str) -> bool {
    DosPath::parse(checkout).is_ok_and(|path| !path.parts.is_empty())
        && !checkout.bytes().any(|b| b"',;=".contains(&b))
}

fn one_line(bytes: &[u8], cap: usize) -> Option<&[u8]> {
    if bytes.len() > cap { return None; }
    Some(bytes.strip_suffix(b"\r\n").or_else(|| bytes.strip_suffix(b"\n")).unwrap_or(bytes))
}

fn tunnel_id(bytes: &[u8]) -> Option<String> {
    fn ascii_id(b: u8) -> bool { b.is_ascii_lowercase() || b.is_ascii_digit() }
    let (_, cap) = OwnerSetting::TunnelId.spec();
    let line = one_line(bytes, cap)?;
    let suffix = line.strip_prefix(b"tunnel_")?;
    let valid = match suffix.len() {
        32 => suffix.iter().copied().all(ascii_id),
        37 => suffix[4] == b'_' && suffix[..4].iter().chain(&suffix[5..]).copied().all(ascii_id),
        _ => false,
    };
    valid.then(|| String::from_utf8(line.to_vec()).expect("validated ASCII"))
}

fn valid_key(bytes: &[u8]) -> bool {
    let (_, cap) = OwnerSetting::TunnelKey.spec();
    one_line(bytes, cap).is_some_and(|key| (8..=4096).contains(&key.len())
        && key.iter().all(|byte| (0x21..=0x7e).contains(byte)))
}

fn hash(mut file: &File) -> io::Result<String> {
    let mut digest = Sha256::new();
    let mut chunk = [0; 16384];
    loop {
        let count = file.read(&mut chunk)?;
        if count == 0 { return Ok(digest.finalize().iter().map(|b| format!("{b:02x}")).collect()); }
        digest.update(&chunk[..count]);
    }
}

fn readiness(input: &Input<'_>, probe: impl FnMut(Probe) -> Result<bool, ProbeError>) -> Result<(), Hold> {
    if !supported_checkout(input.checkout) || (!matches!(input.mode, Mode::ReadOnly) && input.checkout.contains(' ')) {
        return Err(BAD_CHECKOUT);
    }
    let outcome = LaunchCheck::Readiness(vec![Probe::TunnelPresent, Probe::PortFree(input.port)])
        .evaluate(Path::new(input.checkout), probe, || unreachable!("readiness has no Owner settings"));
    match outcome.exit_code {
        0 => Ok(()),
        3 => Err(BUSY),
        6 => Err(BAD_CHECKOUT),
        _ => Err(PROBE_FAILED),
    }
}

fn parse_folders(bytes: &[u8], spec: FolderSpec) -> Result<Vec<String>, Hold> {
    if bytes.len() > spec.setting.spec().1 { return Err(spec.unavailable); }
    let text = std::str::from_utf8(bytes).map_err(|_| spec.format)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut folders = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') { continue; }
        let path = line.strip_prefix(spec.prefix).filter(|p| p.starts_with([' ', '\t']))
            .ok_or(spec.format)?.trim_start_matches([' ', '\t']);
        if !path.bytes().enumerate().all(|(index, byte)| byte.is_ascii_alphanumeric()
            || b" _-.()/\\\\ ".contains(&byte) || (index == 1 && byte == b':'))
        {
            return Err(spec.path);
        }
        let dos = DosPath::parse(path).map_err(|_| spec.path)?;
        if dos.parts.is_empty() || dos.parts.iter().any(|part| part.starts_with(' ')) {
            return Err(spec.path);
        }
        folders.push(path.replace('\\', "/"));
        if folders.len() > MAX_ROOTS { return Err(spec.count); }
    }
    if folders.is_empty() { return Err(spec.count); }
    Ok(folders)
}

pub(crate) fn parse_screen_app(bytes: &[u8]) -> Result<String, Hold> {
    if bytes.len() > OwnerSetting::TunnelScreenApp.spec().1 { return Err(SCREEN_SETTING_UNAVAILABLE); }
    single_value(bytes, "app:").filter(|name| valid_package_family(name))
        .map(str::to_owned).ok_or(SCREEN_SETTING_FORMAT)
}

/// The unified command line has one value containing up to four verified PFNs.
/// '+' is not a legal PFN character. Never put spaces or shell syntax in this field.
pub fn unified_screen_apps(value: &str) -> Option<Vec<&str>> {
    let mut apps=Vec::new();
    for app in value.split('+') {
        if apps.len()==4 || !valid_package_family(app)
            || apps.iter().any(|previous:&&str| previous.eq_ignore_ascii_case(app))
        { return None; }
        apps.push(app);
    }
    Some(apps)
}

fn parse_screen_apps(bytes:&[u8]) -> Result<String,Hold> {
    if bytes.len()>OwnerSetting::TunnelScreenApps.spec().1 { return Err(SCREEN_APPS_FORMAT); }
    let text=std::str::from_utf8(bytes).map_err(|_|SCREEN_APPS_FORMAT)?;
    let mut apps=Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let visible=line.trim_start_matches([' ','\t']);
        if visible.is_empty() || visible.starts_with('#') {continue;}
        let app=line.strip_prefix("app:")
            .filter(|tail| tail.starts_with([' ','\t']))
            .map(|tail|tail.trim_start_matches([' ','\t']))
            .filter(|app| valid_package_family(app)).ok_or(SCREEN_APPS_FORMAT)?;
        if apps.len()==4 {return Err(SCREEN_APPS_FORMAT);}
        apps.push(app);
    }
    let packed=apps.join("+");
    unified_screen_apps(&packed).ok_or(SCREEN_APPS_FORMAT)?;
    Ok(packed)
}

pub(crate) fn read_unified_screen_apps(profile:&str) -> Result<String,Hold> {
    if let Some(raw)=read_owner_setting(profile,OwnerSetting::TunnelScreenApps)
        .map_err(|_|SCREEN_SETTING_UNAVAILABLE)?
    { return parse_screen_apps(&raw); }
    let raw=read_owner_setting(profile,OwnerSetting::TunnelScreenApp)
        .map_err(|_|SCREEN_SETTING_UNAVAILABLE)?.ok_or(SCREEN_SETTING_UNAVAILABLE)?;
    parse_screen_app(&raw)
}

/// The value of the only line that is not blank or a comment.
fn single_value<'a>(bytes: &'a [u8], prefix: &str) -> Option<&'a str> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut values = text.lines().filter(|line| {
        let content = line.trim_start_matches([' ', '\t']);
        !content.is_empty() && !content.starts_with('#')
    });
    let value = values.next()?.strip_prefix(prefix)
        .filter(|tail| tail.starts_with([' ', '\t']))?.trim_start_matches([' ', '\t']);
    values.next().is_none().then_some(value)
}

/// Only the location comes from the Owner settings. The EXE must still match the pinned hash.
fn parse_client(bytes: &[u8]) -> Result<String, Hold> {
    if bytes.len() > OwnerSetting::TunnelClient.spec().1 { return Err(CLIENT_SETTING_UNAVAILABLE); }
    single_value(bytes, "client:")
        .filter(|path| DosPath::parse(path).is_ok_and(|dos| !dos.parts.is_empty()))
        .map(str::to_owned).ok_or(CLIENT_SETTING_FORMAT)
}

fn mcp_command(checkout: &str, folders: &[String], command_folders: &[String],
               screen_app: Option<&str>, mode: &ModeSpec) -> Result<String, Hold> {
    let mut command = MCP_COMMAND_HOST.replace("{checkout}", &checkout.replace('\\', "/"));
    if let Some(spec) = &mode.command { command.push_str(spec.mcp_flags); }
    if let Some(spec) = &mode.screen {
        command.push_str(spec.args_prefix);
        let app=screen_app.ok_or(SCREEN_SETTING_FORMAT)?;
        if mode.broker==BrokerPolicy::Own {
            unified_screen_apps(app).ok_or(SCREEN_APPS_FORMAT)?;
        } else if !valid_package_family(app) { return Err(SCREEN_SETTING_FORMAT); }
        command.push_str(app);
    }
    for folder in folders { command.push_str(&MCP_COMMAND_ROOT.replace("{root}", folder)); }
    if let Some(spec) = &mode.command {
        for folder in command_folders { command.push_str(&spec.argument.replace("{root}", folder)); }
    }
    // Checkout and all roots are already restricted to ASCII.
    let reserve = if mode.broker == BrokerPolicy::Own { unified::MAX_IDENTITY_CHARS } else { 0 };
    if command.len() + reserve > MAX_COMMAND_CHARS { return Err(ROOTS_LENGTH); }
    Ok(command)
}

fn listed_folders(profile: &str, spec: FolderSpec) -> Result<Vec<String>, Hold> {
    let raw = read_owner_setting(profile, spec.setting).ok().flatten().ok_or(spec.unavailable)?;
    parse_folders(&raw, spec)
}

fn hold_folders(profile: &str, folders: &[String]) -> Result<Vec<(crate::read_files::Walk, File)>, Hold> {
    // Do not publish private profile descendants even if ordinary read rules admit them.
    let profile_prefix = format!("{}/", crate::python_casefold::fold(&profile.replace('\\', "/")));
    if folders.iter().any(|folder| crate::python_casefold::fold(folder).starts_with(&profile_prefix)) {
        return Err(ROOT_REFUSED);
    }
    let guards = folders.iter()
        .map(|folder| open_tunnel_path(folder, TunnelPathKind::ReadFolder).map_err(|_| ROOT_REFUSED))
        .collect::<Result<Vec<_>, _>>()?;
    let roots = ReadRoots::from_args(folders.iter().flat_map(|folder| ["--read-root".to_owned(), folder.clone()]))
        .map_err(|_| ROOT_REFUSED)?;
    if roots.has_overlapping_roots() { return Err(OVERLAP); }
    Ok(guards)
}

fn checked<'a>(
    input: &'a Input<'a>, mode: &ModeSpec, probe: &mut impl FnMut(Probe) -> Result<bool, ProbeError>,
) -> Result<Checked<'a>, Hold> {
    match input.elevated {
        Some(true) => return Err(ELEVATED),
        None => return Err(ELEVATION_UNKNOWN),
        Some(false) => {}
    }
    readiness(input, &mut *probe)?;

    let host_path = format!("{}{HOST}", input.checkout);
    let (host_walk, host) = open_tunnel_path(&host_path, TunnelPathKind::Host).map_err(|_| HOST_REFUSED)?;
    let image = input.image.and_then(Path::to_str).ok_or(HOST_REFUSED)?;
    let (_image_walk, image) = open_tunnel_path(image, TunnelPathKind::Host).map_err(|_| HOST_REFUSED)?;
    if !same_tunnel_file(&host, &image).map_err(|_| HOST_REFUSED)? { return Err(HOST_REFUSED); }
    drop(image);
    drop(_image_walk);

    let pin = input.pin.ok_or(NO_PIN)?;
    let profile = input.profile.ok_or(CLIENT_SETTING_UNAVAILABLE)?;
    let raw_client = read_owner_setting(profile, OwnerSetting::TunnelClient).ok().flatten()
        .ok_or(CLIENT_SETTING_UNAVAILABLE)?;
    let client_path = parse_client(&raw_client)?;
    let (client_walk, client) = open_tunnel_path(&client_path, TunnelPathKind::Client).map_err(|_| CLIENT_REFUSED)?;
    if hash(&client).map_err(|_| CLIENT_REFUSED)? != pin { return Err(CLIENT_REFUSED); }

    let folders = listed_folders(profile, READ_FOLDERS)?;
    let command_folders = match &mode.command {
        Some(spec) => listed_folders(profile, spec.folders)?,
        None => Vec::new(),
    };
    let screen_app = match &mode.screen {
        Some(_) if mode.broker==BrokerPolicy::Own => Some(read_unified_screen_apps(profile)?),
        Some(spec) => {
            let raw = read_owner_setting(profile, spec.setting).ok().flatten().ok_or(SCREEN_SETTING_UNAVAILABLE)?;
            Some(parse_screen_app(&raw)?)
        }
        None => None,
    };
    let command = mcp_command(input.checkout, &folders, &command_folders, screen_app.as_deref(), mode)?;
    let guards = hold_folders(profile, &folders)?;
    let command_guards = hold_folders(profile, &command_folders)?;
    let raw_id = read_owner_setting(profile, OwnerSetting::TunnelId).ok().flatten().ok_or(ID_REFUSED)?;
    let id = tunnel_id(&raw_id).ok_or(ID_REFUSED)?;
    let (key_walk, key, bytes) = open_tunnel_key(profile).ok().flatten().ok_or(KEY_REFUSED)?;
    if !valid_key(&bytes) { return Err(KEY_REFUSED); }
    drop(bytes);

    let mut held = vec![host, client, key];
    let mut walks = Vec::new();
    if mode.broker == BrokerPolicy::Own {
        // The sibling is built by Cargo like the Host; neither may be a reparse point.
        let (walk, broker) = open_tunnel_path(&format!("{}{BROKER_EXE}", input.checkout), TunnelPathKind::Host)
            .map_err(|_| BROKER_REFUSED)?;
        if same_tunnel_file(&held[0], &broker).map_err(|_| BROKER_REFUSED)?
            || same_tunnel_file(&held[1], &broker).map_err(|_| BROKER_REFUSED)? { return Err(BROKER_REFUSED); }
        held.push(broker);
        walks.extend([host_walk, client_walk, key_walk, walk]);
    }
    for (walk, file) in guards.into_iter().chain(command_guards) {
        if mode.broker == BrokerPolicy::Own { walks.push(walk); }
        held.push(file);
    }
    check_broker(mode, probe)?;
    Ok(Checked { input, profile, client: client_path, id, folders, command_folders, screen_app, command, held, _walks: walks })
}

fn arguments(ready: &Checked<'_>) -> [String; 6] {
    let profile = ready.profile.replace('\\', "/");
    [
        "run".into(),
        format!("--control-plane.tunnel-id={}", ready.id),
        format!("--control-plane.api-key=file:{profile}/.config/sora-commander/tunnel-rust.key"),
        format!("--mcp.command={}", ready.command),
        "--mcp.stdio-failure-policy=exit".into(),
        format!("--health.listen-addr=127.0.0.1:{}", ready.input.port),
    ]
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "system" fn console_signal(event: u32) -> i32 {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        STOP.store(true, std::sync::atomic::Ordering::SeqCst);
        return 1;
    }
    0
}

struct ConsoleGuard;
impl ConsoleGuard {
    fn install() -> Result<Self, Hold> {
        STOP.store(false, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: the handler has static lifetime and only sets an atomic flag.
        if unsafe { SetConsoleCtrlHandler(Some(console_signal), 1) } == 0 { return Err(START_REFUSED); }
        Ok(Self)
    }
}
impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        // SAFETY: unregister the same handler registered by this guard.
        unsafe { SetConsoleCtrlHandler(Some(console_signal), 0); }
    }
}

fn launch(
    ready: Checked<'_>, environment: impl Fn(&str) -> Option<OsString>, emit: &mut impl FnMut(&str),
) -> Result<u8, Hold> {
    // The native handler is process-global. Keep installation and removal single-owner.
    static SIGNALS: Mutex<()> = Mutex::new(());
    let _single = SIGNALS.lock().map_err(|_| START_REFUSED)?;
    let _ctrl = ConsoleGuard::install()?;
    if matches!(ready.input.mode, Mode::Unified) {
        return unified::launch(ready, environment, emit);
    }
    let mut client = Command::new(&ready.client);
    client.current_dir(ready.input.checkout).args(arguments(&ready))
        .stdin(Stdio::null()).stdout(Stdio::inherit()).stderr(Stdio::inherit()).env_clear();
    for &name in CHILD_ENV {
        if name == "USERPROFILE" { client.env(name, ready.profile); }
        else if let Some(value) = environment(name) { client.env(name, value); }
    }
    emit("[INFO] Starting the tunnel client once, without retry.");
    let mut child = client.spawn().map_err(|_| START_REFUSED)?;
    let status = child.wait().map_err(|_| WAIT_FAILED)?;
    drop(ready.held);
    if let Some(code) = status.code() { emit(&format!("[INFO] Tunnel client exit code: {code}.")); }
    else { return Err(WAIT_FAILED); }
    Ok(if status.success() { 0 } else { 15 })
}

#[cfg(test)]
fn execute(
    start: bool, input: &Input<'_>, probe: impl FnMut(Probe) -> Result<bool, ProbeError>,
    environment: impl Fn(&str) -> Option<OsString>, interactive: bool,
    confirm: impl FnOnce() -> Option<Vec<u8>>, emit: impl FnMut(&str),
) -> u8 {
    execute_observed(start,input,probe,environment,interactive,confirm,emit).0
}

fn execute_observed(
    start: bool, input: &Input<'_>, mut probe: impl FnMut(Probe) -> Result<bool, ProbeError>,
    environment: impl Fn(&str) -> Option<OsString>, interactive: bool,
    confirm: impl FnOnce() -> Option<Vec<u8>>, mut emit: impl FnMut(&str),
) -> (u8,Option<Hold>) {
    let mode = input.mode.spec();
    let result = checked(input, &mode, &mut probe).and_then(|ready| {
        if start && !interactive && mode.broker == BrokerPolicy::None { return Err(NOT_CONFIRMED); }
        emit(&format!("[INFO] ChatGPT can read these folders ({}):", ready.folders.len()));
        for (index, folder) in ready.folders.iter().enumerate() {
            emit(&format!("[FOLDER {}] {folder}", index + 1));
        }
        if let Some(spec) = &mode.command {
            emit(&format!("{} ({}):", spec.header, ready.command_folders.len()));
            for (index, folder) in ready.command_folders.iter().enumerate() {
                emit(&format!("[{} {}] {folder}", spec.folder_label, index + 1));
            }
            for line in spec.notices { emit(line); }
        }
        if let Some(spec) = &mode.screen {
            let app = ready.screen_app.as_deref().ok_or(SCREEN_SETTING_FORMAT)?;
            if mode.broker==BrokerPolicy::Own && app.contains('+') {
                emit("[INFO] Shared applications; each capture or action targets only one window:");
                for member in unified_screen_apps(app).ok_or(SCREEN_APPS_FORMAT)? {
                    emit(&format!("[APP] {member}"));
                }
            } else { emit(&format!("{} {app}", spec.heading)); }
            for &line in spec.notices { emit(line); }
        }
        if !start { emit(CHECK_OK); return Ok(0); }
        if !interactive { return Err(NOT_CONFIRMED); }
        emit(mode.prompt);
        let selection = confirm();
        if selection.as_deref().and_then(|line| one_line(line, 64)) != Some(mode.word) {
            return Err(NOT_CONFIRMED);
        }
        // The checks before the prompt may be several minutes old.
        readiness(input, &mut probe)?;
        check_broker(&mode, &mut probe)?;
        if mode.broker==BrokerPolicy::Own
            && ready.screen_app.as_deref()!=Some(read_unified_screen_apps(ready.profile)?.as_str())
        { return Err(SCREEN_SETTING_UNAVAILABLE); }
        launch(ready, environment, &mut emit)
    });
    match result {
        Ok(code) => (code,None),
        Err(hold @ Hold(code, line)) => { emit(line); (code,Some(hold)) }
    }
}

fn startup_hold_reason(hold: Hold) -> startup_log::Reason {
    use startup_log::Reason::*;
    if hold.1 == SCREEN_SETTING_UNAVAILABLE.1 || hold.1 == SCREEN_SETTING_FORMAT.1 || hold.1 == SCREEN_APPS_FORMAT.1 { return ScreenSetting; }
    if hold.1 == HOST_REFUSED.1 { return HostIdentity; }
    if hold.1 == BROKER_UNKNOWN.1 || hold.1 == BROKER_REFUSED.1 { return BrokerIdentity; }
    match hold.0 {
        19 => AdminOrIdentity, 6 => Checkout, 3 => Busy, 7 => Probe,
        16 => BrokerIdentity, 10 => ClientPinOrSetting, 13 | 17 => Roots,
        18 => Confirmation, 11 => TunnelId, 12 => TunnelKey, 14 => ClientStart, 15 => ClientWait,
        20 => BrokerReady, 21 => BrokerExited, 22 => Cleanup, _ => Other,
    }
}

/// The executable hash, port, and location of the Owner settings are fixed.
/// The Owner settings name where the executable is.
/// The CLI never overrides admission or console confirmation with flags.
pub fn run(
    mode: Mode, start: bool, checkout: &str, profile: Option<&str>, interactive: bool,
    confirm: impl FnOnce() -> Option<Vec<u8>>, mut emit: impl FnMut(&str),
) -> u8 {
    let image = std::env::current_exe().ok();
    let input = Input { mode, elevated: process_elevated().ok(), checkout, profile,
        image: image.as_deref(), pin: CLIENT_SHA256, port: PORT };
    let probe = match mode.spec().broker {
        BrokerPolicy::None => native_probe,
        BrokerPolicy::Existing => command_probe,
        BrokerPolicy::Own => unified_probe,
    };
    use startup_log::{Event,LaunchLog};
    let mut log = if start && interactive && matches!(mode,Mode::Unified) && input.elevated==Some(false) {
        LaunchLog::start(crate::commander_log_level::Level::parse(
            std::env::var_os(crate::commander_log_level::ENV).as_deref()))
    } else { None };
    if let Some(log) = &mut log { log.event(Event::Preflight,None,None); }
    let (code,hold) = execute_observed(start, &input, probe, |name| std::env::var_os(name),
        interactive, confirm, |line| {
        if line == unified::CONNECTED_MSG {
            if let Some(log) = &mut log { log.event(Event::Connected,None,None); }
        }
        emit(line);
    });
    if let Some(log) = &mut log {
        match hold {
            Some(hold)=>log.event(Event::Hold,Some(code),Some(startup_hold_reason(hold))),
            None=>log.event(Event::Exited,Some(code),None),
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf, thread, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

    const ID: &str = "tunnel_ab19_89abcdefghijklmnopqrstuvwxyz0123";
    const KEY: &str = "synthetic-key-not-in-argv";
    const HOST_TEST: &str = "target/debug/sora-commander-rust.exe";
    const ROOT_TEST: &str = "target/r2-trial/root";
    const SECOND: &str = "target/r2-trial/two words";
    const OWNER: &str = "profile space/.config/sora-commander";
    const CHILD: &str = "SCN_T1_INTERNAL_TEST_FIXTURE";
    const START_TEST: &str = "tunnel_launch::tests::fake_start_holds_only_the_checked_resources";
    const CHECK_TEST: &str = "tunnel_launch::tests::checks_stop_in_order_without_exposing_inputs";
    const COMMAND_TEST: &str = "tunnel_launch::tests::command_checks_and_guards_are_isolated_from_read_only";
    const SCREEN_TEST: &str = "tunnel_launch::tests::screen_setting_and_three_consent_words_are_isolated";
    const STUB: &str = r#"
use std::{env, fs, thread, time::{Duration, Instant}};
fn json_strings(items: impl Iterator<Item=String>) -> String {
    let quoted: Vec<_> = items.map(|p| format!("{p:?}")).collect();
    format!("[{}]", quoted.join(","))
}
fn main() {
    let evidence = format!("{{\"args\":{},\"env\":{}}}",
        json_strings(env::args().skip(1)), json_strings(env::vars().map(|(name,_)| name)));
    let mut file = fs::OpenOptions::new().create_new(true).write(true).open("stub.json").unwrap();
    std::io::Write::write_all(&mut file, evidence.as_bytes()).unwrap();
    drop(file);
    fs::write("stub-ready", "").unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while !std::path::Path::new("stub-release").is_file() {
        if Instant::now() >= until { std::process::exit(124); }
        thread::sleep(Duration::from_millis(20));
    }
    std::process::exit(fs::read_to_string("stub-release").unwrap_or_default().trim().parse().unwrap_or(125));
}
"#;

    fn unique() -> PathBuf {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("t1-{}-{ns}", std::process::id()));
        fs::create_dir(&base).unwrap();
        base
    }

    fn child_fixture(test: &str) -> Option<PathBuf> {
        if let Some(path) = std::env::var_os(CHILD) { return Some(PathBuf::from(path)); }
        let base = unique();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, &base).env("USERPROFILE", base.join("profile space"))
            .env("LOCALAPPDATA", base.join("profile space/AppData/Local"))
            .env("APPDATA", base.join("profile space/AppData/Roaming"))
            .stdin(Stdio::null()).output().unwrap();
        assert!(output.status.success(), "isolated case failed: {} {}",
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        fs::remove_dir(base).unwrap();
        None
    }

    struct Fixture { base: PathBuf, profile: String, client: String }
    impl Fixture {
        fn new(base: PathBuf) -> Self {
            for folder in [OWNER, ROOT_TEST, SECOND, "target/debug", "profile space/documents", "temp"] { fs::create_dir_all(base.join(folder)).unwrap(); }
            fs::write(base.join(HOST_TEST), b"synthetic host").unwrap();
            fs::hard_link(base.join(HOST_TEST), base.join("same-host.exe")).unwrap();
            fs::write(base.join("different-host.exe"), b"synthetic host").unwrap();
            fs::write(base.join("client.exe"), b"not an executable").unwrap();
            fs::write(base.join(OWNER).join("tunnel-rust-id.txt"), format!("{ID}\r\n")).unwrap();
            fs::write(base.join(OWNER).join("tunnel-rust.key"), format!("{KEY}\r\n")).unwrap();
            Self::put_roots(&base, &[ROOT_TEST, SECOND]);
            fs::write(base.join(OWNER).join("tunnel-rust-client.txt"),
                format!("client: {}\r\n", base.join("client.exe").display())).unwrap();
            Self {
                profile: base.join("profile space").to_str().unwrap().to_owned(),
                client: base.join("client.exe").to_str().unwrap().to_owned(),
                base,
            }
        }
        fn config<'a>(&'a self, pin: Option<&'a str>, image: &'a Path) -> Input<'a> {
            Input { mode: Mode::ReadOnly, elevated: Some(false), checkout: self.base.to_str().unwrap(), profile: Some(&self.profile),
                image: Some(image), pin, port: 38411 }
        }
        fn roots(&self) -> PathBuf { self.base.join(OWNER).join("tunnel-rust-roots.txt") }
        fn put_roots(base: &Path, choices: &[&str]) {
            let config = choices.iter().map(|choice| format!("read: {}\n", base.join(choice).display()))
                .collect::<String>();
            fs::write(base.join(OWNER).join("tunnel-rust-roots.txt"), config).unwrap();
        }
        fn client_setting(&self) -> PathBuf { self.base.join(OWNER).join("tunnel-rust-client.txt") }
        fn key(&self) -> PathBuf { self.base.join(OWNER).join("tunnel-rust.key") }
        fn id(&self) -> PathBuf { self.base.join(OWNER).join("tunnel-rust-id.txt") }
        fn digest(&self) -> String { hash(&File::open(&self.client).unwrap()).unwrap() }
        fn cleanup(self) {
            for name in [HOST_TEST, "same-host.exe", "different-host.exe", "client.exe", "client.pdb", "stub.rs",
                "stub.json", "stub-ready", "stub-release", "stub-release.pending", "target/r2-trial/root/sample.txt",
                "target/r2-trial/two words/sample.txt", "sample.txt"] {
                remove_fixture_file(&self.base.join(name));
            }
            for name in [self.key(), self.id(), self.roots(), self.client_setting()] { remove_fixture_file(&name); }
            for name in [OWNER, "profile space/.config", "profile space/AppData/Roaming",
                "profile space/AppData/Local", "profile space/AppData", "profile space/documents", "profile space", ROOT_TEST, SECOND, "temp",
                "target/r2-trial", "target/debug", "target", "compiler-temp"] {
                fs::remove_dir(self.base.join(name)).or_else(|e| {
                    if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) }
                }).unwrap();
            }
        }
    }

    fn remove_fixture_file(path: &Path) {
        use std::os::windows::fs::MetadataExt;
        match fs::symlink_metadata(path) {
            Ok(info) => {
                assert!(info.is_file() && info.file_attributes() & 0x400 == 0);
                fs::remove_file(path).unwrap();
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("fixture inspection failed: {error}"),
        }
    }

    fn free(probe: Probe) -> Result<bool, ProbeError> {
        Ok(matches!(probe, Probe::PortFree(_)))
    }

    #[test]
    fn unified_shared_app_list_is_bounded_exact_and_unique() {
        let a="NousResearchInc.HermesAgent_sznbd6dv1j3v4";
        let b="Microsoft.WindowsNotepad_8wekyb3d8bbwe";
        let pair=format!("app: {a}\r\napp: {b}\r\n");
        let packed=parse_screen_apps(pair.as_bytes()).unwrap_or_else(|_|panic!("valid shared list"));
        assert_eq!(unified_screen_apps(&packed),Some(vec![a,b]));
        for bad in [
            format!("app: {a}\napp: {}\n",a.to_ascii_lowercase()),
            format!("app: {a}+{b}\n"),
            format!("app: {a}\napp: {b} \n"),
            (0..5).map(|i|format!("app: Test.App{i}_0123456789abc\n")).collect(),
            "# no apps".into(),
        ] {
            assert!(parse_screen_apps(bad.as_bytes()).is_err(),"{bad}");
        }
        assert!(parse_screen_app(pair.as_bytes()).is_err());
        assert!(unified_screen_apps(&format!("{a}+")).is_none());
    }

    #[test]
    fn unified_admission_conflicts_check_and_denial_never_spawn() {
        let Some(base) = child_fixture("tunnel_launch::tests::unified_admission_conflicts_check_and_denial_never_spawn") else { return };
        let fixture = Fixture::new(base);
        let host = fixture.base.join(HOST_TEST);
        let pin = fixture.digest();
        let mut input = fixture.config(Some(&pin), &host);
        input.mode = Mode::Unified;
        let command = fixture.base.join(OWNER).join("tunnel-rust-command-roots.txt");
        let screen = fixture.base.join(OWNER).join("tunnel-rust-screen-app.txt");
        let broker = fixture.base.join("target/debug/sora-commander-broker.exe");
        let folder = fixture.base.join(SECOND).to_str().unwrap().replace('\\', "/");
        fs::write(&command, format!("run: {folder}\n")).unwrap();
        fs::write(&screen, "app: Synthetic.App_0123456789abc\n").unwrap();

        let attempt = |start, tty, elevated, answer: &str, conflict: usize| {
            let mut lines = Vec::new();
            let mut calls = 0;
            let code = execute(start, &Input { elevated, ..input }, |probe| {
                calls += 1;
                if calls == conflict { Ok(!free(probe).unwrap()) } else { free(probe) }
            }, |_| panic!("no environment or process access in preflight"), tty, || {
                assert!(start && tty);
                Some(answer.as_bytes().to_vec())
            }, |line| lines.push(line.to_owned()));
            assert!(!lines.iter().any(|line| line.contains(ID) || line.contains(KEY)));
            (code, lines)
        };
        let word = "START UNIFIED";
        assert_eq!(attempt(true, true, Some(false), word, 0).0, BROKER_REFUSED.0);
        fs::hard_link(&host, &broker).unwrap();
        assert_eq!(attempt(true, true, Some(false), word, 0).0, BROKER_REFUSED.0);
        remove_fixture_file(&broker);
        fs::write(&broker, b"synthetic broker, not runnable").unwrap();
        let (code, lines) = attempt(false, false, Some(false), "", 0);
        assert_eq!(code, 0);
        assert!(lines.iter().any(|s| s.contains("COMMAND FOLDER")));
        assert!(lines.iter().any(|s| s.contains("Synthetic.App_0123456789abc")));
        assert_eq!(lines.last().unwrap(), CHECK_OK);
        let multi=fixture.base.join(OWNER).join("tunnel-rust-screen-apps.txt");
        let first="Synthetic.App_0123456789abc";
        let second="Synthetic.Editor_0123456789abc";
        fs::write(&multi,format!("app: {first}\napp: {second}\n")).unwrap();
        let (code,lines)=attempt(false,false,Some(false),"",0);
        assert_eq!(code,0);
        assert!(lines.contains(&format!("[APP] {first}")) && lines.contains(&format!("[APP] {second}")));
        let ready=checked(&input,&Mode::Unified.spec(),&mut free).unwrap_or_else(|_|panic!("synthetic multi check"));
        assert_eq!(ready.screen_app.as_deref(),Some(format!("{first}+{second}").as_str()));
        assert!(ready.command.contains(&format!("--screen-app {first}+{second} ")));
        drop(ready);
        fs::write(&multi,format!("app: {first}\napp: {first}\n")).unwrap();
        assert_eq!(attempt(false,false,Some(false),"",0).0,SCREEN_APPS_FORMAT.0);
        remove_fixture_file(&multi);
        assert_eq!(attempt(true, true, None, word, 0).0, ELEVATION_UNKNOWN.0);
        assert_eq!(attempt(true, true, Some(true), word, 0).0, ELEVATED.0);
        assert_eq!(attempt(true, false, Some(false), word, 0).0, NOT_CONFIRMED.0);
        for other in ["START", "START COMMANDS", "START SCREEN", "START WINDOW ACTIONS", "start unified", "START UNIFIED "] {
            assert_eq!(attempt(true, true, Some(false), other, 0).0, NOT_CONFIRMED.0);
        }
        for probe in 1..=6 {
            let (code, lines) = attempt(true, true, Some(false), word, probe);
            assert_eq!(code, 3);
            assert_eq!(lines.last().unwrap(), if probe % 3 == 0 { BROKER_BUSY.1 } else { BUSY.1 });
        }
        let mut ready = checked(&input, &input.mode.spec(), &mut free).unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!(ready.held.len(), 7);
        assert_eq!(ready._walks.len(), ready.held.len());
        let child = crate::windows_broker_pipe::ExpectedBroker { pid: 71, created: 88 };
        assert!(unified::bind_child(&mut ready.command, child).is_ok());
        let args = arguments(&ready);
        assert!(args[3].contains(" --tunnel-unified --screen-app Synthetic.App_0123456789abc --read-root "));
        assert!(args[3].ends_with(&format!(" --command-check-root \"{folder}\" --broker-pid 71 --broker-created 88")));
        assert!(!args[3].contains("--dev-"));
        assert_eq!(args[4], "--mcp.stdio-failure-policy=exit");
        drop(ready);
        for file in [&command, &screen, &broker] { remove_fixture_file(file); }
        fixture.cleanup();
    }

    #[test]
    fn elevation_holds_before_checkout_and_any_start_action() {
        for start in [false, true] {
            for (elevated, expected_code, expected_line) in [
                (Some(true), 19, "[HOLD] This is an administrator console. Open a normal PowerShell window and try again."),
                (None, 7, "[HOLD] Could not check whether this is an administrator console."),
            ] {
                for checkout in ["D:/synthetic-checkout", "not an absolute path"] {
                    let input = Input { mode: Mode::ReadOnly, elevated, checkout, profile: None, image: None,
                        pin: None, port: 38411 };
                    let mut lines = Vec::new();
                    let code = execute(start, &input, |_| panic!("probe reached"), |_| panic!("launch reached"),
                        true, || panic!("confirmation reached"), |line| lines.push(line.to_owned()));
                    assert_eq!(code, expected_code);
                    assert_eq!(lines, [expected_line]);
                }
            }
        }
    }

    #[test]
    fn checks_stop_in_order_without_exposing_inputs() {
        let Some(base) = child_fixture(CHECK_TEST) else { return };
        let fixture = Fixture::new(base);
        let same = fixture.base.join("same-host.exe");
        let pin = fixture.digest();
        let mut input = fixture.config(Some(&pin), &same);
        let detailed = |start, config: &Input<'_>, probe: &mut dyn FnMut(Probe) -> Result<bool, ProbeError>, expected| {
            let mut lines = Vec::new();
            let code = execute(start, config, probe, |_| None, true,
                || panic!("a check or an earlier failure must not ask"), |line| lines.push(line.to_owned()));
            assert_eq!(code, expected);
            if code == 0 {
                assert_eq!(lines, [
                    "[INFO] ChatGPT can read these folders (2):".to_owned(),
                    format!("[FOLDER 1] {}", fixture.base.join(ROOT_TEST).to_str().unwrap().replace('\\', "/")),
                    format!("[FOLDER 2] {}", fixture.base.join(SECOND).to_str().unwrap().replace('\\', "/")),
                    CHECK_OK.to_owned(),
                ]);
            } else {
                assert_eq!(lines.len(), 1);
                assert!(lines[0].starts_with("[HOLD]"));
                assert!(!lines[0].contains(&fixture.base.to_str().unwrap().replace('\\', "/")));
            }
            for secret in [KEY, ID, &fixture.profile] { assert!(!lines.join("\n").contains(secret)); }
        };
        assert_eq!(ID.len(), 44);
        detailed(false, &input, &mut free, 0);
        input.checkout = "D:/invalid,checkout";
        for start in [false, true] {
            detailed(start, &input, &mut |_| panic!("invalid checkout probed"), 6);
        }
        input.checkout = fixture.base.to_str().unwrap();
        let bad = fixture.base.join("different-host.exe");
        for start in [false, true] {
            detailed(start, &input, &mut |p| { assert_eq!(p, Probe::TunnelPresent); Ok(true) }, 3);
            detailed(start, &input, &mut |p| { assert_eq!(p, Probe::TunnelPresent); Err(probe_error()) }, 7);
            let mut seen = Vec::new();
            detailed(start, &input, &mut |p| { seen.push(p); Ok(false) }, 3);
            assert_eq!(seen, [Probe::TunnelPresent, Probe::PortFree(input.port)]);
            input.image = Some(&bad);
            input.pin = None;
            detailed(start, &input, &mut free, 16);
            input.image = Some(&same);
            let host = fixture.base.join(HOST_TEST);
            let displaced = fixture.base.join("target/debug/other.exe");
            fs::rename(&host, &displaced).unwrap();
            detailed(start, &input, &mut free, 16);
            fs::rename(&displaced, &host).unwrap();
            detailed(start, &input, &mut free, 10);
            input.pin = Some("wrong");
            detailed(start, &input, &mut free, 10);
            input.pin = Some(&pin);
            let link = fixture.base.join("client-copy.exe");
            fs::hard_link(&fixture.client, &link).unwrap();
            detailed(start, &input, &mut free, 10);
            remove_fixture_file(&link);
            let setting = fs::read(fixture.client_setting()).unwrap();
            let client_holds = |raw: Option<&[u8]>, expected: Hold| {
                remove_fixture_file(&fixture.client_setting());
                if let Some(raw) = raw { fs::write(fixture.client_setting(), raw).unwrap(); }
                let mut log = Vec::new();
                assert_eq!(execute(start, &input, free, |_| None, true, || panic!("client setting prompted"),
                    |line| log.push(line.to_owned())), expected.0);
                assert_eq!(log, [expected.1]);
            };
            client_holds(None, CLIENT_SETTING_UNAVAILABLE);
            client_holds(Some(b"# no client"), CLIENT_SETTING_FORMAT);
            client_holds(Some(format!("client: {}\n", fixture.base.join("absent.exe").display()).as_bytes()), CLIENT_REFUSED);
            client_holds(Some(format!("client: {}\n", fixture.base.join("different-host.exe").display()).as_bytes()), CLIENT_REFUSED);
            fs::write(fixture.client_setting(), setting).unwrap();
            fs::remove_dir(fixture.base.join(ROOT_TEST)).unwrap();
            detailed(start, &input, &mut free, 13);
            fs::create_dir(fixture.base.join(ROOT_TEST)).unwrap();
            remove_fixture_file(&fixture.roots());
            detailed(start, &input, &mut free, 17);
            for choices in [
                &[ROOT_TEST, "target/r2-trial/Root"][..],
                &[ROOT_TEST, HOST_TEST],
                &[ROOT_TEST, "temp"],
                &[ROOT_TEST, ROOT_TEST],
                &[ROOT_TEST, "profile space"],
                &[ROOT_TEST, "profile space/documents"],
            ] {
                Fixture::put_roots(&fixture.base, choices);
                detailed(start, &input, &mut free, 13);
            }
            for choices in [["target/r2-trial", ROOT_TEST], [ROOT_TEST, "target/r2-trial"]] {
                Fixture::put_roots(&fixture.base, &choices);
                assert_eq!(checked(&input, &input.mode.spec(), &mut free).err().map(|hold| hold.1), Some(OVERLAP.1));
                detailed(start, &input, &mut free, 13);
            }
            assert!(ReadRoots::from_args(["--read-root".to_owned(),
                fixture.base.join("profile space/documents").to_str().unwrap().to_owned()]).is_ok());
            let long = ("a".repeat(176) + "/").repeat(45) + "leaf";
            Fixture::put_roots(&fixture.base, &[&long]);
            let mut log = Vec::new();
            assert_eq!(execute(start, &input, free, |_| None, true, || panic!("overlong list prompted"),
                |line| log.push(line.to_owned())), 17);
            assert_eq!(log, [ROOTS_LENGTH.1]);
            Fixture::put_roots(&fixture.base, &[ROOT_TEST, SECOND]);
            fs::write(fixture.id(), format!("{ID}\r\n\r\n")).unwrap();
            detailed(start, &input, &mut free, 11);
            fs::write(fixture.id(), vec![b'a'; 257]).unwrap();
            detailed(start, &input, &mut free, 11);
            fs::write(fixture.id(), ID).unwrap();
            fs::write(fixture.key(), format!("{KEY}\r\n\r\n")).unwrap();
            detailed(start, &input, &mut free, 12);
            fs::write(fixture.key(), vec![b'!'; 8193]).unwrap();
            detailed(start, &input, &mut free, 12);
            fs::write(fixture.key(), KEY).unwrap();
            let link = fixture.base.join("key-copy");
            fs::hard_link(fixture.key(), &link).unwrap();
            detailed(start, &input, &mut free, 12);
            remove_fixture_file(&link);
        }

        let debug = fixture.base.join("target/debug");
        let ordinary = fixture.base.join("target/ordinary-debug");
        fs::rename(&debug, &ordinary).unwrap();
        let system = std::env::var_os("SystemRoot").unwrap();
        let shell = Path::new(&system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let junction = Command::new(shell).args(["-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:T1_LINK -Target $env:T1_TARGET | Out-Null"])
            .env_clear().env("SystemRoot", system).env("USERPROFILE", &fixture.profile)
            .env("T1_LINK", &debug).env("T1_TARGET", &ordinary).current_dir(&fixture.base)
            .stdin(Stdio::null()).output().unwrap();
        assert!(junction.status.success(), "junction creation failed: {} {}",
            String::from_utf8_lossy(&junction.stdout), String::from_utf8_lossy(&junction.stderr));
        detailed(false, &input, &mut free, 16);
        assert!(fs::symlink_metadata(&debug).unwrap().file_type().is_symlink()
            || { use std::os::windows::fs::MetadataExt; fs::symlink_metadata(&debug).unwrap().file_attributes() & 0x400 != 0 });
        fs::remove_dir(&debug).unwrap(); // remove the junction itself
        fs::rename(&ordinary, &debug).unwrap();
        let linked = fixture.base.join("linked");
        let system = std::env::var_os("SystemRoot").unwrap();
        let shell = Path::new(&system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let result = Command::new(shell).args(["-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:T1_LINK -Target $env:T1_TARGET | Out-Null"])
            .env_clear().env("SystemRoot", system).env("USERPROFILE", &fixture.profile)
            .env("T1_LINK", &linked).env("T1_TARGET", fixture.base.join(ROOT_TEST))
            .current_dir(&fixture.base).stdin(Stdio::null()).output().unwrap();
        assert!(result.status.success(), "junction fixture failed: {}", String::from_utf8_lossy(&result.stderr));
        Fixture::put_roots(&fixture.base, &[ROOT_TEST, "linked"]);
        detailed(false, &input, &mut free, 13);
        use std::os::windows::fs::MetadataExt;
        assert_ne!(fs::symlink_metadata(&linked).unwrap().file_attributes() & 0x400, 0);
        fs::remove_dir(&linked).unwrap();
        Fixture::put_roots(&fixture.base, &[ROOT_TEST, SECOND]);
        detailed(false, &input, &mut free, 0);
        assert!(!fixture.base.join("stub.json").exists());
        fixture.cleanup();
    }

    #[test]
    fn client_setting_names_one_absolute_local_path() {
        let parse = |bytes: &[u8]| parse_client(bytes).map_err(|hold| hold.1);
        assert_eq!(parse(b"\xef\xbb\xbf# where the EXE is\r\n\r\nclient: D:\\synthetic dir\\client.exe\r\n"),
            Ok("D:\\synthetic dir\\client.exe".into()));
        for raw in [&b""[..], b"\xff", b"D:\\x.exe", b"client:D:\\x.exe", b" client: D:\\x.exe", b"CLIENT: D:\\x.exe",
            b"client: x.exe", b"client: D:\\", b"client: \\\\server\\x.exe", b"client: D:\\..\\x.exe",
            b"client: D:\\x.exe\nclient: D:\\y.exe", b"client: \"D:\\x.exe\""]
        {
            assert_eq!(parse(raw), Err(CLIENT_SETTING_FORMAT.1));
        }
        let mut cap = b"client: D:\\x.exe\n#".to_vec();
        cap.resize(1024, b' ');
        assert!(parse(&cap).is_ok());
        cap.push(b' ');
        assert_eq!(parse(&cap), Err(CLIENT_SETTING_UNAVAILABLE.1));
    }

    #[test]
    fn folder_list_parser_and_length_limits() {
        let parse = |bytes: &[u8]| parse_folders(bytes, READ_FOLDERS).map_err(|hold| (hold.0, hold.1));
        assert_eq!(parse(b"read: D:\\one"), Ok(vec!["D:/one".into()]));
        assert_eq!(parse(b"\xef\xbb\xbf  # heading\r\n \r\nread:\tD:\\one\r\nread: D:/two words\r\nread: D:/three\r\nread: D:/four\r\n"),
            Ok(["D:/one", "D:/two words", "D:/three", "D:/four"].map(str::to_owned).to_vec()));
        for (raw, expected) in [
            (&b"\xff"[..], ROOTS_FORMAT), (b"D:/one", ROOTS_FORMAT), (b"READ: D:/one", ROOTS_FORMAT),
            (b" read: D:/one", ROOTS_FORMAT), (b"read:D:/one", ROOTS_FORMAT), (b"# only", ROOTS_COUNT),
            (b"", ROOTS_COUNT), (b"read: D:/one ", ROOTS_PATH), (b"read: D:/ one", ROOTS_PATH),
            (b"read: relative/path", ROOTS_PATH), (b"read: D:/../one", ROOTS_PATH), (b"read: \\\\server\\one", ROOTS_PATH),
            (b"read: D:/", ROOTS_PATH), (b"read: D://one", ROOTS_PATH), (b"read: D:/one/", ROOTS_PATH),
            (b"read: D:/x\"y", ROOTS_PATH), (b"read: D:/x'y", ROOTS_PATH), (b"read: D:/x,y", ROOTS_PATH),
            (b"read: D:/x;y", ROOTS_PATH), (b"read: D:/x=y", ROOTS_PATH), (b"read: D:/x&y", ROOTS_PATH),
            (b"read: D:/x%y", ROOTS_PATH), (b"read: D:/x{y", ROOTS_PATH), ("read: D:/é".as_bytes(), ROOTS_PATH),
        ] {
            assert_eq!(parse(raw), Err((expected.0, expected.1)));
        }

        let sixteen: String = (0..16).map(|index| format!("read: D:/root{index}\n")).collect();
        assert_eq!(parse(sixteen.as_bytes()).unwrap().len(), 16);
        let seventeen = sixteen + "read: D:/extra\n";
        assert_eq!(parse(seventeen.as_bytes()), Err((ROOTS_COUNT.0, ROOTS_COUNT.1)));
        let mut cap = b"read: D:/one\n#".to_vec();
        cap.resize(16384, b' ');
        assert_eq!(parse(&cap).unwrap().len(), 1);
        cap.push(b' ');
        assert_eq!(parse(&cap), Err((ROOTS_UNAVAILABLE.0, ROOTS_UNAVAILABLE.1)));

        let checkout = "D:/checkout";
        let base_len = mcp_command(checkout, &["D:/x".into()], &[], None, &Mode::ReadOnly.spec()).ok().unwrap().len();
        let path = format!("D:/x{}", "a".repeat(MAX_COMMAND_CHARS - base_len));
        assert_eq!(mcp_command(checkout, &[path.clone()], &[], None, &Mode::ReadOnly.spec()).ok().unwrap().len(), 8000);
        assert_eq!(mcp_command(checkout, &[path + "a"], &[], None, &Mode::ReadOnly.spec()).err().map(|hold| (hold.0, hold.1)),
            Some((ROOTS_LENGTH.0, ROOTS_LENGTH.1)));
    }

    #[test]
    fn command_checks_and_guards_are_isolated_from_read_only() {
        let Some(base) = child_fixture(COMMAND_TEST) else { return };
        let fixture = Fixture::new(base);
        let same = fixture.base.join("same-host.exe");
        let pin = fixture.digest();
        let mut input = fixture.config(Some(&pin), &same);
        let spec = Mode::Command.spec();
        let command_file = fixture.base.join(OWNER).join("tunnel-rust-command-roots.txt");
        let read_folder = fixture.base.join(ROOT_TEST);
        let command_folder = fixture.base.join(SECOND);
        let r = read_folder.to_str().unwrap().replace('\\', "/");
        let c = command_folder.to_str().unwrap().replace('\\', "/");
        let all = vec![Probe::TunnelPresent, Probe::PortFree(38411), Probe::BrokerPresent];
        let run_check = |input: &Input<'_>, answer: Result<bool, ProbeError>| {
            let mut calls = Vec::new();
            let mut lines = Vec::new();
            let code = execute(false, input, |which| {
                calls.push(which);
                if which == Probe::BrokerPresent { answer.clone() } else { free(which) }
            }, |_| panic!("check started a process"), true, || panic!("check asked for consent"),
                |line| lines.push(line.to_owned()));
            (code, calls, lines)
        };
        let is_hold = |input: &Input<'_>, answer: Result<bool, ProbeError>, expected: Hold, probes: &[Probe]| {
            let (code, calls, lines) = run_check(input, answer);
            assert_eq!(code, expected.0);
            assert_eq!(calls, probes);
            assert_eq!(lines, [expected.1]);
        };
        // Whether absent or invalid, the command list is not part of read-only admission.
        assert_eq!(run_check(&input, Err(probe_error())).0, 0);
        fs::write(&command_file, b"broken").unwrap();
        assert_eq!(run_check(&input, Err(probe_error())).0, 0);
        input.mode = Mode::Command;
        let lists = spec.command.as_ref().unwrap().folders;
        is_hold(&input, Ok(true), lists.format, &all[..2]);
        remove_fixture_file(&command_file);
        is_hold(&input, Ok(true), lists.unavailable, &all[..2]);
        fs::write(&command_file, b"run: D:/").unwrap();
        is_hold(&input, Ok(true), lists.path, &all[..2]);
        fs::write(&command_file, b"# no roots").unwrap();
        is_hold(&input, Ok(true), lists.count, &all[..2]);
        fs::write(&command_file, format!("run: {c}\nrun: {}\n", fixture.base.join("target/r2-trial").display())).unwrap();
        is_hold(&input, Ok(true), OVERLAP, &all[..2]);
        fs::write(&command_file, format!("run: {c}\n")).unwrap();
        is_hold(&input, Ok(false), BROKER_ABSENT, &all);
        is_hold(&input, Err(probe_error()), BROKER_UNKNOWN, &all);
        let (_, calls, lines) = run_check(&input, Ok(true));
        assert_eq!(calls, all);
        assert_eq!(lines, [
            "[INFO] ChatGPT can read these folders (2):".to_owned(),
            format!("[FOLDER 1] {r}"), format!("[FOLDER 2] {c}"),
            "[INFO] ChatGPT can ask to run commands in these folders (1):".into(),
            format!("[COMMAND FOLDER 1] {c}"),
            "[INFO] Every command needs your approval in the local review window.".into(),
            "[INFO] Approved commands run with your rights and can reach other folders. Their output is sent to ChatGPT.".into(),
            CHECK_OK.into(),
        ]);

        // The same exact folder is in both lists. Both guards remain held.
        let ready = match checked(&input, &spec, &mut |p| if p == Probe::BrokerPresent { Ok(true) } else { free(p) }) {
            Ok(value) => value,
            Err(Hold(code, line)) => panic!("checked command fixture: {code}: {line}"),
        };
        assert_eq!(ready.held.len(), 6);
        assert_eq!(ready.command_folders, [c.clone()]);
        let base = fixture.base.to_str().unwrap().replace('\\', "/");
        assert_eq!(arguments(&ready)[3], format!(
            "--mcp.command={base}/{HOST_TEST} --tunnel-command --dev-broker-read --dev-broker-effects --read-root \"{r}\" --read-root \"{c}\" --command-check-root \"{c}\""));
        let cwd = crate::read_files::CommandRoots::from_paths(&[c.clone()], &[]).unwrap().open_cwd(&c).unwrap();
        assert!(!cwd.is_empty());
        // Ordinary submission validates cwd before launch, without retaining the
        // read-shared path walk used for interactive cwd pinning. Keep the
        // launcher's independent read/write-shared guards for the save.
        drop(cwd);
        let leaf = command_folder.join("sample.txt");
        let temp = command_folder.join("sample.tmp");
        fs::write(&leaf, "before").unwrap();
        fs::write(&temp, "after").unwrap();
        fs::rename(&temp, &leaf).unwrap();
        assert_eq!(fs::read_to_string(&leaf).unwrap(), "after");
        drop(ready);

        for (tty, word, last, status, count) in [
            (false, "START COMMANDS", NOT_CONFIRMED.1, 18, 3),
            (true, "START", NOT_CONFIRMED.1, 18, 3),
            (true, "start commands", NOT_CONFIRMED.1, 18, 3),
            (true, "START COMMANDS", BROKER_ABSENT.1, 3, 6),
            (true, "START COMMANDS", BROKER_UNKNOWN.1, 7, 6),
        ] {
            let mut calls = Vec::new();
            let mut lines = Vec::new();
            assert_eq!(execute(true, &input, |p| {
                calls.push(p);
                if p != Probe::BrokerPresent { free(p) }
                else if calls.len() == 3 { Ok(true) }
                else if status == 7 { Err(probe_error()) }
                else { Ok(false) }
            }, |_| panic!("a refused launch reached process creation"), tty, || {
                assert!(tty);
                Some(word.as_bytes().to_owned())
            }, |line| lines.push(line.to_owned())), status);
            let expected: Vec<_> = all.iter().copied().cycle().take(count).collect();
            assert_eq!(calls, expected);
            assert_eq!(lines.last().map(String::as_str), Some(last));
            if tty {
                assert_eq!(lines[7], "[CONFIRM] Type START COMMANDS to open this command tunnel once. Anything else cancels.");
            }
        }
        remove_fixture_file(&command_file);
        fixture.cleanup();
    }

    #[test]
    fn screen_setting_and_three_consent_words_are_isolated() {
        let Some(base) = child_fixture(SCREEN_TEST) else { return };
        let fixture = Fixture::new(base);
        let same = fixture.base.join("same-host.exe");
        let pin = fixture.digest();
        let mut input = fixture.config(Some(&pin), &same);
        let dir = fixture.base.join(OWNER);
        let app_file = dir.join("tunnel-rust-screen-app.txt");
        let run_file = dir.join("tunnel-rust-command-roots.txt");
        fs::write(&run_file, format!("run: {}\n", fixture.base.join(SECOND).display())).unwrap();
        let app = "Synthetic.DoesNotExist_0123456789abc";
        let live = |mode, words: Option<&[u8]>, stop_second_probe| {
            let mut config = fixture.config(Some(&pin), &same);
            config.mode = mode;
            let mut logs = Vec::new();
            let mut calls = Vec::new();
            let code = execute(words.is_some(), &config, |p| {
                calls.push(p);
                match p {
                    Probe::BrokerPresent => {
                        assert!(matches!(mode, Mode::Command | Mode::WindowAction));
                        Ok(true)
                    }
                    Probe::TunnelPresent => Ok(stop_second_probe && calls.len() > 2),
                    _ => free(p),
                }
            }, |_| panic!("client launch not allowed in this test"), true,
                || Some(words.expect("check requested confirmation").to_owned()), |s| logs.push(s.to_owned()));
            (code, logs, calls)
        };
        let missing = live(Mode::Screen, None, false);
        assert_eq!(missing.0, 17);
        assert_eq!(missing.1, [SCREEN_SETTING_UNAVAILABLE.1]);
        assert_eq!(missing.2, [Probe::TunnelPresent, Probe::PortFree(38411)]);
        // Screen setting is checked before any attempt to read the ID.
        remove_fixture_file(&fixture.id());
        for bad in ["", "# comment only\n", "app:bad", "app: Invalid_0123456789abO",
                    "app: Valid_0123456789abc \n", "app: AAA_0123456789abc\napp: BBB_0123456789abc"] {
            fs::write(&app_file, bad).unwrap();
            let (code, lines, probes) = live(Mode::Screen, None, false);
            assert_eq!((code, lines), (17, vec![SCREEN_SETTING_FORMAT.1.into()]));
            assert_eq!(probes.len(), 2);
        }
        fs::write(fixture.id(), ID).unwrap();
        assert_eq!(live(Mode::ReadOnly, None, false).0, 0);
        assert_eq!(live(Mode::Command, None, false).0, 0);
        fs::write(&app_file, format!("\u{feff} # comment\r\n\r\napp:\t{app}\r\n")).unwrap();

        input.mode = Mode::Screen;
        let spec = input.mode.spec();
        let checked = match checked(&input, &spec, &mut free) {
            Ok(value) => value,
            Err(Hold(code, line)) => panic!("screen fixture {code}: {line}"),
        };
        let base = fixture.base.to_str().unwrap().replace('\\', "/");
        assert_eq!(arguments(&checked)[3], format!(
            "--mcp.command={base}/{HOST_TEST} --tunnel-screen --screen-app {app} --read-root \"{base}/{ROOT_TEST}\" --read-root \"{base}/{SECOND}\""));
        assert_eq!(checked.screen_app.as_deref(), Some(app));
        drop(checked);
        let (code, lines, probes) = live(Mode::Screen, None, false);
        assert_eq!(code, 0);
        assert_eq!(probes.len(), 2);
        assert_eq!(lines[3..],[
            format!("[INFO] ChatGPT can take pictures of this application's window: {app}"),
            "[INFO] It can do so at any time until you stop this tunnel with Ctrl+C.".into(),
            "[INFO] Everything visible in that window is sent to ChatGPT, including account names, keys, passwords and messages shown there.".into(),
            "[INFO] Sora Commander cannot recognize secrets in a picture. Hide them before you continue.".into(),
            CHECK_OK.into(),
        ]);
        input.mode = Mode::WindowAction;
        let action = "[INFO] ChatGPT can take pictures of this application's window and ask to operate it:";
        let (code, lines, probes) = live(Mode::WindowAction, None, false);
        assert_eq!(code,0);
        assert_eq!(lines[3],format!("{action} {app}"));
        assert_eq!(lines.len(),10);
        assert_eq!(probes,[Probe::TunnelPresent,Probe::PortFree(38411),Probe::BrokerPresent]);
        let spec = input.mode.spec();
        let verified = super::checked(&input,&spec,&mut |p| if p == Probe::BrokerPresent {Ok(true)} else {free(p)})
            .unwrap_or_else(|Hold(code,line)| panic!("action fixture {code}: {line}"));
        assert_eq!(arguments(&verified)[3], format!(
            "--mcp.command={base}/{HOST_TEST} --tunnel-window-action --screen-app {app} --read-root \"{base}/{ROOT_TEST}\" --read-root \"{base}/{SECOND}\""));
        drop(verified);
        for (refuse_at,status,outcome) in [(1,Ok(false),BROKER_ABSENT),(1,Err(probe_error()),BROKER_UNKNOWN),
                                          (2,Ok(false),BROKER_ABSENT),(2,Err(probe_error()),BROKER_UNKNOWN)] {
            let mut count = 0;
            let mut calls = Vec::new();
            let mut lines = Vec::new();
            let code = execute(true,&input,|probe| {
                calls.push(probe);
                if probe != Probe::BrokerPresent { return free(probe); }
                count += 1;
                if count == refuse_at { status } else { Ok(true) }
            },|_| panic!("no launch"),true,|| {
                assert_eq!(refuse_at,2);
                Some(b"START WINDOW ACTIONS".to_vec())
            },|line|lines.push(line.to_owned()));
            assert_eq!(count,refuse_at);
            let sequence = [Probe::TunnelPresent,Probe::PortFree(38411),Probe::BrokerPresent];
            assert_eq!(calls, sequence.repeat(refuse_at));
            assert_eq!((code,lines.last().map(String::as_str)),(outcome.0,Some(outcome.1)));
        }
        let modes = [Mode::ReadOnly, Mode::Command, Mode::Screen, Mode::WindowAction];
        let words: [&[u8]; 4] = [b"START", b"START COMMANDS", b"START SCREEN", b"START WINDOW ACTIONS"];
        for (i, mode) in modes.into_iter().enumerate() {
            for (j, word) in words.into_iter().enumerate() {
                let (code, lines, calls) = live(mode, Some(word), true);
                assert_eq!(code, if i == j { 3 } else { 18 });
                assert_eq!(lines.last().map(String::as_str), Some(if i == j { BUSY.1 } else { NOT_CONFIRMED.1 }));
                assert_eq!(calls.len(), 2 + usize::from(matches!(i, 1 | 3)) + usize::from(i == j));
            }
        }
        remove_fixture_file(&app_file);
        remove_fixture_file(&run_file);
        fixture.cleanup();
    }

    #[test]
    fn native_loopback_port_probe() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(native_probe(Probe::PortFree(port)), Ok(false));
        drop(listener);
        assert_eq!(native_probe(Probe::PortFree(port)), Ok(true));
        assert!(native_probe(Probe::BrokerPresent).is_err());
    }

    // Windows can briefly retain an image mapping after the stub has exited.
    // Poll only a non-mutating open, never the launch, rename or cleanup.
    fn wait_for_stub_release(mut probe: impl FnMut() -> io::Result<()>) -> io::Result<()> {
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match probe() {
                Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
                    && Instant::now() < until => thread::sleep(Duration::from_millis(20)),
                result => return result,
            }
        }
    }

    #[test]
    fn stub_release_wait_only_rechecks_sharing_violations() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        let mut attempts = 0;
        wait_for_stub_release(|| {
            attempts += 1;
            if attempts == 1 { Err(io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION as i32)) }
            else { Ok(()) }
        }).unwrap();
        assert_eq!(attempts, 2);
        let denied = wait_for_stub_release(|| {
            attempts += 1;
            Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32))
        }).unwrap_err();
        assert_eq!(denied.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        assert_eq!(attempts, 3);
    }

    #[test]
    fn fake_start_holds_only_the_checked_resources() {
        let Some(base) = child_fixture(START_TEST) else { return };
        let fixture = Fixture::new(base);
        let same = fixture.base.join("same-host.exe");
        let pin = fixture.digest();
        let mut lines = Vec::new();
        assert_eq!(execute(true, &fixture.config(Some(&pin), &same), free,
            |name| std::env::var_os(name), true, || Some(b"START".to_vec()), |line| lines.push(line.to_owned())), 14);
        assert!(!fixture.base.join("stub.json").exists());

        let source = fixture.base.join("stub.rs");
        fs::write(&source, STUB).unwrap();
        let scratch = fixture.base.join("compiler-temp");
        fs::create_dir(&scratch).unwrap();
        let compile = Command::new("rustc").arg(&source).args(["--crate-name", "t1_stub", "-o"]).arg(&fixture.client)
            .env("TMP", &scratch).env("TEMP", &scratch).stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap();
        assert!(compile.status.success(), "stub compile failed: {}", String::from_utf8_lossy(&compile.stderr));
        let pin = fixture.digest();
        let inside = fixture.base.join(ROOT_TEST).join("sample.txt");
        fs::write(&inside, b"trial contents").unwrap();
        let record = fixture.base.join("stub.json");
        let marker = fixture.base.join("stub-ready");
        let release = fixture.base.join("stub-release");
        let paths = [fixture.base.join(HOST_TEST), PathBuf::from(&fixture.client), fixture.key()];
        let trials = [fixture.base.join(ROOT_TEST), fixture.base.join(SECOND)];
        let replace = |directory: &Path| {
            let destination = directory.join("sample.txt");
            let temporary = directory.join("sample.tmp");
            fs::write(&temporary, b"updated").unwrap();
            fs::rename(&temporary, &destination).unwrap();
            assert_eq!(fs::read(destination).unwrap(), b"updated");
        };
        fs::write(trials[1].join("sample.txt"), b"second").unwrap();
        fs::write(fixture.base.join("sample.txt"), b"checkout").unwrap();
        let move_to = fixture.base.join("moved");
        let protected_source = [
            "CONTROL_PLANE_API_KEY", "OPENAI_API_KEY", "MCP_COMMAND", "TUNNEL_CLIENT_CONFIG", "HTTPS_PROXY",
        ];
        let child_env = |key: &str| {
            if protected_source.contains(&key) { Some("synthetic unwanted value".into()) }
            else {
                match key {
                    "APPDATA" | "LOCALAPPDATA" => std::env::var_os(key),
                    "TEMP" | "TMP" => Some(scratch.as_os_str().to_owned()),
                    _ => std::env::var_os(key),
                }
            }
        };
        let mut expected_env: Vec<_> = CHILD_ENV.iter().copied()
            .filter(|&key| key == "USERPROFILE" || child_env(key).is_some())
            .map(str::to_ascii_uppercase).collect();
        expected_env.sort();
        for value in [None, Some(&b""[..]), Some(b"start"), Some(b" START"), Some(b"START "), Some(b"\n")] {
            let mut log = Vec::new();
            assert_eq!(execute(true, &fixture.config(Some(&pin), &same), free, child_env, true,
                || value.map(<[u8]>::to_vec), |line| log.push(line.to_owned())), 18);
            assert_eq!(log.last().map(String::as_str), Some(NOT_CONFIRMED.1));
            assert!(!record.exists());
        }
        assert_eq!(execute(true, &fixture.config(Some(&pin), &same), free, child_env, false,
            || panic!("nonterminal was read"), |_| {}), 18);
        let mut probes = Vec::new();
        assert_eq!(execute(true, &fixture.config(Some(&pin), &same), |p| {
            probes.push(p);
            Ok(matches!(p, Probe::PortFree(_)) && probes.len() == 2)
        }, child_env, true, || Some(b"START\r\n".to_vec()), |_| {}), 3);
        assert_eq!(probes, [Probe::TunnelPresent, Probe::PortFree(38411), Probe::TunnelPresent, Probe::PortFree(38411)]);
        assert!(!record.exists());
        for (child_code, host_code, approval) in [(0, 0, &b"START"[..]), (9, 15, b"START\r\n"), (0, 0, b"START\n")] {
            Fixture::put_roots(&fixture.base, &[ROOT_TEST, SECOND]);
            let (code, report) = thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut log = Vec::new();
                    let code = execute(true, &fixture.config(Some(&pin), &same), free, child_env, true,
                        || {
                            replace(&fixture.base);
                            for folder in &trials { replace(folder); }
                            Fixture::put_roots(&fixture.base, &[SECOND]); // next invocation only
                            Some(approval.to_vec())
                        }, |line| log.push(line.to_owned()));
                    (code, log)
                });
                let until = Instant::now() + Duration::from_secs(12);
                while !marker.is_file() && !worker.is_finished() && Instant::now() < until {
                    thread::sleep(Duration::from_millis(20));
                }
                assert!(marker.is_file(), "stub never completed startup");
                let proof: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
                let base = fixture.base.to_str().unwrap().replace('\\', "/");
                let profile = fixture.profile.replace('\\', "/");
                assert_eq!(proof["args"], serde_json::json!([
                    "run", format!("--control-plane.tunnel-id={ID}"),
                    format!("--control-plane.api-key=file:{profile}/.config/sora-commander/tunnel-rust.key"),
                    format!("--mcp.command={}{}{}",
                        MCP_COMMAND_HOST.replace("{checkout}", &base),
                        MCP_COMMAND_ROOT.replace("{root}", &format!("{base}/{ROOT_TEST}")),
                        MCP_COMMAND_ROOT.replace("{root}", &format!("{base}/{SECOND}"))),
                    "--mcp.stdio-failure-policy=exit", "--health.listen-addr=127.0.0.1:38411",
                ]));
                assert!(!proof["args"].to_string().contains(KEY));
                let mut seen = proof["env"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_ascii_uppercase()).collect::<Vec<_>>();
                seen.sort();
                assert_eq!(seen, expected_env);
                for path in &paths {
                    assert!(File::open(path).is_ok());
                    assert!(File::options().write(true).open(path).is_err());
                    assert!(fs::rename(path, &move_to).is_err());
                    assert!(fs::remove_file(path).is_err());
                }
                assert!(File::options().write(true).open(&same).is_err());
                for folder in &trials {
                    replace(folder);
                    assert!(fs::rename(folder, &move_to).is_err());
                    assert!(fs::rename(folder.parent().unwrap(), &move_to).is_err());
                }
                assert_eq!(fs::read(&inside).unwrap(), b"updated");
                let pending = fixture.base.join("stub-release.pending");
                fs::write(&pending, child_code.to_string()).unwrap();
                fs::rename(&pending, &release).unwrap();
                worker.join().unwrap()
            });
            assert_eq!(code, host_code);
            assert_eq!(report.len(), 6);
            assert_eq!(report[3], CONFIRM);
            assert!(report[5].contains(&child_code.to_string()));
            assert!(!report.join("").contains(KEY));
            assert!(!report.join("").contains(ID));
            for path in &paths {
                wait_for_stub_release(|| File::options().write(true).open(path).map(drop))
                    .expect("checked file not writable after stub exit");
                fs::rename(path, &move_to).unwrap();
                fs::rename(&move_to, path).unwrap();
            }
            for folder in &trials {
                fs::rename(folder, &move_to).unwrap();
                fs::rename(&move_to, folder).unwrap();
            }
            let parent = trials[0].parent().unwrap();
            fs::rename(parent, &move_to).unwrap();
            fs::rename(&move_to, parent).unwrap();
            for path in [&record, &marker, &release] { remove_fixture_file(path); }
        }
        fixture.cleanup();
    }
}
