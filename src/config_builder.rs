//! Interactive editor for the three fixed Owner settings.
use super::allowed_roots_config::{
    AllowedRootsConfig, ConfigSource, OwnerFileRecord, OwnerSetting, read_config_record,
};
use super::{
    COMPONENT_NOT_FOUND, ComponentOpen, DosPath, EntryKind, Identity, ReadRoots, Walk,
    component_handle, identity, plain_component, raw, read_all,
};
use crate::{doctor, task_presets};
use chrono::{DateTime, Utc};
use std::{
    fs::{self, File},
    io::{self, BufRead, Read, Seek, Write},
    mem::{offset_of, size_of},
    os::windows::fs::OpenOptionsExt,
    ptr::null_mut,
    time::SystemTime,
};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT,
        FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile,
    },
    Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, OBJ_CASE_INSENSITIVE},
        Storage::FileSystem::{
            DELETE, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

const LOCK: &str = ".config-builder.lock";
type EditResult<T> = Result<T, String>;
type Draft = [Option<Vec<u8>>; 3];

#[derive(PartialEq, Eq)]
struct Snapshot {
    folder_id: Option<Identity>,
    files: [Option<OwnerFileRecord>; 3],
}

impl Snapshot {
    fn read(folder: Option<&Walk>) -> EditResult<Self> {
        let mut snapshot = Self { folder_id: None, files: [None, None, None] };
        if let Some(folder) = folder {
            snapshot.folder_id = Some(identity(folder.current())?);
            for (slot, setting) in snapshot.files.iter_mut().zip(OwnerSetting::ALL) {
                let (name, cap) = setting.spec();
                *slot = read_config_record(folder, name, cap)?;
            }
        }
        Ok(snapshot)
    }

    fn data(&self, index: usize) -> Option<&[u8]> {
        self.files[index].as_ref().map(|record| record.bytes.as_slice())
    }
}

fn config_folder(profile: &str, create: bool) -> EditResult<Option<Walk>> {
    let path = DosPath::parse(profile)?;
    if path.parts.is_empty() {
        return Err("A local Owner profile directory is required.".into());
    }
    let mut folder = Walk::new(&path)?;
    for component in &path.parts {
        folder.descend(component)?;
    }
    for component in [".config", "sora-commander"] {
        // Replacement needs write sharing on its destination parent. Delete sharing stays
        // disabled so the pinned directory itself cannot be renamed during the save.
        let share = if create && component == "sora-commander" {
            FILE_SHARE_READ | FILE_SHARE_WRITE
        } else {
            FILE_SHARE_READ
        };
        match folder.descend_shared(component, share) {
            Ok(()) => {}
            Err(COMPONENT_NOT_FOUND) if !create => return Ok(None),
            Err(COMPONENT_NOT_FOUND) => {
                fs::create_dir(folder.child_name(component)).map_err(|error|
                    format!("Create settings directory: {error}"))?;
                folder.descend_shared(component, share)?;
            }
            Err(reason) => return Err(reason.into()),
        }
    }
    Ok(Some(folder))
}

fn validate(checkout: &str, draft: &Draft, out: &mut impl Write) -> EditResult<()> {
    let roots_error = |error: super::allowed_roots_config::ConfigError| {
        format!("allowed-roots.txt line {}: {}", error.line, error.reason)
    };
    let fallback = AllowedRootsConfig::startup(checkout, ConfigSource::Missing)
        .map_err(roots_error)?;
    let roots = match &draft[0] {
        Some(bytes) => AllowedRootsConfig::startup(checkout, ConfigSource::Bytes(bytes))
            .map_err(roots_error)?,
        None => {
            emit(out, "[WARN] allowed-roots.txt absent. Only the checkout will be used.")?;
            fallback
        }
    };
    for line in roots.skipped() {
        emit(out, &format!("[WARN] allowed-roots line {line}: folder does not exist"))?;
    }
    if let Some(bytes) = &draft[1] {
        doctor::parse_language(bytes)?;
    }
    if let Some(bytes) = &draft[2] {
        let full: Vec<_> = roots.full().iter()
            .map(|path| DosPath::parse(path).map(|path| path.folded()))
            .collect::<Result<_, _>>()?;
        for (index, task) in task_presets::parse(bytes)?.iter().enumerate() {
            let cwd = DosPath::parse(task.cwd())?.folded();
            if !full.iter().any(|root| cwd.within(root)) {
                emit(out, &format!("[WARN] task {}: cwd outside full folders", index + 1))?;
            }
        }
    }
    Ok(())
}

fn write_new(folder: &Walk, name: &str, bytes: &[u8]) -> EditResult<()> {
    let mut file = File::options().write(true).create_new(true).share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL)
        .open(folder.child_name(name)).map_err(|error| format!("Create {name}: {error}"))?;
    file.write_all(bytes).and_then(|()| file.sync_all())
        .map_err(|error| format!("Write and flush {name}: {error}"))
}

fn ensure_data(folder: &Walk, name: &str, cap: usize, expected: Option<&[u8]>) -> EditResult<()> {
    let record = read_config_record(folder, name, cap)?;
    if record.as_ref().map(|record| record.bytes.as_slice()) != expected {
        return Err(format!("{name}: bytes differ from the reviewed content."));
    }
    Ok(())
}

pub(super) fn create_rename_source(folder: &Walk, name: &str) -> super::BoundaryResult<File> {
    if !plain_component(name) {
        return Err("Invalid staged filename.");
    }
    let file = component_handle(folder.current(), name, OBJ_CASE_INSENSITIVE, ComponentOpen {
        access: GENERIC_READ | GENERIC_WRITE | DELETE,
        share: 0,
        disposition: FILE_CREATE,
        options: FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
    })?;
    folder.verify_child(&file, name, EntryKind::File)?;
    Ok(file)
}

fn write_staged(folder: &Walk, name: &str, bytes: &[u8]) -> EditResult<File> {
    let mut file = create_rename_source(folder, name)?;
    file.write_all(bytes).and_then(|()| file.sync_all())
        .map_err(|error| format!("Write and flush {name}: {error}"))?;
    Ok(file)
}

fn verify_staged(folder: &Walk, name: &str, file: &mut File, cap: usize, expected: &[u8]) -> EditResult<()> {
    folder.verify_child(file, name, EntryKind::File)?;
    file.rewind().map_err(|error| format!("Rewind {name}: {error}"))?;
    let (bytes, _, _) = ReadRoots::read_pinned_file(
        &folder.child_name(name), file, cap, "Staged configuration exceeds its size limit.", read_all,
    )?;
    if bytes != expected {
        return Err(format!("{name}: bytes differ from the reviewed content."));
    }
    Ok(())
}

const MAX_RENAME_NAME_UNITS: usize = 255;

#[repr(C)]
struct RenameInformation {
    replace: u32,
    root_directory: HANDLE,
    name_length: u32,
    name: [u16; MAX_RENAME_NAME_UNITS],
}

fn rename_information(name: &str, replace: bool) -> EditResult<RenameInformation> {
    let encoded = name.encode_utf16();
    let units = encoded.clone().count();
    if !(1..=MAX_RENAME_NAME_UNITS).contains(&units) || !plain_component(name) {
        return Err("Invalid installation filename.".into());
    }
    let mut request = RenameInformation {
        replace: u32::from(replace),
        root_directory: null_mut(),
        name_length: (units * size_of::<u16>()) as u32,
        name: [0; MAX_RENAME_NAME_UNITS],
    };
    for (index, unit) in encoded.enumerate() {
        request.name[index] = unit;
    }
    Ok(request)
}

/// Rename the exclusively held source within its pinned parent.
pub(super) fn install(file: &File, name: &str, replace: bool) -> EditResult<()> {
    const NAME_OFFSET: usize = offset_of!(RenameInformation, name);
    const { assert!(NAME_OFFSET == offset_of!(FILE_RENAME_INFORMATION, FileName)); }
    let request = rename_information(name, replace)?;
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: the aligned request uses the native layout and a bounded single
    // leaf. The synchronous source handle has DELETE access and no sharing.
    let status = unsafe {
        NtSetInformationFile(raw(file), &mut io, (&request as *const RenameInformation).cast(),
            NAME_OFFSET as u32 + request.name_length, FileRenameInformation)
    };
    if status < 0 {
        return Err(format!("Windows rename failed (NTSTATUS 0x{:08X}).", status as u32));
    }
    Ok(())
}

#[derive(Default)]
struct Progress {
    completed: Vec<&'static str>,
    backups: Vec<String>,
}

fn save(
    profile: &str, checkout: &str, baseline: &Snapshot, draft: &Draft,
    changed: &[usize], progress: &mut Progress,
) -> EditResult<Vec<String>> {
    if Snapshot::read(config_folder(profile, false)?.as_ref())? != *baseline {
        return Err("Configuration changed since editing began. Reopen the Builder.".into());
    }
    let folder = config_folder(profile, true)?.ok_or("Settings directory unavailable.")?;
    // Pinned ancestor handles prevent directory rename or reparse replacement.
    let now = DateTime::<Utc>::from(SystemTime::now());
    let marker = format!("{}-{}", std::process::id(), now.to_rfc3339());
    write_new(&folder, LOCK, marker.as_bytes())?;
    let lock_record = read_config_record(&folder, LOCK, marker.len())?;
    if lock_record.as_ref().map(|record| record.bytes.as_slice()) != Some(marker.as_bytes()) {
        return Err("Save lock changed after creation.".into());
    }

    let verify_baseline = || -> EditResult<()> {
        let current = Snapshot::read(Some(&folder))?;
        if current.files != baseline.files
            || baseline.folder_id.as_ref().is_some_and(|id| Some(id) != current.folder_id.as_ref())
        {
            return Err("Configuration changed before replacement.".into());
        }
        Ok(())
    };
    verify_baseline()?;
    let stamp = now.format("%Y%m%d-%H%M%S");
    let backup_name = |name| format!("{name}.bak-{stamp}");
    let stage_name = |name| format!(".{name}.config-builder.tmp");
    let mut staged: [Option<File>; 3] = [None, None, None];
    for &index in changed {
        let (name, cap) = OwnerSetting::ALL[index].spec();
        if let Some(previous) = baseline.data(index) {
            let backup = backup_name(name);
            write_new(&folder, &backup, previous)?;
            ensure_data(&folder, &backup, cap, Some(previous))?;
            progress.backups.push(backup);
        }
        if let Some(bytes) = &draft[index] {
            let stage = stage_name(name);
            let mut file = write_staged(&folder, &stage, bytes)?;
            verify_staged(&folder, &stage, &mut file, cap, bytes)?;
            staged[index] = Some(file);
        }
    }
    verify_baseline()?;
    for &index in changed {
        let (name, cap) = OwnerSetting::ALL[index].spec();
        if let Some(previous) = baseline.data(index) {
            ensure_data(&folder, &backup_name(name), cap, Some(previous))?;
        }
    }
    for &index in changed {
        let (name, cap) = OwnerSetting::ALL[index].spec();
        if read_config_record(&folder, name, cap)? != baseline.files[index] {
            return Err(format!("{name}: changed before replacement."));
        }
        match draft[index].as_deref() {
            Some(bytes) => {
                let stage = stage_name(name);
                let mut file = staged[index].take().ok_or("Staged configuration is unavailable.")?;
                verify_staged(&folder, &stage, &mut file, cap, bytes)?;
                install(&file, name, baseline.data(index).is_some())
                    .map_err(|reason| format!("Install {name}: {reason}"))?;
                // Verification by name below needs a fresh read handle.
                drop(file);
            }
            None => fs::remove_file(folder.child_name(name))
                .map_err(|error| format!("Delete {name}: {error}"))?,
        }
        progress.completed.push(name);
        ensure_data(&folder, name, cap, draft[index].as_deref())?;
    }
    let (code, report) = doctor::check_config(checkout, Some(profile));
    if code != 0 {
        return Err(report.join("\n"));
    }
    let current = Snapshot::read(Some(&folder))?;
    if draft.iter().enumerate().any(|(index, bytes)| current.data(index) != bytes.as_deref()) {
        return Err("Configuration changed after replacement.".into());
    }
    if read_config_record(&folder, LOCK, marker.len())? != lock_record {
        return Err("Save lock changed before completion.".into());
    }
    fs::remove_file(folder.child_name(LOCK)).map_err(|error| format!("Remove save lock: {error}"))?;
    Ok(report)
}

fn emit(out: &mut impl Write, text: &str) -> EditResult<()> {
    writeln!(out, "{text}").and_then(|()| out.flush()).map_err(|error| error.to_string())
}

fn input_line(input: &mut impl BufRead, cap: usize) -> EditResult<String> {
    let mut text = String::new();
    let size = input.take((cap + 2) as u64).read_line(&mut text).map_err(|error| error.to_string())?;
    if size == 0 {
        return Err("Input ended before confirmation.".into());
    }
    let line = text.strip_suffix('\n').ok_or("Input line exceeds the limit or is incomplete.")?;
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.len() > cap {
        return Err("Input line exceeds the limit or is incomplete.".into());
    }
    Ok(line.to_owned())
}

fn display(bytes: Option<&[u8]>) -> EditResult<String> {
    let Some(bytes) = bytes else { return Ok("(absent)".into()) };
    let text = std::str::from_utf8(bytes).map_err(|_| "Configuration must be UTF-8 to edit.")?;
    // Render terminal control characters as text, including bidirectional overrides.
    Ok(text.chars().map(|c| match c {
        '\n' | '\t' => c.to_string(),
        c if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            c.escape_default().to_string(),
        _ => c.to_string(),
    }).collect())
}

fn edit(
    checkout: &str, profile: &str, input: &mut impl BufRead, out: &mut impl Write,
    progress: &mut Progress,
) -> EditResult<()> {
    let baseline = Snapshot::read(config_folder(profile, false)?.as_ref())?;
    let mut draft = [None, None, None];
    let mut previous = Vec::new();
    for (index, setting) in OwnerSetting::ALL.into_iter().enumerate() {
        let (_, cap) = setting.spec();
        let bytes = baseline.data(index);
        if bytes.is_some_and(|bytes| bytes.len() > cap) {
            return Err("Configuration is too large to edit safely.".into());
        }
        previous.push(display(bytes)?);
    }
    for (index, setting) in OwnerSetting::ALL.into_iter().enumerate() {
        let (name, cap) = setting.spec();
        emit(out, &format!("--- {name} ---\n{}\nEnter KEEP, EDIT, DELETE, or CANCEL.", previous[index]))?;
        draft[index] = match input_line(input, 16)?.as_str() {
            "KEEP" | "" => baseline.data(index).map(<[u8]>::to_vec),
            "DELETE" => None,
            "CANCEL" => return emit(out, "Cancelled."),
            "EDIT" => {
                emit(out, "Enter the complete UTF-8 text. Finish with a line containing only .")?;
                let mut data = Vec::new();
                loop {
                    let line = input_line(input, cap)?;
                    if line == "." { break; }
                    if data.len() + line.len() + 1 > cap {
                        return Err(format!("{name}: input exceeds the size limit."));
                    }
                    data.extend_from_slice(line.as_bytes());
                    data.push(b'\n');
                }
                Some(data)
            }
            _ => return Err("Unrecognized edit choice.".into()),
        };
    }
    validate(checkout, &draft, out)?;
    let mut changed = Vec::new();
    for (index, setting) in OwnerSetting::ALL.into_iter().enumerate() {
        let (name, _) = setting.spec();
        let bytes = draft[index].as_deref();
        let action = if bytes == baseline.data(index) {
            "KEEP"
        } else {
            changed.push(index);
            if bytes.is_some() { "WRITE" } else { "DELETE" }
        };
        emit(out, &format!("--- {name} [{action}] ---\n{}", display(bytes)?))?;
    }
    if changed.is_empty() {
        return emit(out, "No changes.");
    }
    emit(out, "ChatGPT can read allowed folders without an approval prompt.\nEnter SAVE to acknowledge this and apply the reviewed changes, or CANCEL.")?;
    if input_line(input, 16)? != "SAVE" {
        return emit(out, "Cancelled.");
    }
    for line in save(profile, checkout, &baseline, &draft, &changed, progress)? {
        emit(out, &line)?;
    }
    emit(out, "Saved. Restart the affected Sora Commander processes manually to reload settings.")
}

pub fn run(checkout: &str) -> u8 {
    let mut progress = Progress::default();
    let result = std::env::var("USERPROFILE").map_err(|_| "Owner profile is unavailable.".into())
        .and_then(|profile| edit(checkout, &profile, &mut io::stdin().lock(), &mut io::stdout().lock(), &mut progress));
    if let Err(reason) = &result {
        eprintln!("[HOLD] {reason}");
    }
    if !progress.completed.is_empty() || !progress.backups.is_empty() {
        println!("Completed: {}", progress.completed.join(", "));
        println!("Backups: {}", progress.backups.join(", "));
    }
    u8::from(result.is_err())
}

#[cfg(test)]
mod tests {
    use super::{display, input_line, rename_information};

    #[test]
    fn confirmation_input_removes_only_one_line_ending() {
        assert_eq!(input_line(&mut &b"SAVE\r\n"[..], 16).unwrap(), "SAVE");
        assert_eq!(input_line(&mut &b"SAVE\n"[..], 16).unwrap(), "SAVE");
        assert_ne!(input_line(&mut &b"SAVE\r\r\n"[..], 16).unwrap(), "SAVE");
        assert!(input_line(&mut &b"SAVE"[..], 16).is_err());
        assert!(input_line(&mut &b"SAVE\n"[..], 3).is_err());
    }

    #[test]
    fn preview_escapes_terminal_controls_and_refuses_invalid_utf8() {
        let preview = display(Some("ja\u{1b}[2J\u{202e}\n".as_bytes())).unwrap();
        assert_eq!(preview, "ja\\u{1b}[2J\\u{202e}\n");
        assert!(display(Some(&[0xff])).is_err());
        assert_eq!(display(None).unwrap(), "(absent)");
    }

    #[test]
    fn rename_information_accepts_255_utf16_units() {
        let name = format!("{}x", "\u{1f642}".repeat(127));
        let request = rename_information(&name, false).unwrap();
        let encoded: Vec<_> = name.encode_utf16().collect();
        assert_eq!(request.name_length, 510);
        assert_eq!(request.name.as_slice(), encoded.as_slice());
    }

    #[test]
    fn rename_information_rejects_256_utf16_units() {
        let name = "\u{1f642}".repeat(128);
        assert_eq!(rename_information(&name, false).err().as_deref(), Some("Invalid installation filename."));
    }

    #[test]
    fn rename_information_rejects_an_empty_name() {
        assert_eq!(rename_information("", false).err().as_deref(), Some("Invalid installation filename."));
    }

    #[test]
    #[ignore = "requires native Windows filesystem access to the local target directory"]
    fn replacement_works_while_settings_directory_remains_pinned() {
        use super::{config_folder, install, verify_staged, write_new, write_staged};
        use std::{fs, os::windows::fs::OpenOptionsExt, path::Path, time::{SystemTime, UNIX_EPOCH}};
        use windows_sys::Win32::{
            Foundation::GENERIC_WRITE,
            Storage::FileSystem::{DELETE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE},
        };

        let id = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let fixture = target.join(format!("config-builder-pin-test-{}-{id}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        let settings = fixture.join(".config").join("sora-commander");
        let folder = config_folder(fixture.to_str().unwrap(), true).unwrap().unwrap();

        write_new(&folder, "language.txt", b"en\n").unwrap();
        let mut stage = write_staged(&folder, ".staged.tmp", b"ja\n").unwrap();
        verify_staged(&folder, ".staged.tmp", &mut stage, 16, b"ja\n").unwrap();
        for access in [GENERIC_WRITE, DELETE] {
            let error = fs::File::options().access_mode(access)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .open(settings.join(".staged.tmp")).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(32));
        }
        install(&stage, "language.txt", true).unwrap();
        drop(stage);
        assert_eq!(fs::read(settings.join("language.txt")).unwrap(), b"ja\n");
        let mut stage = write_staged(&folder, ".staged.tmp", b"en\n").unwrap();
        assert!(install(&stage, "language.txt", false).unwrap_err().contains("0xC0000035"));
        verify_staged(&folder, ".staged.tmp", &mut stage, 16, b"en\n").unwrap();
        assert_eq!(fs::read(settings.join("language.txt")).unwrap(), b"ja\n");
        install(&stage, "new.txt", false).unwrap();
        drop(stage);
        assert_eq!(fs::read(settings.join("new.txt")).unwrap(), b"en\n");
        assert_eq!(
            fs::rename(&settings, settings.with_file_name("moved")).unwrap_err().raw_os_error(),
            Some(32),
        );

        drop(folder);
        fs::remove_file(settings.join("language.txt")).unwrap();
        fs::remove_file(settings.join("new.txt")).unwrap();
        fs::remove_dir(&settings).unwrap();
        fs::remove_dir(settings.parent().unwrap()).unwrap();
        fs::remove_dir(fixture).unwrap();
    }
}
