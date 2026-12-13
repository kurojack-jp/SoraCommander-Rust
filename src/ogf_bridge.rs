//! Protected, local OGF cue preparation and the one-time inbox writer.
use crate::{
    broker_wire::lower_hex_id,
    ogf_cue::OgfCue,
    owner_storage::{
        PrivateFileError, StorageError, create_private_leaf, ensure_owner_storage, ensure_private_child,
        fixed_volume_name, open_plain_leaf, open_private_child, owner_storage_path, pin_directory_chain,
        pin_executable_directory_chain, pin_owner_storage, rename_leaf, verify_private_acl,
    },
    read_files::{CommandRoots, DosPath, Walk, hex_digest},
    task_presets::owner_presets_path,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, types::ValueRef};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{fs::{MetadataExt, OpenOptionsExt}, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::Mutex,
    time::{Duration, SystemTime},
};
use windows_sys::Win32::{
    Foundation::{STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_EXISTS},
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_TRAVERSE,
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_NO_RECALL,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FILE_WRITE_DATA, FileDispositionInfo,
        GetFileInformationByHandle, GetFileType, READ_CONTROL, SetFileInformationByHandle,
    },
};

pub const WRITER_FLAG: &str = "--write-ogf-cue";
pub const NOT_CONFIGURED: &str = "OgfBridgeNotConfigured";
pub const STORAGE_UNAVAILABLE: &str = "OgfStorageUnavailable";
const INVALID_CONFIG: &str = "OgfBridgeInvalidConfig";
const SEQUENCE_EXHAUSTED: &str = "OgfSequenceExhausted";
const CHILD: &str = "ogf-cue";
const SEQUENCE_DB: &str = "sequence.sqlite3";
const SESSION_EXT: &str = ".session";
const INBOX: &str = "inbox.json";
const MAX_BYTES: usize = 4096;
const SESSION_MAX_AGE: Duration = Duration::from_secs(600);
const SHARE_IO: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
const ARGS: [&str; 10] = [
    "--inbox", "--profile", "--sequence", "--ttl-ms", "--action", "--emotion", "--intensity",
    "--gaze", "--message-b64", "--session-file",
];

type BridgeResult<T> = Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    inbox: String,
    profile_id: String,
}

impl Config {
    fn load(path: &Path) -> BridgeResult<Option<Self>> {
        let parent = path.parent().ok_or(INVALID_CONFIG)?;
        let name = path.file_name().and_then(OsStr::to_str).ok_or(INVALID_CONFIG)?;
        DosPath::parse(path.to_str().ok_or(INVALID_CONFIG)?).map_err(|_| INVALID_CONFIG)?;
        let chain = match pin_directory_chain(parent) {
            Ok(chain) => chain,
            Err(StorageError::Missing) => return Ok(None),
            Err(_) => return Err(INVALID_CONFIG),
        };
        let folder = PinnedFolder::new(chain).ok_or(INVALID_CONFIG)?;
        let Some(file) = folder.plain_leaf(name, FILE_SHARE_READ).map_err(|_| INVALID_CONFIG)? else {
            return Ok(None);
        };
        let bytes = read_bounded(file, MAX_BYTES).map_err(|_| INVALID_CONFIG)?;
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        if bytes.iter().copied().find(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) != Some(b'{') {
            return Err(INVALID_CONFIG);
        }
        let config: Self = serde_json::from_slice(bytes).map_err(|_| INVALID_CONFIG)?;
        if !valid_inbox(&config.inbox) || !valid_profile(&config.profile_id) {
            return Err(INVALID_CONFIG);
        }
        Ok(Some(config))
    }
}

fn valid_inbox(text: &str) -> bool {
    let path = Path::new(text);
    !text.contains('\0') && path.is_absolute() && path.file_name() == Some(OsStr::new(INBOX))
        && path.parent().and_then(Path::file_name) == Some(OsStr::new("external-brain"))
}

fn valid_profile(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn read_bounded(file: File, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(bytes)
}

struct PinnedFolder {
    chain: Vec<File>,
    final_name: String,
}

impl PinnedFolder {
    fn new(chain: Vec<File>) -> Option<Self> {
        let final_name = fixed_volume_name(chain.last()?)?;
        Some(Self { chain, final_name })
    }

    fn directory(&self) -> &File {
        self.chain.last().expect("pinned directory")
    }

    fn path(&self, leaf: &str) -> PathBuf {
        PathBuf::from(&self.final_name).join(leaf)
    }

    fn plain_leaf(&self, name: &str, share: u32) -> BridgeResult<Option<File>> {
        open_plain_leaf(self.directory(), &self.final_name, name, share)
    }

    fn open_regular(&self, name: &str, access: u32, share: u32) -> io::Result<File> {
        let file = OpenOptions::new().access_mode(access | FILE_READ_ATTRIBUTES)
            .share_mode(share).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL)
            .open(self.path(name))?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the live file handle and writable output buffer outlive both queries.
        let plain = unsafe {
            GetFileType(file.as_raw_handle()) == FILE_TYPE_DISK
                && GetFileInformationByHandle(file.as_raw_handle(), &mut info) != 0
        };
        const UNSAFE: u32 = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE
            | FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        if !plain || info.dwFileAttributes & UNSAFE != 0 || info.nNumberOfLinks != 1
            || fixed_volume_name(&file).as_deref() != self.path(name).to_str()
        {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(file)
    }
}

fn remove_open_file(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the verified, exclusively opened file grants DELETE and info is valid for the call.
    if unsafe {
        SetFileInformationByHandle(file.as_raw_handle(), FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32)
    } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn nonce() -> BridgeResult<String> {
    let mut bytes = [0; 16];
    // SAFETY: the system RNG takes no provider and receives a writable 16-byte buffer.
    if unsafe { BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), 16, BCRYPT_USE_SYSTEM_PREFERRED_RNG) } != 0 {
        return Err(STORAGE_UNAVAILABLE);
    }
    Ok(hex_digest(&bytes))
}

struct CueStorage {
    path: PathBuf,
    folder: PinnedFolder,
    sid: String,
}

impl CueStorage {
    fn open(local: &Path, create: bool) -> BridgeResult<Self> {
        let owner = if create { ensure_owner_storage(local).map_err(|error| storage_error("ensure Owner directory", error))? }
            else { owner_storage_path(local) };
        let (mut chain, sid) = pin_owner_storage(&owner).map_err(|error| storage_error("pin Owner directory", error))?;
        let parent = chain.last().ok_or(STORAGE_UNAVAILABLE)?;
        let child = OsStr::new(CHILD);
        let folder = if create { ensure_private_child(parent, child, &sid) }
            else { open_private_child(parent, child, &sid) }
            .map_err(|error| storage_error("open protected OGF child", error))?;
        chain.push(folder);
        let folder = PinnedFolder::new(chain).ok_or(STORAGE_UNAVAILABLE)?;
        Ok(Self { path: owner.join(child), folder, sid })
    }

    fn clean(&self, now: SystemTime) -> BridgeResult<()> {
        let entries = fs::read_dir(&self.folder.final_name).map_err(|_| STORAGE_UNAVAILABLE)?;
        for entry in entries {
            let entry = entry.map_err(|_| STORAGE_UNAVAILABLE)?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| name.ends_with(SESSION_EXT)) else { continue };
            // Use a single lexical leaf even when a pre-existing entry did not come from us.
            let text = self.path.join(name);
            DosPath::parse(text.to_str().ok_or(STORAGE_UNAVAILABLE)?).map_err(|_| STORAGE_UNAVAILABLE)?;
            let inspected = match self.folder.open_regular(name, 0, SHARE_IO | FILE_SHARE_DELETE) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(STORAGE_UNAVAILABLE),
            };
            if !stale_session(&inspected, now)? {
                continue;
            }
            drop(inspected);
            let file = match self.folder.open_regular(name, DELETE, 0) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(STORAGE_UNAVAILABLE),
            };
            if stale_session(&file, now)? {
                remove_open_file(&file).map_err(|_| STORAGE_UNAVAILABLE)?;
            }
        }
        Ok(())
    }

    fn reserve(&self, session: &str) -> BridgeResult<i64> {
        let mut db_pin = match self.folder.open_regular(SEQUENCE_DB, FILE_READ_DATA | READ_CONTROL, SHARE_IO) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound =>
                create_private_leaf(self.folder.directory(), SEQUENCE_DB, &self.sid,
                    FILE_READ_DATA | FILE_WRITE_DATA | READ_CONTROL, SHARE_IO).map_err(|_| STORAGE_UNAVAILABLE)?,
            Err(_) => return Err(STORAGE_UNAVAILABLE),
        };
        verify_private_acl(&db_pin, &self.sid).map_err(|_| STORAGE_UNAVAILABLE)?;
        for sidecar in ["sequence.sqlite3-wal", "sequence.sqlite3-shm"] {
            if self.folder.plain_leaf(sidecar, SHARE_IO | FILE_SHARE_DELETE)
                .map_err(|_| STORAGE_UNAVAILABLE)?.is_some()
            {
                return Err(STORAGE_UNAVAILABLE);
            }
        }
        let _journal = self.folder.plain_leaf("sequence.sqlite3-journal", SHARE_IO | FILE_SHARE_DELETE)
            .map_err(|_| STORAGE_UNAVAILABLE)?;

        // Check the existing file's journal-format header before SQLite opens it.
        // A zero-size file can be left by a process that stopped after create-new.
        if db_pin.metadata().map_err(|_| STORAGE_UNAVAILABLE)?.len() != 0 {
            let mut header = [0u8; 20];
            db_pin.read_exact(&mut header).map_err(|_| STORAGE_UNAVAILABLE)?;
            if &header[..16] != b"SQLite format 3\0" || header[18..] != [1, 1] {
                return Err(STORAGE_UNAVAILABLE);
            }
        }
        let io = |_| STORAGE_UNAVAILABLE;
        let mut db = Connection::open_with_flags(self.folder.path(SEQUENCE_DB), OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(io)?;
        db.busy_timeout(Duration::ZERO).map_err(io)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;").map_err(io)?;
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(io)?;
        transaction.execute_batch("CREATE TABLE IF NOT EXISTS sequences (session_hash TEXT PRIMARY KEY, sequence INTEGER NOT NULL)")
            .map_err(io)?;
        let key = hex_digest(&Sha256::digest(session.to_ascii_lowercase()));
        let previous = transaction.query_row("SELECT sequence FROM sequences WHERE session_hash=?1", [&key],
            |row| Ok(match row.get_ref(0)? {
                ValueRef::Integer(value) => value,
                _ => -1,
            })).optional().map_err(io)?.unwrap_or(0);
        if !(0..1_000_000).contains(&previous) {
            return Err(SEQUENCE_EXHAUSTED);
        }
        let next = previous + 1;
        transaction.execute("INSERT OR REPLACE INTO sequences VALUES (?1, ?2)", params![key, next]).map_err(io)?;
        transaction.commit().map_err(io)?;
        drop(db);
        drop(db_pin);
        Ok(next)
    }

    fn write_session(&self, name: &str, session: &str) -> BridgeResult<()> {
        let mut file = create_private_leaf(self.folder.directory(), name, &self.sid,
            FILE_WRITE_DATA | READ_CONTROL | DELETE, 0).map_err(|_| STORAGE_UNAVAILABLE)?;
        verify_private_acl(&file, &self.sid).map_err(|_| STORAGE_UNAVAILABLE)?;
        if let Err(_error) = file.write_all(session.as_bytes()).and_then(|_| file.sync_all()) {
            let _ = remove_open_file(&file);
            return Err(STORAGE_UNAVAILABLE);
        }
        Ok(())
    }

    fn consume(&self, token: &str) -> io::Result<Vec<u8>> {
        let path = Path::new(token);
        let name = path.file_name().and_then(OsStr::to_str)
            .filter(|name| name.strip_suffix(SESSION_EXT).is_some_and(|stem| lower_hex_id(stem, 32)))
            .ok_or(io::ErrorKind::InvalidData)?;
        if path.parent() != Some(self.path.as_path()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut file = self.folder.open_regular(name, FILE_READ_DATA | READ_CONTROL | DELETE, 0)?;
        verify_private_acl(&file, &self.sid).map_err(|_| io::ErrorKind::InvalidData)?;
        let mut bytes = Vec::new();
        (&mut file).take(37).read_to_end(&mut bytes)?;
        remove_open_file(&file)?;
        Ok(bytes)
    }
}

fn stale_session(file: &File, now: SystemTime) -> BridgeResult<bool> {
    let modified = file.metadata().and_then(|metadata| metadata.modified()).map_err(|_| STORAGE_UNAVAILABLE)?;
    Ok(now.duration_since(modified).is_ok_and(|age| age > SESSION_MAX_AGE))
}

fn storage_error(_step: &str, _error: StorageError) -> &'static str {
    #[cfg(test)]
    eprintln!("synthetic OGF storage: {_step}: {_error:?}");
    STORAGE_UNAVAILABLE
}

struct PinnedWriter {
    executable: String,
    cwd: String,
    _image: File,
    _folder: PinnedFolder,
}

impl PinnedWriter {
    fn open(image: &Path, roots: &CommandRoots) -> BridgeResult<Self> {
        let executable = image.to_str().ok_or(STORAGE_UNAVAILABLE)?;
        let cwd = image.parent().and_then(Path::to_str).ok_or(STORAGE_UNAVAILABLE)?;
        roots.check_cwd(cwd)?;
        let path = DosPath::parse(executable).map_err(|_| STORAGE_UNAVAILABLE)?;
        let (leaf, parent) = path.parts.split_last().ok_or(STORAGE_UNAVAILABLE)?;
        let anchor = Walk::new(&path).map_err(|_| STORAGE_UNAVAILABLE)?;
        let chain = pin_executable_directory_chain(&anchor, parent).map_err(|_| STORAGE_UNAVAILABLE)?;
        let folder = PinnedFolder::new(chain).ok_or(STORAGE_UNAVAILABLE)?;
        let image = folder.plain_leaf(leaf, FILE_SHARE_READ).map_err(|_| STORAGE_UNAVAILABLE)?
            .ok_or(STORAGE_UNAVAILABLE)?;
        Ok(Self { executable: executable.to_owned(), cwd: cwd.to_owned(), _image: image, _folder: folder })
    }
}

/// An already prepared command for the existing one-shot wait submission.
pub struct OgfCommand {
    pub executable: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub timeout: f64,
    pub output_limit: u32,
    pub wait_seconds: f64,
}

pub struct OgfBridge {
    config: Config,
    storage: CueStorage,
    writer: PinnedWriter,
    prepare_lock: Mutex<()>,
}

impl OgfBridge {
    pub fn startup(roots: Option<&CommandRoots>) -> BridgeResult<Self> {
        let profile = std::env::var_os("USERPROFILE").ok_or(NOT_CONFIGURED)?;
        Self::startup_at(Path::new(&profile), || {
            let local = std::env::var_os("LOCALAPPDATA").ok_or(STORAGE_UNAVAILABLE)?;
            let image = std::env::current_exe().map_err(|_| STORAGE_UNAVAILABLE)?;
            Ok((local.into(), image))
        }, roots)
    }

    /// Resolve the fixed config beside the profile's tasks before opening runtime paths.
    pub fn startup_at(
        profile: &Path, runtime_paths: impl FnOnce() -> BridgeResult<(PathBuf, PathBuf)>,
        roots: Option<&CommandRoots>,
    ) -> BridgeResult<Self> {
        let configuration = owner_presets_path(profile).with_file_name("ogf-bridge.json");
        let config = Config::load(&configuration)?.ok_or(NOT_CONFIGURED)?;
        let (local, image) = runtime_paths()?;
        Self::open(config, &local, &image, roots.ok_or(STORAGE_UNAVAILABLE)?)
    }

    fn open(config: Config, local: &Path, image: &Path, roots: &CommandRoots) -> BridgeResult<Self> {
        let writer = PinnedWriter::open(image, roots)?;
        let storage = CueStorage::open(local, true)?;
        storage.clean(SystemTime::now())?;
        Ok(Self { config, storage, writer, prepare_lock: Mutex::new(()) })
    }

    pub fn prepare(&self, cue: &OgfCue<'_>) -> BridgeResult<OgfCommand> {
        cue.validate()?;
        let storage_path = self.storage.path.to_str().ok_or(STORAGE_UNAVAILABLE)?;
        let uuid = cue.session_id.to_ascii_lowercase();
        if [&self.writer.executable[..], &self.writer.cwd, &self.config.inbox, &self.config.profile_id, storage_path]
            .iter().any(|argument| argument.to_ascii_lowercase().contains(&uuid))
        {
            return Err(crate::ogf_cue::INVALID);
        }
        let _hold = self.prepare_lock.lock().map_err(|_| STORAGE_UNAVAILABLE)?;
        self.storage.clean(SystemTime::now())?;
        let sequence = self.storage.reserve(cue.session_id)?;
        let name = format!("{}{SESSION_EXT}", nonce()?);
        let token = self.storage.path.join(&name).into_os_string().into_string().map_err(|_| STORAGE_UNAVAILABLE)?;
        self.storage.write_session(&name, cue.session_id)?;

        let values = [
            self.config.inbox.clone(), self.config.profile_id.clone(), sequence.to_string(), cue.ttl_ms.to_string(),
            cue.action.to_owned(), cue.emotion.to_owned(), cue.intensity.to_string(), cue.gaze.to_owned(),
            cue.message.map_or_else(|| "-".to_owned(), |message| STANDARD.encode(message)), token,
        ];
        let argv = std::iter::once(WRITER_FLAG.to_owned())
            .chain(ARGS.into_iter().zip(values).flat_map(|(flag, value)| [flag.to_owned(), value]))
            .collect();
        Ok(OgfCommand {
            executable: self.writer.executable.clone(), argv, cwd: self.writer.cwd.clone(),
            timeout: 15.0, output_limit: 4096, wait_seconds: cue.wait_seconds,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WriterError {
    Invalid,
    Session,
    Occupied,
    Collision,
}

impl WriterError {
    fn code(&self) -> u8 {
        match self {
            Self::Invalid => 2,
            Self::Session => 3,
            Self::Occupied | Self::Collision => 4,
        }
    }
}

#[derive(Serialize)]
struct Control<'a> {
    emotion: &'a str,
    intensity: f64,
    action: &'a str,
    gaze: &'a str,
    message: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Payload<'a> {
    version: u8,
    #[serde(rename = "type")]
    kind: &'static str,
    session: &'a str,
    profile_id: &'a str,
    sequence: i64,
    ttl_ms: u32,
    control: Control<'a>,
}

#[derive(Debug, Serialize)]
struct Sent<'a> {
    status: &'static str,
    sequence: i64,
    action: &'a str,
    emotion: &'a str,
    gaze: &'a str,
    bytes: usize,
}

pub fn run_writer(args: impl IntoIterator<Item = OsString>) -> u8 {
    let args = args.into_iter().collect::<Vec<_>>();
    let local = std::env::var_os("LOCALAPPDATA");
    match send(&args, local.as_deref().map(Path::new)) {
        Ok(reply) => {
            let mut stdout = io::stdout().lock();
            if serde_json::to_writer(&mut stdout, &reply).is_err() || stdout.write_all(b"\n").is_err() { 2 } else { 0 }
        }
        Err(error) => {
            if error == WriterError::Occupied {
                let _ = io::stderr().lock().write_all(b"one cue already waiting\n");
            }
            error.code()
        }
    }
}

fn send<'a>(args: &'a [OsString], local: Option<&Path>) -> Result<Sent<'a>, WriterError> {
    // Consume the token even when the later argument validation refuses the cue.
    let mut markers = args.iter().enumerate().filter(|(_, argument)| *argument == ARGS[9]);
    let (index, _) = markers.next().ok_or(WriterError::Session)?;
    if markers.next().is_some() {
        return Err(WriterError::Session);
    }
    let token = args.get(index + 1).and_then(|token| token.to_str()).ok_or(WriterError::Session)?;
    let storage = CueStorage::open(local.ok_or(WriterError::Session)?, false).map_err(|_| WriterError::Session)?;
    let session = storage.consume(token).map_err(|_| WriterError::Session)?;
    let session = std::str::from_utf8(&session).map_err(|_| WriterError::Invalid)?;

    let [inbox, profile, sequence, ttl, action, emotion, intensity, gaze, message, _] = writer_args(args)?;
    let sequence: i64 = sequence.parse().map_err(|_| WriterError::Invalid)?;
    if !(1..=1_000_000).contains(&sequence) || !valid_inbox(inbox) || !valid_profile(profile) {
        return Err(WriterError::Invalid);
    }
    let message = if message == "-" {
        None
    } else {
        // A 120-scalar UTF-8 string can occupy at most 480 bytes.
        if message.len() > 640 {
            return Err(WriterError::Invalid);
        }
        let bytes = STANDARD.decode(message).map_err(|_| WriterError::Invalid)?;
        Some(String::from_utf8(bytes).map_err(|_| WriterError::Invalid)?)
    };
    let cue = OgfCue {
        session_id: session, action, emotion, gaze, message: message.as_deref(),
        intensity: intensity.parse().map_err(|_| WriterError::Invalid)?,
        ttl_ms: ttl.parse().map_err(|_| WriterError::Invalid)?, wait_seconds: 0.0,
    };
    cue.validate().map_err(|_| WriterError::Invalid)?;
    let body = Payload {
        version: 1, kind: "companion.intent", session, profile_id: profile, sequence, ttl_ms: cue.ttl_ms,
        control: Control { emotion, intensity: cue.intensity, action, gaze, message: cue.message },
    };
    let payload = serde_json::to_vec(&body).map_err(|_| WriterError::Invalid)?;
    if payload.len() > MAX_BYTES {
        return Err(WriterError::Invalid);
    }
    publish(inbox, &payload)?;
    Ok(Sent { status: "SENT", sequence, action, emotion, gaze, bytes: payload.len() })
}

fn writer_args(args: &[OsString]) -> Result<[&str; ARGS.len()], WriterError> {
    if args.len() != ARGS.len() * 2 {
        return Err(WriterError::Invalid);
    }
    let mut result = [None; ARGS.len()];
    for pair in args.chunks_exact(2) {
        let key = ARGS.iter().position(|flag| pair[0] == *flag).ok_or(WriterError::Invalid)?;
        let value = pair[1].to_str().ok_or(WriterError::Invalid)?;
        if result[key].replace(value).is_some() {
            return Err(WriterError::Invalid);
        }
    }
    let [Some(inbox), Some(profile), Some(sequence), Some(ttl), Some(action), Some(emotion), Some(intensity),
        Some(gaze), Some(message), Some(token)] = result else { return Err(WriterError::Invalid) };
    Ok([inbox, profile, sequence, ttl, action, emotion, intensity, gaze, message, token])
}

fn pin_inbox_folder(parent: &File, name: &str) -> Result<File, WriterError> {
    let parent_name = fixed_volume_name(parent).ok_or(WriterError::Invalid)?;
    let expected = format!("{}\\{name}", parent_name.trim_end_matches('\\'));
    let folder = OpenOptions::new().access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL)
        .open(&expected).map_err(|_| WriterError::Invalid)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the live directory handle and writable output buffer outlive both queries.
    let disk = unsafe {
        GetFileType(folder.as_raw_handle()) == FILE_TYPE_DISK
            && GetFileInformationByHandle(folder.as_raw_handle(), &mut info) != 0
    };
    const UNSAFE: u32 = FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    // The normalized long name rejects aliases, links and a swapped folder.
    if !disk || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 || info.dwFileAttributes & UNSAFE != 0
        || fixed_volume_name(&folder).as_deref() != Some(expected.as_str())
    {
        return Err(WriterError::Invalid);
    }
    Ok(folder)
}

fn publish(inbox: &str, payload: &[u8]) -> Result<(), WriterError> {
    let path = DosPath::parse(inbox).map_err(|_| WriterError::Invalid)?;
    let (_, parents) = path.parts.split_last().ok_or(WriterError::Invalid)?;
    let (folder_name, ancestors) = parents.split_last().ok_or(WriterError::Invalid)?;
    let anchor = Walk::new(&path).map_err(|_| WriterError::Invalid)?;
    let mut chain = pin_executable_directory_chain(&anchor, ancestors).map_err(|_| WriterError::Invalid)?;
    // The rename below makes Windows reopen the destination folder for writing,
    // which fails with a sharing violation while that folder is held with
    // FILE_SHARE_READ only. Hold the inbox folder itself with read and write
    // sharing (never delete sharing, so it cannot be renamed or replaced) and
    // keep its ancestors pinned as before.
    let folder = pin_inbox_folder(chain.last().ok_or(WriterError::Invalid)?, folder_name)?;
    chain.push(folder);
    let folder = PinnedFolder::new(chain).ok_or(WriterError::Invalid)?;
    match fs::symlink_metadata(folder.path(INBOX)) {
        Ok(metadata) if metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 =>
            return Err(WriterError::Occupied),
        Ok(_) => return Err(WriterError::Invalid),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(WriterError::Invalid),
    }
    let name = format!(".scn-cue-{}.tmp", nonce().map_err(|_| WriterError::Invalid)?);
    let mut staged = OpenOptions::new().access_mode(FILE_WRITE_DATA | DELETE | FILE_READ_ATTRIBUTES)
        .write(true).create_new(true).share_mode(0).open(folder.path(&name))
        .map_err(|_| WriterError::Invalid)?;
    let result = staged.write_all(payload).and_then(|_| staged.sync_all()).map_err(|_| WriterError::Invalid)
        .and_then(|_| match rename_leaf(&staged, folder.directory(), INBOX, false) {
            Ok(()) => Ok(()),
            Err(PrivateFileError::Storage(StorageError::NtStatus(code)))
                if matches!(code, STATUS_OBJECT_NAME_COLLISION | STATUS_OBJECT_NAME_EXISTS) => Err(WriterError::Collision),
            Err(_) => Err(WriterError::Invalid),
        });
    if result.is_err() {
        let _ = remove_open_file(&staged);
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::broker_runner::tests::fixture;
    use serde_json::{Value, json};
    use std::{sync::{Arc, Barrier}, thread};

    pub(crate) const SESSION: &str = "deadbeef-CAFE-4000-8123-0123456789ab";

    pub(crate) fn cue(session_id: &str) -> OgfCue<'_> {
        OgfCue {
            session_id, action: "wave", emotion: "happy", intensity: 0.5,
            gaze: "user", message: Some("合成 cue"), ttl_ms: 3000, wait_seconds: 50.0,
        }
    }

    pub(crate) fn bridge(root: &Path, roots: &CommandRoots) -> OgfBridge {
        let inbox = root.join("external-brain").join(INBOX);
        fs::create_dir(inbox.parent().unwrap()).expect("create synthetic external-brain");
        let image = root.join("fixture.exe");
        File::create_new(&image).expect("create inert synthetic writer file");
        OgfBridge::open(Config { inbox: inbox.to_str().unwrap().to_owned(), profile_id: "ogf-test".into() },
            root, &image, roots).expect("open isolated bridge")
    }

    #[test]
    fn ogf_bridge_config_missing_bom_cap_and_strict_shape() {
        let root = fixture();
        let path = owner_presets_path(&root).with_file_name("ogf-bridge.json");
        assert!(matches!(OgfBridge::startup_at(&root, || panic!("unconfigured bridge opened storage"), None),
            Err(NOT_CONFIGURED)));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(Config::load(&path).unwrap().is_none());
        let inbox = root.join("external-brain").join(INBOX);
        let valid = json!({"inbox":inbox, "profile_id":"Abc.09_-"}).to_string();
        let mut bom = b"\xef\xbb\xbf".to_vec();
        bom.extend_from_slice(valid.as_bytes());
        fs::write(&path, &bom).unwrap();
        let config = Config::load(&path).unwrap().unwrap();
        assert_eq!(config.inbox, inbox.to_str().unwrap());
        assert_eq!(config.profile_id, "Abc.09_-");
        let at_cap = format!("{:width$}", valid, width = MAX_BYTES);
        fs::write(&path, &at_cap).unwrap();
        assert!(Config::load(&path).unwrap().is_some());
        let invalid = [
            format!("{at_cap} "),
            "{}".into(),
            format!(" \t\r\n{}", json!([inbox, "Abc.09_-"])),
            valid.replace("Abc.09_-", ""),
            valid.replace("Abc.09_-", "a/b"),
            valid.replace("Abc.09_-", "a b"),
            valid.replace("Abc.09_-", &"a".repeat(65)),
            valid.replace("inbox.json", "other.json"),
            valid.replace("external-brain", "other-folder"),
            valid.replacen("{", "{\"inbox\":\"relative\",", 1),
            valid.replacen("{", "{\"profile_id\":\"dup\",", 1),
            valid.replacen("{", "{\"extra\":0,", 1),
            json!({"inbox": "external-brain/inbox.json","profile_id":"a"}).to_string(),
            json!({"inbox": format!("{}\0", inbox.display()),"profile_id":"a"}).to_string(),
            json!({"inbox":inbox}).to_string(),
            json!({"inbox":inbox,"profile_id":true}).to_string(),
            "[]".into(),
        ];
        for bytes in invalid {
            fs::write(&path, bytes).unwrap();
            assert!(matches!(Config::load(&path), Err(INVALID_CONFIG)));
        }
        fs::write(&path, b"\xff").unwrap();
        assert!(matches!(Config::load(&path), Err(INVALID_CONFIG)));
    }

    #[test]
    fn ogf_bridge_sequences_are_committed_case_folded_busy_and_bounded() {
        let root = fixture();
        let storage = CueStorage::open(&root, true).unwrap();
        assert_eq!(storage.reserve(SESSION), Ok(1));
        assert_eq!(storage.reserve(&SESSION.to_ascii_lowercase()), Ok(2));
        let independent = "88888888-8888-4888-8888-888888888888";
        assert_eq!(storage.reserve(independent), Ok(1));
        let key = hex_digest(&Sha256::digest(SESSION.to_ascii_lowercase()));
        let mut unrelated = Connection::open(storage.folder.path(SEQUENCE_DB)).unwrap();
        let lock = unrelated.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
        assert_eq!(storage.reserve(SESSION), Err(STORAGE_UNAVAILABLE));
        lock.rollback().unwrap();
        assert_eq!(storage.reserve(SESSION), Ok(3));
        for bad in [rusqlite::types::Value::Integer(-1), rusqlite::types::Value::Integer(1_000_000),
            rusqlite::types::Value::Text("invalid".into())]
        {
            unrelated.execute("UPDATE sequences SET sequence=?1 WHERE session_hash=?2", params![bad, &key]).unwrap();
            assert_eq!(storage.reserve(SESSION), Err(SEQUENCE_EXHAUSTED));
        }
        unrelated.execute("UPDATE sequences SET sequence=999999 WHERE session_hash=?1", [&key]).unwrap();
        assert_eq!(storage.reserve(SESSION), Ok(1_000_000));
        assert_eq!(storage.reserve(SESSION), Err(SEQUENCE_EXHAUSTED));
    }

    #[test]
    fn ogf_bridge_prepares_one_private_distinct_token_per_concurrent_reservation() {
        let root = fixture();
        let roots = CommandRoots::from_paths(&[root.to_str().unwrap().to_owned()], &[]).unwrap();
        let bridge = Arc::new(bridge(&root, &roots));
        let barrier = Arc::new(Barrier::new(4));
        let mut commands = (0..4).map(|_| {
            let bridge = Arc::clone(&bridge);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                bridge.prepare(&cue(SESSION)).expect("serialized cue reservation")
            })
        }).collect::<Vec<_>>().into_iter().map(|worker| worker.join().unwrap()).collect::<Vec<_>>();
        commands.sort_by(|a, b| a.argv[6].cmp(&b.argv[6]));
        let mut tokens = std::collections::HashSet::new();
        for (index, command) in commands.iter().enumerate() {
            let token = Path::new(&command.argv[20]);
            let filename = token.file_name().unwrap().to_str().unwrap();
            assert!(lower_hex_id(filename.strip_suffix(SESSION_EXT).unwrap(), 32));
            assert!(tokens.insert(token));
            assert_eq!(command.cwd, root.to_str().unwrap());
            assert_eq!(command.executable, root.join("fixture.exe").to_str().unwrap());
            assert_eq!((command.timeout, command.output_limit, command.wait_seconds), (15.0, 4096, 50.0));
            assert_eq!(command.argv, [
                WRITER_FLAG, "--inbox", &bridge.config.inbox, "--profile", "ogf-test", "--sequence",
                &(index + 1).to_string(), "--ttl-ms", "3000", "--action", "wave", "--emotion", "happy",
                "--intensity", "0.5", "--gaze", "user", "--message-b64", &STANDARD.encode("合成 cue"),
                "--session-file", token.to_str().unwrap(),
            ]);
            assert!(!command.argv.iter().any(|arg| arg.contains(SESSION)));
            assert_eq!(fs::read(token).unwrap(), SESSION.as_bytes());
        }
        let fake_profile_uuid = Config { inbox: bridge.config.inbox.clone(), profile_id: SESSION.to_ascii_lowercase() };
        let other = OgfBridge::open(fake_profile_uuid, &root, Path::new(&bridge.writer.executable), &roots);
        // The already-held image is read-only and can be pinned by both hosts.
        assert!(matches!(other.unwrap().prepare(&cue(SESSION)), Err(crate::ogf_cue::INVALID)));
        assert_eq!(bridge.storage.reserve(SESSION), Ok(5));
    }

    #[test]
    fn ogf_bridge_session_creation_is_exclusive_and_cleanup_uses_age() {
        let root = fixture();
        let storage = CueStorage::open(&root, true).unwrap();
        let stale = "0123456789abcdef0123456789abcdef.session";
        let recent = "fedcba9876543210fedcba9876543210.session";
        storage.write_session(stale, SESSION).unwrap();
        assert_eq!(storage.write_session(stale, "must not replace"), Err(STORAGE_UNAVAILABLE));
        assert_eq!(fs::read(storage.path.join(stale)).unwrap(), SESSION.as_bytes());
        fs::write(storage.path.join("legacy.session"), b"older legacy entry").unwrap();
        fs::write(storage.path.join("unrelated.txt"), b"keep").unwrap();
        storage.write_session(recent, SESSION).unwrap();
        let now = SystemTime::now();
        let earlier = now - Duration::from_secs(601);
        for name in [stale, "legacy.session", "unrelated.txt"] {
            File::options().write(true).open(storage.path.join(name)).unwrap()
                .set_modified(earlier).unwrap();
        }
        File::options().write(true).open(storage.path.join(recent)).unwrap()
            .set_modified(now - SESSION_MAX_AGE).unwrap();
        // Derive exact-boundary time from stored mtime to avoid timestamp rounding.
        let boundary = fs::metadata(storage.path.join(recent)).unwrap().modified().unwrap() + SESSION_MAX_AGE;
        let in_use = File::options().read(true).share_mode(0).open(storage.path.join(recent)).unwrap();
        storage.clean(boundary).unwrap();
        drop(in_use);
        assert!(!storage.path.join(stale).exists());
        assert!(!storage.path.join("legacy.session").exists());
        assert!(storage.path.join(recent).is_file());
        assert!(storage.path.join("unrelated.txt").is_file());
    }

    fn writer_arguments(command: &OgfCommand) -> Vec<OsString> {
        command.argv[1..].iter().map(OsString::from).collect()
    }

    #[test]
    fn ogf_bridge_writer_consumes_session_and_publishes_exact_schema_without_overwrite() {
        let root = fixture();
        let roots = CommandRoots::from_paths(&[root.to_str().unwrap().to_owned()], &[]).unwrap();
        let bridge = bridge(&root, &roots);
        let original = bridge.prepare(&cue(SESSION)).unwrap();
        let args = writer_arguments(&original);
        let output = send(&args, Some(&root)).unwrap();
        let inbox = Path::new(&bridge.config.inbox);
        let bytes = fs::read(inbox).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({
            "version":1,"type":"companion.intent","session":SESSION,"profileId":"ogf-test",
            "sequence":1,"ttlMs":3000,"control":{"emotion":"happy","intensity":0.5,"action":"wave",
                "gaze":"user","message":"合成 cue"}
        }));
        assert_eq!(serde_json::to_value(output).unwrap(), json!({
            "status":"SENT","sequence":1,"action":"wave","emotion":"happy","gaze":"user","bytes":bytes.len()
        }));
        assert_eq!(fs::read_dir(inbox.parent().unwrap()).unwrap().count(), 1);
        assert!(!Path::new(&original.argv[20]).exists());
        assert_eq!(send(&args, Some(&root)).unwrap_err().code(), 3);
        let later = bridge.prepare(&cue(SESSION)).unwrap();
        assert_eq!(send(&writer_arguments(&later), Some(&root)).unwrap_err().code(), 4);
        assert_eq!(fs::read(inbox).unwrap(), bytes);
        assert!(!Path::new(&later.argv[20]).exists());
    }

    #[test]
    fn ogf_bridge_writer_no_replace_is_atomic_in_race() {
        let root = fixture();
        let roots = CommandRoots::from_paths(&[root.to_str().unwrap().to_owned()], &[]).unwrap();
        let bridge = bridge(&root, &roots);
        let barrier = Arc::new(Barrier::new(2));
        let commands = [bridge.prepare(&cue(SESSION)).unwrap(), bridge.prepare(&cue(SESSION)).unwrap()];
        let workers = commands.map(|command| {
            let root = root.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let args = writer_arguments(&command);
                barrier.wait();
                let result = send(&args, Some(&root)).map(|sent| sent.sequence).map_err(|error| error.code());
                assert!(!Path::new(&command.argv[20]).exists());
                result
            })
        });
        let [first, second] = workers.map(|worker| worker.join().unwrap());
        let written = match (first, second) {
            (Ok(sequence), Err(4)) | (Err(4), Ok(sequence)) => sequence,
            pair => panic!("expected one cue and a fixed collision code, observed {pair:?}"),
        };
        let inbox = Path::new(&bridge.config.inbox);
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(inbox).unwrap()).unwrap()["sequence"], written);
        assert_eq!(fs::read_dir(inbox.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn ogf_bridge_writer_refuses_invalid_values_and_only_opens_its_own_tokens() {
        let root = fixture();
        let roots = CommandRoots::from_paths(&[root.to_str().unwrap().to_owned()], &[]).unwrap();
        let bridge = bridge(&root, &roots);
        for (index, value) in [
            (1, "external-brain/inbox.json"), (3, "bad/profile"), (5, "0"), (5, "1000001"),
            (7, "99"), (9, "dance"), (11, "grief"), (13, "NaN"), (15, "camera"), (17, "@"),
        ] {
            let command = bridge.prepare(&cue(SESSION)).unwrap();
            let mut args = writer_arguments(&command);
            args[index] = value.into();
            assert_eq!(send(&args, Some(&root)).unwrap_err().code(), 2);
            assert!(!Path::new(&command.argv[20]).exists());
        }
        let command = bridge.prepare(&cue(SESSION)).unwrap();
        let mut args = writer_arguments(&command);
        let fake_path = root.join("11111111111111111111111111111111.session");
        fs::write(&fake_path, SESSION).unwrap();
        args[19] = fake_path.as_os_str().to_owned();
        assert_eq!(send(&args, Some(&root)).unwrap_err().code(), 3);
        assert!(fake_path.is_file());
        assert!(Path::new(&command.argv[20]).is_file());
        assert!(!Path::new(&bridge.config.inbox).exists());
    }

    #[test]
    #[ignore = "Windows native synthetic junctions and hard links"]
    fn ogf_bridge_native_link_refusals() {
        let root = fixture();
        let linked = root.join("junction");
        fs::create_dir(&linked).unwrap();
        let destination = root.join("destination");
        fs::create_dir(&destination).unwrap();
        make_junction(&linked, &destination).expect("create synthetic junction");
        fs::create_dir(destination.join("external-brain")).unwrap();
        assert!(matches!(Config::load(&linked.join("missing").join("ogf-bridge.json")), Err(INVALID_CONFIG)));
        let inbox = linked.join("external-brain").join(INBOX);
        assert_eq!(publish(inbox.to_str().unwrap(), b"synthetic"), Err(WriterError::Invalid));
        assert!(!destination.join("external-brain").join(INBOX).exists());

        let plain = root.join("plain.json");
        let config_link = root.join("ogf-bridge.json");
        fs::write(&plain, b"{}").unwrap();
        fs::hard_link(&plain, &config_link).expect("create synthetic configuration hard link");
        assert!(matches!(Config::load(&config_link), Err(INVALID_CONFIG)));
        let storage = CueStorage::open(&root, true).unwrap();
        let session = format!("{}{SESSION_EXT}", "a".repeat(32));
        let token = storage.path.join(&session);
        storage.write_session(&session, SESSION).unwrap();
        let alias = storage.path.join("alias.session");
        fs::hard_link(&token, &alias).expect("create synthetic session hard link");
        assert_eq!(storage.clean(SystemTime::now()), Err(STORAGE_UNAVAILABLE));
        assert!(storage.consume(token.to_str().unwrap()).is_err());
        assert!(token.is_file() && alias.is_file());
    }

    fn make_junction(junction: &Path, target: &Path) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::{
            Foundation::GENERIC_WRITE,
            Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
            System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_MOUNT_POINT},
        };
        let directory = OpenOptions::new().access_mode(GENERIC_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(junction)?;
        let display: Vec<_> = target.as_os_str().encode_wide().collect();
        let nt_path: Vec<_> = r"\??\".encode_utf16().chain(display.iter().copied()).collect();
        let substitute_len = u16::try_from(nt_path.len() * 2).unwrap();
        let display_len = u16::try_from(display.len() * 2).unwrap();
        let display_offset = substitute_len + 2;
        let data_len = 8 + display_offset + display_len + 2;
        let mut record = Vec::new();
        record.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        for value in [data_len, 0, 0, substitute_len, display_offset, display_len] {
            record.extend(value.to_le_bytes());
        }
        for unit in nt_path.into_iter().chain(Some(0)).chain(display).chain(Some(0)) {
            record.extend(unit.to_le_bytes());
        }
        let mut returned = 0;
        // SAFETY: the open fixture directory, complete record and count output outlive synchronous I/O.
        if unsafe {
            DeviceIoControl(directory.as_raw_handle(), FSCTL_SET_REPARSE_POINT, record.as_ptr().cast(),
                record.len() as u32, null_mut(), 0, &mut returned, null_mut())
        } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
