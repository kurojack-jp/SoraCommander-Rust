//! Local preflight and verified ZIP assembly for the standalone Config Builder.
use super::{
    BoundaryResult, COMPONENT_NOT_FOUND, ComponentOpen, DosPath, EntryKind, Identity, MAX_HASH_BYTES, ReadRoots,
    UNSAFE, UNSAFE_ATTRIBUTES, Walk, component_handle, config_builder_zip::Archive,
    config_builder::{create_rename_source, install},
    directory_entries::visit_native, final_name, hash_stream, hex_digest, identity, metadata,
    metadata_with_links, open_component, open_component_with_attributes, read_all,
};
use crate::release_checks::with_rust_gates;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs::File, io::{Cursor, Read}};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT,
    },
    Win32::{
        Foundation::OBJ_CASE_INSENSITIVE,
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_SYSTEM, FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE},
    },
};

const MAX_TEXT_MEMBER: usize = 1024 * 1024;
const MAX_PE_HEADER: usize = 65_536;
const MAX_MANIFEST_BYTES: usize = 65_536;
pub(super) const INVALID_PE: &str = "Expected a Windows x64 executable.";
const EMPTY_MEMBER: &str = "The package input is empty.";
const LAUNCHER: &str = "tools/config-builder.cmd";
const HOST: &str = "target/debug/sora-commander-rust.exe";
const ZIP: &str = "config-builder.zip";
const TEMP_ZIP: &str = "config-builder.zip.tmp";
const MANIFEST: &str = "MANIFEST.json";
const INPUTS: [&str; 4] = ["LICENSE", "NOTICE.md", LAUNCHER, HOST];
const INVALID_LAYOUT: &str = "The directory does not match the Config Builder package layout.";

const GUIDES: [(&str, &str); 2] = [
    ("QUICKSTART.md", concat!(
        "# Sora Commander Config Builder\n\n",
        "Extract the entire ZIP on Windows x64. Run tools\\config-builder.cmd to open the editor.\n",
        "The editor shows the three Owner settings. Enter KEEP, EDIT, DELETE or CANCEL for each file.\n",
        "For EDIT, finish the text with a line containing only a period. Review WRITE or DELETE before entering SAVE.\n",
        "Files in allowed folders can be read without a separate approval prompt. Keep secrets out of those folders.\n",
        "Each changed existing file has a verified backup. A failed save may retain a lock and temporary files.\n",
        "Inspect completed files and backups before another save. Restart affected processes manually after saving.\n",
        "For a read-only diagnostic, run target\\debug\\sora-commander-rust.exe --check-config with the absolute extracted directory.\n",
    )),
    ("QUICKSTART.ja.md", concat!(
        "# Sora Commander Config Builder\n\n",
        "Windows x64でZIPをすべて展開し、tools\\config-builder.cmd を起動します。\n",
        "Owner設定3ファイルごとに、KEEP、EDIT、DELETE、CANCELを指定します。\n",
        "EDITの入力はピリオド1文字の行で終了します。WRITEとDELETEの内容を確認してからSAVEを入力します。\n",
        "許可フォルダのファイルは個別の承認なしで読み取れます。秘密情報は許可フォルダに置かないでください。\n",
        "変更した既存ファイルはバックアップと照合されます。失敗時はロックや一時ファイルが残る場合があります。\n",
        "再保存前に完了ファイルとバックアップを確認し、保存後は影響するプロセスを手動で再起動してください。\n",
        "読み取り専用の診断は target\\debug\\sora-commander-rust.exe --check-config に展開先の絶対パスを渡します。\n",
    )),
];

#[derive(Serialize)]
struct ManifestEntry {
    path: &'static str,
    bytes: u64,
    sha256: String,
}

fn manifest_bytes(entries: &[ManifestEntry]) -> BoundaryResult<Vec<u8>> {
    let mut manifest = serde_json::to_vec_pretty(entries).map_err(|_| "Manifest serialization failed.")?;
    manifest.push(b'\n');
    Ok(manifest)
}

struct Input {
    absolute: String,
    entry: ManifestEntry,
    limit: usize,
}

struct Checkout {
    roots: ReadRoots,
    walk: Walk,
    root: File,
    inputs: Vec<Input>,
}

fn ordinary_child(parent: &File, name: &str, kind: EntryKind) -> BoundaryResult<Option<File>> {
    let file = match open_component_with_attributes(
        parent, name, kind == EntryKind::Directory, OBJ_CASE_INSENSITIVE,
    ) {
        Ok(file) => file,
        Err(COMPONENT_NOT_FOUND) => return Ok(None),
        Err(reason) => return Err(reason),
    };
    metadata(&file, kind, true)?;
    if final_name(&file)? != format!("{}\\{name}", final_name(parent)?) {
        return Err(UNSAFE);
    }
    Ok(Some(file))
}

fn nonempty_hash(stream: &mut dyn Read, size: usize) -> BoundaryResult<(String, usize)> {
    if size == 0 {
        return Err(EMPTY_MEMBER);
    }
    hash_stream(stream, size)
}

pub(super) fn windows_x64_hash(stream: &mut dyn Read, size: usize) -> BoundaryResult<(String, usize)> {
    let mut prefix = vec![0; 64];
    stream.read_exact(&mut prefix).map_err(|_| INVALID_PE)?;
    if &prefix[..2] != b"MZ" {
        return Err(INVALID_PE);
    }
    // PE format: e_lfanew, PE signature, COFF header, PE32+ magic.
    let offset = u32::from_le_bytes(prefix[60..64].try_into().unwrap()) as usize;
    let end = offset.checked_add(26).ok_or(INVALID_PE)?;
    if offset < 64 || end > size || end > MAX_PE_HEADER {
        return Err(INVALID_PE);
    }
    prefix.resize(end, 0);
    stream.read_exact(&mut prefix[64..]).map_err(|_| INVALID_PE)?;
    let u16_at = |pos| u16::from_le_bytes(prefix[pos..pos + 2].try_into().unwrap());
    let optional_size = usize::from(u16_at(offset + 20));
    let characteristics = u16_at(offset + 22);
    if &prefix[offset..offset + 4] != b"PE\0\0" || u16_at(offset + 4) != 0x8664
        || u16_at(offset + 6) == 0 || characteristics & 0x0002 == 0 || characteristics & 0x2000 != 0
        || optional_size < 112 || offset + 24 + optional_size > size || u16_at(offset + 24) != 0x020b
    {
        return Err(INVALID_PE);
    }
    hash_stream(&mut Cursor::new(prefix).chain(stream), size)
}

type MemberReader = fn(&mut dyn Read, usize) -> BoundaryResult<(String, usize)>;

fn member_reader(path: &str) -> (usize, MemberReader) {
    if path == HOST { (MAX_HASH_BYTES, windows_x64_hash) } else { (MAX_TEXT_MEMBER, nonempty_hash) }
}

const MAX_CARGO_ENTRIES: usize = 10_000;

/// Read only the fixed package input. For a Cargo hard link, prove that
/// both names are within this checkout's known output layout before reading.
fn read_input<T>(
    roots: &ReadRoots, path: &str, member: &str, limit: usize,
    read: impl FnOnce(&mut dyn Read, usize) -> BoundaryResult<(T, usize)>,
) -> BoundaryResult<(T, u64, u64)> {
    const OVER_LIMIT: &str = "The package input exceeds the supported size.";
    if member != HOST {
        return roots.with_checked_file(path, limit, OVER_LIMIT, read);
    }
    let dos_path = DosPath::parse(path)?;
    let (walk, file) = roots.open_parsed_target(&dos_path, EntryKind::File, FILE_SHARE_READ, |walk, name| {
        let file = open_component(walk.current(), name, false)?;
        metadata_with_links(&file, EntryKind::File, true, true)?;
        if final_name(&file)? != walk.child_name(name) { return Err(UNSAFE); }
        Ok(file)
    })?;
    let name = walk.child_name(leaf(HOST));
    let links = metadata_with_links(&file, EntryKind::File, true, true)?.nNumberOfLinks;
    if links == 1 {
        return ReadRoots::read_pinned_file(&name, &file, limit, OVER_LIMIT, read);
    }
    if links != 2 { return Err(UNSAFE); }
    let id = identity(&file)?;
    let mut visited = 0;
    let proof = if let Some(proof) = deps_alias(walk.current(), &id, &mut visited)? {
        proof
    } else {
        build_alias(walk.current(), &id, &mut visited)?.ok_or(UNSAFE)?
    };
    let result = ReadRoots::read_pinned_file_with_links(&name, &file, limit, OVER_LIMIT, 2, read)?;
    if metadata_with_links(&file, EntryKind::File, true, true)?.nNumberOfLinks != 2
        || identity(&proof[0])? != id
    {
        return Err(UNSAFE);
    }
    Ok(result)
}

fn visit_cargo_entries(
    folder: &File, visited: &mut usize,
    mut visit: impl FnMut(&str, &super::directory_entries::NativeEntry) -> BoundaryResult<()>,
) -> BoundaryResult<()> {
    visit_native(folder, |entry| {
        *visited += 1;
        if *visited > MAX_CARGO_ENTRIES { return Err(UNSAFE); }
        if let Some(name) = entry.name.as_deref() {
            visit(name, &entry)?;
        }
        Ok(())
    })
}

fn cargo_hash_suffix(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn alias_file(parent: &File, name: &str, id: &Identity) -> BoundaryResult<Option<File>> {
    let alias = match component_handle(parent, name, 0, ComponentOpen {
        access: 0,
        share: FILE_SHARE_READ,
        disposition: FILE_OPEN,
        options: FILE_OPEN_NO_RECALL | FILE_OPEN_REPARSE_POINT,
    }) {
        Ok(file) => file,
        Err(COMPONENT_NOT_FOUND) => return Ok(None),
        Err(reason) => return Err(reason),
    };
    let info = metadata_with_links(&alias, EntryKind::File, true, true)?;
    if &identity(&alias)? != id {
        return Ok(None);
    }
    if info.nNumberOfLinks != 2 || final_name(&alias)? != format!("{}\\{name}", final_name(parent)?) {
        return Err(UNSAFE);
    }
    Ok(Some(alias))
}

fn deps_alias(debug: &File, id: &Identity, visited: &mut usize) -> BoundaryResult<Option<Vec<File>>> {
    let Some(deps) = ordinary_child(debug, "deps", EntryKind::Directory)? else { return Ok(None); };
    let mut proof = None;
    visit_cargo_entries(&deps, visited, |name, entry| {
        let suffix = name.strip_prefix("sora_commander_rust-").and_then(|name| name.strip_suffix(".exe"));
        if entry.id == id.1 && suffix.is_some_and(cargo_hash_suffix) {
            proof = alias_file(&deps, name, id)?;
        }
        Ok(())
    })?;
    Ok(proof.map(|file| vec![file, deps]))
}

fn build_alias(debug: &File, id: &Identity, visited: &mut usize) -> BoundaryResult<Option<Vec<File>>> {
    let Some(build) = ordinary_child(debug, "build", EntryKind::Directory)? else { return Ok(None); };
    // Cargo supports both a split package/hash layout and a package-hash component.
    let mut proof = if let Some(package) = ordinary_child(&build, "sora-commander-rust", EntryKind::Directory)? {
        scan_build_alias(&package, id, visited, "")?.map(|mut files| { files.push(package); files })
    } else {
        None
    };
    if proof.is_none() {
        proof = scan_build_alias(&build, id, visited, "sora-commander-rust-")?;
    }
    Ok(proof.map(|mut files| { files.push(build); files }))
}

fn scan_build_alias(
    parent: &File, id: &Identity, visited: &mut usize, prefix: &str,
) -> BoundaryResult<Option<Vec<File>>> {
    let mut proof = None;
    visit_cargo_entries(parent, visited, |name, entry| {
        if proof.is_some() || entry.attributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || !name.strip_prefix(prefix).is_some_and(cargo_hash_suffix)
        {
            return Ok(());
        }
        if let Some(package_dir) = ordinary_child(parent, name, EntryKind::Directory)? {
            if let Some(out) = ordinary_child(&package_dir, "out", EntryKind::Directory)? {
                if let Some(file) = alias_file(&out, "sora_commander_rust.exe", id)? {
                    proof = Some(vec![file, out, package_dir]);
                }
            }
        }
        Ok(())
    })?;
    Ok(proof)
}

fn inspect(checkout: &str) -> Result<Checkout, String> {
    let roots = ReadRoots::from_args(["--read-root".to_owned(), checkout.to_owned()])?;
    let (walk, root) = roots.open_target(checkout, EntryKind::Directory)?;
    let docs = ordinary_child(&root, "docs", EntryKind::Directory)
        .map_err(|reason| format!("docs: {reason}"))?;
    let public_release = match &docs {
        Some(docs) => ordinary_child(docs, "public_release", EntryKind::Directory)
            .map_err(|reason| format!("docs/public_release: {reason}"))?,
        None => None,
    };
    let license_dir = if public_release.is_some() { "docs/public_release/" } else { "" };
    let mut inputs = Vec::new();
    for member in INPUTS {
        let relative = if matches!(member, "LICENSE" | "NOTICE.md") {
            format!("{license_dir}{member}")
        } else {
            member.to_owned()
        };
        let absolute = format!("{checkout}\\{}", relative.replace('/', "\\"));
        let (limit, reader) = member_reader(member);
        let (digest, bytes, _) = read_input(
            &roots, &absolute, member, limit, reader,
        ).map_err(|reason| format!("{relative}: {reason}"))?;
        inputs.push(Input { absolute, limit, entry: ManifestEntry { path: member, bytes, sha256: digest } });
    }
    Ok(Checkout { roots, walk, root, inputs })
}

fn output_parent(root: &File) -> Result<Option<File>, String> {
    let artifacts = ordinary_child(root, "artifacts", EntryKind::Directory)
        .map_err(|reason| format!("artifacts: {reason}"))?;
    if let Some(artifacts) = &artifacts {
        if ordinary_child(artifacts, "config-builder", EntryKind::Either)
            .map_err(|reason| format!("artifacts/config-builder: {reason}"))?.is_some()
        {
            return Err("artifacts/config-builder: output already exists.".into());
        }
    }
    Ok(artifacts)
}

fn report(status: &'static str, manifest: impl Serialize) -> Value {
    with_rust_gates(json!({
        "status": status,
        "manifest": manifest,
        "release_authorized": false,
        "remote_ready": false,
    }))
}

/// Inspect only fixed package inputs and the output location. No files are created.
pub fn check(checkout: &str) -> Result<Value, String> {
    let checkout = inspect(checkout)?;
    output_parent(&checkout.root)?;
    let manifest: Vec<_> = checkout.inputs.iter().map(|input| &input.entry).collect();
    Ok(report("PACKAGE_PREFLIGHT_PASS", manifest))
}

fn required_child(parent: &File, name: &str, kind: EntryKind) -> BoundaryResult<File> {
    ordinary_child(parent, name, kind)?.ok_or(INVALID_LAYOUT)
}

fn exact_directory(parent: &File, entries: &[(&str, &File)]) -> BoundaryResult<()> {
    metadata(parent, EntryKind::Directory, true)?;
    let volume = identity(parent)?.0;
    let mut missing = Vec::with_capacity(entries.len());
    for &(name, file) in entries {
        let id = identity(file)?;
        if id.0 != volume {
            return Err(INVALID_LAYOUT);
        }
        let is_dir = metadata(file, EntryKind::Either, true)?.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        missing.push((name, id.1, is_dir));
    }
    visit_native(parent, |entry| {
        if entry.attributes & (UNSAFE_ATTRIBUTES | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 {
            return Err(INVALID_LAYOUT);
        }
        let is_dir = entry.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let index = missing.iter().position(|&(name, id, directory)| {
            entry.name.as_deref() == Some(name) && entry.id == id && is_dir == directory
        }).ok_or(INVALID_LAYOUT)?;
        missing.swap_remove(index);
        Ok(())
    })?;
    if !missing.is_empty() {
        return Err(INVALID_LAYOUT);
    }
    Ok(())
}

fn read_member<T>(
    parent: &File, file: &File, name: &str, limit: usize,
    reader: impl FnOnce(&mut dyn Read, usize) -> BoundaryResult<(T, usize)>,
) -> BoundaryResult<(T, u64)> {
    let expected_name = format!("{}\\{name}", final_name(parent)?);
    let (value, size, _) = ReadRoots::read_pinned_file(
        &expected_name, file, limit, "The package member exceeds the supported size.", reader,
    )?;
    metadata(file, EntryKind::File, true)?;
    Ok((value, size))
}

fn leaf(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// Check an already extracted candidate against a separately supplied manifest digest.
pub fn verify(root: &str, expected_sha256: &str) -> BoundaryResult<Value> {
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("Expected manifest SHA-256 must be 64 lowercase hexadecimal digits.");
    }
    let roots = ReadRoots::from_args(["--read-root".to_owned(), root.to_owned()])?;
    let (_walk, root) = roots.open_target(root, EntryKind::Directory)?;
    let manifest = required_child(&root, MANIFEST, EntryKind::File)?;
    let (raw, _) = read_member(&root, &manifest, MANIFEST, MAX_MANIFEST_BYTES, read_all)?;
    if hex_digest(&Sha256::digest(&raw)) != expected_sha256 {
        return Err("Manifest SHA-256 differs from the supplied value.");
    }

    let [license, notice, launcher, host] = INPUTS;
    let [guide_en, guide_ja] = GUIDES.map(|(name, _)| name);
    let tools = required_child(&root, "tools", EntryKind::Directory)?;
    let target = required_child(&root, "target", EntryKind::Directory)?;
    let debug = required_child(&target, "debug", EntryKind::Directory)?;
    let license_file = required_child(&root, license, EntryKind::File)?;
    let notice_file = required_child(&root, notice, EntryKind::File)?;
    let launcher_file = required_child(&tools, leaf(launcher), EntryKind::File)?;
    let host_file = required_child(&debug, leaf(host), EntryKind::File)?;
    let guide_en_file = required_child(&root, guide_en, EntryKind::File)?;
    let guide_ja_file = required_child(&root, guide_ja, EntryKind::File)?;
    let files = [
        (license, &root, &license_file), (notice, &root, &notice_file),
        (launcher, &tools, &launcher_file), (host, &debug, &host_file),
        (guide_en, &root, &guide_en_file), (guide_ja, &root, &guide_ja_file),
    ];
    let directories: [(&File, &[(&str, &File)]); 4] = [
        (&root, &[(MANIFEST, &manifest), (license, &license_file), (notice, &notice_file),
            (guide_en, &guide_en_file), (guide_ja, &guide_ja_file), ("tools", &tools), ("target", &target)]),
        (&tools, &[(leaf(launcher), &launcher_file)]),
        (&target, &[("debug", &debug)]),
        (&debug, &[(leaf(host), &host_file)]),
    ];
    for &(parent, expected) in &directories {
        exact_directory(parent, expected)?;
    }

    let mut entries = Vec::with_capacity(files.len());
    for (path, parent, file) in files {
        let (limit, reader) = member_reader(path);
        let (sha256, bytes) = read_member(parent, file, leaf(path), limit, reader)?;
        entries.push(ManifestEntry { path, bytes, sha256 });
    }
    if manifest_bytes(&entries)? != raw {
        return Err("Files do not match the canonical package manifest.");
    }
    for (parent, expected) in directories {
        exact_directory(parent, expected)?;
    }
    let mut result = report("PACKAGE_CONTENTS_VERIFIED", entries);
    result["manifest_sha256"] = json!(expected_sha256);
    Ok(result)
}

fn create_directory(walk: &mut Walk, name: &str) -> BoundaryResult<()> {
    // FILE_CREATE returns the newly created object or fails if the name is occupied.
    let directory = component_handle(walk.current(), name, OBJ_CASE_INSENSITIVE, ComponentOpen {
        access: FILE_LIST_DIRECTORY | FILE_TRAVERSE,
        share: FILE_SHARE_READ | FILE_SHARE_WRITE,
        disposition: FILE_CREATE,
        options: FILE_DIRECTORY_FILE,
    })?;
    walk.verify_child(&directory, name, EntryKind::Directory)?;
    walk.name = walk.child_name(name);
    walk.parents.push(directory);
    Ok(())
}

fn create_temporary_zip(walk: &Walk) -> BoundaryResult<File> {
    create_rename_source(walk, TEMP_ZIP)
}

fn place_zip(file: &File) -> Result<(), String> {
    install(file, ZIP, false).map_err(|reason| format!("Place ZIP: {reason}"))
}

/// Build an offline review artifact, using exclusive output creation and byte read-back.
pub fn build(checkout: &str) -> Result<Value, String> {
    let Checkout { roots, mut walk, root, inputs } = inspect(checkout)?;
    let artifacts = output_parent(&root)?;
    walk.parents.push(root);
    if let Some(artifacts) = artifacts {
        walk.name = walk.child_name("artifacts");
        walk.parents.push(artifacts);
    } else {
        create_directory(&mut walk, "artifacts").map_err(|error| format!("Create artifacts: {error}"))?;
    }
    create_directory(&mut walk, "config-builder")
        .map_err(|error| format!("Create config-builder output: {error}"))?;
    let mut temporary = create_temporary_zip(&walk).map_err(|error| format!("Create temporary ZIP: {error}"))?;
    let mut archive = Archive::new(&mut temporary);
    let mut entries = Vec::new();
    for Input { absolute, entry, limit } in inputs {
        let mut io_failure = None;
        let observed = read_input(
            &roots, &absolute, entry.path, limit,
            |stream, size| {
                if size as u64 != entry.bytes {
                    return Err("The package input size changed.");
                }
                match archive.add(entry.path, stream, size) {
                    Ok(digest) => Ok((digest.to_owned(), size)),
                    Err(error) => {
                        io_failure = Some(error);
                        Err("ZIP member could not be written.")
                    }
                }
            },
        );
        if let Some(error) = io_failure {
            return Err(format!("Archive {}: {error}", entry.path));
        }
        let (digest, _, _) = observed.map_err(|reason| format!("{}: {reason}", entry.path))?;
        if digest != entry.sha256 {
            return Err(format!("{}: package input changed after preflight.", entry.path));
        }
        entries.push(entry);
    }
    for (name, text) in GUIDES {
        let mut data = text.as_bytes();
        let size = data.len();
        let sha256 = archive.add(name, &mut data, size).map_err(|error| format!("Archive {name}: {error}"))?;
        entries.push(ManifestEntry { path: name, bytes: size as u64, sha256: sha256.to_owned() });
    }
    let manifest = manifest_bytes(&entries)?;
    archive.add(MANIFEST, &mut manifest.as_slice(), manifest.len())
        .map_err(|error| format!("Archive MANIFEST.json: {error}"))?;
    let proof = archive.finish().map_err(|error| format!("Finalize ZIP: {error}"))?;
    temporary.sync_all().map_err(|error| format!("Flush ZIP: {error}"))?;
    proof.verify(&mut temporary).map_err(|error| format!("Verify temporary ZIP: {error}"))?;
    place_zip(&temporary)?;
    walk.verify_child(&temporary, ZIP, EntryKind::File)?;
    proof.verify(&mut temporary).map_err(|error| format!("Verify placed ZIP: {error}"))?;
    let mut result = report("PACKAGE_BUILT_FOR_REVIEW", entries);
    result["archive"] = json!("artifacts/config-builder/config-builder.zip");
    result["manifest_sha256"] = json!(hex_digest(&Sha256::digest(&manifest)));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{INVALID_PE, windows_x64_hash};
    use crate::read_files::hex_digest;
    use sha2::{Digest, Sha256};

    fn pe_bytes() -> Vec<u8> {
        let mut file = vec![0u8; 512];
        file[..2].copy_from_slice(b"MZ");
        file[60..64].copy_from_slice(&128u32.to_le_bytes());
        file[128..132].copy_from_slice(b"PE\0\0");
        file[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
        file[134..136].copy_from_slice(&1u16.to_le_bytes());
        file[148..150].copy_from_slice(&112u16.to_le_bytes());
        file[150..152].copy_from_slice(&0x0002u16.to_le_bytes());
        file[152..154].copy_from_slice(&0x020bu16.to_le_bytes());
        file[511] = 0xff;
        file
    }

    #[test]
    fn hashes_the_complete_executable_and_rejects_invalid_headers() {
        let file = pe_bytes();
        assert_eq!(
            windows_x64_hash(&mut file.as_slice(), file.len()).unwrap(),
            (hex_digest(&Sha256::digest(&file)), file.len()),
        );
        for range in [0..2, 60..64, 128..132, 132..134, 148..150, 150..152, 152..154] {
            let mut invalid = file.clone();
            invalid[range].fill(0);
            assert_eq!(windows_x64_hash(&mut invalid.as_slice(), invalid.len()), Err(INVALID_PE));
        }
    }

    #[test]
    #[ignore = "requires native Windows hard-link support in the local target directory"]
    fn package_preflight_accepts_only_the_expected_cargo_executable_alias() {
        use super::{HOST, check};
        use std::{fs, path::Path, time::{SystemTime, UNIX_EPOCH}};

        let id = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        for case in ["single", "build", "split", "deps", "unrelated", "third", "legal"] {
            let checkout = target.join(format!("config-builder-link-{}-{id}-{case}", std::process::id()));
            fs::create_dir(&checkout).unwrap();
            let debug = checkout.join("target/debug");
            let deps = debug.join("deps");
            let out = debug.join(if case == "split" {
                "build/sora-commander-rust/1234567890abcdef/out"
            } else {
                "build/sora-commander-rust-1234567890abcdef/out"
            });
            fs::create_dir_all(&deps).unwrap();
            fs::create_dir_all(&out).unwrap();
            fs::create_dir(checkout.join("tools")).unwrap();
            for name in ["LICENSE", "NOTICE.md", "tools/config-builder.cmd"] {
                fs::write(checkout.join(name), b"synthetic test").unwrap();
            }
            let host = checkout.join(HOST);
            fs::write(&host, pe_bytes()).unwrap();
            if matches!(case, "build" | "split" | "third") {
                fs::hard_link(&host, out.join("sora_commander_rust.exe")).unwrap();
            }
            if case == "deps" {
                fs::hard_link(&host, deps.join("sora_commander_rust-1234567890abcdef.exe")).unwrap();
            }
            if matches!(case, "unrelated" | "third") {
                fs::hard_link(&host, checkout.join("unrelated.exe")).unwrap();
            }
            if case == "legal" {
                fs::hard_link(checkout.join("LICENSE"), checkout.join("legal-alias")).unwrap();
            }
            let result = check(checkout.to_str().unwrap());
            match case {
                "unrelated" | "third" => assert!(result.unwrap_err().starts_with(HOST)),
                "legal" => assert!(result.unwrap_err().starts_with("LICENSE: ")),
                _ => {
                    let report = result.unwrap();
                    assert_eq!(report["status"], "PACKAGE_PREFLIGHT_PASS");
                    assert_eq!(report["release_authorized"], false);
                    assert_eq!(report["manifest"][3]["sha256"], hex_digest(&Sha256::digest(pe_bytes())));
                }
            }
            assert!(!checkout.join("artifacts").exists());
        }
    }

    #[test]
    #[ignore = "requires native Windows filesystem access to the local target directory"]
    fn package_placement_keeps_the_verified_handle_and_refuses_a_collision() {
        use super::{EntryKind, ReadRoots, TEMP_ZIP, ZIP, create_directory, create_temporary_zip, place_zip};
        use std::{fs, io::Write, path::Path, time::{SystemTime, UNIX_EPOCH}};

        let id = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let fixture = target.join(format!("config-builder-zip-test-{}-{id}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        let checkout = fixture.to_str().unwrap();
        let roots = ReadRoots::from_args(["--read-root".to_owned(), checkout.to_owned()]).unwrap();
        let (mut walk, root) = roots.open_target(checkout, EntryKind::Directory).unwrap();
        walk.parents.push(root);
        create_directory(&mut walk, "output").unwrap();
        let output = fixture.join("output");
        let staged = output.join(TEMP_ZIP);
        let final_zip = output.join(ZIP);

        let mut first = create_temporary_zip(&walk).unwrap();
        first.write_all(b"verified candidate").unwrap();
        assert_eq!(fs::File::open(&staged).unwrap_err().raw_os_error(), Some(32));
        place_zip(&first).unwrap();
        walk.verify_child(&first, ZIP, EntryKind::File).unwrap();
        assert_eq!(fs::File::open(&final_zip).unwrap_err().raw_os_error(), Some(32));
        drop(first);
        assert!(!staged.try_exists().unwrap());
        assert_eq!(fs::read(&final_zip).unwrap(), b"verified candidate");

        let mut second = create_temporary_zip(&walk).unwrap();
        second.write_all(b"second candidate").unwrap();
        assert!(place_zip(&second).unwrap_err().contains("0xC0000035"));
        walk.verify_child(&second, TEMP_ZIP, EntryKind::File).unwrap();
        drop(second);
        assert_eq!(fs::read(&staged).unwrap(), b"second candidate");
        assert_eq!(fs::read(&final_zip).unwrap(), b"verified candidate");

        drop(walk);
        fs::remove_file(staged).unwrap();
        fs::remove_file(final_zip).unwrap();
        fs::remove_dir(output).unwrap();
        fs::remove_dir(fixture).unwrap();
    }
}
